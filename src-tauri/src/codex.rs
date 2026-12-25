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
/// 啟動最多等多久。平常 0.5 秒；codex.exe 有 400 MB，不在記憶體裡時實測要 24 秒（只讀 1 MB）
const START: Duration = Duration::from_secs(30);
/// 用專用資料夾啟動正常只讀 1 MB；超過這個量代表它在重讀對話紀錄（可能好幾 GB），要立刻停掉
const STORE_READ_MAX: u64 = 20_000_000;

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
    /// 等回應時，程式讀取超過這個量就放棄（只在用專用資料夾啟動時設定）
    read_max: Option<u64>,
}

/// 啟動 app-server 並完成 initialize。先用專用資料夾（省讀取），不行就照 Codex 預設再開一次
fn connect(exe: &Path, dir: Option<&Path>) -> Result<Rpc, Reason> {
    let base = crate::config::local_dir();
    // 暖身時關掉外掛：家目錄是空的，Codex 會在背景用 git 下載外掛清單，它結束後 git 還會多跑約 10 秒
    let warm_up = |home: &Path, db: &Path| Rpc::open(exe, &["-c", "features.plugins=false"], Some(home), Some(db), START).map(Rpc::close).is_ok();
    let Some(mut store) = base.and_then(|b| Store::open(&b, exe, dir, warm_up)) else {
        return Rpc::open(exe, &[], dir, None, START);
    };
    let started = Instant::now();
    match Rpc::open(exe, &[], dir, Some(&store.sqlite_home()), START) {
        Ok(rpc) => {
            store.report(true);
            // 慢但有成功：留一筆紀錄，之後查得到
            if started.elapsed() > Duration::from_secs(5) {
                crate::applog::log(&format!("codex slow start ms={}", started.elapsed().as_millis()));
            }
            Ok(rpc)
        }
        Err(e) => {
            crate::applog::log(&format!("codex store start failed ({}); use codex defaults", e.key));
            let rpc = Rpc::open(exe, &[], dir, None, START);
            // 預設方式也開不了＝電腦忙或 Codex 本身的問題，不算專用資料夾的失敗
            if rpc.is_ok() {
                store.report(false);
            }
            rpc
        }
    }
}

impl Rpc {
    fn open(exe: &Path, extra: &[&str], codex_home: Option<&Path>, sqlite_home: Option<&Path>, limit: Duration) -> Result<Self, Reason> {
        let mut rpc = Self::start(exe, extra, codex_home, sqlite_home)?;
        rpc.deadline = Instant::now() + limit;
        rpc.read_max = sqlite_home.map(|_| STORE_READ_MAX);
        rpc.send(Some(1), "initialize", json!({ "clientInfo": { "name": "aixai-token-usage", "version": env!("CARGO_PKG_VERSION") } }))?;
        rpc.wait(1, limit)?;
        // 啟動花掉的時間不佔查詢的期限
        rpc.read_max = None;
        rpc.deadline = Instant::now() + TIMEOUT;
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
        Ok(Self { child, stdin: Some(stdin), rx, early: HashMap::new(), deadline: Instant::now() + TIMEOUT, read_max: None })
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
            let left = until.saturating_duration_since(Instant::now());
            // 要看讀取量時每 0.2 秒醒來一次，否則一路等到期限
            let step = if self.read_max.is_some() { left.min(Duration::from_millis(200)) } else { left };
            match self.rx.recv_timeout(step) {
                // 沒有 id 的是通知，略過
                Ok(v) => {
                    if let Some(got) = v.get("id").and_then(Value::as_u64) {
                        self.early.insert(got, v);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self.read_max.is_some_and(|max| read_bytes(&self.child) > max) {
                        return Err(Reason::new("rereading"));
                    }
                    if Instant::now() >= until {
                        return Err(Reason::new("timeout"));
                    }
                }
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

/// 程式到目前為止讀了多少位元組（不含載入執行檔本身）；查不到回 0
#[cfg(windows)]
fn read_bytes(child: &Child) -> u64 {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{GetProcessIoCounters, IO_COUNTERS};
    let mut c: IO_COUNTERS = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetProcessIoCounters(child.as_raw_handle() as _, &mut c) };
    if ok == 0 { 0 } else { c.ReadTransferCount }
}
#[cfg(not(windows))]
fn read_bytes(_: &Child) -> u64 {
    0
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

/// dir＝None 用預設的 ~/.codex
pub fn home(dir: Option<&Path>) -> Option<PathBuf> {
    match dir {
        Some(d) => Some(d.to_path_buf()),
        None => Some(PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?).join(".codex")),
    }
}

fn fetch_local_log(dir: Option<&Path>) -> Option<Provider> {
    let reading = crate::codex_tail::latest(&home(dir)?.join("sessions"))?;
    let mut p = Provider::placeholder("codex", "ok");
    p.source = Some("local_log".into());
    p.as_of = Some(reading.at);
    p.windows = reading.windows;
    Some(p)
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

    /// 還沒回應但讀很多＝在重讀對話紀錄：不等到期限就停；沒用專用資料夾時不看讀取量
    #[cfg(windows)]
    #[test]
    fn heavy_reading_is_cut_off_early() {
        let exe = fake("heavy", &[json!({"method":"note"})]);
        let big = exe.with_file_name("big.bin");
        std::fs::write(&big, vec![b'x'; 30_000_000]).unwrap();
        // cmd 的 type 由 cmd 自己讀檔，讀取量算在這個程式上
        std::fs::write(&exe, "@echo off\r\ntype \"%~dp0big.bin\" >nul\r\nset /p x=\r\nset /p x=\r\nset /p x=\r\n").unwrap();
        let t = Instant::now();
        let err = Rpc::open(&exe, &[], None, Some(Path::new("C:/db")), Duration::from_secs(20)).err().unwrap();
        assert_eq!(err.key, "rereading");
        assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
        let err = Rpc::open(&exe, &[], None, None, Duration::from_secs(2)).err().unwrap();
        assert_eq!(err.key, "timeout");
    }

    /// 啟動慢但沒有多讀：等它，不要砍掉重開
    #[cfg(windows)]
    #[test]
    fn slow_start_without_reading_is_waited_for() {
        let exe = fake("cold", &[json!({"id":1,"result":{}})]);
        let calls = exe.with_file_name("calls.txt");
        std::fs::write(&exe, "@echo off\r\necho x>>\"%~dp0calls.txt\"\r\nping -n 3 127.0.0.1 >nul\r\ntype \"%~dp0out.txt\"\r\nset /p x=\r\nset /p x=\r\nset /p x=\r\n").unwrap();
        let t = Instant::now();
        let rpc = Rpc::open(&exe, &[], None, Some(Path::new("C:/db")), START).unwrap();
        assert!(t.elapsed() > Duration::from_secs(1));
        // 啟動花的時間不能吃掉查詢的期限
        assert!(rpc.deadline > Instant::now() + TIMEOUT - Duration::from_secs(1));
        assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 1);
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
