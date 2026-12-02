// Colab 運算單元餘額：透過官方 `colab usage` CLI 查詢（不加 OAuth scope、不直連 API）。
// 只查詢不開 VM、不扣 CU；失敗時保留最後一次成功的數字。
use serde::Serialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_STDOUT_BYTES: u64 = 64 * 1024;
const CACHE_TTL_SECS: i64 = 300;

#[derive(Debug, Clone, PartialEq)]
pub struct ColabUsage {
    pub balance: f64,
    pub rate_hourly: f64,
    pub assignments: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ColabView {
    pub state: &'static str, // "ok" | "not_installed" | "failed"
    pub balance: Option<f64>,
    pub rate_hourly: Option<f64>,
    pub assignments: Option<u32>,
    pub checked_at: Option<i64>,
}

impl ColabView {
    pub fn not_installed() -> Self {
        Self { state: "not_installed", balance: None, rate_hourly: None, assignments: None, checked_at: None }
    }

    pub fn failed(last_ok: Option<&(ColabUsage, i64)>) -> Self {
        match last_ok {
            Some((u, ts)) => Self {
                state: "failed",
                balance: Some(u.balance),
                rate_hourly: Some(u.rate_hourly),
                assignments: Some(u.assignments),
                checked_at: Some(*ts),
            },
            None => Self { state: "failed", balance: None, rate_hourly: None, assignments: None, checked_at: None },
        }
    }

