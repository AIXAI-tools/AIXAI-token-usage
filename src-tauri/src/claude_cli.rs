// Claude 額度（主要來源）：官方 CLI 的結構化查詢 `get_usage`（TASK-042）；不支援或失敗才用文字版 `/usage`。
// 兩種都在本機處理，不送對話、不耗額度。文字版會順便掃 7 天對話紀錄（每次讀約 2 GB），所以只當退路。
// AItoken 不碰登入 token（ADR-013 精神不變）；都失敗時由 claude.rs 退回狀態列檔案。
// 安全：每次回應都檢查花費必須是 0、沒有呼叫模型，否則視為異常，本次執行不再查詢。
use crate::claude::parse_iso;
use crate::model::{Reason, UsageWindow, WindowLabel};
use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const TEXT_TIMEOUT: Duration = Duration::from_secs(45);
const JSON_TIMEOUT: Duration = Duration::from_secs(15);
/// 拿到答案後，等程式自己結束的時間
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// `get_usage` 暫時失敗時，文字版最多多久用一次（它很耗磁碟）；CLI 不支援 `get_usage` 時不受限
const TEXT_EVERY: i64 = 30 * 60;
const MAX_OUTPUT: u64 = 2_000_000;
/// CLI 不認得 `get_usage`，或回應裡沒有可以確認「沒花錢」的欄位
const UNSUPPORTED_KEY: &str = "claude_usage_unsupported";
/// 要載入使用者設定：公司代理伺服器、憑證常寫在 settings.json 的 env，不載入就連不上（2026-12-25 實測）。
/// 只關掉 hooks，免得每次查詢都觸發使用者的自動指令
const COMMON_ARGS: [&str; 6] = ["--no-session-persistence", "--strict-mcp-config", "--setting-sources", "user", "--settings", r#"{"disableAllHooks":true}"#];

/// 執行檔的（路徑, 大小, 修改時間）；CLI 升級後會不同
type ExeId = (PathBuf, u64, Option<SystemTime>);

static STOPPED: AtomicBool = AtomicBool::new(false);
static LAST_TEXT: AtomicI64 = AtomicI64::new(0);
/// 不支援 `get_usage` 的執行檔；升級後就再試一次
static UNSUPPORTED: Mutex<Option<ExeId>> = Mutex::new(None);

#[derive(Debug)]
pub struct Usage {
    pub windows: Vec<UsageWindow>,
    /// 官方這次有沒有給「單一模型」額度清單；false＝快取回答，單一模型窗口要沿用上次的
    pub scoped_known: bool,
}

fn find_claude() -> Option<PathBuf> {
    // 測試用：AITOKEN_CLAUDE_PATH 設了就只用它（指到不存在的檔案＝模擬找不到）
    if let Some(p) = std::env::var_os("AITOKEN_CLAUDE_PATH") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("claude.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let p = crate::config::home_dir()?.join(".local").join("bin").join("claude.exe");
    p.is_file().then_some(p)
}

/// config_dir：額外帳號的 Claude 資料夾（預設資料夾傳 None）
pub fn fetch(config_dir: Option<&Path>, now: i64) -> Result<Usage, Reason> {
    // 單元測試不執行真的 claude（真的跑用 real_get_usage、real_claude_usage）
    if cfg!(test) {
        return Err(Reason::new("claude_cli_not_found"));
    }
    if STOPPED.load(Ordering::SeqCst) {
        return Err(Reason::new("claude_cli_abnormal"));
    }
    if std::env::var_os("AITOKEN_OFFLINE").is_some() {
        return Err(Reason::new("offline"));
    }
    let exe = find_claude().ok_or_else(|| Reason::new("claude_cli_not_found"))?;
    let r = query(&exe, config_dir, now, JSON_TIMEOUT, &UNSUPPORTED, &LAST_TEXT);
    if matches!(&r, Err(e) if e.key == "claude_cli_abnormal") {
        STOPPED.store(true, Ordering::SeqCst);
        crate::applog::log("claude usage query abnormal (cost or turns > 0); stop querying");
    }
    r
}

fn query(exe: &Path, config_dir: Option<&Path>, now: i64, timeout: Duration, unsupported: &Mutex<Option<ExeId>>, last_text: &AtomicI64) -> Result<Usage, Reason> {
    let meta = std::fs::metadata(exe).ok();
    let id: ExeId = (exe.to_path_buf(), meta.as_ref().map_or(0, |m| m.len()), meta.and_then(|m| m.modified().ok()));
    let known_unsupported = unsupported.lock().unwrap_or_else(|e| e.into_inner()).as_ref() == Some(&id);
    if !known_unsupported {
        match run_get_usage(exe, config_dir, timeout).and_then(|v| parse_get_usage(&v)) {
            Ok(u) => return Ok(u),
            Err(e) if e.key == "claude_cli_abnormal" => return Err(e),
            Err(e) if e.key == UNSUPPORTED_KEY => {
                crate::applog::log("claude get_usage not supported by this CLI; use /usage text");
                *unsupported.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);
            }
            Err(e) => {
                if now - last_text.load(Ordering::SeqCst) < TEXT_EVERY {
                    return Err(e);
                }
                crate::applog::log(&format!("claude get_usage failed ({}); try /usage text", e.key));
            }
        }
    }
    last_text.store(now, Ordering::SeqCst);
    let out = run_text(exe, config_dir)?;
    let v: Value = serde_json::from_str(&out).map_err(|_| Reason::new("no_data"))?;
    parse_usage(&v, now).map(|windows| Usage { windows, scoped_known: true })
}

fn command(exe: &Path, config_dir: Option<&Path>) -> Command {
    let mut cmd = Command::new(exe);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    // 固定工作目錄，避免讀到某個專案的設定；也只會在 ~/.claude/projects 留一個空資料夾
    if let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("tools.aixai.token-usage")) {
        if std::fs::create_dir_all(&dir).is_ok() {
            cmd.current_dir(dir);
        }
    }
    match config_dir {
        Some(d) => { cmd.env("CLAUDE_CONFIG_DIR", d); }
        // 本程式若從別的 Claude 分頁裡啟動，會帶著那個分頁的帳號設定；預設帳號有登入就不沿用，免得查成別人的
        None if crate::config::home_dir().is_some_and(|h| h.join(".claude.json").is_file()) => { cmd.env_remove("CLAUDE_CONFIG_DIR"); }
        None => {}
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 等程式自己結束，過了期限就強制結束；不留殭屍程序
fn finish(child: &mut Child, grace: Duration) {
    let until = Instant::now() + grace;
    while Instant::now() < until {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 送出 `get_usage`，回傳對應的那一行 control_response
fn run_get_usage(exe: &Path, config_dir: Option<&Path>, timeout: Duration) -> Result<Value, Reason> {
    let mut child = command(exe, config_dir)
        .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"])
        .args(COMMON_ARGS)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| Reason::error(e.kind().to_string()))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        finish(&mut child, Duration::ZERO);
        return Err(Reason::error("stdio"));
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut rd = BufReader::new(stdout.take(MAX_OUTPUT));
        let mut line = Vec::new();
        while matches!(rd.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            let answer = serde_json::from_slice::<Value>(&line)
                .ok()
                .filter(|v| v["type"] == "control_response" && v["response"]["request_id"] == "r2");
            if let Some(v) = answer {
                let _ = tx.send(v);
                break;
            }
            line.clear();
        }
        // 剩下的讀完丟掉，讓對方能正常結束
        let _ = std::io::copy(&mut rd, &mut std::io::sink());
    });
    let ask = concat!(
        r#"{"type":"control_request","request_id":"r1","request":{"subtype":"initialize"}}"#, "\n",
        r#"{"type":"control_request","request_id":"r2","request":{"subtype":"get_usage","skip_behaviors":true}}"#, "\n"
    );
    // 寫入失敗＝對方已經結束，下面會等不到答案
    let _ = stdin.write_all(ask.as_bytes()).and_then(|_| stdin.flush());
    let answer = rx.recv_timeout(timeout).map_err(|e| Reason::new(if e == mpsc::RecvTimeoutError::Timeout { "timeout" } else { "no_data" }));
    drop(stdin); // 關掉輸入，對方就會結束
    finish(&mut child, if answer.is_ok() { EXIT_GRACE } else { Duration::ZERO });
    answer
}

/// 解析 `get_usage` 的 control_response。官方標示為實驗性，認不得的一律當成失敗，不猜
pub fn parse_get_usage(v: &Value) -> Result<Usage, Reason> {
    let r = &v["response"];
    if r["subtype"] != "success" {
        let unsupported = r["error_code"] == "unsupported_request" || r["error"].as_str().is_some_and(|e| e.contains("Unsupported control request"));
        return Err(Reason::new(if unsupported { UNSUPPORTED_KEY } else { "no_data" }));
    }
    let r = &r["response"];
    let (Some(cost), Some(models)) = (r["session"]["total_cost_usd"].as_f64(), r["session"]["model_usage"].as_object()) else {
        return Err(Reason::new(UNSUPPORTED_KEY));
    };
    if cost != 0.0 || !models.is_empty() {
        return Err(Reason::new("claude_cli_abnormal"));
    }
    let limits = &r["rate_limits"];
    // utilization 是整數，和狀態列、文字版一致；utilization_precise 有小數，混用會來回跳
    let window = |w: &Value, minutes: u64, model: Option<String>| {
        let used = w["utilization"].as_f64()?.clamp(0.0, 100.0);
        Some(UsageWindow::new(WindowLabel::from_minutes(minutes, model), used, w["resets_at"].as_str().and_then(parse_iso)))
    };
    let mut windows: Vec<UsageWindow> = window(&limits["five_hour"], 300, None).into_iter().chain(window(&limits["seven_day"], 10080, None)).collect();
    if windows.is_empty() {
        return Err(Reason::new("no_data"));
    }
    let scoped = limits["model_scoped"].as_array();
    windows.extend(
        scoped
            .into_iter()
            .flatten()
            .filter_map(|m| window(m, 10080, Some(m["display_name"].as_str()?.to_string())))
            .filter(|w| w.used_percent > 0.0),
    );
    Ok(Usage { windows, scoped_known: scoped.is_some() })
}

fn run_text(exe: &Path, config_dir: Option<&Path>) -> Result<String, Reason> {
    let mut child = command(exe, config_dir)
        .args(["-p", "/usage", "--output-format", "json"])
        .args(COMMON_ARGS)
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| Reason::error(e.kind().to_string()))?;
    let Some(stdout) = child.stdout.take() else {
        finish(&mut child, Duration::ZERO);
        return Err(Reason::error("stdout"));
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.take(MAX_OUTPUT).read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let out = rx.recv_timeout(TEXT_TIMEOUT).map_err(|_| Reason::new("timeout"));
    finish(&mut child, if out.is_ok() { EXIT_GRACE } else { Duration::ZERO });
    out
}

/// 解析 `/usage` 的 JSON：result 是文字，一行一個窗口
/// 「Current session: 5% used · resets Nov 15, 11:49pm (Asia/Taipei)」
/// 「Current week (all models): 87% used · resets Nov 19, 4:59am (Asia/Taipei)」
/// 「Current week (Fable): 56% used · …」→ 額外每週窗口，名稱取括號內；0% 不顯示（同 TASK-008）
pub fn parse_usage(v: &Value, now: i64) -> Result<Vec<UsageWindow>, Reason> {
    let cost = v.get("total_cost_usd").and_then(Value::as_f64);
    let turns = v.get("num_turns").and_then(Value::as_u64);
    let out_tokens = v.pointer("/usage/output_tokens").and_then(Value::as_u64).unwrap_or(0);
    if cost != Some(0.0) || turns != Some(0) || out_tokens != 0 {
        return Err(Reason::new("claude_cli_abnormal"));
    }
    if v.get("is_error").and_then(Value::as_bool) == Some(true) {
        return Err(Reason::new("no_data"));
    }
    let text = v.get("result").and_then(Value::as_str).ok_or_else(|| Reason::new("no_data"))?;
    let mut five = None;
    let mut week = None;
    let mut scoped = vec![];
    for line in text.lines().map(str::trim) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let Some(used) = percent(rest) else { continue };
        let resets = rest.split_once("resets ").and_then(|(_, r)| parse_reset(r, now));
        match name.trim() {
            "Current session" => five = Some(UsageWindow::new(WindowLabel::from_minutes(300, None), used, resets)),
            "Current week (all models)" => week = Some(UsageWindow::new(WindowLabel::from_minutes(10080, None), used, resets)),
            n => {
                if let Some(model) = n.strip_prefix("Current week (").and_then(|s| s.strip_suffix(')')) {
                    if used > 0.0 {
                        scoped.push(UsageWindow::new(WindowLabel::from_minutes(10080, Some(model.to_string())), used, resets));
                    }
                }
            }
        }
    }
    let mut out: Vec<UsageWindow> = five.into_iter().chain(week).collect();
    if out.is_empty() {
        return Err(Reason::new("no_data"));
    }
    out.extend(scoped);
    Ok(out)
}

