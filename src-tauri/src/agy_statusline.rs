//! agy 視窗狀態列開關（TASK-048 B 段）。打開後，agy 每次回應都把額度交給狀態列小程式存檔，視窗裡約 1 秒就跟上。
//!
//! 只動 agy 設定檔裡 statusLine 那一段：其他文字與排版一個字都不改，關掉後和打開前完全相同。
//! 使用者原本有自己的狀態列時，原文存起來、照樣執行，關掉時放回去。
use crate::model::UsageWindow;
use crate::state::AppState;
use crate::{applog, atomic, claude, config, model, statusline, statusline_exe};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Manager};

pub const FOLDER: &str = "agy-status";
const KEY: &str = "statusLine";
static LOCK: Mutex<()> = Mutex::new(());

// ---------- 改設定檔的文字（純函式） ----------

/// 設定檔最外層的一個項目
struct Member {
    name: String,
    start: usize,
    value: Range<usize>,
}

/// 回傳「{ 之後的位置」與每個項目的位置；不是正常的 JSON 物件就回 None
fn members(text: &str) -> Option<(usize, Vec<Member>)> {
    let skip = |i: usize| text.len() - text[i..].trim_start_matches([' ', '\t', '\r', '\n']).len();
    let one = |i: usize| {
        let mut values = serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>();
        let v = values.next()?.ok()?;
        Some((v, i + values.byte_offset()))
    };
    let open = skip(if text.starts_with('\u{feff}') { 3 } else { 0 });
    text[open..].starts_with('{').then_some(())?;
    let (mut i, mut list) = (open + 1, vec![]);
    loop {
        i = skip(i);
        if text[i..].starts_with('}') {
            return Some((open + 1, list));
        }
        let start = i;
        let (name, end) = one(i)?;
        i = skip(end);
        text[i..].starts_with(':').then_some(())?;
        i = skip(i + 1);
        let (_, end) = one(i)?;
        list.push(Member { name: name.as_str()?.to_string(), start, value: i..end });
        i = skip(end);
        if text[i..].starts_with(',') {
            i += 1;
        }
    }
}

fn parse(text: &str) -> Result<Value, &'static str> {
    serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok().filter(Value::is_object).ok_or("settings_invalid")
}

/// 找到 statusLine 那一項。同名的有兩個就不碰
fn locate(text: &str) -> Result<(usize, Vec<Member>, Option<usize>), &'static str> {
    parse(text)?;
    let (head, list) = members(text).ok_or("settings_invalid")?;
    if list.iter().filter(|m| m.name == KEY).count() > 1 {
        return Err("settings_invalid");
    }
    let at = list.iter().position(|m| m.name == KEY);
    Ok((head, list, at))
}

/// 改完一定要符合：statusLine 是 want，其他內容完全相同
fn checked(old: &str, new: String, want: Option<&Value>) -> Result<String, &'static str> {
    let (mut a, mut b) = (parse(old)?, parse(&new)?);
    let got = b.as_object_mut().and_then(|o| o.remove(KEY));
    a.as_object_mut().map(|o| o.remove(KEY));
    if got.as_ref() == want && a == b { Ok(new) } else { Err("settings_invalid") }
}

/// 打開。回傳新的內容，和使用者原本的 statusLine 原文
fn turn_on(text: &str, command: &str) -> Result<(String, Option<String>), &'static str> {
    let (head, list, at) = locate(text)?;
    let fresh = json!({ "type": "command", "command": command, "stack_with_default": true });
    let Some(m) = at.map(|i| &list[i]) else {
        // 插在最前面，沿用原本第一項前面的換行與縮排
        let piece = match list.first() {
            Some(first) => format!("{}\"{KEY}\": {fresh},", &text[head..first.start]),
            None => format!("\"{KEY}\": {fresh}"),
        };
        return Ok((checked(text, format!("{}{piece}{}", &text[..head], &text[head..]), Some(&fresh))?, None));
    };
    let raw = &text[m.value.clone()];
    // 使用者自己的其他選項（要不要保留 agy 預設那行等）照舊，只換指令
    let mut ours = parse(raw).unwrap_or(fresh);
    ours["type"] = "command".into();
    ours["command"] = command.into();
    Ok((checked(text, format!("{}{ours}{}", &text[..m.value.start], &text[m.value.end..]), Some(&ours))?, Some(raw.to_string())))
}

