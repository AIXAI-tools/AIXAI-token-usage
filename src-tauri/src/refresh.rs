//! 定時查詢（三家各查各的）、查完後更新畫面與通知
use crate::config::{AccountCfg, PLATFORMS};
use crate::hub::{self, Reading};
use crate::model::{now_epoch, Provider, Reason, Snapshot};
use crate::snapshot::{accounts_of, fetch_platform_in, is_removable, Fetched};
use crate::state::{platform_name, zh_of, AppState};
use crate::tray::{update_tray, PANEL};
use crate::{applog, notify, tabstatus};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;

pub(crate) const REFRESH_EVERY: Duration = Duration::from_secs(5 * 60);

/// 定時與手動更新：三家同時開始，馬上返回；正在查的那家等它查完就好，不多查一次
pub(crate) fn refresh_all(app: &AppHandle) {
    request(app, &PLATFORMS, false, true);
}

/// 設定變動後重查指定的家；那一家正在查的話，查完再查一次（正在跑的那次用的是舊設定）
pub(crate) fn refresh_soon(app: &AppHandle, families: &[&'static str]) {
    request(app, families, true, true);
}

/// 使用中每 20 秒一次的背景更新：面板不顯示「更新中」，免得一直閃
pub(crate) fn refresh_quietly(app: &AppHandle, family: &'static str) {
    request(app, &[family], true, false);
}

fn request(app: &AppHandle, families: &[&'static str], again: bool, show: bool) {
    let state = app.state::<AppState>();
    let start: Vec<&'static str> = {
        let mut gate = state.gate.lock().unwrap();
        families.iter().copied().filter(|f| gate.begin(f, again)).collect()
    };
    if start.is_empty() {
        return;
    }
    if show {
        hub::touch(&state);
        emit_panel(app); // 先讓面板顯示「更新中」
    }
    for family in start {
        let app = app.clone();
        std::thread::spawn(move || {
            let state = app.state::<AppState>();
            let app_dir = state.config_path.parent().unwrap_or(Path::new(""));
            let run = || drive(&state, family, |a| fetch_platform_in(app_dir, a), |changed| publish(&app, changed));
            if catch_unwind(AssertUnwindSafe(run)).is_err() {
                applog::log(&format!("ERROR refresh {family} panicked"));
                state.gate.lock().unwrap().release(family);
                hub::touch(&state);
                emit_panel(&app);
            }
        });
    }
}

/// 一家從頭查到尾。query、publish 由外面給，測試時不用真的連線
fn drive(state: &AppState, family: &'static str, query: impl Fn(&AccountCfg) -> Fetched, publish: impl Fn(&[String])) {
    loop {
        let changed = run_family(state, family, &query, &publish);
        let again = state.gate.lock().unwrap().finish(family);
        hub::touch(state); // 「查詢中」要跟最後一筆數字一起變
        publish(&changed);
        if !again {
            break;
        }
    }
}

/// 查這一家的每個帳號，查到一個就送出一個；最後一個留給呼叫端送。回傳還沒送出的帳號
fn run_family(state: &AppState, family: &str, query: &impl Fn(&AccountCfg) -> Fetched, publish: &impl Fn(&[String])) -> Vec<String> {
    let (accounts, agy_current) = accounts_of(state, family);
    let switched = |a: &AccountCfg| family == "antigravity" && a.id != agy_current;
    let (to_query, keep): (Vec<_>, Vec<_>) = accounts.iter().partition(|a| a.visible && !switched(a));
    for a in keep {
        let reason = a.visible.then(|| Reason::new("agy_switched"));
        if let Some(p) = hub::apply(state, &a.id, is_removable(a, &agy_current), Reading::Keep(reason), now_epoch()) {
            log_result(&p, None);
        }
    }
    let mut changed = vec![];
    for a in to_query {
        if !changed.is_empty() {
            publish(&std::mem::take(&mut changed));
        }
        let (now, timer) = (now_epoch(), Instant::now());
        let fetched = query(a);
        if let Some(p) = hub::apply(state, &a.id, is_removable(a, &agy_current), Reading::Queried(fetched), now) {
            log_result(&p, Some(timer.elapsed()));
            changed.push(p.key);
        }
    }
    if family == "claude" {
        if let Some(dir) = state.config_path.parent() {
            hub::apply_tabs(state, &tabstatus::read_all(&dir.join("claude-status")), now_epoch());
        }
    }
    changed
}

fn log_result(p: &Provider, took: Option<Duration>) {
    applog::log(&format!(
        "refresh {} visible={} status={} source={} reason={} ms={}",
        p.key,
        p.visible,
        p.status,
        p.source.as_deref().unwrap_or("-"),
        p.reason.as_ref().map(|r| r.key.as_str()).unwrap_or("-"),
        took.map_or("-".into(), |t| t.as_millis().to_string())
    ));
}

/// 數字變了之後要做的事，畫面排最前面。changed＝這次查到的帳號；三家的執行緒可能同時進來
pub(crate) fn publish(app: &AppHandle, changed: &[String]) {
    let snap = emit_snapshot(app);
    hub::save(&app.state::<AppState>());
    send_notifications(app, &snap, changed);
    crate::terminal::write_now(app); // Claude Code 狀態列後面接的 Codex／agy 額度
    crate::planlive::on_refresh(app, changed); // 重置券、每日目標、模型用量
}

pub(crate) fn account_title(p: &Provider) -> String {
    let who = if !p.name.is_empty() { p.name.clone() } else { p.account_masked.clone().unwrap_or_default() };
    if who.is_empty() {
        platform_name(&p.id).to_string()
    } else {
        format!("{} · {}", platform_name(&p.id), who)
    }
}

fn send_notifications(app: &AppHandle, snap: &Snapshot, changed: &[String]) {
    let state = app.state::<AppState>();
    let now = now_epoch();
    let (zh, threshold, on_reset) = {
        let c = state.config.lock().unwrap();
        (zh_of(&c), c.notify_threshold, c.notify_on_reset)
    };
    let live = |p: &&Provider| changed.contains(&p.key) && p.visible && p.status == "ok" && matches!(p.source.as_deref(), Some("live") | Some("local_log") | Some("statusline"));
    let messages: Vec<(String, String)> = {
        let mut tracker = state.tracker.lock().unwrap();
        snap.providers
            .iter()
            .filter(live)
            .flat_map(|p| tracker.evaluate(&p.key, &p.windows, threshold, on_reset, now).into_iter().map(|n| notify::message(zh, &account_title(p), &n)).collect::<Vec<_>>())
            .collect()
    };
    for (title, body) in messages {
        let _ = app.notification().builder().title(title).body(body).show();
    }
}

fn emit_panel(app: &AppHandle) -> Snapshot {
    let snap = app.state::<AppState>().snapshot.lock().unwrap().clone();
    let _ = app.emit_to(PANEL, "snapshot", snap.clone());
    snap
}

/// 不重新查詢，用現有資料更新面板和圖示。同時送出時先後可能顛倒，面板只收序號比較大的
pub(crate) fn emit_snapshot(app: &AppHandle) -> Snapshot {
    let snap = emit_panel(app);
    update_tray(app);
    snap
}

/// 背景定時更新：啟動時一次，之後每 5 分鐘
pub(crate) fn spawn_refresh_loop(app: &AppHandle) {
    let handle = app.clone();
    // 測試用：設了 AITOKEN_SHOW_ON_START 就在第一次查詢後直接打開面板（方便截圖驗證）
    let show_on_start = std::env::var_os("AITOKEN_SHOW_ON_START").is_some();
    std::thread::spawn(move || {
        refresh_all(&handle);
        if show_on_start {
            while !handle.state::<AppState>().gate.lock().unwrap().idle() {
                std::thread::sleep(Duration::from_millis(200));
            }
            // 等網頁載入完成再打開，太早顯示會被初始化時的失焦事件收起來
            std::thread::sleep(Duration::from_secs(2));
            let h = handle.clone();
            let _ = handle.run_on_main_thread(move || crate::tray::toggle_panel(&h));
        }
        loop {
            std::thread::sleep(REFRESH_EVERY);
            refresh_all(&handle);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{UsageWindow, WindowLabel};
    use crate::state::test_state;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn answer(used: f64) -> Fetched {
        let w = UsageWindow::new(WindowLabel::from_minutes(10080, None), used, Some(now_epoch() + 86_400));
        Fetched { email: Some("a@example.invalid".into()), as_of: None, outcome: Ok((vec![w], "live")), keep_scoped: false }
    }

    #[test]
    fn slow_provider_does_not_delay_the_others() {
        let state = test_state("refresh-parallel");
        let shown = Mutex::new(vec![]);
        let begin = Instant::now();
        std::thread::scope(|s| {
            for family in PLATFORMS {
                assert!(state.gate.lock().unwrap().begin(family, false));
                let (state, shown) = (&state, &shown);
                s.spawn(move || {
                    let query = |_: &AccountCfg| {
                        std::thread::sleep(Duration::from_millis(if family == "claude" { 1500 } else { 50 }));
                        answer(10.0)
                    };
                    drive(state, family, query, |changed| {
                        assert_eq!(changed.len(), 1);
                        shown.lock().unwrap().push((family, begin.elapsed()));
                    });
                });
            }
        });
        let shown = shown.into_inner().unwrap();
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[2].0, "claude");
        assert!(shown[..2].iter().all(|(_, t)| *t < Duration::from_millis(1000)), "{shown:?}");
        assert!(state.gate.lock().unwrap().idle() && !state.snapshot.lock().unwrap().refreshing);
    }

    #[test]
    fn asking_five_times_during_a_query_adds_one_query() {
        let state = test_state("refresh-again");
        let queries = AtomicUsize::new(0);
        assert!(state.gate.lock().unwrap().begin("codex", true));
        let query = |_: &AccountCfg| {
            if queries.fetch_add(1, Ordering::SeqCst) == 0 {
                for _ in 0..5 {
                    assert!(!state.gate.lock().unwrap().begin("codex", true));
                }
            }
            answer(10.0)
        };
        let busy = Mutex::new(vec![]);
        drive(&state, "codex", query, |_| busy.lock().unwrap().push(state.snapshot.lock().unwrap().refreshing));
        assert_eq!(queries.load(Ordering::SeqCst), 2);
        assert_eq!(busy.into_inner().unwrap(), [true, false]); // 還要再查一次時，畫面仍是「更新中」
    }

    #[test]
    fn hidden_account_is_not_queried() {
        let state = test_state("refresh-hidden");
        state.config.lock().unwrap().find_mut("codex:default").unwrap().visible = false;
        state.gate.lock().unwrap().begin("codex", false);
        drive(&state, "codex", |_| panic!("隱藏的帳號不該查"), |changed| assert!(changed.is_empty()));
        assert!(state.snapshot.lock().unwrap().providers.iter().any(|p| p.key == "codex:default" && !p.visible));
    }
}
