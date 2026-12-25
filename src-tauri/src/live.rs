//! 即時來源（TASK-046C）：Claude 狀態檔、Codex 對話紀錄一變就更新，不用等 5 分鐘一次的官方查詢。
//! agy 的紀錄裡沒有額度，只當成「有人在用」的訊號，有動靜就去問官方（TASK-048）。
//! 只有這一條執行緒在等；沒有正在寫的 Codex 對話、也沒人用 agy 時，沒事件就 10 分鐘才醒一次。
use crate::agy_pulse::{Pulse, Step};
use crate::agy_statusline;
use crate::codex_tail::Tails;
use crate::fswatch::{self, FsEvent, Root};
use crate::hub::{self, Verdict};
use crate::model::{now_epoch, UsageWindow};
use crate::refresh::{publish, refresh_quietly, refresh_soon};
use crate::state::AppState;
use crate::tabstatus::{self, Tab};
use crate::{antigravity, applog, codex, snapshot, statusline};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

const STATUS: &str = "claude-status";
const SESSIONS: &str = "codex-sessions";
const HISTORY: &str = "codex-history";
const AGY: &str = "agy-activity";
const AGY_STATUS: &str = agy_statusline::FOLDER;
/// 保險：監看可能漏掉事件，也順便看設定裡的帳號有沒有增減
const BACKSTOP: Duration = Duration::from_secs(10 * 60);
/// Codex 開著檔不關，寫入時收不到事件，只能定時看長度
const CODEX_POLL: Duration = Duration::from_secs(5);
/// 可疑時問官方，兩次至少隔這麼久（秒）
const ASK_GAP: i64 = 60;

pub(crate) fn start(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || run(&app));
}

/// 一個 Codex 帳號的對話紀錄
struct CodexLog {
    key: String,
    tails: Tails,
}

fn run(app: &AppHandle) {
    let state = app.state::<AppState>();
    let status_dir = state.config_path.with_file_name(STATUS);
    let _ = std::fs::create_dir_all(&status_dir);
    let _ = std::fs::create_dir_all(status_dir.with_file_name(AGY_STATUS));
    let (tx, rx) = mpsc::channel();
    let mut homes = codex_homes(&state);
    let mut logs = codex_logs(&homes);
    let mut watching = fswatch::start(roots(&status_dir, &homes), tx.clone());
    let mut doubts = Doubts::default();
    let mut checked = Instant::now();
    // 在 Codex 打字後，對話檔可能晚一點才變長：多看兩次
    let mut look_again = 0;
    let mut pulse = Pulse::default();
    loop {
        let writing = look_again > 0 || logs.iter().any(|l| l.tails.is_active());
        let nap = if writing { CODEX_POLL } else { BACKSTOP };
        let nap = pulse.wait(Instant::now()).map_or(nap, |w| w.min(nap));
        let mut events: Vec<FsEvent> = rx.recv_timeout(nap).into_iter().collect();
        events.extend(rx.try_iter());
        let now = now_epoch();
        let backstop = checked.elapsed() >= BACKSTOP;
        if backstop {
            checked = Instant::now();
            let current = codex_homes(&state);
            if current != homes {
                homes = current;
                logs = codex_logs(&homes);
                drop(watching);
                watching = fswatch::start(roots(&status_dir, &homes), tx.clone());
            }
        }
        // 只看真的有寫檔的事件：剛開始監看的 Rescan 不代表有人在用
        if events.iter().any(|e| matches!(e, FsEvent::Changed { root: AGY, .. })) && agy_shown(&state) {
            antigravity::keep_warm(true);
            pulse.seen(Instant::now(), antigravity::ask_gap());
        }
        match pulse.step(Instant::now()) {
            Step::Ask => refresh_quietly(app, "antigravity"),
            Step::Stop => antigravity::keep_warm(false),
            Step::Wait => {}
        }
        let touched = |id: &str| backstop || events.iter().any(|e| matches!(e, FsEvent::Changed { root, .. } | FsEvent::Rescan { root } if *root == id));

        let mut found = Found::default();
        if touched(STATUS) {
            read_status(&state, &tabstatus::read_all(&status_dir), &mut doubts, now, &mut found);
        }
        if touched(AGY_STATUS) {
            read_agy(&state, antigravity::active_email(), &mut doubts, now, &mut found);
        }
        let typed = touched(HISTORY);
        let rescan = typed || look_again > 0 || events.contains(&FsEvent::Rescan { root: SESSIONS });
        look_again = if typed { 2 } else { (look_again - 1).max(0) };
        for log in &mut logs {
            for e in &events {
                if let FsEvent::Changed { root: SESSIONS, path } = e {
                    log.tails.add(path, now);
                }
            }
            if rescan {
                log.tails.scan(now);
            }
            if let Some(r) = log.tails.poll(now) {
                match hub::apply_indirect(&state, &log.key, r.at, &r.windows, now) {
                    Verdict::Changed => found.changed.push(log.key.clone()),
                    Verdict::AskOfficial if doubts.raise(signature(&log.key, "", &r.windows), now) => found.ask.push("codex"),
                    _ => {}
                }
            }
        }

        if found.offline || !found.changed.is_empty() {
            publish(app, &found.changed);
        }
        if !found.ask.is_empty() {
            refresh_soon(app, &found.ask);
        }
    }
}