/// 關掉。Ok(None)＝現在的 statusLine 不是我們的，不用動
fn turn_off(text: &str, command: &str, original: Option<&str>) -> Result<Option<String>, &'static str> {
    let (_, list, at) = locate(text)?;
    let Some(i) = at else { return Ok(None) };
    let m = &list[i];
    let now = parse(&text[m.value.clone()]).ok().and_then(|v| v["command"].as_str().map(str::to_string)).unwrap_or_default();
    if now != command {
        // 別的程式在外面又包了一層：拿掉會弄壞別人的，不動
        return if now.contains(command) { Err("changed") } else { Ok(None) };
    }
    let (cut, put) = match original {
        Some(raw) => (m.value.clone(), raw),
        None => match (list.get(i + 1), i.checked_sub(1).map(|p| &list[p])) {
            (Some(next), _) => (m.start..next.start, ""),
            (None, Some(before)) => (before.value.end..m.value.end, ""),
            (None, None) => (m.start..m.value.end, ""),
        },
    };
    let want = original.map(serde_json::from_str::<Value>).transpose().map_err(|_| "settings_invalid")?;
    checked(text, format!("{}{put}{}", &text[..cut.start], &text[cut.end..]), want.as_ref()).map(Some)
}

// ---------- 開關 ----------

/// 打開時記下的事（agy-statusline.json）；小程式只看 prev
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    since: i64,
    /// 使用者原本的指令，小程式會照樣執行
    prev: Option<String>,
    /// 使用者原本的 statusLine 原文，關掉時放回去
    original: Option<String>,
}

