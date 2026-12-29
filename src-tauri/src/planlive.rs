//! 額度規劃的即時更新（TASK-046B）：合併高頻刷新、面板關閉時略過重組畫面、維護快取與過期狀態。
use crate::model::{now_epoch, Provider};
use crate::plan_types::{ModelShare, Sample};
use crate::planview::{self, Inputs, Row};
use crate::state::{zh_of, AppState};
use crate::panel;
use crate::{applog, cache, credits, history, ledger, modelusage, modelusage_cache, snapshot};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager};

const COALESCE_WAIT: Duration = Duration::from_millis(250);
/// 面板關著、數字沒變也至少隔這麼久（秒）算一次：券快到期的提醒和時間有關，和數字有沒有變無關
const REBUILD_EVERY: i64 = 270;

#[derive(Default)]
struct Shared {
    view: Option<Value>,
    notified: HashSet<String>,
    stale: bool,
    built_at: i64,
}
static SHARED: Mutex<Option<Shared>> = Mutex::new(None);

fn with_shared<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    let mut g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Shared::default))
}

struct CoalesceState {
    running: bool,
    pending: bool,
    changed: Vec<String>,
}

/// 合併太密的重算呼叫：第一次立刻跑，跑完等一段冷卻時間；期間有新待辦就合併再跑一次。
struct Coalescer {
    state: Mutex<CoalesceState>,
    cooldown: Duration,
}

impl Coalescer {
    const fn new(cooldown: Duration) -> Self {
        Self { state: Mutex::new(CoalesceState { running: false, pending: false, changed: Vec::new() }), cooldown }
    }

    fn submit(&self, changed: &[String], mut run: impl FnMut(&[String])) {
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            s.pending = true;
            for k in changed {
                if !s.changed.contains(k) {
                    s.changed.push(k.clone());
                }
            }
            if s.running {
                return;
            }
            s.running = true;
        }
        // run 若 panic 也要交出執行權，避免後續刷新全部卡住
        struct RunGuard<'a>(&'a Coalescer);
        impl Drop for RunGuard<'_> {
            fn drop(&mut self) {
                let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                s.running = false;
            }
        }
        let guard = RunGuard(self);
        loop {
            let batch = {
                let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !s.pending {
                    s.running = false;
                    // 已在同一把鎖裡確認無待辦並交出執行權，不必再進 Drop
                    std::mem::forget(guard);
                    return;
                }
                s.pending = false;
                std::mem::take(&mut s.changed)
            };
            run(&batch);
            if !self.cooldown.is_zero() {
                std::thread::sleep(self.cooldown);
            }
        }
    }
}

static COALESCER: Coalescer = Coalescer::new(COALESCE_WAIT);

fn emails_of(app: &AppHandle, providers: &[Provider]) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = providers.iter().filter_map(|p| p.account_full.as_ref().map(|e| (p.key.clone(), e.to_lowercase()))).collect();
    for e in app.state::<AppState>().offline.lock().unwrap().iter() {
        map.insert(format!("offline:{}", cache::offline_id(&e.email)), e.email.to_lowercase());
    }
    map
}

fn claude_project_dirs(app: &AppHandle) -> Vec<PathBuf> {
    let cfg = app.state::<AppState>().config.lock().unwrap().clone();
    let mut dirs: Vec<PathBuf> = cfg.accounts.iter().filter(|a| a.provider == "claude").filter_map(snapshot::cfg_dir).map(|d| d.join("projects")).collect();
    dirs.sort();
    modelusage_cache::unique_dirs(dirs)
}

fn model_shares(rows: &[Row], hist: &[Sample]) -> HashMap<String, Vec<ModelShare>> {
    let since_of = |account: &str| rows.iter().find(|r| r.id == account).map_or(i64::MAX, |r| r.resets_at - planview::WEEK);
    let account_at = |t: i64| history::account_at(hist, "claude", t);
    let grouped = modelusage_cache::with_rows(|m| modelusage::by_account(m, &account_at, &since_of));
    grouped
        .into_iter()
        .filter_map(|(account, usages)| {
            let used = rows.iter().find(|r| r.id == account).map(|r| 100.0 - r.weekly_left)?;
            Some((account, modelusage::shares(&usages, used)))
        })
        .collect()
}