/// 「 5% used · resets …」→ 5.0
fn percent(rest: &str) -> Option<f64> {
    let (num, _) = rest.split_once("% used")?;
    num.trim().parse::<f64>().ok().map(|p| p.clamp(0.0, 100.0))
}

/// 「Nov 15, 11:49pm (Asia/Taipei)」或「11:49pm (Asia/Taipei)」→ epoch。時間以本機時區解讀（Claude Code 也用本機時區顯示）。
/// 沒寫年份：取 now 前 1 天之後最近的那一次。
fn parse_reset(s: &str, now: i64) -> Option<i64> {
    let s = s.split(" (").next()?.trim();
    let (date, time) = match s.rsplit_once(", ") {
        Some((d, t)) => (Some(d.trim()), t.trim()),
        None => (None, s),
    };
    let t = parse_time(time)?;
    let today = Local.timestamp_opt(now, 0).single()?.date_naive();
    let day = match date {
        Some(d) => {
            let (mon, dd) = d.split_once(' ')?;
            let m = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"]
                .iter().position(|x| mon.to_ascii_lowercase().starts_with(x))? as u32 + 1;
            let dd: u32 = dd.trim().parse().ok()?;
            let mut nd = NaiveDate::from_ymd_opt(today.year(), m, dd)?;
            if (nd - today).num_days() < -1 {
                nd = NaiveDate::from_ymd_opt(today.year() + 1, m, dd)?;
            }
            nd
        }
        None => today,
    };
    let local = Local.from_local_datetime(&NaiveDateTime::new(day, t)).earliest()?;
    let mut at = local.timestamp();
    if date.is_none() && at < now {
        at += 86400;
    }
    Some(at)
}

