//! 換出去的 Claude 帳號若在別的分頁使用中（例如 plAI 的分頁帳號，各有自己的設定資料夾），
//! 那個分頁的狀態列也會寫 claude-status/<代號>.json；用裡面的 email 對到離線帳號，較新才採用。
use crate::cache::Offline;
use crate::claude::status_windows;
use crate::merge;
use crate::model::UsageWindow;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

/// 一個設定資料夾寫的狀態檔
#[derive(Clone, Debug)]
pub struct Tab {
    /// 檔名＝帳號代號（statusline::key），看得出是哪個設定資料夾寫的
    pub key: String,
    pub email: String,
    pub at: i64,
    data: Value,
}

impl Tab {
    pub fn windows(&self, now: i64) -> Vec<UsageWindow> {
        status_windows(&self.data, now)
    }
}

/// 讀出所有分頁的狀態檔（不拿鎖），舊的排前面；讀不到、寫到一半、格式不同的略過
pub fn read_all(status_dir: &Path) -> Vec<Tab> {
    let Ok(entries) = std::fs::read_dir(status_dir) else { return vec![] };
    let read = |path: std::path::PathBuf| {
        let data = serde_json::from_str::<Value>(&std::fs::read_to_string(&path).ok()?).ok()?;
        if data.get("v").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        let email = data.get("email").and_then(Value::as_str)?.to_string();
        let at = data.get("captured_at").and_then(Value::as_i64)?;
        Some(Tab { key: path.file_stem()?.to_string_lossy().into_owned(), email, at, data })
    };
    let mut tabs: Vec<Tab> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).filter_map(read).collect();
    tabs.sort_by_key(|t| t.at);
    tabs
}

/// 閒置分頁會一直重寫同一份舊數字：同一個分頁、同一個原因只記一次
fn log_once(line: String) {
    static LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    if logged.get_or_insert_with(HashSet::new).insert(line.clone()) {
        crate::applog::log(&line);
    }
}

