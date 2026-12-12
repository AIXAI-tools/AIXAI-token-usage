//! Manus 雲端助理多帳號點數查詢。
//! 金鑰只存 Windows 認證管理員（target `AItoken/manus/<label>`），
//! 帳號縮寫清單存 `%LOCALAPPDATA%\tools.aixai.token-usage\cloud-accounts.json`。
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const ACCOUNTS_FILE: &str = "cloud-accounts.json";
const ENDPOINT: &str = "https://api.manus.ai/v2/usage.availableCredits";
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: u64 = 64 * 1024;
const CACHE_TTL_SECS: i64 = 300;
const UA: &str = concat!("aixai-token-usage/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ManusAccount {
    pub label: String,
    /// "ok" | "auth"（金鑰錯／失效）| "failed"（網路或其他）
    pub state: &'static str,
    pub total_credits: Option<u32>,
    pub refresh_credits: Option<u32>,
    pub max_refresh_credits: Option<u32>,
    pub next_refresh: Option<i64>,
    pub checked_at: Option<i64>,
    /// 這次和上次比 total_credits 有減少＝最近在用（記憶體比較，重開歸零）
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Credits {
    pub total_credits: u32,
    pub refresh_credits: Option<u32>,
    pub max_refresh_credits: Option<u32>,
    pub next_refresh: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CloudAccounts {
    #[serde(default)]
    manus: Vec<String>,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    last_attempt: i64,
    last_ok: Option<(Credits, i64)>,
    account: ManusAccount,
}

static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cred_target(label: &str) -> String {
    format!("AItoken/manus/{label}")
}

/// label 規則：1–8 個英數字或 `-`
pub fn is_valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 8
        && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub(crate) fn load_accounts(dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(dir.join(ACCOUNTS_FILE)) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<CloudAccounts>(text.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    parsed.manus
}

pub(crate) fn save_accounts(dir: &Path, labels: &[String]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|_| "accounts_write".to_string())?;
    let data = CloudAccounts { manus: labels.to_vec() };
    let text = serde_json::to_string(&data).map_err(|_| "accounts_write".to_string())?;
    let tmp = dir.join(format!("{ACCOUNTS_FILE}.tmp"));
    let dst = dir.join(ACCOUNTS_FILE);
    std::fs::write(&tmp, text).map_err(|_| "accounts_write".to_string())?;
    if std::fs::rename(&tmp, &dst).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err("accounts_write".into());
    }
    Ok(())
}

/// 解析 Manus `/v2/usage.availableCredits` 回應（頂層欄位，無 data 包裝）
pub fn parse_credits(body: &str) -> Result<Credits, &'static str> {
    let v: serde_json::Value = serde_json::from_str(body.trim_start_matches('\u{feff}')).map_err(|_| "failed")?;
    match v.get("ok").and_then(|x| x.as_bool()) {
        Some(false) => return Err("auth"),
        Some(true) => {}
        None => return Err("failed"),
    }
    let total_credits = v
        .get("total_credits")
        .and_then(|x| x.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or("failed")?;
    let refresh_credits = v
        .get("refresh_credits")
        .and_then(|x| x.as_u64())
        .and_then(|n| u32::try_from(n).ok());
    let max_refresh_credits = v
        .get("max_refresh_credits")
        .and_then(|x| x.as_u64())
        .and_then(|n| u32::try_from(n).ok());
    let next_refresh = v.get("next_refresh_time").and_then(|x| {
        x.as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .or_else(|| x.as_i64())
    });
    Ok(Credits {
        total_credits,
        refresh_credits,
        max_refresh_credits,
        next_refresh,
    })
}

fn fetch_live(key: &str) -> Result<Credits, &'static str> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(TIMEOUT)
        .timeout_read(TIMEOUT)
        .redirects(0)
        .build();
    let resp = match agent
        .get(ENDPOINT)
        .set("x-manus-api-key", key)
        .set("User-Agent", UA)
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(401 | 403, _)) => return Err("auth"),
        Err(_) => return Err("failed"),
    };
    let mut body = String::new();
    resp.into_reader()
        .take(MAX_BODY_BYTES)
        .read_to_string(&mut body)
        .map_err(|_| "failed")?;
    parse_credits(&body)
}

