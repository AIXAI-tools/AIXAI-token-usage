// Antigravity 額度：官方 `agy -p "/usage" --output-format json`（不啟動對話、不耗額度）。
// 安全：每次回應都檢查 usage.total_tokens 與 num_turns 必須是 0，否則視為異常並停止查詢。
use crate::agy_acp;
use crate::agy_home::{private_home, tidy_soon};
use crate::applog;
use crate::claude::parse_iso;
use crate::config::home_dir;
use crate::model::{Reason, UsageWindow, WindowLabel};
use serde_json::Value;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);
/// 發現異常（花了 token 或進了對話）後，本次執行不再查詢
static STOPPED: AtomicBool = AtomicBool::new(false);

pub struct AgyResult {
    pub email: Option<String>,
    pub windows: Result<Vec<UsageWindow>, Reason>,
}

/// 唯讀模型清單，沿用專用家目錄與更新檢查時間，避免背景更新閃窗。
pub fn list_models() -> Result<Vec<crate::models::ModelEntry>, Reason> {
    if STOPPED.load(Ordering::SeqCst) {
        return Err(Reason::new("agy_abnormal"));
    }
    if std::env::var_os("AITOKEN_OFFLINE").is_some() {
        return Err(Reason::new("offline"));
    }
    let exe = find_agy().ok_or_else(|| Reason::new("agy_not_found"))?;
    let home = private_home()?;
    let mut cmd = Command::new(exe);
    cmd.arg("models").env("USERPROFILE", &home).env("HOME", &home)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| Reason::error(e.kind().to_string()))?;
    let stdout = child.stdout.take().ok_or_else(|| Reason::error("stdout"))?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.take(2_000_001).read_to_end(&mut bytes).map(|_| bytes);
        let _ = tx.send(result);
    });
    // 即使 stdout 已關閉，仍以同一個期限等待程序，避免 wait() 無限阻塞。
    let deadline = std::time::Instant::now() + TIMEOUT;
    let result = (|| {
        let bytes = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .map_err(|_| Reason::new("timeout"))?
            .map_err(|_| Reason::new("no_data"))?;
        if bytes.len() > 2_000_000 { return Err(Reason::new("response_too_large")); }
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) | Err(_) => return Err(Reason::new("no_data")),
                Ok(None) if std::time::Instant::now() >= deadline => return Err(Reason::new("timeout")),
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        let text = String::from_utf8(bytes).map_err(|_| Reason::new("no_data"))?;
        crate::models::parse_agy_models(&text)
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

pub fn fetch() -> AgyResult {
    let email = active_email();
    if let Some(windows) = quick(&email) {
        return AgyResult { email, windows: Ok(windows) };
    }
    let windows = fetch_windows();
    // 查詢途中換了帳號，這份就不能當成之後比對的依據
    if let Some(w) = windows.as_ref().ok().filter(|_| active_email() == email) {
        *KNOWN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Known { email: email.clone(), at: Instant::now(), windows: w.clone() });
    }
    AgyResult { email, windows }
}

// ---------- 常駐查詢（只在有人用 agy 時開，TASK-048） ----------

/// 常駐查詢只有整數百分比，每隔這麼久還是要完整查一次。比定時更新的 5 分鐘短，所以定時那次一定是完整的
const FULL_EVERY: Duration = Duration::from_secs(4 * 60);
/// 連續失敗幾次就不再用，等下次啟動
const MAX_FAILS: u32 = 3;
static WARM: AtomicBool = AtomicBool::new(false);
static FAILS: AtomicU32 = AtomicU32::new(0);
static SESSION: Mutex<Option<agy_acp::Session>> = Mutex::new(None);
static KNOWN: Mutex<Option<Known>> = Mutex::new(None);

/// 上一次完整查詢的結果（之後用常駐查詢更新）
struct Known {
    email: Option<String>,
    at: Instant,
    windows: Vec<UsageWindow>,
}

/// 有人在用 agy → true；停了一陣子 → false，關掉常駐程序
pub fn keep_warm(on: bool) {
    WARM.store(on, Ordering::SeqCst);
    if !on && SESSION.lock().unwrap_or_else(|e| e.into_inner()).take().is_some() {
        applog::log("agy session closed");
    }
}