/// 給背景執行緒用：合併太密的刷新呼叫，減少重複計算
pub(crate) fn on_refresh(app: &AppHandle, changed: &[String]) {
    COALESCER.submit(changed, |batch| recompute(app, batch));
}

/// 立刻重算：記歷史（只記 changed 這些帳號）、視面板狀態決定要不要組畫面、通知面板、發通知
pub(crate) fn recompute(app: &AppHandle, changed: &[String]) {
    recompute_inner(app, changed, false);
}

fn recompute_inner(app: &AppHandle, changed: &[String], force: bool) {
    // 三家的執行緒和主執行緒可能同時進來：排隊算，而且輪到了才拿快照，後算完的一定比較新。
    // 提醒視窗需要主執行緒，要等放開 turn 才能碰，否則會互等卡死
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let providers = &app.state::<AppState>().snapshot.lock().unwrap().providers.clone();
    let updated: Vec<Provider> = providers.iter().filter(|p| changed.contains(&p.key)).cloned().collect();
    let dir = planview::app_dir(app);
    let cfg = planview::load_cfg(&dir);
    let now = now_epoch();
    let emails = emails_of(app, providers);
    let codex_credits = crate::codex::last_credits();
    let mut manual = credits::load(&dir.join("reset-credits.json"));
    if credits::prune_expired(&mut manual, now) > 0 {
        let _ = credits::save(&dir.join("reset-credits.json"), &manual);
    }
    let empty = HashMap::new();
    let rows_of = |providers: &[Provider]| {
        planview::rows(&Inputs { providers, emails: &emails, codex_credits: &codex_credits, manual: &manual, history: &[], shares: &empty, now, tz_offset: cfg.tz_offset })
    };
    let current = rows_of(providers);
    let fresh = planview::samples(&rows_of(&updated), now);
    // 用券偵測：每週用量在重置時間前大降。記下前後的重置時間，用來確認用券後重置日期會不會變
    let rec = ledger::record(&dir.join("history.json"), &fresh, now, cfg.tz_offset, |hist, admitted| {
        for cur in admitted {
            if let Some(prev) = hist.iter().rfind(|s| s.account == cur.account) {
                if history::looks_like_credit_use(prev, cur) {
                    applog::log(&format!(
                        "credit use detected provider={} used {:.0}->{:.0} resets_at {:?}->{:?}",
                        cur.provider, prev.weekly_used, cur.weekly_used, prev.weekly_resets_at, cur.weekly_resets_at
                    ));
                }
            }
        }
    });
    // 分頁帳號另存一檔：history.json 還用來判斷「那時登入的是哪個帳號」（模型用量歸戶），混進去會算錯人
    let tabs = ledger::record(&dir.join("tab-history.json"), &planview::tab_samples(&current, now), now, cfg.tz_offset, |_, _| {});
    let admitted = rec.admitted + tabs.admitted;
    let panel_open = panel::is_awake();
    // 面板沒開或藏著、沒有新記下的樣本、剛剛才算過：略過組畫面，只標記過期，等下次打開面板再補算
    if !force && !panel_open && admitted == 0 && with_shared(|s| now - s.built_at < REBUILD_EVERY) {
        with_shared(|s| s.stale = true);
        return;
    }
    let show_models = cfg.model_usage && current.iter().any(|r| r.provider == "claude");
    let shares = if show_models { model_shares(&current, &rec.history) } else { HashMap::new() };
    let mut all_history = rec.history;
    all_history.extend(tabs.history);
    all_history.sort_by_key(|s| s.t);
    let built = planview::build(&Inputs { providers, emails: &emails, codex_credits: &codex_credits, manual: &manual, history: &all_history, shares: &shares, now, tz_offset: cfg.tz_offset });
    let zh = zh_of(&app.state::<AppState>().config.lock().unwrap());
    let notes = with_shared(|s| {
        s.view = Some(built.view.clone());
        s.stale = false;
        s.built_at = now;
        planview::notices(&built.rows, &built.plans, &built.paces, now, zh, &mut s.notified)
    });
    if force || admitted > 0 {
        planview::save_last_view(&dir, &built.view);
    }
    panel::emit(app, "plan", built.view);
    drop(turn);
    crate::alert::on_rows(app, &built.rows, now, zh);
    for n in notes {
        crate::alert::show(app, n);
    }
    if show_models {
        let handle = app.clone();
        modelusage_cache::refresh_in_background(claude_project_dirs(app), now - 8 * planview::DAY, now, move || {
            rebuild(&handle);
        });
    }
}