pub fn fetch(key: &str) -> Result<Credits, &'static str> {
    // 單元測試不連網（實測請用 #[ignore] 的 real_manus_credits）
    if cfg!(test) {
        return Err("failed");
    }
    fetch_live(key)
}

fn account_from_ok(label: &str, c: &Credits, checked_at: i64, active: bool) -> ManusAccount {
    ManusAccount {
        label: label.to_string(),
        state: "ok",
        total_credits: Some(c.total_credits),
        refresh_credits: c.refresh_credits,
        max_refresh_credits: c.max_refresh_credits,
        next_refresh: c.next_refresh,
        checked_at: Some(checked_at),
        active,
    }
}

fn account_from_err(label: &str, state: &'static str, prev_ok: Option<&(Credits, i64)>) -> ManusAccount {
    match prev_ok {
        Some((c, ts)) => ManusAccount {
            label: label.to_string(),
            state,
            total_credits: Some(c.total_credits),
            refresh_credits: c.refresh_credits,
            max_refresh_credits: c.max_refresh_credits,
            next_refresh: c.next_refresh,
            checked_at: Some(*ts),
            active: false,
        },
        None => ManusAccount {
            label: label.to_string(),
            state,
            total_credits: None,
            refresh_credits: None,
            max_refresh_credits: None,
            next_refresh: None,
            checked_at: None,
            active: false,
        },
    }
}

fn cached_account(map: &HashMap<String, CacheEntry>, label: &str, now: i64, offline: bool) -> Option<ManusAccount> {
    let entry = map.get(label)?;
    if offline || (now >= entry.last_attempt && now - entry.last_attempt < CACHE_TTL_SECS) {
        return Some(entry.account.clone());
    }
    None
}

fn apply_result(map: &mut HashMap<String, CacheEntry>, label: &str, now: i64, res: Result<Credits, &'static str>) -> ManusAccount {
    let prev_ok = map.get(label).and_then(|e| e.last_ok.clone());
    let (last_ok, account) = match res {
        Ok(c) => {
            let active = prev_ok.as_ref().is_some_and(|(prev, _)| c.total_credits < prev.total_credits);
            let acc = account_from_ok(label, &c, now, active);
            (Some((c, now)), acc)
        }
        Err(state) => {
            let acc = account_from_err(label, state, prev_ok.as_ref());
            (prev_ok, acc)
        }
    };
    map.insert(
        label.to_string(),
        CacheEntry {
            last_attempt: now,
            last_ok,
            account: account.clone(),
        },
    );
    account
}

fn fetch_cached_with<F>(
    map_lock: &Mutex<HashMap<String, CacheEntry>>,
    label: &str,
    now: i64,
    offline: bool,
    fetcher: F,
) -> ManusAccount
where
    F: FnOnce() -> Result<Credits, &'static str>,
{
    {
        let guard = map_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(acc) = cached_account(&guard, label, now, offline) {
            return acc;
        }
        if offline {
            return account_from_err(label, "failed", None);
        }
    }
    let res = fetcher();
    let mut guard = map_lock.lock().unwrap_or_else(|e| e.into_inner());
    apply_result(&mut guard, label, now, res)
}

fn validate_add_inputs(label: &str, key: &str, existing: &[String]) -> Result<(), String> {
    if !is_valid_label(label) {
        return Err("label_invalid".into());
    }
    if existing.iter().any(|x| x == label) {
        return Err("label_taken".into());
    }
    if key.is_empty() || key.chars().count() > 512 {
        return Err("key_invalid".into());
    }
    Ok(())
}