/// 兩次查詢至少隔多久。常駐查詢不能用時每次都要重開官方程式，問少一點
pub fn ask_gap() -> Duration {
    Duration::from_secs(if FAILS.load(Ordering::SeqCst) < MAX_FAILS { 20 } else { 60 })
}

/// 用常駐查詢更新上一次的數字。回 None＝這次要完整查
fn quick(email: &Option<String>) -> Option<Vec<UsageWindow>> {
    let mut session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    // 常駐程序記著開啟當時的登入：換了帳號就要重開
    if known.as_ref().is_some_and(|k| k.email != *email) {
        *known = None;
        *session = None;
    }
    let k = known.as_mut()?;
    let usable = WARM.load(Ordering::SeqCst) && !STOPPED.load(Ordering::SeqCst) && FAILS.load(Ordering::SeqCst) < MAX_FAILS;
    if !usable || k.at.elapsed() >= FULL_EVERY || std::env::var_os("AITOKEN_OFFLINE").is_some() {
        return None;
    }
    let result = ask(&mut session).and_then(|text| {
        let lines = agy_acp::parse(&text)?;
        agy_acp::refine(&k.windows, &lines, crate::model::now_epoch()).map_err(Reason::error)
    });
    match result {
        Ok(windows) => {
            FAILS.store(0, Ordering::SeqCst);
            k.windows = windows.clone();
            Some(windows)
        }
        Err(e) => {
            *session = None;
            // 花了 token 或看不懂回答：馬上停用，不再試
            let fails = if e.key == "agy_abnormal" { MAX_FAILS } else { FAILS.load(Ordering::SeqCst) + 1 };
            FAILS.store(fails, Ordering::SeqCst);
            applog::log(&format!("agy session failed ({}: {}){}", e.key, e.detail.as_deref().unwrap_or("-"), if fails >= MAX_FAILS { "; off until restart" } else { "" }));
            None
        }
    }
}

fn ask(session: &mut Option<agy_acp::Session>) -> Result<String, Reason> {
    if session.is_none() {
        let exe = find_agy().ok_or_else(|| Reason::new("agy_not_found"))?;
        *session = Some(agy_acp::Session::open(&exe, &private_home()?)?);
        applog::log("agy session opened");
    }
    session.as_mut().ok_or_else(|| Reason::new("no_data"))?.usage()
}

/// agy 工作時會一直寫的對話紀錄放在這裡（只看檔案有沒有變，不讀內容）。視窗和背景派工都會寫
pub fn activity_dir() -> Option<PathBuf> {
    Some(home_dir()?.join(".gemini").join("antigravity-cli").join("brain"))
}