fn saved(app_dir: &Path) -> Saved {
    std::fs::read(saved_path(app_dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn saved_path(app_dir: &Path) -> PathBuf {
    app_dir.join("agy-statusline.json")
}

fn settings_path() -> Option<PathBuf> {
    Some(config::home_dir()?.join(".gemini").join("antigravity-cli").join("settings.json"))
}

fn command(app_dir: &Path) -> Option<String> {
    statusline_exe::shell_path(app_dir).map(|p| format!("{p} -Agy"))
}

fn is_on(app_dir: &Path, settings: &Path) -> bool {
    let current = || parse(&std::fs::read_to_string(settings).ok()?).ok()?.pointer("/statusLine/command")?.as_str().map(str::to_string);
    command(app_dir).zip(current()).is_some_and(|(ours, now)| now.contains(&ours))
}

/// ready＝把小程式放好並試跑，成功才能打開
fn set(app_dir: &Path, settings: &Path, on: bool, ready: impl FnOnce() -> bool) -> Result<(), &'static str> {
    let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if on == is_on(app_dir, settings) {
        return Ok(());
    }
    let command = command(app_dir).ok_or("io")?;
    let folder = settings.parent().filter(|d| d.is_dir()).ok_or("io")?;
    let old = match std::fs::read(settings) {
        Ok(b) => Some(String::from_utf8(b).map_err(|_| "settings_invalid")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("io"),
    };
    let text = old.as_deref().unwrap_or("{}");
    let new = if on {
        let (new, original) = turn_on(text, &command)?;
        if !ready() {
            return Err("io");
        }
        let prev = original.as_deref().and_then(|raw| parse(raw).ok()?["command"].as_str().map(str::to_string));
        let bytes = serde_json::to_vec_pretty(&Saved { since: model::now_epoch(), prev, original }).map_err(|_| "io")?;
        atomic::write(&saved_path(app_dir), &bytes).map_err(|_| "io")?;
        new
    } else {
        match turn_off(text, &command, saved(app_dir).original.as_deref())? {
            Some(new) => new,
            None => return Ok(()),
        }
    };
    if let Some(old) = &old {
        statusline::backup(folder, old.as_bytes()).map_err(|_| "io")?;
    }
    atomic::write(settings, new.as_bytes()).map_err(|_| "io")
}

/// App 啟動時：開著的話，把小程式換成這一版
pub fn upgrade(app_dir: &Path) {
    if settings_path().is_some_and(|s| is_on(app_dir, &s)) && !statusline_exe::ready(app_dir) {
        applog::log("agy statusline program not ready");
    }
}

#[derive(Serialize)]
pub(crate) struct Dto {
    on: bool,
    /// 打開之後最近一次收到資料的時間
    last_at: Option<i64>,
    /// 使用者原本就有自己的狀態列
    has_prev: bool,
}

fn dto(app_dir: &Path, settings: &Path) -> Dto {
    let on = is_on(app_dir, settings);
    let s = saved(app_dir);
    Dto { on, last_at: read(app_dir).map(|r| r.at).filter(|t| on && *t >= s.since), has_prev: on && s.prev.is_some() }
}

#[tauri::command]
pub(crate) fn get_agy_statusline(app: AppHandle) -> Result<Dto, String> {
    let state = app.state::<AppState>();
    Ok(dto(state.config_path.parent().ok_or("io")?, &settings_path().ok_or("io")?))
}

/// 要試跑小程式，不能佔用畫面的執行緒
#[tauri::command(async)]
pub(crate) fn set_agy_statusline(app: AppHandle, on: bool) -> Result<Dto, String> {
    let state = app.state::<AppState>();
    let app_dir = state.config_path.parent().ok_or("io")?;
    let settings = settings_path().ok_or("io")?;
    let done = set(app_dir, &settings, on, || statusline_exe::ready(app_dir));
    applog::log(&format!("agy statusline on={on} result={}", done.err().unwrap_or("ok")));
    done?;
    Ok(dto(app_dir, &settings))
}

// ---------- 小程式存下的額度 ----------

pub struct Reading {
    pub email: String,
    pub at: i64,
    quota: Value,
}

pub fn read(app_dir: &Path) -> Option<Reading> {
    let v: Value = serde_json::from_slice(&std::fs::read(app_dir.join(FOLDER).join("default.json")).ok()?).ok()?;
    (v["v"] == 1).then(|| Some(Reading { email: v["email"].as_str()?.to_string(), at: v["captured_at"].as_i64()?, quota: v["quota"].clone() }))?
}

/// 狀態列裡的額度代號 → 官方查詢的組名
const GROUPS: &[(&str, &str)] = &[("gemini", "Gemini"), ("3p", "Claude and GPT")];

impl Reading {
    /// 換成 known（手上的窗口）的樣子：順序、組名、模型名稱都沿用。沒帶到的、已經過期的不列
    pub fn windows(&self, known: &[UsageWindow], now: i64) -> Vec<UsageWindow> {
        let update = |w: &UsageWindow| {
            let id = GROUPS.iter().find(|(_, g)| Some(*g) == w.group.as_deref())?.0;
            let q = &self.quota[format!("{id}-{}", if w.label.kind == "weekly" { "weekly" } else { "5h" })];
            let left = q["remaining_fraction"].as_f64()?;
            let resets_at = q["reset_time"].as_str().and_then(claude::parse_iso);
            if resets_at.is_some_and(|r| r <= now) {
                return None;
            }
            let used_percent = ((1.0 - left) * 100.0).clamp(0.0, 100.0);
            Some(UsageWindow { used_percent, resets_at, disabled: q["disabled"] == true, reset_done: false, ..w.clone() })
        };
        known.iter().filter_map(update).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WindowLabel;

    const CMD: &str = "C:/App/aitoken-statusline.exe -Agy";
    /// 排版故意不標準：\u003e 寫法、鍵沒排序、一行多項
    const REAL: &str = "{\n  \"model\": \"x\",\n  \"title\": {\"type\": \"command\", \"command\": \"a 2\\u003enul\"},\n  \"list\": [1,  2], \"n\": 5\n}\n";

    #[test]
    fn on_then_off_restores_every_byte() {
        let bom = format!("\u{feff}{REAL}");
        let crlf = REAL.replace('\n', "\r\n");
        for text in [REAL, &bom, &crlf, "{}", "{ }\n", "{\"n\":5}", "{\"a\":\"}\",\"b\":true}"] {
            let (on, original) = turn_on(text, CMD).unwrap();
            assert!(original.is_none() && on != text);
            assert_eq!(parse(&on).unwrap()["statusLine"], json!({"type":"command","command":CMD,"stack_with_default":true}));
            assert_eq!(turn_off(&on, CMD, None).unwrap().as_deref(), Some(text));
        }
        assert!(turn_on(REAL, CMD).unwrap().0.starts_with("{\n  \"statusLine\": {"));
    }

    #[test]
    fn own_statusline_is_wrapped_and_put_back() {
        let own = "{ \"type\":\"command\",  \"command\":\"mine \\\"q\\\" 2\\u003enul\", \"stack_with_default\": false }";
        let text = format!("{{\n  \"a\": 1,\n  \"statusLine\": {own}\n}}");
        let (on, original) = turn_on(&text, CMD).unwrap();
        assert_eq!(original.as_deref(), Some(own));
        assert_eq!(parse(&on).unwrap()["statusLine"], json!({"type":"command","command":CMD,"stack_with_default":false}));
        assert_eq!(turn_off(&on, CMD, original.as_deref()).unwrap(), Some(text));
        let empty = "{\"statusLine\":null}";
        let (on, original) = turn_on(empty, CMD).unwrap();
        assert_eq!(turn_off(&on, CMD, original.as_deref()).unwrap().as_deref(), Some(empty));
    }

    #[test]
    fn agy_rewriting_the_file_does_not_break_turning_off() {
        // agy 存檔後可能換了順序：在最後、在中間
        let last = format!("{{\"a\":1,\n \"statusLine\":{{\"command\":\"{CMD}\"}}\n}}");
        assert_eq!(turn_off(&last, CMD, None).unwrap().as_deref(), Some("{\"a\":1\n}"));
        let middle = format!("{{\"a\":1, \"statusLine\":{{\"command\":\"{CMD}\"}}, \"b\":2}}");
        assert_eq!(turn_off(&middle, CMD, None).unwrap().as_deref(), Some("{\"a\":1, \"b\":2}"));
    }

    #[test]
    fn unreadable_or_foreign_settings_are_left_alone() {
        for bad in ["", "[]", "{", "{\"a\":1,}", "{\"a\":1} x", "// 註解\n{}", "{\"statusLine\":1,\"statusLine\":2}"] {
            assert_eq!(turn_on(bad, CMD).unwrap_err(), "settings_invalid", "{bad}");
        }
        assert_eq!(turn_off("{\"statusLine\":{\"command\":\"other\"}}", CMD, None), Ok(None));
        assert_eq!(turn_off("{}", CMD, None), Ok(None));
        let wrapped = format!("{{\"statusLine\":{{\"command\":\"wrap '{CMD}'\"}}}}");
        assert_eq!(turn_off(&wrapped, CMD, None), Err("changed"));
    }

    #[test]
    fn switch_writes_backup_and_state() {
        let d = std::env::temp_dir().join(format!("aitoken-agysl-{}-{}", std::process::id(), chrono::Utc::now().timestamp_millis()));
        let (app, agy) = (d.join("app"), d.join("agy"));
        std::fs::create_dir_all(&app).unwrap();
        let settings = agy.join("settings.json");
        assert_eq!(set(&app, &settings, true, || true), Err("io")); // 沒裝過 agy
        std::fs::create_dir_all(&agy).unwrap();
        std::fs::write(&settings, REAL).unwrap();
        // 小程式被擋住：設定檔不能動
        assert_eq!(set(&app, &settings, true, || false), Err("io"));
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), REAL);
        set(&app, &settings, true, || true).unwrap();
        let on = dto(&app, &settings);
        assert!(on.on && on.last_at.is_none() && !on.has_prev);
        // 打開之前的舊資料不算「收到」
        let status = |at: i64| {
            std::fs::create_dir_all(app.join(FOLDER)).unwrap();
            std::fs::write(app.join(FOLDER).join("default.json"), json!({"v":1,"captured_at":at,"email":"a@example.invalid","quota":{}}).to_string()).unwrap();
        };
        status(5);
        assert_eq!(dto(&app, &settings).last_at, None);
        let now = model::now_epoch() + 1;
        status(now);
        assert_eq!(dto(&app, &settings).last_at, Some(now));
        set(&app, &settings, true, || panic!("已經開著")).unwrap();
        set(&app, &settings, false, || panic!("關掉不用試跑")).unwrap();
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), REAL);
        assert!(!dto(&app, &settings).on);
        let backups = std::fs::read_dir(&agy).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("aitoken-bak")).count();
        assert_eq!(backups, 2);
    }

    #[cfg(windows)]
    #[test]
    fn program_saves_quota_and_runs_the_original() {
        let app = std::env::temp_dir().join(format!("aitoken-agyprog-{}-{}", std::process::id(), chrono::Utc::now().timestamp_millis()));
        std::fs::create_dir_all(&app).unwrap();
        let run = |raw: &str| {
            let mut out = vec![];
            crate::statusline_cli::run_agy(&app, raw.as_bytes(), 1_800_000_000, &mut out);
            String::from_utf8(out).unwrap().trim().to_string()
        };
        // 剛開視窗、還沒有額度，或看不懂的內容：不寫檔
        for raw in [r#"{"email":"a@example.invalid","quota":{}}"#, r#"{"quota":{"gemini-5h":{}}}"#, "not json"] {
            assert_eq!(run(raw), "");
        }
        assert!(read(&app).is_none());
        assert_eq!(run(r#"{"email":"a@example.invalid","cwd":"C:/private","quota":{"gemini-5h":{"remaining_fraction":0.5}}}"#), "");
        let r = read(&app).unwrap();
        assert_eq!((r.email.as_str(), r.at, r.quota["gemini-5h"]["remaining_fraction"].as_f64()), ("a@example.invalid", 1_800_000_000, Some(0.5)));
        // 只存需要的三項，不存工作資料夾等其他內容
        assert!(!std::fs::read_to_string(app.join(FOLDER).join("default.json")).unwrap().contains("private"));
        std::fs::write(saved_path(&app), json!({"since":1,"prev":"echo mine"}).to_string()).unwrap();
        assert_eq!(run("{}"), "mine");
    }

    /// 實機檢查：拿真的 agy 設定檔的副本打開再關掉，內容要一個字不差（不碰原檔）
    #[test]
    #[ignore]
    fn real_settings_round_trip() {
        let real = std::fs::read(settings_path().unwrap()).unwrap();
        let d = std::env::temp_dir().join(format!("aitoken-agyreal-{}", chrono::Utc::now().timestamp_millis()));
        std::fs::create_dir_all(&d).unwrap();
        let copy = d.join("settings.json");
        std::fs::write(&copy, &real).unwrap();
        set(&d, &copy, true, || true).unwrap();
        let on = std::fs::read(&copy).unwrap();
        println!("bytes {} -> {} on={}", real.len(), on.len(), is_on(&d, &copy));
        assert!(is_on(&d, &copy) && on != real);
        set(&d, &copy, false, || true).unwrap();
        assert!(std::fs::read(&copy).unwrap() == real);
    }

    #[test]
    fn reading_follows_the_known_windows() {
        let w = |group: &str, minutes, used| UsageWindow { group: Some(group.into()), group_models: Some("m".into()), ..UsageWindow::new(WindowLabel::from_minutes(minutes, None), used, None) };
        let known = [w("Gemini", 300, 1.0), w("Gemini", 10080, 2.0), w("Claude and GPT", 300, 3.0), w("Claude and GPT", 10080, 4.0), w("New", 300, 5.0)];
        let quota = json!({"3p-5h":{"remaining_fraction":1},"3p-weekly":{"remaining_fraction":0.5,"reset_time":"2027-01-01T00:40:42Z"},
            "gemini-5h":{"remaining_fraction":0.8726509,"reset_time":"2026-12-25T10:34:52Z"},"gemini-weekly":{"remaining_fraction":0.94297856,"reset_time":"2026-12-26T22:36:35Z"},"other":{"remaining_fraction":0}});
        let r = Reading { email: "a".into(), at: 1, quota };
        let now = claude::parse_iso("2026-12-25T08:00:00Z").unwrap();
        let got = r.windows(&known, now);
        assert_eq!(got.iter().map(|w| (w.group.as_deref().unwrap(), w.label.minutes, (w.used_percent * 100.0).round())).collect::<Vec<_>>(),
            [("Gemini", 300, 1273.0), ("Gemini", 10080, 570.0), ("Claude and GPT", 300, 0.0), ("Claude and GPT", 10080, 5000.0)]);
        assert!(got.iter().all(|w| w.group_models.as_deref() == Some("m")) && got[2].resets_at.is_none());
        // 5 小時窗口過期了：那一項不列
        assert_eq!(r.windows(&known, now + 3 * 3600).len(), 3);
    }
}