/// 「11:49pm」「4am」→ NaiveTime
fn parse_time(s: &str) -> Option<NaiveTime> {
    let s = s.to_ascii_lowercase();
    let (body, pm) = if let Some(b) = s.strip_suffix("pm") { (b, true) } else { (s.strip_suffix("am")?, false) };
    let (h, m) = match body.trim().split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (body.trim().parse::<u32>().ok()?, 0),
    };
    if !(1..=12).contains(&h) {
        return None;
    }
    let h24 = (h % 12) + if pm { 12 } else { 0 };
    NaiveTime::from_hms_opt(h24, m, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).earliest().unwrap().timestamp()
    }

    fn resp(text: &str) -> Value {
        json!({"total_cost_usd":0,"num_turns":0,"is_error":false,"usage":{"input_tokens":0,"output_tokens":0},"result":text})
    }

    const SAMPLE: &str = "You are currently using your subscription to power your Claude Code usage\n\n\
Current session: 5% used · resets Nov 15, 11:49pm (Asia/Taipei)\n\
Current week (all models): 87% used · resets Nov 19, 4:59am (Asia/Taipei)\n\
Current week (Fable): 56% used · resets Nov 19, 4:59am (Asia/Taipei)\n\n\
What's contributing to your usage?\nLast 24h · 2019 requests · 13 sessions\n  76%  Start fresh when you switch tasks · run /clear\n";

    #[test]
    fn parses_real_sample() {
        let now = local(2026, 11, 15, 19, 0);
        let w = parse_usage(&resp(SAMPLE), now).unwrap();
        assert_eq!(w.len(), 3);
        assert_eq!(w[0].label.kind, "five_hour");
        assert_eq!(w[0].used_percent, 5.0);
        assert_eq!(w[0].resets_at, Some(local(2026, 11, 15, 23, 49)));
        assert_eq!(w[1].label.kind, "weekly");
        assert_eq!(w[1].used_percent, 87.0);
        assert_eq!(w[1].resets_at, Some(local(2026, 11, 19, 4, 59)));
        assert_eq!(w[2].label.bucket.as_deref(), Some("Fable"));
        assert_eq!(w[2].used_percent, 56.0);
    }

    #[test]
    fn scoped_zero_hidden_and_year_rollover() {
        let now = local(2026, 12, 30, 12, 0);
        let text = "Current session: 0% used\nCurrent week (all models): 3% used · resets Jan 2, 9am (X)\nCurrent week (Fable): 0% used · resets Jan 2, 9am (X)";
        let w = parse_usage(&resp(text), now).unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].resets_at, None);
        assert_eq!(w[1].resets_at, Some(local(2027, 1, 2, 9, 0)));
        // 只有時間、已過 → 明天
        assert_eq!(parse_reset("11:00am (X)", now), Some(local(2026, 12, 31, 11, 0)));
        assert_eq!(parse_reset("12:30pm (X)", now), Some(local(2026, 12, 30, 12, 30)));
    }

    #[test]
    fn abnormal_and_unrecognized() {
        let now = local(2026, 11, 15, 19, 0);
        let mut v = resp(SAMPLE);
        v["total_cost_usd"] = json!(0.15);
        assert_eq!(parse_usage(&v, now).unwrap_err().key, "claude_cli_abnormal");
        let mut v = resp(SAMPLE);
        v["num_turns"] = json!(1);
        assert_eq!(parse_usage(&v, now).unwrap_err().key, "claude_cli_abnormal");
        assert_eq!(parse_usage(&resp("Unknown command: /usage"), now).unwrap_err().key, "no_data");
        let mut v = resp(SAMPLE);
        v["is_error"] = json!(true);
        assert_eq!(parse_usage(&v, now).unwrap_err().key, "no_data");
    }

    fn answer(limits: Value) -> Value {
        json!({"type":"control_response","response":{"subtype":"success","request_id":"r2","response":{
            "session":{"total_cost_usd":0,"model_usage":{}},"rate_limits_available":true,"rate_limits":limits,"behaviors":null}}})
    }
    fn limits() -> Value {
        json!({"five_hour":{"utilization":59,"resets_at":"2026-12-25T11:10:00+00:00","utilization_precise":58.9},
            "seven_day":{"utilization":55,"resets_at":"2026-12-29T13:00:00+00:00","utilization_precise":54.2},
            "model_scoped":[{"display_name":"Fable","utilization":56,"resets_at":"2026-12-29T13:00:00+00:00"},{"display_name":"Idle","utilization":0,"resets_at":null}]})
    }

    #[test]
    fn get_usage_windows_and_model_list() {
        let u = parse_get_usage(&answer(limits())).unwrap();
        let got: Vec<_> = u.windows.iter().map(|w| (w.label.kind.as_str(), w.label.bucket.as_deref(), w.used_percent, w.resets_at)).collect();
        assert_eq!(got, [("five_hour", None, 59.0, Some(1798197000)), ("weekly", None, 55.0, Some(1798549200)), ("weekly", Some("Fable"), 56.0, Some(1798549200))]);
        assert!(u.scoped_known);
        let week = json!({"utilization":55,"resets_at":null});
        let u = parse_get_usage(&answer(json!({"five_hour":null,"seven_day":week,"model_scoped":[]}))).unwrap();
        assert_eq!((u.windows.len(), u.windows[0].resets_at, u.scoped_known), (1, None, true));
        // 沒有 model_scoped 這個鍵＝快取回答
        assert!(!parse_get_usage(&answer(json!({"seven_day":week}))).unwrap().scoped_known);
    }

    #[test]
    fn get_usage_failures_are_told_apart() {
        let key = |v: Value| parse_get_usage(&v).unwrap_err().key;
        assert_eq!(key(answer(Value::Null)), "no_data");
        let error = |code: &str, text: &str| json!({"type":"control_response","response":{"subtype":"error","request_id":"r2","error":text,"error_code":code}});
        assert_eq!(key(error("unsupported_request", "x")), UNSUPPORTED_KEY);
        assert_eq!(key(error("", "Unsupported control request subtype: get_usage")), UNSUPPORTED_KEY);
        assert_eq!(key(error("rate_limited", "try later")), "no_data");
        for (field, bad) in [("total_cost_usd", json!(0.01)), ("model_usage", json!({"claude-opus":{}}))] {
            let mut v = answer(limits());
            v["response"]["response"]["session"][field] = bad;
            assert_eq!(key(v), "claude_cli_abnormal");
        }
        // 沒有欄位能確認「沒花錢」→ 不再用這個查法
        let mut v = answer(limits());
        v["response"]["response"]["session"] = Value::Null;
        assert_eq!(key(v), UNSUPPORTED_KEY);
    }

    /// 假的 claude：`get_usage` 走 json 段、文字版走 text 段；每次被叫就在 calls.txt 記一行
    #[cfg(windows)]
    fn fake(name: &str, json_part: &str) -> (PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!("aitoken-fakeclaude-{name}-{}-{}", std::process::id(), chrono::Utc::now().timestamp_millis()));
        std::fs::create_dir_all(&d).unwrap();
        let text = json!({"total_cost_usd":0,"num_turns":0,"is_error":false,"usage":{"output_tokens":0},"result":"Current session: 7% used"}).to_string();
        std::fs::write(d.join("text.json"), text).unwrap();
        let exe = d.join("claude.cmd");
        let script = format!(
            "@echo off\r\nif \"%~2\"==\"/usage\" goto text\r\necho json>>\"%~dp0calls.txt\"\r\n{json_part}\r\nexit /b 0\r\n:text\r\necho text>>\"%~dp0calls.txt\"\r\ntype \"%~dp0text.json\"\r\n"
        );
        std::fs::write(&exe, script).unwrap();
        (exe, d.join("calls.txt"))
    }

    #[cfg(windows)]
    #[test]
    fn query_uses_json_then_falls_back_to_text() {
        let calls = |p: &Path| std::fs::read_to_string(p).unwrap().split_whitespace().map(str::to_string).collect::<Vec<_>>();
        let long = Duration::from_secs(20);
        // 正常：只問一次，不碰文字版
        let (exe, log) = fake("ok", "type \"%~dp0json.txt\"");
        std::fs::write(exe.with_file_name("json.txt"), format!("{{\"type\":\"system\"}}\n{}\n", answer(limits()))).unwrap();
        let (memo, last) = (Mutex::new(None), AtomicI64::new(0));
        assert_eq!(query(&exe, None, 10_000, long, &memo, &last).unwrap().windows[0].used_percent, 59.0);
        assert_eq!(calls(&log), ["json"]);
        // 不支援：記住，之後直接用文字版
        let (exe, log) = fake("old", "echo {\"type\":\"control_response\",\"response\":{\"subtype\":\"error\",\"request_id\":\"r2\",\"error_code\":\"unsupported_request\"}}");
        let (memo, last) = (Mutex::new(None), AtomicI64::new(0));
        for t in [10_000, 10_300] {
            assert_eq!(query(&exe, None, t, long, &memo, &last).unwrap().windows[0].used_percent, 7.0);
        }
        assert_eq!(calls(&log), ["json", "text", "text"]);
        // 不回應：期限內結束；暫時失敗時文字版 30 分鐘只用一次
        let (exe, log) = fake("hang", "ping -n 30 127.0.0.1 >nul");
        let (memo, last) = (Mutex::new(None), AtomicI64::new(0));
        let (t, short) = (Instant::now(), Duration::from_secs(2));
        assert_eq!(query(&exe, None, 10_000, short, &memo, &last).unwrap().windows[0].used_percent, 7.0);
        assert_eq!(query(&exe, None, 10_300, short, &memo, &last).unwrap_err().key, "timeout");
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
        assert_eq!(calls(&log), ["json", "text", "json"]);
    }

    /// 真的查一次（cargo test -- --ignored real_get_usage --nocapture）
    #[test]
    #[ignore]
    fn real_get_usage() {
        let t = Instant::now();
        let v = run_get_usage(&find_claude().unwrap(), None, JSON_TIMEOUT).unwrap();
        let u = parse_get_usage(&v).unwrap();
        println!("{:?} scoped_known={}", t.elapsed(), u.scoped_known);
        for x in &u.windows {
            println!("{} {:?} {} {:?}", x.label.kind, x.label.bucket, x.used_percent, x.resets_at);
        }
        assert!(u.windows.len() >= 2 && t.elapsed() < Duration::from_secs(5));
    }

    /// 真的跑一次文字版 `/usage`（cargo test -- --ignored real_claude_usage --nocapture）
    #[test]
    #[ignore]
    fn real_claude_usage() {
        let now = chrono::Utc::now().timestamp();
        let out = run_text(&find_claude().unwrap(), None).unwrap();
        let w = parse_usage(&serde_json::from_str(&out).unwrap(), now).unwrap();
        for x in &w {
            println!("{} {:?} {} {:?}", x.label.kind, x.label.bucket, x.used_percent, x.resets_at);
        }
        assert!(w.len() >= 2);
    }
}
