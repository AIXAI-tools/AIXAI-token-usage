// Claude 額度：先問官方 CLI（claude_cli.rs，0 token）；失敗才讀本機狀態列檔案。
use crate::claude_cli::Usage;
use crate::config::home_dir;
use crate::model::{now_epoch, Reason, UsageWindow, WindowLabel};
use crate::statusline;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

pub struct ClaudeResult {
    pub email: Option<String>,
    pub captured_at: Option<i64>,
    pub windows: Result<Vec<UsageWindow>, Reason>,
    /// true＝這次由官方 CLI 即時讀到；false＝狀態列檔案
    pub live: bool,
    /// 見 `Usage::scoped_known`；狀態列檔案沒有單一模型額度，一律 false
    pub scoped_known: bool,
}

pub fn default_dir() -> Option<PathBuf> {
    // 測試用：AITOKEN_CLAUDE_HOME 可把預設資料夾指到別處
    if let Some(p) = std::env::var_os("AITOKEN_CLAUDE_HOME") {
        return Some(PathBuf::from(p));
    }
    home_dir().map(|h| h.join(".claude"))
}

/// 帳號 email：預設資料夾在 ~/.claude.json，額外資料夾在 <資料夾>\.claude.json
fn read_email(dir: &Path) -> Option<String> {
    // .claude.json 約 0.4 MB，每輪查詢前後都會查 email；大小與修改時間沒變就沿用記憶。
    // 剛寫過的檔案不記：同一瞬間再寫一次、email 又一樣長時，大小與修改時間都看不出差別
    const SETTLED: std::time::Duration = std::time::Duration::from_secs(2);
    type Known = HashMap<PathBuf, (u64, SystemTime, String)>;
    static CACHE: Mutex<Option<Known>> = Mutex::new(None);
    let home = home_dir();
    let is_default = home.as_ref().is_some_and(|h| h.join(".claude") == dir);
    let file = if is_default { home?.join(".claude.json") } else { dir.join(".claude.json") };
    // 先取中繼資料再讀內容，這樣讀到一半被改寫時下次一定會重讀
    let meta = std::fs::metadata(&file).ok()?;
    let stamp = meta.modified().ok().filter(|m| m.elapsed().is_ok_and(|age| age >= SETTLED)).map(|m| (meta.len(), m));
    if let Some((len, mtime)) = stamp {
        let g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((l, m, email)) = g.as_ref().and_then(|c| c.get(&file)) {
            if *l == len && *m == mtime {
                return Some(email.clone());
            }
        }
    }
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).ok()?).ok()?;
    let email = v.pointer("/oauthAccount/emailAddress").and_then(Value::as_str).map(str::to_string)?;
    if let Some((len, mtime)) = stamp {
        let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        g.get_or_insert_with(HashMap::new).insert(file, (len, mtime, email.clone()));
    }
    Some(email)
}

pub fn fetch(app_dir: &Path, account_id: &str, dir: &Path) -> ClaudeResult {
    let now = now_epoch();
    // 預設資料夾不設 CLAUDE_CONFIG_DIR；額外帳號資料夾才指定
    let config_dir = (default_dir().as_deref() != Some(dir) && !dir.as_os_str().is_empty()).then_some(dir);
    fetch_with(app_dir, account_id, dir, now, || crate::claude_cli::fetch(config_dir, now))
}

fn fetch_with(app_dir: &Path, account_id: &str, dir: &Path, now: i64, mut query: impl FnMut() -> Result<Usage, Reason>) -> ClaudeResult {
    // 查詢途中剛好 /login 換帳號 → 不知道數字是誰的，作廢重查一次
    for _ in 0..2 {
        let before = read_email(dir);
        match query() {
            Ok(u) => {
                let email = read_email(dir);
                if matches!((&before, &email), (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b)) {
                    crate::applog::log("claude account changed during query; discard result");
                    continue;
                }
                return ClaudeResult { email, captured_at: Some(now), windows: Ok(u.windows), live: true, scoped_known: u.scoped_known };
            }
            Err(e) => {
                if !matches!(e.key.as_str(), "offline" | "claude_cli_not_found") {
                    crate::applog::log(&format!("claude usage query failed ({}); fall back to status line", e.key));
                }
                break;
            }
        }
    }
    from_status_file(app_dir, account_id, dir)
}