pub(crate) fn view() -> Vec<ManusAccount> {
    let Some(dir) = crate::config::local_dir() else {
        return Vec::new();
    };
    let labels = load_accounts(&dir);
    let now = crate::model::now_epoch();
    let offline = std::env::var_os("AITOKEN_OFFLINE").is_some();
    labels
        .into_iter()
        .map(|label| {
            fetch_cached_with(cache(), &label, now, offline, || {
                match crate::credstore::read_target(&cred_target(&label)) {
                    Ok(Some(key)) => fetch(&key),
                    Ok(None) => Err("auth"),
                    Err(_) => Err("failed"),
                }
            })
        })
        .collect()
}

pub(crate) fn add(label: String, key: String) -> Result<(), String> {
    let key = key.trim();
    let dir = crate::config::local_dir().ok_or_else(|| "credential_write".to_string())?;
    let mut labels = load_accounts(&dir);
    validate_add_inputs(&label, key, &labels)?;
    let credits = match fetch(key) {
        Ok(c) => c,
        Err("auth") => return Err("key_invalid".into()),
        Err(_) => return Err("network".into()),
    };
    let target = cred_target(&label);
    crate::credstore::write_target(&target, key).map_err(|_| "credential_write".to_string())?;
    labels.push(label.clone());
    if save_accounts(&dir, &labels).is_err() {
        let _ = crate::credstore::delete_target(&target);
        return Err("credential_write".into());
    }
    let now = crate::model::now_epoch();
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    apply_result(&mut guard, &label, now, Ok(credits));
    Ok(())
}

