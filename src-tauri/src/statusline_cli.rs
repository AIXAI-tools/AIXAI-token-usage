//! 狀態列小程式的內容，行為和 statusline.ps1 相同（約定 contracts/claude-statusline.md）。
//! Claude Code 每次回應都會執行一次，所以只用標準函式庫和 serde_json，不引用主程式的其他模組。
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, UNIX_EPOCH};

/// 其他平台的額度超過這個秒數沒更新，就改用標成舊資料的那份文字
const STALE: i64 = 900;

pub struct Env {
    pub home: Option<PathBuf>,
    /// 終端機寬度；0＝不知道
    pub columns: i64,
    pub now: i64,
}

/// app＝AItoken 資料夾（小程式自己所在的位置）、raw＝Claude Code 給的 JSON 原文
pub fn run(app: &Path, key: &str, dir: &Path, raw: &[u8], env: &Env, out: &mut dyn Write) {
    // key 會變成檔名
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return;
    }
    let data = parse(raw);
    let limits = &data["rate_limits"];
    if !limits["five_hour"].is_null() || !limits["seven_day"].is_null() {
        let _ = save_status(app, key, dir, limits, env);
    }
    let config = read(&app.join("statusline.json"));
    match config["prev"][key].as_str().filter(|p| !p.is_empty()) {
        Some(prev) => {
            let _ = run_prev(prev, raw, out);
        }
        None if config["show"] == true => {
            for line in lines(&read(&app.join("terminal-line.json")), limits, env) {
                let _ = write!(out, "{line}\r\n");
            }
        }
        None => {}
    }
}

/// agy 視窗的狀態列（使用者在設定頁打開才會執行）：只存下額度，不多印東西；使用者原本的狀態列照樣執行
pub fn run_agy(app: &Path, raw: &[u8], now: i64, out: &mut dyn Write) {
    let data = parse(raw);
    if data["email"].is_string() && data["quota"].as_object().is_some_and(|q| !q.is_empty()) {
        let status = json!({ "v": 1, "captured_at": now, "email": data["email"], "quota": data["quota"] });
        let _ = write_status(&app.join("agy-status"), "default", &status);
    }
    if let Some(prev) = read(&app.join("agy-statusline.json"))["prev"].as_str().filter(|p| !p.is_empty()) {
        let _ = run_prev(prev, raw, out);
    }
}

/// 讀不懂就當成空的
fn parse(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).unwrap_or(Value::Null)
}

fn read(path: &Path) -> Value {
    fs::read(path).map_or(Value::Null, |b| parse(&b))
}

// ---------- 狀態檔 ----------

fn save_status(app: &Path, key: &str, dir: &Path, limits: &Value, env: &Env) -> std::io::Result<()> {
    let folder = app.join("claude-status");
    let path = folder.join(format!("{key}.json"));
    let (email, src) = email(&account_file(dir, env), &read(&path));
    let mut status = json!({ "v": 1, "captured_at": env.now, "email": email, "src": src });
    for name in ["five_hour", "seven_day"] {
        if !limits[name].is_null() {
            status[name] = limits[name].clone();
        }
    }
    write_status(&folder, key, &status)
}

fn write_status(folder: &Path, key: &str, status: &Value) -> std::io::Result<()> {
    fs::create_dir_all(folder)?;
    let path = folder.join(format!("{key}.json"));
    // 先寫暫存檔再改名，讀的人不會看到一半。檔名帶程序編號：同帳號的兩個分頁可能同時寫
    let tmp = folder.join(format!("{key}.json.{}.tmp", std::process::id()));
    fs::write(&tmp, status.to_string())?;
    let mut done = fs::rename(&tmp, &path);
    for _ in 0..5 {
        if done.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        done = fs::rename(&tmp, &path);
    }
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

/// 預設帳號的登入資訊在家目錄，其他帳號在自己的設定資料夾
fn account_file(dir: &Path, env: &Env) -> PathBuf {
    let same = |a: &Path, b: &Path| {
        let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
        norm(a) == norm(b)
    };
    match &env.home {
        Some(home) if same(dir, &home.join(".claude")) => home.join(".claude.json"),
        _ => dir.join(".claude.json"),
    }
}

/// 目前登入的 email，和檔案的（大小-修改時間）。檔案約 0.4 MB，跟上次寫狀態檔時一樣就沿用、不重讀。
/// 上次讀的時候檔案才剛寫好就不沿用：同一瞬間再寫一次、email 又一樣長時，大小與修改時間都看不出差別
fn email(file: &Path, last: &Value) -> (Option<String>, Option<String>) {
    #[derive(Deserialize)]
    struct Account {
        #[serde(rename = "emailAddress")]
        email: Option<String>,
    }
    #[derive(Deserialize)]
    struct Config {
        #[serde(rename = "oauthAccount")]
        account: Option<Account>,
    }
    const SETTLED: i64 = 2;
    let stamp = fs::metadata(file).ok().and_then(|m| {
        let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some((format!("{}-{}", m.len(), t.as_nanos()), t.as_secs() as i64))
    });
    if let (Some((s, modified)), Some(e)) = (&stamp, last["email"].as_str()) {
        let settled = last["captured_at"].as_i64().is_some_and(|read_at| read_at >= modified + SETTLED);
        if settled && last["src"] == s.as_str() {
            return (Some(e.to_string()), Some(s.clone()));
        }
    }
    let src = stamp.map(|(s, _)| s);
    let config: Option<Config> = fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok());
    (config.and_then(|c| c.account).and_then(|a| a.email), src)
}