/// 狀態檔裡的 5 小時／每週窗口；重置時間已過的視為已重置
pub(crate) fn status_windows(v: &Value, now: i64) -> Vec<UsageWindow> {
    let mut windows = vec![];
    for (key, minutes) in [("five_hour", 300), ("seven_day", 10080)] {
        let Some(w) = v.get(key) else { continue };
        let Some(used) = w.get("used_percentage").and_then(Value::as_f64) else { continue };
        let resets = w.get("resets_at").and_then(Value::as_i64);
        let mut window = UsageWindow::new(WindowLabel::from_minutes(minutes, None), used, resets);
        if resets.is_some_and(|r| r <= now) {
            window.used_percent = 0.0;
            window.reset_done = true;
        }
        windows.push(window);
    }
    windows
}

fn from_status_file(app_dir: &Path, account_id: &str, dir: &Path) -> ClaudeResult {
    let result = std::fs::read_to_string(statusline::status_path(app_dir, account_id));
    let value = match result {
        Ok(text) => serde_json::from_str::<Value>(&text).map_err(|_| Reason::new("no_data")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Reason::new(
            if statusline::is_installed(app_dir, account_id, dir) {
                "claude_statusline_waiting"
            } else {
                "claude_statusline_missing"
            }
        )),
        Err(_) => Err(Reason::new("no_data")),
    };
    match value {
        Ok(v) => {
            let file_email = v.get("email").and_then(Value::as_str).map(str::to_string);
            let current = read_email(dir);
            // /login 換了帳號、還沒在 Claude Code 回應過：狀態檔是上一個帳號的，不能算在新帳號頭上
            if let (Some(f), Some(c)) = (&file_email, &current) {
                if !f.eq_ignore_ascii_case(c) {
                    return ClaudeResult { email: current, captured_at: None, windows: Err(Reason::new("claude_statusline_switched")), live: false, scoped_known: false };
                }
            }
            let email = file_email.or(current);
            let captured_at = v.get("captured_at").and_then(Value::as_i64);
            let windows = status_windows(&v, now_epoch());
            let windows = if v.get("v").and_then(Value::as_i64) != Some(1) || captured_at.is_none() || windows.is_empty() {
                Err(Reason::new("no_data"))
            } else { Ok(windows) };
            ClaudeResult { email, captured_at, windows, live: false, scoped_known: false }
        }
        Err(reason) => ClaudeResult { email: read_email(dir), captured_at: None, windows: Err(reason), live: false, scoped_known: false },
    }
}