/// 用目前的快照重算（券或設定變動後，一定要組畫面並更新 last-view.json）
pub(crate) fn rebuild(app: &AppHandle) -> Value {
    recompute_inner(app, &[], true);
    with_shared(|s| s.view.clone()).unwrap_or(Value::Null)
}

#[tauri::command]
pub(crate) fn get_plan_view(app: AppHandle, tz_offset: Option<i64>) -> Value {
    let dir = planview::app_dir(&app);
    let mut cfg = planview::load_cfg(&dir);
    let tz_changed = tz_offset.is_some_and(|tz| tz.abs() <= 14 * planview::HOUR && tz != cfg.tz_offset);
    if let (true, Some(tz)) = (tz_changed, tz_offset) {
        cfg.tz_offset = tz;
        planview::save_cfg(&dir, &cfg);
    }
    let (view, stale) = with_shared(|s| (s.view.clone(), s.stale));
    if stale {
        recompute(&app, &[]);
        return with_shared(|s| s.view.clone()).unwrap_or(Value::Null);
    }
    match view {
        Some(v) if !tz_changed => v,
        Some(_) => rebuild(&app),
        // 剛啟動還沒算好：不在這裡算（會卡住畫面），先給上次的；啟動時的查詢算完會送 plan 事件
        None => planview::load_last_view(&dir).unwrap_or(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::mpsc;
    use std::time::Instant;

    #[test]
    fn coalescer_runs_first_immediately() {
        let c = Coalescer::new(Duration::from_millis(250));
        let start = Instant::now();
        let mut first_delay = None;
        c.submit(&["a".into()], |batch| {
            assert_eq!(batch, ["a"]);
            first_delay = Some(start.elapsed());
        });
        assert!(first_delay.unwrap() < Duration::from_millis(100));
    }

    #[test]
    fn coalescer_batches_twenty_calls_during_run_into_one() {
        let c = Coalescer::new(Duration::from_millis(20));
        let runs: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        std::thread::scope(|s| {
            let c_ref = &c;
            let runs_ref = &runs;
            s.spawn(move || {
                c_ref.submit(&["init".into()], |batch| {
                    let idx = {
                        let mut g = runs_ref.lock().unwrap();
                        g.push(batch.to_vec());
                        g.len() - 1
                    };
                    if idx == 0 {
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    }
                });
            });

            entered_rx.recv().unwrap();
            for i in 0..20 {
                c.submit(&[format!("acc-{i}")], |_| panic!("已經有人在跑時不該由呼叫端執行"));
            }
            release_tx.send(()).unwrap();
        });

        let runs = runs.into_inner().unwrap();
        assert_eq!(runs.len(), 2, "途中來 20 次應只多跑 1 次：{runs:?}");
        assert_eq!(runs[0], vec!["init"]);
        assert_eq!(runs[1].len(), 20);
        for i in 0..20 {
            assert!(runs[1].contains(&format!("acc-{i}")));
        }
    }

    #[test]
    fn coalescer_eight_threads_five_hundred_submits_lose_nothing() {
        let c = Coalescer::new(Duration::from_millis(1));
        let seen: Mutex<HashSet<String>> = Mutex::new(HashSet::new());

        std::thread::scope(|s| {
            for t in 0..8 {
                let c_ref = &c;
                let seen_ref = &seen;
                s.spawn(move || {
                    for i in (t..500).step_by(8) {
                        let key = format!("k-{i}");
                        c_ref.submit(&[key], |batch| {
                            let mut g = seen_ref.lock().unwrap();
                            for k in batch {
                                g.insert(k.clone());
                            }
                        });
                    }
                });
            }
        });

        let got = seen.into_inner().unwrap();
        assert_eq!(got.len(), 500);
        for i in 0..500 {
            assert!(got.contains(&format!("k-{i}")));
        }
    }

    #[test]
    fn coalescer_recovers_after_panic() {
        let c = Coalescer::new(Duration::from_millis(1));
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            c.submit(&["boom".into()], |_| panic!("simulated recompute panic"));
        }));
        assert!(panicked.is_err());

        let mut got = Vec::new();
        c.submit(&["after".into()], |batch| got.extend_from_slice(batch));
        assert_eq!(got, vec!["after"]);
    }
}