    fn ok(u: &ColabUsage, checked_at: i64) -> Self {
        Self {
            state: "ok",
            balance: Some(u.balance),
            rate_hourly: Some(u.rate_hourly),
            assignments: Some(u.assignments),
            checked_at: Some(checked_at),
        }
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    last_attempt: i64,
    last_ok: Option<(ColabUsage, i64)>,
    view: ColabView,
}

#[derive(Debug, Clone, PartialEq)]
enum ProbeResult {
    Ok(ColabUsage),
    NotInstalled,
    Failed,
}

static CACHE: Mutex<Option<CacheEntry>> = Mutex::new(None);

pub fn find_colab() -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("colab.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let p = crate::config::home_dir()?.join(".local").join("bin").join("colab.exe");
    p.is_file().then_some(p)
}

fn run_usage(exe: &Path) -> Option<String> {
    let mut cmd = Command::new(exe);
    cmd.arg("usage")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("tools.aixai.token-usage")) {
        if std::fs::create_dir_all(&dir).is_ok() {
            cmd.current_dir(dir);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = (&mut stdout).take(MAX_STDOUT_BYTES).read_to_string(&mut s);
        let _ = tx.send(s);
    });
    match rx.recv_timeout(TIMEOUT) {
        Ok(s) => {
            let status = child.wait().ok()?;
            status.success().then_some(s)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// 解析 `colab usage` 的三行輸出：
/// Current balance: 596.70 compute units
/// Usage rate: 0.00/hr
/// Active assignments: 0
pub fn parse_usage(text: &str) -> Option<ColabUsage> {
    let mut balance = None;
    let mut rate_hourly = None;
    let mut assignments = None;
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("Current balance:") {
            let v = rest.split_whitespace().next()?.parse::<f64>().ok()?;
            if !v.is_finite() {
                return None;
            }
            balance = Some(v);
        } else if let Some(rest) = line.strip_prefix("Usage rate:") {
            let num = rest.trim().strip_suffix("/hr")?.trim();
            let v = num.parse::<f64>().ok()?;
            if !v.is_finite() {
                return None;
            }
            rate_hourly = Some(v);
        } else if let Some(rest) = line.strip_prefix("Active assignments:") {
            let v = rest.trim().parse::<u32>().ok()?;
            assignments = Some(v);
        }
    }
    Some(ColabUsage {
        balance: balance?,
        rate_hourly: rate_hourly?,
        assignments: assignments?,
    })
}

fn probe_real() -> ProbeResult {
    let Some(exe) = find_colab() else {
        return ProbeResult::NotInstalled;
    };
    let Some(out) = run_usage(&exe) else {
        return ProbeResult::Failed;
    };
    match parse_usage(&out) {
        Some(u) => ProbeResult::Ok(u),
        None => ProbeResult::Failed,
    }
}

fn cached_view(cache: &Option<CacheEntry>, now: i64, offline: bool) -> Option<ColabView> {
    let entry = cache.as_ref()?;
    if offline || (now >= entry.last_attempt && now - entry.last_attempt < CACHE_TTL_SECS) {
        return Some(entry.view.clone());
    }
    None
}

fn apply_probe(cache: &mut Option<CacheEntry>, now: i64, result: ProbeResult) -> ColabView {
    let prev_ok = cache.as_ref().and_then(|e| e.last_ok.clone());
    let (last_ok, view) = match result {
        ProbeResult::Ok(u) => {
            let view = ColabView::ok(&u, now);
            (Some((u, now)), view)
        }
        ProbeResult::NotInstalled => (prev_ok, ColabView::not_installed()),
        ProbeResult::Failed => {
            let view = ColabView::failed(prev_ok.as_ref());
            (prev_ok, view)
        }
    };
    *cache = Some(CacheEntry { last_attempt: now, last_ok, view: view.clone() });
    view
}

fn fetch_with<F>(cache: &Mutex<Option<CacheEntry>>, now: i64, offline: bool, probe: F) -> ColabView
where
    F: FnOnce() -> ProbeResult,
{
    {
        let guard = cache.lock().unwrap();
        if let Some(view) = cached_view(&guard, now, offline) {
            return view;
        }
        if offline {
            return ColabView::failed(None);
        }
    }
    let result = probe();
    let mut guard = cache.lock().unwrap();
    apply_probe(&mut guard, now, result)
}

pub fn fetch() -> ColabView {
    // 單元測試不執行真的 colab（真的跑用 real_colab_usage）
    if cfg!(test) {
        return ColabView::not_installed();
    }
    let now = crate::model::now_epoch();
    let offline = std::env::var_os("AITOKEN_OFFLINE").is_some();
    fetch_with(&CACHE, now, offline, probe_real)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn parse_valid_outputs() {
        let idle = "Current balance: 596.70 compute units\nUsage rate: 0.00/hr\nActive assignments: 0\n";
        assert_eq!(
            parse_usage(idle),
            Some(ColabUsage { balance: 596.70, rate_hourly: 0.0, assignments: 0 })
        );

        let running = "Current balance: 482.35 compute units\r\nUsage rate: 1.97/hr\r\nActive assignments: 1\r\n";
        assert_eq!(
            parse_usage(running),
            Some(ColabUsage { balance: 482.35, rate_hourly: 1.97, assignments: 1 })
        );
    }

    #[test]
    fn parse_invalid_outputs() {
        assert_eq!(parse_usage(""), None);
        assert_eq!(parse_usage("Current balance: 596.70 compute units\nUsage rate: 0.00/hr\n"), None);
        assert_eq!(parse_usage("Current balance: NaN compute units\nUsage rate: 0.00/hr\nActive assignments: 0\n"), None);
        assert_eq!(parse_usage("Current balance: abc\nUsage rate: 0.00/hr\nActive assignments: 0\n"), None);
        assert_eq!(parse_usage("garbage\noutput\nhere"), None);
        assert_eq!(parse_usage("Current balance: 100 compute units\nUsage rate: 1.0/min\nActive assignments: 0"), None);
    }

    #[test]
    fn cache_ttl_and_failure_fallback() {
        let cache = Mutex::new(None);
        let calls = AtomicUsize::new(0);

        // 第一次查詢成功
        let v1 = fetch_with(&cache, 1000, false, || {
            calls.fetch_add(1, Ordering::SeqCst);
            ProbeResult::Ok(ColabUsage { balance: 596.7, rate_hourly: 0.0, assignments: 0 })
        });
        assert_eq!(v1.state, "ok");
        assert_eq!(v1.balance, Some(596.7));
        assert_eq!(v1.checked_at, Some(1000));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // < 5 分鐘（299 秒）內回快取，不重跑
        let v2 = fetch_with(&cache, 1299, false, || {
            calls.fetch_add(1, Ordering::SeqCst);
            ProbeResult::Failed
        });
        assert_eq!(v2, v1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 滿 5 分鐘重跑，這次失敗 → 保留上次成功的數字與 checked_at，state="failed"
        let v3 = fetch_with(&cache, 1300, false, || {
            calls.fetch_add(1, Ordering::SeqCst);
            ProbeResult::Failed
        });
        assert_eq!(v3.state, "failed");
        assert_eq!(v3.balance, Some(596.7));
        assert_eq!(v3.rate_hourly, Some(0.0));
        assert_eq!(v3.assignments, Some(0));
        assert_eq!(v3.checked_at, Some(1000));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 離線模式直接回快取，不執行
        let v4 = fetch_with(&cache, 2000, true, || {
            calls.fetch_add(1, Ordering::SeqCst);
            ProbeResult::Ok(ColabUsage { balance: 1.0, rate_hourly: 0.0, assignments: 0 })
        });
        assert_eq!(v4, v3);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn offline_without_cache_returns_failed() {
        let cache = Mutex::new(None);
        let v = fetch_with(&cache, 1000, true, || panic!("should not run when offline"));
        assert_eq!(v.state, "failed");
        assert_eq!(v.balance, None);
        assert_eq!(v.checked_at, None);
    }

    /// 真的跑一次 `colab usage`（cargo test -- --ignored real_colab_usage --nocapture）
    #[test]
    #[ignore]
    fn real_colab_usage() {
        let exe = find_colab().expect("colab.exe not found");
        let out = run_usage(&exe).expect("colab usage failed");
        let usage = parse_usage(&out).expect("parse_usage failed");
        println!(
            "colab.exe={} balance={:.2} rate_hourly={:.2} assignments={}",
            exe.display(),
            usage.balance,
            usage.rate_hourly,
            usage.assignments
        );
        assert!(usage.balance >= 0.0);
    }
}