// Antigravity 仍使用這個時間解析函式。
pub fn parse_iso(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_file_windows_email_reset_and_missing_window() {
        let root = std::env::temp_dir().join(format!("aitoken-claude-{}-{}", std::process::id(), now_epoch()));
        let app = root.join("app");
        let dir = root.join("claude");
        std::fs::create_dir_all(&dir).unwrap();
        let path = statusline::status_path(&app, "claude:test");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut v = json!({"v":1,"captured_at":123,"email":"file@example.invalid",
            "five_hour":{"used_percentage":46.0,"resets_at":i64::MAX},
            "seven_day":{"used_percentage":20.0,"resets_at":1}});
        std::fs::write(&path, v.to_string()).unwrap();
        let r = fetch(&app, "claude:test", &dir);
        assert_eq!(r.email.as_deref(), Some("file@example.invalid"));
        assert_eq!(r.captured_at, Some(123));
        let w = r.windows.unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].label.kind, "five_hour");
        assert_eq!(w[0].used_percent, 46.0);
        assert_eq!(w[1].label.kind, "weekly");
        assert_eq!(w[1].used_percent, 0.0);
        assert!(w[1].reset_done);
        v.as_object_mut().unwrap().remove("five_hour");
        v["email"] = Value::Null;
        std::fs::write(dir.join(".claude.json"), json!({"oauthAccount":{"emailAddress":"fallback@example.invalid"}}).to_string()).unwrap();
        std::fs::write(&path, v.to_string()).unwrap();
        let r = fetch(&app, "claude:test", &dir);
        assert_eq!(r.windows.unwrap().len(), 1);
        assert_eq!(r.email.as_deref(), Some("fallback@example.invalid"));
    }

    #[test]
    fn account_change_during_query_discards_result() {
        let root = std::env::temp_dir().join(format!("aitoken-claude-swap-{}-{}", std::process::id(), now_epoch()));
        let (app, dir) = (root.join("app"), root.join("claude"));
        std::fs::create_dir_all(&dir).unwrap();
        let login = |m: &str| std::fs::write(dir.join(".claude.json"), json!({"oauthAccount":{"emailAddress":m}}).to_string()).unwrap();
        let usage = |used: f64| Ok(Usage { windows: vec![UsageWindow::new(WindowLabel::from_minutes(10080, None), used, None)], scoped_known: true });
        // 第一次查到一半換帳號 → 丟掉重查，第二次的才算
        login("a@example.invalid");
        let mut n = 0;
        let r = fetch_with(&app, "claude:test", &dir, 100, || {
            n += 1;
            if n == 1 {
                login("b@example.invalid");
                usage(69.0)
            } else {
                usage(37.0)
            }
        });
        assert_eq!((n, r.email.as_deref(), r.windows.unwrap()[0].used_percent), (2, Some("b@example.invalid"), 37.0));
        // 只有大小寫不同不算換
        let r = fetch_with(&app, "claude:test", &dir, 100, || {
            login("B@Example.invalid");
            usage(38.0)
        });
        assert!(r.live && r.scoped_known && r.windows.unwrap()[0].used_percent == 38.0);
        // 每次都在換 → 不用任何一次的結果
        let mut n = 0;
        let r = fetch_with(&app, "claude:test", &dir, 100, || {
            n += 1;
            login(&format!("c{n}@example.invalid"));
            usage(1.0)
        });
        assert!(n == 2 && !r.live && r.windows.is_err());
    }

    #[test]
    fn read_email_caches_and_reloads_on_change() {
        let root = std::env::temp_dir().join(format!("aitoken-claude-email-{}-{}", std::process::id(), now_epoch()));
        let dir = root.join("claude");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(".claude.json");
        assert_eq!(read_email(&dir), None);
        std::fs::write(&file, json!({"oauthAccount":{"emailAddress":"one@example.invalid"}}).to_string()).unwrap();
        assert_eq!(read_email(&dir).as_deref(), Some("one@example.invalid"));
        assert_eq!(read_email(&dir).as_deref(), Some("one@example.invalid"));
        std::fs::write(&file, json!({"oauthAccount":{"emailAddress":"second-user@example.invalid"}}).to_string()).unwrap();
        assert_eq!(read_email(&dir).as_deref(), Some("second-user@example.invalid"));
        std::fs::write(&file, "broken").unwrap();
        assert_eq!(read_email(&dir), None);
        std::fs::rename(&file, dir.join("moved.json")).unwrap();
        assert_eq!(read_email(&dir), None);
    }

    #[test]
    fn read_email_notices_same_size_same_mtime_rewrite() {
        let dir = std::env::temp_dir().join(format!("aitoken-claude-email-tick-{}-{}", std::process::id(), now_epoch()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(".claude.json");
        let write = |email: &str, mtime: SystemTime| {
            std::fs::write(&file, json!({"oauthAccount":{"emailAddress":email}}).to_string()).unwrap();
            std::fs::File::options().write(true).open(&file).unwrap().set_modified(mtime).unwrap();
        };
        // 同一瞬間寫兩次、email 一樣長：大小與修改時間都沒變，也要讀到新的
        let tick = SystemTime::now();
        write("a@example.invalid", tick);
        assert_eq!(read_email(&dir).as_deref(), Some("a@example.invalid"));
        write("b@example.invalid", tick);
        assert_eq!(read_email(&dir).as_deref(), Some("b@example.invalid"));
        // 放了一陣子的檔案才沿用記憶（內容換掉但大小、時間相同 → 沒有重讀）
        let old = tick - std::time::Duration::from_secs(60);
        write("c@example.invalid", old);
        assert_eq!(read_email(&dir).as_deref(), Some("c@example.invalid"));
        write("d@example.invalid", old);
        assert_eq!(read_email(&dir).as_deref(), Some("c@example.invalid"));
    }

    #[test]
    fn missing_status_installed_waiting_otherwise_missing() {
        let root = std::env::temp_dir().join(format!("aitoken-claude-missing-{}-{}", std::process::id(), now_epoch()));
        let app = root.join("app");
        let dir = root.join("claude");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(fetch(&app, "claude:test", &dir).windows.unwrap_err().key, "claude_statusline_missing");
        statusline::install(&app, "claude:test", &dir).unwrap();
        assert_eq!(fetch(&app, "claude:test", &dir).windows.unwrap_err().key, "claude_statusline_waiting");
        let path = statusline::status_path(&app, "claude:test");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in ["broken", "{}", r#"{"v":1,"captured_at":1}"#] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(fetch(&app, "claude:test", &dir).windows.unwrap_err().key, "no_data");
        }
    }
}