fn codex_homes(state: &AppState) -> Vec<(String, PathBuf)> {
    let cfg = state.config.lock().unwrap();
    cfg.accounts.iter().filter(|a| a.provider == "codex").filter_map(|a| Some((a.id.clone(), codex::home(snapshot::cfg_dir(a).as_deref())?))).collect()
}

/// 有沒有顯示 agy 的帳號；全部隱藏就不用問
fn agy_shown(state: &AppState) -> bool {
    state.config.lock().unwrap().accounts.iter().any(|a| a.provider == "antigravity" && a.visible)
}

fn codex_logs(homes: &[(String, PathBuf)]) -> Vec<CodexLog> {
    homes.iter().map(|(key, home)| CodexLog { key: key.clone(), tails: Tails::new(home.join("sessions")) }).collect()
}

fn roots(status_dir: &Path, homes: &[(String, PathBuf)]) -> Vec<Root> {
    let json = |p: &Path| p.extension().is_some_and(|x| x == "json");
    let mut roots = vec![
        Root { id: STATUS, path: status_dir.into(), recursive: false, accept: json },
        Root { id: AGY_STATUS, path: status_dir.with_file_name(AGY_STATUS), recursive: false, accept: json },
    ];
    if let Some(path) = antigravity::activity_dir() {
        roots.push(Root { id: AGY, path, recursive: true, accept: |p| p.file_name().is_some_and(|n| n == "transcript.jsonl") });
    }
    for (_, home) in homes {
        roots.push(Root { id: SESSIONS, path: home.join("sessions"), recursive: true, accept: |p| p.extension().is_some_and(|x| x == "jsonl") });
        // 在 Codex 打字會寫這個檔：接續舊對話不會有新檔，靠它提早發現。資料夾裡其他檔會被自己的查詢動到，不看
        roots.push(Root { id: HISTORY, path: home.clone(), recursive: false, accept: |p| p.file_name().is_some_and(|n| n == "history.jsonl") });
    }
    roots
}

/// 這一輪的結果
#[derive(Default)]
struct Found {
    changed: Vec<String>,
    /// 離線卡片的數字變了
    offline: bool,
    ask: Vec<&'static str>,
}

/// 用狀態檔更新 Claude 帳號
fn read_status(state: &AppState, tabs: &[Tab], doubts: &mut Doubts, now: i64, found: &mut Found) {
    let accounts: Vec<(String, String, i64)> = {
        let cfg = state.config.lock().unwrap();
        let cache = state.cache.lock().unwrap();
        cfg.accounts.iter().filter(|a| a.provider == "claude").filter_map(|a| cache.get(&a.id).and_then(|c| Some((a.id.clone(), c.email.clone()?, c.queried_at)))).collect()
    };
    let mut ask = false;
    for (key, email, queried_at) in &accounts {
        let own = statusline::key(key);
        for tab in tabs {
            let same_account = tab.email.eq_ignore_ascii_case(email);
            if tab.key == own {
                // 這個設定資料夾剛 /login 換了帳號：不等 5 分鐘，馬上問官方
                let login = format!("login|{own}|{}", tab.email.to_lowercase());
                if same_account {
                    doubts.settle(&format!("login|{own}|"));
                } else if tab.at > *queried_at {
                    ask |= doubts.raise(login, now);
                }
            }
            if !same_account {
                continue;
            }
            let windows = tab.windows(now);
            match hub::apply_indirect(state, key, tab.at, &windows, now) {
                Verdict::Changed if !found.changed.contains(key) => found.changed.push(key.clone()),
                Verdict::AskOfficial => ask |= doubts.raise(signature(key, &tab.key, &windows), now),
                _ => {}
            }
        }
    }
    found.offline = hub::apply_tabs(state, tabs, now);
    if ask {
        found.ask.push("claude");
    }
}

