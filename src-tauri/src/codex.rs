// Codex 額度：透過官方 `codex app-server`（stdio JSON-RPC）查詢。
// 安全：本程式不讀 Codex 的任何憑證檔，登入與連線全部由 codex 自己處理；
//       只允許呼叫白名單內的唯讀方法。
use crate::codex_store::Store;
use crate::model::{mask_email, now_epoch, Provider, Reason, UsageWindow, WindowLabel};
use crate::plan_types::ResetCredit;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// 只准呼叫這些方法。協定裡另有 logout、消耗重置額度等會改變狀態的方法，一律禁止。
const ALLOWED_METHODS: &[&str] = &["initialize", "initialized", "account/read", "account/rateLimits/read", "model/list"];
const TIMEOUT: Duration = Duration::from_secs(20);
/// 用專用資料夾時，正常 0.2 秒就啟動好；超過這個時間代表它在重讀對話紀錄，要立刻停掉
const STORE_START: Duration = Duration::from_secs(5);

/// 唯讀模型清單；所有頁面共用既有 RPC 的總逾時與程序清理。
pub fn list_models(dir: Option<&Path>) -> Result<Vec<crate::models::ModelEntry>, Reason> {
    let exe = find_codex().ok_or_else(|| Reason::new("codex_not_found"))?;
    let mut rpc = connect(&exe, dir)?;
    crate::models::collect_codex_pages(|page, cursor| {
        rpc.call(page + 2, "model/list", json!({ "cursor": cursor }))
    })
}

/// dir＝None 用預設的 ~/.codex；額外帳號傳入 CODEX_HOME 資料夾
pub fn fetch(dir: Option<&Path>) -> Provider {
    let (p, credits) = fetch_full(dir);
    // 只有即時查到時才更新券清單（走本機紀錄備援時沿用上一次的）
    if p.source.as_deref() == Some("live") {
        let account = p.account_full.clone().unwrap_or_default().to_lowercase();
        let mut all = LAST_CREDITS.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|c| c.account != account);
        all.extend(credits);
    }
    p
}

static LAST_CREDITS: std::sync::Mutex<Vec<ResetCredit>> = std::sync::Mutex::new(Vec::new());