// ---------- 使用者原本的狀態列 ----------

fn run_prev(prev: &str, raw: &[u8], out: &mut dyn Write) -> std::io::Result<()> {
    let mut cmd = Command::new("cmd.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.raw_arg(format!("/d /s /c \"{prev}\"")).creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    cmd.arg(prev);
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    std::thread::scope(|s| {
        // 邊寫邊讀，免得兩邊都在等對方
        s.spawn(move || stdin.map(|mut i| i.write_all(raw)));
        if let Some(mut o) = stdout {
            let _ = std::io::copy(&mut o, out);
        }
    });
    child.wait().map(|_| ())
}

// ---------- 顯示 ----------

/// 一段文字。sep＝接在前一段後面時的分隔；lead＝換到新的一行時補在前面的字
struct Piece {
    sep: String,
    text: String,
    lead: String,
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

fn lines(term: &Value, limits: &Value, env: &Env) -> Vec<String> {
    if term.is_null() {
        let parts: Vec<String> = [("5h", "five_hour"), ("本週", "seven_day")]
            .iter()
            .filter(|(_, name)| limits[name]["used_percentage"].is_number())
            .map(|(label, name)| format!("{label} {}%", limits[name]["used_percentage"]))
            .collect();
        return if parts.is_empty() { vec![] } else { vec![format!("Claude {}", parts.join("｜"))] };
    }
    let mut pieces = vec![];
    if term["claude"] != false {
        let parts: Vec<String> = [("l5", "five_hour"), ("lw", "seven_day")]
            .iter()
            .filter_map(|(label, name)| {
                let used = limits[name]["used_percentage"].as_f64()?;
                let left = 100.0 - used;
                let color = if left < 10.0 { 31 } else if left < 30.0 { 33 } else { 32 };
                let shown = if term["used"] == true { used } else { left };
                Some(format!("{} \x1b[{color}m{}%\x1b[0m", text(&term[label]), shown.round() as i64))
            })
            .collect();
        if !parts.is_empty() {
            let body = parts.join(&text(&term["dot"]));
            pieces.push(Piece { sep: String::new(), text: format!("{} {body}", text(&term["claude_label"])), lead: String::new() });
        }
    }
    let fresh = env.now - term["updated_at"].as_i64().unwrap_or(0) <= STALE;
    if term["pieces"].is_null() {
        let extra = text(&term[if fresh { "extra" } else { "extra_stale" }]);
        if !extra.is_empty() {
            pieces.push(Piece { sep: text(&term["join"]), text: extra, lead: String::new() });
        }
    } else {
        let more = term[if fresh { "pieces" } else { "pieces_stale" }].as_array();
        pieces.extend(more.into_iter().flatten().map(|p| Piece { sep: text(&p["s"]), text: text(&p["t"]), lead: text(&p["c"]) }));
    }
    wrap(&pieces, env.columns)
}

/// 太窄時只在段與段之間換行
fn wrap(pieces: &[Piece], columns: i64) -> Vec<String> {
    let max = if columns > 4 { (columns - 4) as usize } else { usize::MAX };
    let mut rows: Vec<String> = vec![];
    for p in pieces {
        match rows.last_mut() {
            Some(row) if width(row) + width(&p.sep) + width(&p.text) <= max => row.push_str(&format!("{}{}", p.sep, p.text)),
            Some(_) => rows.push(format!("{}{}", p.lead, p.text)),
            None => rows.push(p.text.clone()),
        }
    }
    rows.retain(|r| !r.is_empty());
    rows
}

/// 佔幾格：中文算 2 格，顏色控制碼不算
fn width(s: &str) -> usize {
    let (mut n, mut in_code) = (0, false);
    for c in s.chars() {
        match c {
            '\x1b' => in_code = true,
            'm' if in_code => in_code = false,
            _ if in_code => {}
            c => n += if c as u32 >= 0x2E80 { 2 } else { 1 },
        }
    }
    n
}