/// 用 agy 視窗狀態列存下的額度更新目前帳號（設定頁打開開關才會有這個檔）
fn read_agy(state: &AppState, login: Option<String>, doubts: &mut Doubts, now: i64, found: &mut Found) {
    let Some(r) = state.config_path.parent().and_then(agy_statusline::read) else { return };
    // 視窗可能是換帳號之前開的：只收目前登入的帳號
    if !login.as_ref().is_some_and(|e| e.eq_ignore_ascii_case(&r.email)) {
        return;
    }
    let key = snapshot::agy_id(&login);
    let Some(known) = state.cache.lock().unwrap().get(&key).map(|c| c.windows.clone()) else { return };
    let windows = r.windows(&known, now);
    match hub::apply_indirect(state, &key, r.at, &windows, now) {
        Verdict::Changed => found.changed.push(key),
        Verdict::AskOfficial if doubts.raise(signature("antigravity", "", &windows), now) => found.ask.push("antigravity"),
        _ => {}
    }
}

fn signature(key: &str, tab: &str, windows: &[UsageWindow]) -> String {
    let numbers: Vec<_> = windows.iter().map(|w| (w.label.minutes, w.used_percent, w.resets_at)).collect();
    format!("numbers|{key}|{tab}|{numbers:?}")
}

/// 可疑的內容：同一份只問一次官方。閒置分頁會一直重寫同一份舊數字，不能每次都去問
#[derive(Default)]
struct Doubts {
    seen: HashSet<String>,
    asked_at: i64,
}

impl Doubts {
    /// true＝現在去問。還沒到間隔的不記下，下次事件再來問
    fn raise(&mut self, what: String, now: i64) -> bool {
        if now - self.asked_at < ASK_GAP || self.seen.contains(&what) {
            return false;
        }
        if self.seen.len() >= 200 {
            self.seen.clear();
        }
        applog::log(&format!("live numbers look wrong ({}); ask official", what.split('|').take(2).collect::<Vec<_>>().join(" ")));
        self.seen.insert(what);
        self.asked_at = now;
        true
    }