/// 最近一次即時查詢讀到的重置券（所有 Codex 帳號）
pub fn last_credits() -> Vec<ResetCredit> {
    LAST_CREDITS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 讀取既有額度資料，並從同一個唯讀回應取得可用重置券。
pub fn fetch_full(dir: Option<&Path>) -> (Provider, Vec<ResetCredit>) {
    match fetch_live(dir) {
        Ok(result) => result,
        Err(reason) => {
            // 未登入／API 金鑰模式時，本機紀錄沒有意義，直接回報
            if reason.key != "not_logged_in" && reason.key != "api_key_mode" {
                if let Some(p) = fetch_local_log(dir) {
                    return (p, Vec::new());
                }
            }
            let mut p = Provider::placeholder("codex", "unavailable");
            p.reason = Some(reason);
            (p, Vec::new())
        }
    }
}

// ---------- 找 codex 執行檔 ----------

fn find_codex() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("AITOKEN_CODEX_PATH") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("codex.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    // npm 全域安裝：codex.cmd 只是殼，直接用裡面的原生執行檔（不會閃出主控台視窗）
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let base = PathBuf::from(appdata).join(r"npm\node_modules\@openai\codex\node_modules\@openai");
        for rel in [
            r"codex-win32-x64\vendor\x86_64-pc-windows-msvc\bin\codex.exe",
            r"codex-win32-arm64\vendor\aarch64-pc-windows-msvc\bin\codex.exe",
        ] {
            let p = base.join(rel);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

// ---------- JSON-RPC ----------

struct Rpc {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<Value>,
    /// 先到、但還沒輪到處理的回應
    early: HashMap<u64, Value>,
    deadline: Instant,
}

/// 啟動 app-server 並完成 initialize。先用專用資料夾（省讀取），不行就照 Codex 預設再開一次
fn connect(exe: &Path, dir: Option<&Path>) -> Result<Rpc, Reason> {
    let base = crate::config::local_dir();
    // 暖身時關掉外掛：家目錄是空的，Codex 會在背景用 git 下載外掛清單，它結束後 git 還會多跑約 10 秒
    let warm_up = |home: &Path, db: &Path| Rpc::open(exe, &["-c", "features.plugins=false"], Some(home), Some(db), STORE_START).map(Rpc::close).is_ok();
    if let Some(mut store) = base.and_then(|b| Store::open(&b, exe, dir, warm_up)) {
        let rpc = Rpc::open(exe, &[], dir, Some(&store.sqlite_home()), STORE_START);
        store.report(rpc.is_ok());
        match rpc {
            Ok(rpc) => return Ok(rpc),
            Err(e) => crate::applog::log(&format!("codex store start failed ({}); use codex defaults", e.key)),
        }
    }
    Rpc::open(exe, &[], dir, None, TIMEOUT)
}

impl Rpc {
    fn open(exe: &Path, extra: &[&str], codex_home: Option<&Path>, sqlite_home: Option<&Path>, limit: Duration) -> Result<Self, Reason> {
        let mut rpc = Self::start(exe, extra, codex_home, sqlite_home)?;
        rpc.send(Some(1), "initialize", json!({ "clientInfo": { "name": "aixai-token-usage", "version": env!("CARGO_PKG_VERSION") } }))?;
        rpc.wait(1, limit)?;
        rpc.send(None, "initialized", Value::Null)?;
        Ok(rpc)
    }

    fn start(exe: &Path, extra: &[&str], codex_home: Option<&Path>, sqlite_home: Option<&Path>) -> Result<Self, Reason> {
        let mut cmd = Command::new(exe);
        for (name, dir) in [("CODEX_HOME", codex_home), ("CODEX_SQLITE_HOME", sqlite_home)] {
            if let Some(d) = dir {
                cmd.env(name, d);
            }
        }
        cmd.arg("app-server").args(extra).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| Reason::error(e.to_string()))?;
        let stdin = child.stdin.take().ok_or_else(|| Reason::error("stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| Reason::error("stdout"))?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        Ok(Self { child, stdin: Some(stdin), rx, early: HashMap::new(), deadline: Instant::now() + TIMEOUT })
    }

    fn send(&mut self, id: Option<u64>, method: &str, params: Value) -> Result<(), Reason> {
        if !ALLOWED_METHODS.contains(&method) {
            return Err(Reason::error(format!("blocked method {method}")));
        }
        let mut msg = json!({ "method": method, "params": params });
        if let Some(id) = id {
            msg["id"] = json!(id);
        }
        let stdin = self.stdin.as_mut().ok_or_else(|| Reason::error("stdin"))?;
        writeln!(stdin, "{msg}").and_then(|_| stdin.flush()).map_err(|e| Reason::error(e.to_string()))
    }

    fn call(&mut self, id: u64, method: &str, params: Value) -> Result<Value, Reason> {
        self.send(Some(id), method, params)?;
        self.wait(id, TIMEOUT)
    }

    /// 等某一個回應，最多 limit，也不超過整體期限。先到的其他回應留著，之後 wait 它時直接用
    fn wait(&mut self, id: u64, limit: Duration) -> Result<Value, Reason> {
        let until = self.deadline.min(Instant::now() + limit);
        while !self.early.contains_key(&id) {
            match self.rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                // 沒有 id 的是通知，略過
                Ok(v) => {
                    if let Some(got) = v.get("id").and_then(Value::as_u64) {
                        self.early.insert(got, v);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(Reason::new("timeout")),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Reason::error("codex app-server exited")),
            }
        }
        let v = self.early.remove(&id).unwrap_or(Value::Null);
        if let Some(err) = v.get("error") {
            return Err(Reason::error(err.get("message").and_then(Value::as_str).unwrap_or("unknown").to_string()));
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }

    /// 關掉輸入讓它自己結束（資料庫才會寫完整），最多等 3 秒
    fn close(mut self) {
        self.stdin = None;
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn fetch_live(dir: Option<&Path>) -> Result<(Provider, Vec<ResetCredit>), Reason> {
    // 額外帳號：只檢查登入檔「是否存在」，不讀內容
    if dir.is_some_and(|d| !d.join("auth.json").is_file()) {
        return Err(Reason::new("not_logged_in"));
    }
    let exe = find_codex().ok_or_else(|| Reason::new("codex_not_found"))?;
    let mut rpc = connect(&exe, dir)?;
    read_account_and_limits(&mut rpc)
}

/// 兩個查詢同時送出，但一定先看帳號：額度會先到，要知道是誰的才能用
fn read_account_and_limits(rpc: &mut Rpc) -> Result<(Provider, Vec<ResetCredit>), Reason> {
    rpc.send(Some(2), "account/read", json!({ "refreshToken": false }))?;
    rpc.send(Some(3), "account/rateLimits/read", Value::Null)?;
    let acct = rpc.wait(2, TIMEOUT)?;
    let account = acct.get("account").cloned().unwrap_or(Value::Null);
    let email = match account.get("type").and_then(Value::as_str) {
        None => return Err(Reason::new("not_logged_in")),
        Some("apiKey") => return Err(Reason::new("api_key_mode")),
        Some(_) => account.get("email").and_then(Value::as_str).map(|s| s.to_lowercase()),
    };

    let limits = rpc.wait(3, TIMEOUT)?;
    let windows = parse_live_limits(&limits);
    if windows.is_empty() {
        return Err(Reason::new("no_data"));
    }
    let mut p = Provider::placeholder("codex", "ok");
    p.source = Some("live".into());
    p.as_of = Some(now_epoch());
    p.account_masked = email.as_deref().map(mask_email);
    p.account_full = email;
    p.windows = windows;
    let account_email = p.account_full.as_deref().unwrap_or("");
    let credits = parse_reset_credits(&limits, account_email);
    Ok((p, credits))
}

/// 解析 account/rateLimits/read 的可用重置券。
pub fn parse_reset_credits(v: &Value, account: &str) -> Vec<ResetCredit> {
    v.get("rateLimitResetCredits")
        .and_then(|v| v.get("credits"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|credit| credit.get("status").and_then(Value::as_str) == Some("available"))
        .map(|credit| ResetCredit {
            id: credit.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
            provider: "codex".into(),
            account: account.to_lowercase(),
            kind: "full".into(),
            model: None,
            max_refund_percent: None,
            refill_five_hour: true,
            expires_at: credit.get("expiresAt").and_then(Value::as_i64),
            source: "auto".into(),
            title: credit.get("title").and_then(Value::as_str).map(str::to_string),
        })
        .collect()
}

/// 解析 app-server 回應（camelCase）。優先用多額度桶 rateLimitsByLimitId。
pub fn parse_live_limits(v: &Value) -> Vec<UsageWindow> {
    let mut buckets: Vec<&Value> = match v.get("rateLimitsByLimitId").and_then(Value::as_object) {
        Some(m) if !m.is_empty() => m.values().collect(),
        _ => v.get("rateLimits").into_iter().collect(),
    };
    // 主要桶 codex 排最前面
    buckets.sort_by_key(|b| b.get("limitId").and_then(Value::as_str) != Some("codex"));
    let mut out = vec![];
    for b in buckets {
        let id = b.get("limitId").and_then(Value::as_str).unwrap_or("codex");
        let bucket = if id == "codex" {
            None
        } else {
            Some(b.get("limitName").and_then(Value::as_str).unwrap_or(id).to_string())
        };
        for key in ["primary", "secondary"] {
            let w = match b.get(key) {
                Some(w) if w.is_object() => w,
                _ => continue,
            };
            let (Some(used), Some(mins)) = (
                w.get("usedPercent").and_then(Value::as_f64),
                w.get("windowDurationMins").and_then(Value::as_u64),
            ) else {
                continue;
            };
            out.push(UsageWindow::new(
                WindowLabel::from_minutes(mins, bucket.clone()),
                used,
                w.get("resetsAt").and_then(Value::as_i64),
            ));
        }
    }
    out
}

// ---------- 備援：讀本機對話紀錄最後一筆 rate_limits（只取額度欄位） ----------

fn fetch_local_log(dir: Option<&Path>) -> Option<Provider> {
    let base = match dir {
        Some(d) => d.to_path_buf(),
        None => PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?).join(".codex"),
    };
    let sessions = base.join("sessions");
    let file = newest_rollout(&sessions)?;
    let modified = std::fs::metadata(&file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);
    let text = std::fs::read_to_string(&file).ok()?;
    let line = text.lines().rev().find(|l| l.contains("\"rate_limits\""))?;
    let v: Value = serde_json::from_str(line).ok()?;
    let rl = find_key(&v, "rate_limits")?;
    let windows = parse_log_limits(rl);
    if windows.is_empty() {
        return None;
    }
    let mut p = Provider::placeholder("codex", "ok");
    p.source = Some("local_log".into());
    p.as_of = modified;
    p.windows = windows;
    Some(p)
}

/// sessions/YYYY/MM/DD/rollout-*.jsonl：依名稱倒序找最新一個檔案
fn newest_rollout(dir: &PathBuf) -> Option<PathBuf> {
    fn sorted_desc(dir: &PathBuf) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(dir).ok().into_iter().flatten().flatten().map(|e| e.path()).collect();
        v.sort();
        v.reverse();
        v
    }
    for y in sorted_desc(dir).into_iter().filter(|p| p.is_dir()) {
        for m in sorted_desc(&y).into_iter().filter(|p| p.is_dir()) {
            for d in sorted_desc(&m).into_iter().filter(|p| p.is_dir()) {
                if let Some(f) = sorted_desc(&d).into_iter().find(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
                }) {
                    return Some(f);
                }
            }
        }
    }
    None
}

fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(key).or_else(|| m.values().find_map(|x| find_key(x, key))),
        Value::Array(a) => a.iter().find_map(|x| find_key(x, key)),
        _ => None,
    }
}

/// 解析本機紀錄（snake_case）
pub fn parse_log_limits(rl: &Value) -> Vec<UsageWindow> {
    let mut out = vec![];
    for key in ["primary", "secondary"] {
        let Some(w) = rl.get(key).filter(|w| w.is_object()) else { continue };
        let (Some(used), Some(mins)) = (
            w.get("used_percent").and_then(Value::as_f64),
            w.get("window_minutes").and_then(Value::as_u64),
        ) else {
            continue;
        };
        out.push(UsageWindow::new(
            WindowLabel::from_minutes(mins, None),
            used,
            w.get("resets_at").and_then(Value::as_i64),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_buckets_and_skips_empty() {
        let v = json!({
            "rateLimitsByLimitId": {
                "premium": { "limitId": "premium", "limitName": null, "primary": null, "secondary": null },
                "codex": { "limitId": "codex", "limitName": null,
                    "primary": { "usedPercent": 6, "windowDurationMins": 300, "resetsAt": 1793686963 },
                    "secondary": { "usedPercent": 93, "windowDurationMins": 10080, "resetsAt": 1793895360 } }
            }
        });
        let w = parse_live_limits(&v);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].label.kind, "five_hour");
        assert_eq!(w[1].label.kind, "weekly");
        assert_eq!(w[1].used_percent, 93.0);
        assert!(w[0].label.bucket.is_none());
    }

    #[test]
    fn non_main_bucket_gets_name() {
        let v = json!({ "rateLimitsByLimitId": { "x": { "limitId": "gpt-pro", "limitName": "Pro 模型",
            "primary": { "usedPercent": 10, "windowDurationMins": 300, "resetsAt": null } } } });
        let w = parse_live_limits(&v);
        assert_eq!(w[0].label.bucket.as_deref(), Some("Pro 模型"));
    }

    #[test]
    fn parses_log_line() {
        let line = r#"{"timestamp":"x","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":6.0,"window_minutes":300,"resets_at":1793686963},"secondary":{"used_percent":93.0,"window_minutes":10080,"resets_at":1793895360}}}}"#;
        let v: Value = serde_json::from_str(line).unwrap();
        let w = parse_log_limits(find_key(&v, "rate_limits").unwrap());
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].used_percent, 6.0);
    }

    #[test]
    fn blocks_methods_outside_whitelist() {
        assert!(!ALLOWED_METHODS.contains(&"account/logout"));
        assert!(!ALLOWED_METHODS.contains(&"account/rateLimitResetCredit/consume"));
    }

    #[test]
    fn parses_available_reset_credits_and_ignores_missing_data() {
        let v = json!({"rateLimits": {}, "rateLimitResetCredits": {"availableCount": 3, "credits": [
            {"id":"rc_1", "status":"available", "resetType":"codexRateLimits", "grantedAt":1793000000,
             "expiresAt":1796070300, "title":"Full reset (Weekly + 5 hr)", "description":null},
            {"id":"rc_2", "status":"consumed", "expiresAt":1796070300}
        ]}});
        let credits = parse_reset_credits(&v, "USER@Example.COM");
        assert_eq!(credits.len(), 1);
        let c = &credits[0];
        assert_eq!(c.id, "rc_1");
        assert_eq!(c.provider, "codex");
        assert_eq!(c.account, "user@example.com");
        assert_eq!(c.kind, "full");
        assert!(c.refill_five_hour);
        assert_eq!(c.source, "auto");
        assert_eq!(c.expires_at, Some(1796070300));
        assert_eq!(c.title.as_deref(), Some("Full reset (Weekly + 5 hr)"));
        for empty in [json!({}), json!({"rateLimitResetCredits":null}),
            json!({"rateLimitResetCredits":{"credits":null}})] {
            assert!(parse_reset_credits(&empty, "a@example.com").is_empty());
        }
    }

    /// 假的 app-server：一啟動就照順序吐出 replies，然後等到被結束；每次啟動在 calls.txt 記下資料庫資料夾
    #[cfg(windows)]
    fn fake(name: &str, replies: &[Value]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aitoken-fakecodex-{name}-{}-{}", std::process::id(), chrono::Utc::now().timestamp_millis()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("out.txt"), replies.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
        let exe = d.join("codex.cmd");
        std::fs::write(&exe, "@echo off\r\necho [%CODEX_SQLITE_HOME%]>>\"%~dp0calls.txt\"\r\ntype \"%~dp0out.txt\"\r\nset /p x=\r\nset /p x=\r\nset /p x=\r\nset /p x=\r\n").unwrap();
        exe
    }

    #[cfg(windows)]
    #[test]
    fn limits_arriving_first_still_wait_for_account() {
        let limits = json!({"id":3,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":6,"windowDurationMins":300,"resetsAt":1793686963}}}}});
        let hello = json!({"id":1,"result":{}});
        let run = |name: &str, account: Value| {
            let exe = fake(name, &[json!({"method":"note"}), hello.clone(), limits.clone(), json!({"id":2,"result":{"account":account}})]);
            read_account_and_limits(&mut Rpc::open(&exe, &[], None, None, TIMEOUT).unwrap())
        };
        let (p, _) = run("ok", json!({"type":"chatgpt","email":"A@Example.invalid"})).unwrap();
        assert_eq!((p.account_full.as_deref(), p.windows[0].used_percent), (Some("a@example.invalid"), 6.0));
        // 額度已經到了，但沒登入或是金鑰模式 → 不能拿來用
        assert_eq!(run("none", Value::Null).unwrap_err().key, "not_logged_in");
        assert_eq!(run("key", json!({"type":"apiKey"})).unwrap_err().key, "api_key_mode");
    }

    #[cfg(windows)]
    #[test]
    fn slow_start_is_cut_off() {
        let exe = fake("slow", &[json!({"method":"note"})]);
        let t = Instant::now();
        assert!(Rpc::open(&exe, &[], None, Some(Path::new("C:/db")), Duration::from_millis(1500)).is_err());
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert_eq!(std::fs::read_to_string(exe.with_file_name("calls.txt")).unwrap().trim(), "[C:/db]");
    }

    /// 實機檢查：真的查一次，印耗時與額度；不印 email（配合 AITOKEN_DATA_DIR 用隔離資料夾）
    #[test]
    #[ignore]
    fn real_codex_limits() {
        for _ in 0..3 {
            let t = Instant::now();
            let (p, credits) = fetch_live(None).unwrap();
            println!("{:?} {:?} credits={}", t.elapsed(), p.windows.iter().map(|w| (w.label.kind.clone(), w.used_percent, w.resets_at)).collect::<Vec<_>>(), credits.len());
        }
    }

    /// 實機檢查：讀目前登入帳號的重置券（只呼叫唯讀方法），印到期時間與 JSON；不印 email
    #[test]
    #[ignore]
    fn real_codex_credits() {
        let (_, credits) = fetch_full(None);
        for c in &credits {
            println!("credit {} expires_at={:?}", c.id, c.expires_at);
        }
        let out: Vec<ResetCredit> = credits.into_iter().map(|mut c| { c.account = String::new(); c }).collect();
        println!("JSON={}", serde_json::to_string(&out).unwrap());
    }
}