pub(crate) fn remove(label: String) -> Result<(), String> {
    if !is_valid_label(&label) {
        return Err("label_invalid".into());
    }
    let dir = crate::config::local_dir().ok_or_else(|| "credential_delete".to_string())?;
    crate::credstore::delete_target(&cred_target(&label))?;
    let mut labels = load_accounts(&dir);
    labels.retain(|x| x != &label);
    save_accounts(&dir, &labels)?;
    cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&label);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("aitoken-manus-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn parse_credits_valid_and_next_refresh_string() {
        let body = r#"{
            "ok": true,
            "request_id": "req-1",
            "total_credits": 1240,
            "free_credits": 0,
            "periodic_credits": 0,
            "addon_credits": 0,
            "refresh_credits": 240,
            "max_refresh_credits": 300,
            "next_refresh_time": "1797465600"
        }"#;
        let c = parse_credits(body).unwrap();
        assert_eq!(
            c,
            Credits {
                total_credits: 1240,
                refresh_credits: Some(240),
                max_refresh_credits: Some(300),
                next_refresh: Some(1_797_465_600),
            }
        );
    }

    #[test]
    fn parse_credits_errors_and_missing_fields() {
        // ok: false → auth
        let err_body = r#"{"ok":false,"request_id":"r","error":{"code":"unauthorized","message":"bad key"}}"#;
        assert_eq!(parse_credits(err_body), Err("auth"));
        // 壞 JSON → failed
        assert_eq!(parse_credits("not json"), Err("failed"));
        // 缺 ok → failed
        assert_eq!(parse_credits(r#"{"total_credits":100}"#), Err("failed"));
        // 缺 total_credits → failed
        assert_eq!(parse_credits(r#"{"ok":true,"refresh_credits":100}"#), Err("failed"));
        // 選填欄位缺席仍可成功
        let min = parse_credits(r#"{"ok":true,"total_credits":50}"#).unwrap();
        assert_eq!(
            min,
            Credits {
                total_credits: 50,
                refresh_credits: None,
                max_refresh_credits: None,
                next_refresh: None,
            }
        );
    }

    #[test]
    fn cache_ttl_failure_fallback_and_active_flag() {
        let map = Mutex::new(HashMap::new());
        let calls = AtomicUsize::new(0);
        let mk = |total: u32| Credits {
            total_credits: total,
            refresh_credits: Some(200),
            max_refresh_credits: Some(300),
            next_refresh: Some(1_797_465_600),
        };

        // 第一次成功：尚無前值 → active=false
        let a1 = fetch_cached_with(&map, "ist7", 1000, false, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(mk(1240))
        });
        assert_eq!(a1.state, "ok");
        assert_eq!(a1.total_credits, Some(1240));
        assert_eq!(a1.checked_at, Some(1000));
        assert!(!a1.active);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 5 分鐘內（299 秒）回快取，不重抓
        let a2 = fetch_cached_with(&map, "ist7", 1299, false, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err("failed")
        });
        assert_eq!(a2, a1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 滿 5 分鐘後重抓，total_credits 變小 → active=true
        let a3 = fetch_cached_with(&map, "ist7", 1300, false, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(mk(1200))
        });
        assert_eq!(a3.state, "ok");
        assert_eq!(a3.total_credits, Some(1200));
        assert_eq!(a3.checked_at, Some(1300));
        assert!(a3.active);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 再次過 5 分鐘，點數沒變 → active=false
        let a4 = fetch_cached_with(&map, "ist7", 1600, false, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(mk(1200))
        });
        assert!(!a4.active);

        // 再過 5 分鐘失敗（auth）→ 保留上次成功數字與 checked_at，state 改 "auth"
        let a5 = fetch_cached_with(&map, "ist7", 1900, false, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err("auth")
        });
        assert_eq!(a5.state, "auth");
        assert_eq!(a5.total_credits, Some(1200));
        assert_eq!(a5.checked_at, Some(1600));
        assert!(!a5.active);

        // 離線模式直接回快取，不重抓
        let before = calls.load(Ordering::SeqCst);
        let a6 = fetch_cached_with(&map, "ist7", 5000, true, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(mk(100))
        });
        assert_eq!(a6, a5);
        assert_eq!(calls.load(Ordering::SeqCst), before);
    }

    #[test]
    fn label_and_add_input_validation() {
        assert!(is_valid_label("ist7"));
        assert!(is_valid_label("a-1B2c3d"));
        assert!(!is_valid_label(""));
        assert!(!is_valid_label("123456789")); // 9 字
        assert!(!is_valid_label("中文"));
        assert!(!is_valid_label("a_b"));
        assert!(!is_valid_label("a b"));

        let existing = vec!["ist7".to_string()];
        assert_eq!(validate_add_inputs("", "k", &existing).unwrap_err(), "label_invalid");
        assert_eq!(validate_add_inputs("123456789", "k", &existing).unwrap_err(), "label_invalid");
        assert_eq!(validate_add_inputs("中文", "k", &existing).unwrap_err(), "label_invalid");
        assert_eq!(validate_add_inputs("ist7", "k", &existing).unwrap_err(), "label_taken");
        assert_eq!(validate_add_inputs("aixa", "", &existing).unwrap_err(), "key_invalid");
        assert_eq!(validate_add_inputs("aixa", &"x".repeat(513), &existing).unwrap_err(), "key_invalid");
        assert!(validate_add_inputs("aixa", "valid-key", &existing).is_ok());
    }

    #[test]
    fn accounts_file_round_trip_and_corrupt() {
        let d = tmp("accts");
        assert!(load_accounts(&d).is_empty());
        save_accounts(&d, &["ist7".into(), "aixa".into()]).unwrap();
        assert_eq!(load_accounts(&d), vec!["ist7", "aixa"]);
        assert!(!d.join("cloud-accounts.json.tmp").exists());
        std::fs::write(d.join(ACCOUNTS_FILE), "{broken").unwrap();
        assert!(load_accounts(&d).is_empty());
    }

    /// 實測 Manus API：AITOKEN_MANUS_KEY=... cargo test real_manus_credits -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_manus_credits() {
        let Ok(key) = std::env::var("AITOKEN_MANUS_KEY") else {
            println!("AITOKEN_MANUS_KEY 未設定，跳過實測");
            return;
        };
        let key = key.trim();
        if key.is_empty() {
            println!("AITOKEN_MANUS_KEY 為空，跳過實測");
            return;
        }
        let credits = fetch_live(key).expect("Manus API 查詢失敗");
        println!("Manus credits: {credits:?}");
    }
}
