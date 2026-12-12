//! Muse 雲端助理使用量：讀取 Claude in Chrome 寫入的本機記錄檔 `muse-usage.json`。
//! AItoken 只讀這個檔；檔案不存在或損毀時回傳空陣列。
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

const FILE: &str = "muse-usage.json";
const MIN_CHECKED_AT: i64 = 1_600_000_000;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MuseAccount {
    pub label: String,
    pub plan: Option<String>,
    pub weekly_used_pct: Option<u8>,
    pub weekly_reset: Option<i64>,
    pub extra_left: Option<u64>,
    pub checked_at: i64,
    pub active: bool,
}

#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    last_account: Option<String>,
    #[serde(default)]
    accounts: HashMap<String, RawAccount>,
}

#[derive(Deserialize)]
struct RawAccount {
    #[serde(default)]
    plan: Option<String>,
    #[serde(default)]
    weekly_used_pct: Option<i64>,
    #[serde(default)]
    weekly_reset: Option<i64>,
    #[serde(default)]
    extra_left: Option<u64>,
    checked_at: i64,
}

pub(crate) fn read_from(dir: &Path) -> Vec<MuseAccount> {
    let Ok(text) = std::fs::read_to_string(dir.join(FILE)) else {
        return Vec::new();
    };
    let Ok(raw) = serde_json::from_str::<RawFile>(text.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    let mut out: Vec<MuseAccount> = raw
        .accounts
        .into_iter()
        .filter_map(|(label, a)| {
            if a.checked_at < MIN_CHECKED_AT {
                return None;
            }
            let weekly_used_pct = match a.weekly_used_pct {
                Some(p) if (0..=100).contains(&p) => Some(p as u8),
                Some(_) => return None,
                None => None,
            };
            let active = raw.last_account.as_deref() == Some(label.as_str());
            Some(MuseAccount {
                label,
                plan: a.plan,
                weekly_used_pct,
                weekly_reset: a.weekly_reset,
                extra_left: a.extra_left,
                checked_at: a.checked_at,
                active,
            })
        })
        .collect();
    out.sort_by(|a, b| a.label.cmp(&b.label));
    out
}

pub(crate) fn view() -> Vec<MuseAccount> {
    crate::config::local_dir().map(|d| read_from(&d)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("aitoken-muse-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn reads_valid_multi_accounts_sorted_and_active() {
        let d = tmp("ok");
        let json = "\u{feff}{\
            \"last_account\": \"ist7\",\
            \"accounts\": {\
                \"zzz\": {\"plan\": \"Pro\", \"weekly_used_pct\": 80, \"weekly_reset\": 1797500000, \"checked_at\": 1797042528},\
                \"ist7\": {\"plan\": \"免費方案\", \"weekly_used_pct\": 13, \"weekly_reset\": 1797426000, \"extra_left\": 7000000000, \"checked_at\": 1797042528}\
            }\
        }";
        std::fs::write(d.join(FILE), json).unwrap();
        let list = read_from(&d);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].label, "ist7");
        assert!(list[0].active);
        assert_eq!(list[0].weekly_used_pct, Some(13));
        assert_eq!(list[0].extra_left, Some(7_000_000_000));
        assert_eq!(list[0].plan.as_deref(), Some("免費方案"));
        assert_eq!(list[1].label, "zzz");
        assert!(!list[1].active);
        assert_eq!(list[1].weekly_used_pct, Some(80));
    }

    #[test]
    fn missing_or_corrupt_returns_empty() {
        let d = tmp("bad");
        assert!(read_from(&d).is_empty());
        std::fs::write(d.join(FILE), "not json").unwrap();
        assert!(read_from(&d).is_empty());
    }

    #[test]
    fn skips_invalid_pct_or_old_timestamp() {
        let d = tmp("guard");
        let json = r#"{
            "last_account": "ok1",
            "accounts": {
                "over": {"weekly_used_pct": 101, "checked_at": 1797042528},
                "neg": {"weekly_used_pct": -1, "checked_at": 1797042528},
                "old": {"weekly_used_pct": 10, "checked_at": 1599999999},
                "ok1": {"weekly_used_pct": 100, "checked_at": 1797042528}
            }
        }"#;
        std::fs::write(d.join(FILE), json).unwrap();
        let list = read_from(&d);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].label, "ok1");
        assert!(list[0].active);
        assert_eq!(list[0].weekly_used_pct, Some(100));
    }
}