/// 只更新已經在清單裡的帳號：使用者按「忘記」的帳號不會自己跑回來。回傳是否有更新。
/// current＝目前登入的 Claude 帳號的每週重置時間，用來認出「寫這個帳號的名字、卻是別人的數字」
pub fn merge(offline: &mut Offline, current: &[i64], tabs: &[Tab], now: i64) -> bool {
    let mut changed = false;
    for tab in tabs {
        let (email, at) = (tab.email.as_str(), tab.at);
        let others: Vec<i64> = offline.iter().filter(|o| !o.email.eq_ignore_ascii_case(email)).filter_map(|o| merge::week_reset(&o.windows)).chain(current.iter().copied()).collect();
        let Some(entry) = offline.iter_mut().find(|o| o.email.eq_ignore_ascii_case(email)) else { continue };
        let fresh = tab.windows(now);
        if at <= entry.queried_at || at > now + 60 || fresh.is_empty() {
            continue;
        }
        let known = merge::Known { windows: &entry.windows, at: entry.queried_at };
        match merge::indirect("claude", Some(known), &others, &fresh, now) {
            Ok(w) => entry.windows = w,
            Err(why) => {
                log_once(format!("ignore tab {} status numbers: {why}", tab.key));
                continue;
            }
        }
        entry.queried_at = at;
        entry.from_tab = true;
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::OfflineEntry;
    use crate::model::WindowLabel;
    use crate::snapshot::offline_provider;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("aitoken-tabstatus-{name}-{}-{}", std::process::id(), crate::model::now_epoch()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(d: &Path, name: &str, email: &str, at: i64, five: f64) {
        let v = json!({"v":1,"captured_at":at,"email":email,"five_hour":{"used_percentage":five,"resets_at":NOW+3600},"seven_day":{"used_percentage":50,"resets_at":NOW+7200}});
        std::fs::write(d.join(name), v.to_string()).unwrap();
    }

    fn entry(email: &str, at: i64) -> OfflineEntry {
        let mut model = UsageWindow::new(WindowLabel::from_minutes(10080, None), 30.0, Some(NOW + 9000));
        model.label.bucket = Some("Fable".into());
        let five = UsageWindow::new(WindowLabel::from_minutes(300, None), 80.0, Some(NOW - 100));
        OfflineEntry { email: email.into(), queried_at: at, windows: vec![five, model], from_tab: false }
    }

    #[test]
    fn newer_tab_status_replaces_guessed_full_quota() {
        let d = dir("newer");
        put(&d, "a.json", "AIXA@example.invalid", NOW - 60, 4.0);
        let mut off = vec![entry("aixa@example.invalid", NOW - 5000), entry("ist@example.invalid", NOW - 5000)];
        assert_eq!(offline_provider(&off[0], &[], NOW).windows[0].used_percent, 0.0); // 修正前：推算成 100% 可用
        let untouched = off[1].clone();
        assert!(merge(&mut off, &[], &read_all(&d), NOW));
        let p = offline_provider(&off[0], &[], NOW);
        assert_eq!((p.source.as_deref(), p.as_of), (Some("tab"), Some(NOW - 60)));
        assert_eq!((p.windows[0].used_percent, p.windows[0].resets_at), (4.0, Some(NOW + 3600)));
        assert!(p.windows.iter().any(|w| w.label.kind == "weekly" && w.label.bucket.is_none() && w.used_percent == 50.0));
        assert!(p.windows.iter().any(|w| w.label.bucket.as_deref() == Some("Fable") && w.used_percent == 30.0));
        assert_eq!(off[1], untouched);
        assert!(!merge(&mut off, &[], &read_all(&d), NOW)); // 同一份不重複算更新
    }

    #[test]
    fn name_of_one_account_with_numbers_of_another_is_ignored() {
        let d = dir("swapped");
        let week = |used: f64, reset: i64| UsageWindow::new(WindowLabel::from_minutes(10080, None), used, Some(reset));
        let mut off = vec![OfflineEntry { email: "ruby@example.invalid".into(), queried_at: NOW - 60, windows: vec![week(24.0, NOW + 100_000)], from_tab: true }];
        let before = off.clone();
        // 檔案寫 ruby，每週重置時間（NOW+7200）卻是目前帳號的
        put(&d, "a.json", "ruby@example.invalid", NOW - 5, 6.0);
        assert!(!merge(&mut off, &[NOW + 7200], &read_all(&d), NOW));
        assert_eq!(off, before);
    }

    #[test]
    fn older_unknown_future_and_broken_files_are_ignored() {
        let d = dir("ignored");
        put(&d, "old.json", "aixa@example.invalid", NOW - 9000, 4.0);
        put(&d, "future.json", "aixa@example.invalid", NOW + 9000, 4.0);
        put(&d, "forgotten.json", "gone@example.invalid", NOW - 60, 4.0);
        std::fs::write(d.join("broken.json"), "{").unwrap();
        std::fs::write(d.join("half.json.tmp"), "{").unwrap();
        let mut off = vec![entry("aixa@example.invalid", NOW - 5000)];
        let before = off.clone();
        assert!(!merge(&mut off, &[], &read_all(&d), NOW));
        assert!(!merge(&mut off, &[], &read_all(&d.join("missing")), NOW));
        assert_eq!(off, before);
    }

    #[test]
    fn newest_of_several_tabs_wins_in_any_order() {
        let d = dir("several");
        put(&d, "a.json", "aixa@example.invalid", NOW - 60, 9.0);
        put(&d, "b.json", "aixa@example.invalid", NOW - 600, 4.0);
        put(&d, "c.json", "aixa@example.invalid", NOW - 300, 6.0);
        let mut off = vec![entry("aixa@example.invalid", NOW - 5000)];
        assert!(merge(&mut off, &[], &read_all(&d), NOW));
        assert_eq!((off[0].windows[0].used_percent, off[0].queried_at), (9.0, NOW - 60));
    }
}