    /// 解決了：以後再發生要重新問
    fn settle(&mut self, prefix: &str) {
        self.seen.retain(|s| !s.starts_with(prefix));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{CacheEntry, OfflineEntry};
    use crate::model::WindowLabel;
    use crate::state::test_state;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;

    fn week(used: f64, reset: i64) -> Vec<UsageWindow> {
        vec![UsageWindow::new(WindowLabel::from_minutes(10080, None), used, Some(reset))]
    }

    /// claude:default 目前是 a 帳號 40%；b 是換出去的帳號 70%
    fn setup(name: &str) -> (AppState, PathBuf) {
        let state = test_state(name);
        state.cache.lock().unwrap().insert("claude:default".into(), CacheEntry { email: Some("a@example.invalid".into()), queried_at: NOW, windows: week(40.0, NOW + DAY) });
        state.offline.lock().unwrap().push(OfflineEntry { email: "b@example.invalid".into(), queried_at: NOW, windows: week(70.0, NOW + 3 * DAY), from_tab: false });
        hub::touch(&state);
        let dir = state.config_path.with_file_name(STATUS);
        std::fs::create_dir_all(&dir).unwrap();
        (state, dir)
    }
    fn write(dir: &Path, file: &str, email: &str, at: i64, used: f64, reset: i64) {
        std::fs::write(dir.join(format!("{file}.json")), json!({"v":1,"captured_at":at,"email":email,"seven_day":{"used_percentage":used,"resets_at":reset}}).to_string()).unwrap();
    }
    fn step(state: &AppState, dir: &Path, doubts: &mut Doubts, now: i64) -> Found {
        let mut found = Found::default();
        read_status(state, &tabstatus::read_all(dir), doubts, now, &mut found);
        found
    }
    fn used(state: &AppState) -> f64 {
        state.cache.lock().unwrap()["claude:default"].windows[0].used_percent
    }

    #[test]
    fn any_tab_of_the_same_account_updates_the_card() {
        let (state, dir) = setup("live-tabs");
        let mut doubts = Doubts::default();
        write(&dir, "tab1", "A@example.invalid", NOW + 5, 42.0, NOW + DAY);
        write(&dir, "tab2", "b@example.invalid", NOW + 6, 71.0, NOW + 3 * DAY);
        let f = step(&state, &dir, &mut doubts, NOW + 7);
        assert_eq!((f.changed, f.offline, f.ask.len()), (vec!["claude:default".to_string()], true, 0));
        assert_eq!((used(&state), state.offline.lock().unwrap()[0].windows[0].used_percent), (42.0, 71.0));
        // 同樣的數字只換時間：不用重畫
        write(&dir, "tab1", "a@example.invalid", NOW + 9, 42.0, NOW + DAY);
        write(&dir, "tab2", "b@example.invalid", NOW + 9, 71.0, NOW + 3 * DAY);
        let f = step(&state, &dir, &mut doubts, NOW + 10);
        assert!(f.changed.is_empty() && !f.offline && f.ask.is_empty());
    }

    #[test]
    fn agy_window_updates_only_the_signed_in_account() {
        let state = test_state("live-agy");
        let login = Some("a@example.invalid".to_string());
        let key = snapshot::agy_id(&login);
        let account = crate::config::AccountCfg { id: key.clone(), provider: "antigravity".into(), dir: login.clone(), name: String::new(), visible: true, extra: false };
        state.config.lock().unwrap().accounts.push(account);
        let known = vec![UsageWindow { group: Some("Gemini".into()), ..week(10.0, NOW + DAY).remove(0) }];
        state.cache.lock().unwrap().insert(key.clone(), CacheEntry { email: login.clone(), queried_at: NOW, windows: known });
        let dir = state.config_path.with_file_name(AGY_STATUS);
        std::fs::create_dir_all(&dir).unwrap();
        let mut doubts = Doubts::default();
        let mut go = |email: &str, at: i64, left: f64, reset: i64| {
            let reset = chrono::DateTime::from_timestamp(reset, 0).unwrap().to_rfc3339();
            let v = json!({"v":1,"captured_at":at,"email":email,"quota":{"gemini-weekly":{"remaining_fraction":left,"reset_time":reset}}});
            std::fs::write(dir.join("default.json"), v.to_string()).unwrap();
            let mut found = Found::default();
            read_agy(&state, login.clone(), &mut doubts, at + 1, &mut found);
            let used = state.cache.lock().unwrap()[&key].windows[0].used_percent.round();
            (found.changed.len(), found.ask.len(), used)
        };
        assert_eq!(go("A@example.invalid", NOW + 5, 0.88, NOW + DAY), (1, 0, 12.0));
        assert_eq!(go("b@example.invalid", NOW + 6, 0.5, NOW + DAY), (0, 0, 12.0)); // 換帳號前開的視窗
        assert_eq!(go("a@example.invalid", NOW + 7, 0.95, NOW + DAY), (0, 0, 12.0)); // 閒置視窗的舊數字
        assert_eq!(go("a@example.invalid", NOW + 80, 0.87, NOW + 3 * DAY), (0, 1, 12.0)); // 對不上 → 問官方
        assert_eq!(go("a@example.invalid", NOW + 200, 0.87, NOW + 3 * DAY), (0, 0, 12.0)); // 同一份只問一次
    }

    #[test]
    fn login_change_asks_official_once() {
        let (state, dir) = setup("live-login");
        let mut doubts = Doubts::default();
        let own = statusline::key("claude:default");
        write(&dir, &own, "c@example.invalid", NOW + 100, 5.0, NOW + 5 * DAY);
        assert_eq!(step(&state, &dir, &mut doubts, NOW + 101).ask, ["claude"]);
        for i in 0..20 {
            write(&dir, &own, "c@example.invalid", NOW + 200 + i, 5.0, NOW + 5 * DAY);
            assert!(step(&state, &dir, &mut doubts, NOW + 200 + i).ask.is_empty());
        }
        assert_eq!(used(&state), 40.0);
        // 換回來、再換一次：要重新問
        write(&dir, &own, "a@example.invalid", NOW + 300, 41.0, NOW + DAY);
        assert_eq!(step(&state, &dir, &mut doubts, NOW + 301).changed.len(), 1);
        write(&dir, &own, "c@example.invalid", NOW + 400, 5.0, NOW + 5 * DAY);
        assert_eq!(step(&state, &dir, &mut doubts, NOW + 401).ask, ["claude"]);
    }

    #[test]
    fn idle_tab_with_foreign_numbers_does_not_keep_asking() {
        let (state, dir) = setup("live-foreign");
        let mut doubts = Doubts::default();
        let mut asked = 0;
        for i in 0..20 {
            let at = NOW + 100 * (i + 1);
            // 寫 a 的名字、數字卻是 b 的；中間夾著正常分頁的更新
            write(&dir, "idle", "a@example.invalid", at, 70.0, NOW + 3 * DAY);
            asked += step(&state, &dir, &mut doubts, at).ask.len();
            write(&dir, "busy", "a@example.invalid", at + 50, 40.0 + i as f64, NOW + DAY);
            asked += step(&state, &dir, &mut doubts, at + 50).ask.len();
        }
        assert_eq!((asked, used(&state)), (1, 59.0));
    }

    #[test]
    fn questions_are_at_least_a_minute_apart_but_not_lost() {
        let mut d = Doubts::default();
        assert!(d.raise("x".into(), NOW));
        assert!(!d.raise("y".into(), NOW + 59));
        assert!(d.raise("y".into(), NOW + 60));
        assert!(!d.raise("x".into(), NOW + 600));
    }
}
