// AI 資源表用的小資料：Google Flow 點數、資源表可開的官方網址。
// Flow 沒有官方 API；Claude 用 Claude in Chrome 操作 Flow 時順手讀頁面上的剩餘點數，
// 由 tools/flow-credits-record.py 寫進 %LOCALAPPDATA%\tools.aixai.token-usage\flow-credits.json。
// AItoken 只讀這個檔；沒有檔或內容不對就不顯示數字（不讓使用者手填）。
use serde::{Deserialize, Serialize};
use std::path::Path;

/// 資源表上的官方連結（open_usage_page 白名單；要和前端 RESOURCE_URLS 一致）
pub(crate) const RESOURCE_URLS: [&str; 3] = [
    "https://one.google.com/ai/activity",
    "https://jules.google",
    "https://stitch.withgoogle.com",
];

const FILE: &str = "flow-credits.json";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct FlowCredits {
    /// Flow 頁面顯示的剩餘點數（合計）
    pub credits: u32,
    /// 讀到的時間（Unix 秒）
    pub checked_at: i64,
    /// 頁面有分開顯示時：每日免費點數剩多少、每月點數剩多少
    #[serde(default)]
    pub daily: Option<u32>,
    #[serde(default)]
    pub monthly: Option<u32>,
    /// 下次每月補點時間（Unix 秒；Google One AI 點數頁有寫）。估算用：過了就把每月點數估回滿額
    #[serde(default)]
    pub next_refresh: Option<i64>,
}

pub(crate) fn read_from(dir: &Path) -> Option<FlowCredits> {
    let text = std::fs::read_to_string(dir.join(FILE)).ok()?;
    let v: FlowCredits = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    // 防呆：時間要合理、點數不會大到離譜（AI Pro 每月 1,000＋每天 50）
    (v.checked_at > 1_600_000_000 && v.credits <= 1_000_000).then_some(v)
}

pub(crate) fn view() -> Option<FlowCredits> {
    read_from(&crate::config::local_dir()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("aitoken-flow-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn reads_valid_file() {
        let d = tmp("ok");
        std::fs::write(d.join(FILE), r#"{"credits": 1030, "checked_at": 1796900000, "source": "claude-in-chrome"}"#).unwrap();
        assert_eq!(read_from(&d), Some(FlowCredits { credits: 1030, checked_at: 1796900000, daily: None, monthly: None, next_refresh: None }));
        std::fs::write(d.join(FILE), r#"{"credits": 1030, "checked_at": 1796900000, "daily": 30, "monthly": 1000, "next_refresh": 1797500000}"#).unwrap();
        let v = read_from(&d).unwrap();
        assert_eq!((v.daily, v.monthly, v.next_refresh), (Some(30), Some(1000), Some(1797500000)));
    }

    #[test]
    fn accepts_bom() {
        let d = tmp("bom");
        std::fs::write(d.join(FILE), "\u{feff}{\"credits\": 50, \"checked_at\": 1796900000}").unwrap();
        assert_eq!(read_from(&d).map(|v| v.credits), Some(50));
    }

    #[test]
    fn missing_or_bad_file_shows_nothing() {
        let d = tmp("bad");
        assert_eq!(read_from(&d), None);
        std::fs::write(d.join(FILE), "not json").unwrap();
        assert_eq!(read_from(&d), None);
        std::fs::write(d.join(FILE), r#"{"credits": -3, "checked_at": 1796900000}"#).unwrap();
        assert_eq!(read_from(&d), None);
        std::fs::write(d.join(FILE), r#"{"credits": 10, "checked_at": 0}"#).unwrap();
        assert_eq!(read_from(&d), None);
    }

    #[test]
    fn urls_are_https_official() {
        for u in RESOURCE_URLS {
            assert!(u.starts_with("https://"), "{u}");
        }
    }
}