/// 目前登入的帳號：只讀 ~/.gemini/google_accounts.json 的 active
pub fn active_email() -> Option<String> {
    let f = home_dir()?.join(".gemini").join("google_accounts.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(f).ok()?).ok()?;
    v.get("active").and_then(Value::as_str).filter(|s| s.contains('@')).map(str::to_string)
}

fn find_agy() -> Option<PathBuf> {
    // 測試用：AITOKEN_AGY_PATH 設了就只用它（指到不存在的檔案＝模擬找不到）
    if let Some(p) = std::env::var_os("AITOKEN_AGY_PATH") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("agy.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let local = std::env::var_os("LOCALAPPDATA")?;
    let p = PathBuf::from(local).join("agy").join("bin").join("agy.exe");
    p.is_file().then_some(p)
}

fn fetch_windows() -> Result<Vec<UsageWindow>, Reason> {
    if STOPPED.load(Ordering::SeqCst) {
        return Err(Reason::new("agy_abnormal"));
    }
    if std::env::var_os("AITOKEN_OFFLINE").is_some() {
        return Err(Reason::new("offline"));
    }
    let exe = find_agy().ok_or_else(|| Reason::new("agy_not_found"))?;
    let out = run_usage(&exe)?;
    tidy_soon();
    let v: Value = serde_json::from_str(&out).map_err(|_| Reason::new("no_data"))?;
    let r = parse_usage(&v);
    if matches!(&r, Err(e) if e.key == "agy_abnormal") {
        STOPPED.store(true, Ordering::SeqCst);
    }
    r
}

fn run_usage(exe: &PathBuf) -> Result<String, Reason> {
    let mut cmd = Command::new(exe);
    cmd.args(["-p", "/usage", "--output-format", "json"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    // agy 每次啟動若距上次檢查超過 15 分鐘，會另開「新主控台」的背景更新程序，
    // Windows 11 會把它交給 Windows Terminal 顯示 → 使用者看到黑窗閃一下（2026-11-03 實測）。
    // CREATE_NO_WINDOW、隱形桌面都擋不住（Terminal 由系統另外啟動），
    // AGY_CLI_DISABLE_AUTO_UPDATE 在 -p 模式也無效（實測）。
    // 做法：給 agy 本程式專用的家目錄，每次查詢前把那裡的「上次檢查時間」設成現在。
    // 登入在 Windows 金鑰圈，與家目錄無關；使用者自己的 ~/.gemini 完全不碰，自己用 agy 時照常更新。
    let home = private_home()?;
    // 固定在空的資料夾執行：在 git 專案裡啟動時，agy 會多跑好幾個 git
    cmd.env("USERPROFILE", &home).env("HOME", &home).current_dir(&home);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| Reason::error(e.kind().to_string()))?;
    let mut stdout = child.stdout.take().ok_or_else(|| Reason::error("stdout"))?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = (&mut stdout).take(2_000_000).read_to_string(&mut s);
        let _ = tx.send(s);
    });
    match rx.recv_timeout(TIMEOUT) {
        Ok(s) => {
            let _ = child.wait();
            Ok(s)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(Reason::new("timeout"))
        }
    }
}

/// 解析 `/usage` 的 JSON。官方分組：每組有 name、description、buckets。
pub fn parse_usage(v: &Value) -> Result<Vec<UsageWindow>, Reason> {
    let total = v.pointer("/usage/total_tokens").and_then(Value::as_u64);
    let turns = v.get("num_turns").and_then(Value::as_u64);
    if total != Some(0) || turns != Some(0) {
        return Err(Reason::new("agy_abnormal"));
    }
    let groups = v.pointer("/command/data/groups").and_then(Value::as_array).ok_or_else(|| Reason::new("no_data"))?;
    let mut out = vec![];
    for g in groups {
        let name = g.get("name").and_then(Value::as_str).unwrap_or("");
        let title = clean_group_name(name);
        let models = group_models(name, g.get("description").and_then(Value::as_str).unwrap_or(""));
        let mut wins = vec![];
        for b in g.get("buckets").and_then(Value::as_array).into_iter().flatten() {
            let Some(left) = b.get("remaining_fraction").and_then(Value::as_f64) else { continue };
            let minutes = match b.get("window").and_then(Value::as_str) {
                Some("5h") => 300,
                Some("weekly") => 10080,
                _ => continue,
            };
            let resets = b.get("reset_time").and_then(Value::as_str).and_then(parse_iso);
            let mut w = UsageWindow::new(WindowLabel::from_minutes(minutes, None), ((1.0 - left) * 100.0).clamp(0.0, 100.0), resets);
            w.disabled = b.get("disabled").and_then(Value::as_bool).unwrap_or(false);
            w.group = Some(title.clone());
            w.group_models = models.clone();
            wins.push(w);
        }
        wins.sort_by_key(|w| w.label.minutes); // 5 小時在前、每週在後
        out.extend(wins);
    }
    if out.is_empty() {
        return Err(Reason::new("no_data"));
    }
    Ok(out)
}

/// "Gemini Models" → "Gemini"；"Claude and GPT models" → "Claude and GPT"；其他原樣
pub(crate) fn clean_group_name(name: &str) -> String {
    let n = name.trim();
    for suffix in [" models", " Models"] {
        if let Some(s) = n.strip_suffix(suffix) {
            return s.to_string();
        }
    }
    n.to_string()
}

/// 官方描述還用舊名，換成 agy `/model` 選單上的名字（2026-11-14 實測扣額度確認歸屬，見 DECISIONS.md）
const MODEL_NAME_MAP: &[(&str, &str)] = &[
    ("Gemini Flash", "3.8 Flash"),
    ("Gemini Pro", "4 Hydrogen"),
    ("Claude Opus", "Opus 5.5"),
    ("Claude Sonnet", "Sonnet 5.5"),
    ("GPT-OSS", "GPT-OSS 120B"),
];

/// 官方沒附模型清單的組（Pro 方案的 Argon 單獨算）；Orchestrator 實測扣這組
const GROUP_MODELS_FALLBACK: &[(&str, &str)] = &[("Gemini 4 Argon", "Argon, Orchestrator")];

/// "Models within this group: Gemini Flash, Gemini Pro" → "3.8 Flash, 4 Hydrogen"。
/// 只要有一個名字不在對照表（官方改了說明），整組照官方原樣（去掉組名前綴）顯示，不混用新舊名。
fn group_models(group_name: &str, desc: &str) -> Option<String> {
    let Some(list) = desc.strip_prefix("Models within this group:") else {
        return GROUP_MODELS_FALLBACK.iter().find(|(g, _)| *g == group_name.trim()).map(|(_, m)| m.to_string());
    };
    let raw: Vec<&str> = list.trim().split(',').map(str::trim).filter(|m| !m.is_empty()).collect();
    if raw.is_empty() {
        return None;
    }
    let mapped: Option<Vec<&str>> = raw.iter().map(|m| MODEL_NAME_MAP.iter().find(|(o, _)| o == m).map(|(_, n)| *n)).collect();
    if let Some(items) = mapped {
        return Some(items.join(", "));
    }
    let first = group_name.split_whitespace().next().unwrap_or("");
    let prefix = format!("{first} ");
    let items: Vec<&str> = raw.iter().map(|m| m.strip_prefix(prefix.as_str()).unwrap_or(m).trim()).collect();
    Some(items.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    fn sample() -> Value {
        json!({"conversation_id":"","status":"SUCCESS","num_turns":0,
          "usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0},
          "command":{"name":"usage","data":{"groups":[
            {"name":"Gemini Models","description":"Models within this group: Gemini Flash, Gemini Pro","buckets":[
              {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.5377,"reset_time":"2026-11-04T04:44:28Z"},
              {"id":"gemini-5h","window":"5h","remaining_fraction":1,"reset_time":"2026-11-03T10:07:00Z"}]},
            {"name":"Claude and GPT models","description":"Models within this group: Claude Opus, Claude Sonnet, GPT-OSS","buckets":[
              {"id":"3p-weekly","window":"weekly","remaining_fraction":0,"reset_time":"2026-11-04T17:24:42Z"},
              {"id":"3p-5h","window":"5h","disabled":true,"remaining_fraction":1}]},
            {"name":"Gemini 4 Argon","description":"For paid Pro plans, Argon quota is separate...","buckets":[
              {"id":"gemini-argon-wtu-weekly","window":"weekly","remaining_fraction":0,"reset_time":"2026-11-04T08:09:38Z"}]}]}}})
    }

    #[test]
    fn parses_groups_and_windows() {
        let w = parse_usage(&sample()).unwrap();
        assert_eq!(w.len(), 5);
        // 第一組：5h 在前，每週在後
        assert_eq!(w[0].label.kind, "five_hour");
        assert_eq!(w[0].group.as_deref(), Some("Gemini"));
        assert_eq!(w[0].group_models.as_deref(), Some("3.8 Flash, 4 Hydrogen"));
        assert_eq!(w[0].used_percent, 0.0);
        assert_eq!(w[1].label.kind, "weekly");
        assert!((w[1].used_percent - 46.23).abs() < 0.01);
        // 第二組：disabled 的 5h
        assert_eq!(w[2].group.as_deref(), Some("Claude and GPT"));
        assert_eq!(w[2].group_models.as_deref(), Some("Opus 5.5, Sonnet 5.5, GPT-OSS 120B"));
        assert!(w[2].disabled && w[2].resets_at.is_none());
        assert_eq!(w[3].used_percent, 100.0);
        // 第三組：描述不是模型清單，用固定清單
        assert_eq!(w[4].group.as_deref(), Some("Gemini 4 Argon"));
        assert_eq!(w[4].group_models.as_deref(), Some("Argon, Orchestrator"));
    }

    #[test]
    fn unknown_model_name_falls_back_to_official() {
        // 官方改了說明（出現對照表沒有的名字）→ 整組照官方原樣，不混用新舊名
        assert_eq!(
            group_models("Gemini Models", "Models within this group: Gemini Flash, Gemini Carbon").as_deref(),
            Some("Flash, Carbon")
        );
        // 不認得的組、描述又不是清單 → 不顯示小字
        assert!(group_models("Some New Group", "Something else").is_none());
        assert!(group_models("Gemini Models", "Models within this group: ").is_none());
    }

    #[test]
    fn nonzero_tokens_or_turns_is_abnormal() {
        let mut v = sample();
        v["usage"]["total_tokens"] = json!(5);
        assert_eq!(parse_usage(&v).unwrap_err().key, "agy_abnormal");
        let mut v = sample();
        v["num_turns"] = json!(1);
        assert_eq!(parse_usage(&v).unwrap_err().key, "agy_abnormal");
        let mut v = sample();
        v.as_object_mut().unwrap().remove("num_turns");
        assert_eq!(parse_usage(&v).unwrap_err().key, "agy_abnormal");
    }

    #[test]
    fn empty_groups_is_no_data() {
        let v = json!({"num_turns":0,"usage":{"total_tokens":0},"command":{"data":{"groups":[]}}});
        assert_eq!(parse_usage(&v).unwrap_err().key, "no_data");
    }

    fn sample_two_groups() -> Value {
        json!({"conversation_id":"","status":"SUCCESS","num_turns":0,
          "usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0},
          "command":{"name":"usage","data":{"groups":[
            {"name":"Gemini","description":"Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Argon, Gemini 4 Hydrogen, Orchestrator (Neon), Orchestrator (Carbon), Orchestrator (Argon), Gemini 3.8 Flash","buckets":[
              {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.9,"reset_time":"2026-11-30T04:44:28Z"},
              {"id":"gemini-5h","window":"5h","remaining_fraction":1,"reset_time":"2026-11-24T10:07:00Z"}]},
            {"name":"Claude and GPT","description":"Models within this group: Claude Opus, Claude Sonnet, GPT-OSS","buckets":[
              {"id":"3p-weekly","window":"weekly","remaining_fraction":0.5,"reset_time":"2026-11-30T17:24:42Z"},
              {"id":"3p-5h","window":"5h","remaining_fraction":0.8,"reset_time":"2026-11-24T10:07:00Z"}]}]}}})
    }

    #[test]
    fn parses_two_groups_without_argon() {
        let w = parse_usage(&sample_two_groups()).unwrap();
        assert_eq!(w.len(), 4);
        assert!(!w.iter().any(|x| x.group.as_deref() == Some("Gemini 4 Argon")));
        let gemini_models = "4 Neon, 4 Carbon, 4 Argon, 4 Hydrogen, Orchestrator (Neon), Orchestrator (Carbon), Orchestrator (Argon), 3.8 Flash";
        assert_eq!(w[0].label.kind, "five_hour");
        assert_eq!(w[0].group.as_deref(), Some("Gemini"));
        assert_eq!(w[0].group_models.as_deref(), Some(gemini_models));
        assert_eq!(w[1].label.kind, "weekly");
        assert_eq!(w[1].group.as_deref(), Some("Gemini"));
        assert_eq!(w[1].group_models.as_deref(), Some(gemini_models));
        assert_eq!(w[2].label.kind, "five_hour");
        assert_eq!(w[2].group.as_deref(), Some("Claude and GPT"));
        assert_eq!(w[2].group_models.as_deref(), Some("Opus 5.5, Sonnet 5.5, GPT-OSS 120B"));
        assert!(!w[2].disabled);
        assert_eq!(w[3].label.kind, "weekly");
        assert_eq!(w[3].group.as_deref(), Some("Claude and GPT"));
        assert_eq!(w[3].group_models.as_deref(), Some("Opus 5.5, Sonnet 5.5, GPT-OSS 120B"));
        assert!(!w[3].disabled);
    }
}
