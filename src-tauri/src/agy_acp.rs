//! agy 常駐查詢（TASK-048）。`agy acp` 是官方給編輯器用的介面，開著時問一次 /usage 約 0.5 秒、不花 token；
//! 每次重開官方程式要 3 秒。開著佔約 95 MB，所以只在有人用 agy 時開（見 agy_pulse.rs）。
//! 它只回給人看的文字、百分比是整數，所以只用來更新「上一次完整查詢」的數字，組別和模型名稱都沿用。
use crate::merge::same_reset;
use crate::model::{Reason, UsageWindow};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const OPEN_LIMIT: Duration = Duration::from_secs(20);
const ASK_LIMIT: Duration = Duration::from_secs(10);

/// 丟掉就關閉。本程式結束時輸入會斷，agy 也會自己結束，不會留在背景
pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<Value>,
    last_id: u64,
    id: String,
}

impl Session {
    pub fn open(exe: &Path, home: &Path) -> Result<Self, Reason> {
        let mut cmd = Command::new(exe);
        cmd.arg("acp").env("USERPROFILE", home).env("HOME", home).current_dir(home).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn().map_err(|e| Reason::error(e.kind().to_string()))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or_else(|| Reason::error("stdout"))?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let mut s = Self { child, stdin, rx, last_id: 0, id: String::new() };
        s.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), OPEN_LIMIT)?;
        let (new, _) = s.call("session/new", json!({ "cwd": home, "mcpServers": [] }), OPEN_LIMIT)?;
        s.id = new["sessionId"].as_str().ok_or_else(|| Reason::new("no_data"))?.to_string();
        Ok(s)
    }

    /// 只會送出 /usage，不提供送其他內容的方法
    pub fn usage(&mut self) -> Result<String, Reason> {
        let ask = json!({ "sessionId": self.id, "prompt": [{ "type": "text", "text": "/usage" }] });
        self.call("session/prompt", ask, ASK_LIMIT).map(|(_, text)| text)
    }

    /// 回傳結果，以及等待期間它說的話
    fn call(&mut self, method: &str, params: Value, limit: Duration) -> Result<(Value, String), Reason> {
        self.last_id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": self.last_id, "method": method, "params": params });
        let stdin = self.stdin.as_mut().ok_or_else(|| Reason::error("stdin"))?;
        writeln!(stdin, "{msg}").and_then(|_| stdin.flush()).map_err(|e| Reason::error(e.kind().to_string()))?;
        let until = Instant::now() + limit;
        let mut text = String::new();
        loop {
            let mut v = self.rx.recv_timeout(until.saturating_duration_since(Instant::now())).map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => Reason::new("timeout"),
                mpsc::RecvTimeoutError::Disconnected => Reason::error("agy acp exited"),
            })?;
            if v["method"] == "session/update" {
                let update = &v["params"]["update"];
                if update["sessionUpdate"] == "agent_message_chunk" {
                    text.push_str(update["content"]["text"].as_str().unwrap_or(""));
                }
            } else if v["method"].is_null() && v["id"] == self.last_id {
                if !v["error"].is_null() {
                    return Err(Reason::error(v["error"]["message"].as_str().unwrap_or("unknown").to_string()));
                }
                return Ok((v["result"].take(), text));
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stdin = None; // 輸入斷了它會自己結束
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug, PartialEq)]
pub struct Line {
    group: String,
    minutes: u64,
    left: f64,
    resets_at: Option<i64>,
}

/// 解析 /usage 的文字。一定要寫明用了 0 個 token，否則當成異常：可能改版後把 /usage 當成一般對話送給模型
pub fn parse(text: &str) -> Result<Vec<Line>, Reason> {
    let mut tokens = None;
    let mut group = String::new();
    let mut out = vec![];
    for line in text.lines() {
        let line = line.trim().trim_start_matches("- ").trim();
        if let Some(n) = line.strip_prefix("Total tokens:") {
            tokens = n.trim().parse::<u64>().ok();
        } else if let Some(name) = line.strip_prefix("**").and_then(|l| l.strip_suffix("**")) {
            group = crate::antigravity::clean_group_name(name);
        } else if let Some((name, rest)) = line.split_once(" Limit Remaining:") {
            let minutes = match name {
                "Weekly" => 10080,
                "Five Hour" => 300,
                _ => continue,
            };
            let Some((left, tail)) = rest.split_once('%') else { continue };
            let Ok(left) = left.trim().parse::<f64>() else { continue };
            let resets_at = tail.split_once("(resets ").and_then(|(_, t)| local_time(t));
            out.push(Line { group: group.clone(), minutes, left, resets_at });
        }
    }
    if tokens != Some(0) {
        return Err(Reason::new("agy_abnormal"));
    }
    if out.is_empty() { Err(Reason::new("no_data")) } else { Ok(out) }
}

/// "2026-12-27 06:36 CST" → 時間。時區縮寫會撞名（CST 有好幾個），它印的是這台電腦的時間，所以不看縮寫
fn local_time(s: &str) -> Option<i64> {
    use chrono::TimeZone;
    let t = chrono::NaiveDateTime::parse_from_str(s.get(..16)?, "%Y-%m-%d %H:%M").ok()?;
    Some(chrono::Local.from_local_datetime(&t).earliest()?.timestamp())
}

/// 用文字版的數字更新上一次完整查詢的結果。組別不同、或每週重置時間對不上（可能換了帳號）就不收
pub fn refine(known: &[UsageWindow], lines: &[Line], now: i64) -> Result<Vec<UsageWindow>, &'static str> {
    let mut out = known.to_vec();
    let mut matched = 0;
    for w in &mut out {
        let Some(l) = lines.iter().find(|l| Some(&l.group) == w.group.as_ref() && l.minutes == w.label.minutes) else {
            if w.disabled {
                continue;
            }
            return Err("groups changed");
        };
        matched += 1;
        let used = (100.0 - l.left).clamp(0.0, 100.0);
        let same = match (w.resets_at, l.resets_at) {
            (Some(a), Some(b)) => same_reset(a, b),
            (a, b) => a == b,
        };
        // 還沒用過的窗口沒有固定的重置時間，不能拿來核對
        if w.label.kind == "weekly" && !same && w.used_percent >= 0.5 && w.resets_at.is_some_and(|r| r > now) {
            return Err("weekly reset changed");
        }
        // 四捨五入後一樣就留著原本比較細的數字，免得同一個用量在 11.95 和 12 之間跳
        if !same || (w.used_percent - used).abs() > 0.5 {
            w.used_percent = used;
        }
        if !same {
            w.resets_at = l.resets_at;
        }
    }
    if matched == lines.len() { Ok(out) } else { Err("groups changed") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WindowLabel;

    const TEXT: &str = "### Session\n- Context: 0 / 1048576 tokens (0%)\n- Total tokens: 0\n\n### Quota\n- **Gemini Models**\n  - Weekly Limit Remaining: 88% (resets 2026-12-27 06:36 CST)\n  - Five Hour Limit Remaining: 90% (resets 2026-12-26 04:12 CST)\n- **Claude and GPT models**\n  - Weekly Limit Remaining: 49% (resets 2027-01-01 08:40 CST)\n  - Five Hour Limit Remaining: 100%\n";

    fn at(s: &str) -> i64 {
        local_time(s).unwrap()
    }

    fn known() -> Vec<UsageWindow> {
        let w = |group: &str, minutes, used, resets| {
            let mut w = UsageWindow::new(WindowLabel::from_minutes(minutes, None), used, resets);
            w.group = Some(group.into());
            w.group_models = Some(format!("{group} 的模型"));
            w
        };
        vec![
            w("Gemini", 300, 10.327, Some(at("2026-12-26 04:12") + 20)),
            w("Gemini", 10080, 11.952, Some(at("2026-12-27 06:36") + 35)),
            w("Claude and GPT", 300, 0.0, None),
            w("Claude and GPT", 10080, 50.0, Some(at("2027-01-01 08:40") + 42)),
        ]
    }

    #[test]
    fn parses_text_and_keeps_precise_numbers() {
        let lines = parse(TEXT).unwrap();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[3], Line { group: "Claude and GPT".into(), minutes: 300, left: 100.0, resets_at: None });
        let old = known();
        let new = refine(&old, &lines, at("2026-12-26 00:52")).unwrap();
        // 四捨五入後一樣的完全不動，連重置時間的秒數都沿用
        assert_eq!(new[..3], old[..3]);
        assert_eq!((new[3].used_percent, new[3].resets_at, new[3].group_models.clone()), (51.0, old[3].resets_at, old[3].group_models.clone()));
    }

    #[test]
    fn first_use_starts_the_five_hour_window() {
        let text = TEXT.replace("Five Hour Limit Remaining: 100%", "Five Hour Limit Remaining: 99% (resets 2026-12-26 05:52 CST)");
        let new = refine(&known(), &parse(&text).unwrap(), at("2026-12-26 00:52")).unwrap();
        assert_eq!((new[2].used_percent, new[2].resets_at), (1.0, Some(at("2026-12-26 05:52"))));
    }

    #[test]
    fn spending_tokens_is_abnormal() {
        for text in [TEXT.replace("Total tokens: 0", "Total tokens: 812"), TEXT.replace("- Total tokens: 0\n", ""), "You have 88% left.".into()] {
            assert_eq!(parse(&text).unwrap_err().key, "agy_abnormal");
        }
        assert_eq!(parse("- Total tokens: 0").unwrap_err().key, "no_data");
    }

    #[test]
    fn other_account_or_groups_are_refused() {
        let now = at("2026-12-26 00:52");
        let other = parse(&TEXT.replace("2026-12-27 06:36", "2026-12-29 11:00")).unwrap();
        assert_eq!(refine(&known(), &other, now), Err("weekly reset changed"));
        // 舊的一週已經過了 → 新的重置時間是正常的
        assert!(refine(&known(), &other, at("2026-12-27 07:00")).is_ok());
        let renamed = parse(&TEXT.replace("Gemini Models", "Google Models")).unwrap();
        assert_eq!(refine(&known(), &renamed, now), Err("groups changed"));
        let extra = parse(&format!("{TEXT}- **New Models**\n  - Weekly Limit Remaining: 5%\n")).unwrap();
        assert_eq!(refine(&known(), &extra, now), Err("groups changed"));
        // 官方暫停的窗口可能不列出來
        let mut paused = known();
        paused[2].disabled = true;
        let text = TEXT.replace("  - Five Hour Limit Remaining: 100%\n", "");
        assert!(refine(&paused, &parse(&text).unwrap(), now).is_ok());
    }

    /// 假的 agy：一啟動就把所有回應照順序吐出來，然後等輸入斷掉
    #[cfg(windows)]
    fn fake(name: &str, replies: &[Value]) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("aitoken-fakeagy-{name}-{}-{}", std::process::id(), chrono::Utc::now().timestamp_millis()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("out.txt"), replies.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
        std::fs::write(d.join("agy.cmd"), "@echo off\r\ntype \"%~dp0out.txt\"\r\nset /p x=\r\nset /p x=\r\nset /p x=\r\nset /p x=\r\nset /p x=\r\n").unwrap();
        d.join("agy.cmd")
    }

    #[cfg(windows)]
    #[test]
    fn asks_over_one_session() {
        let say = |kind: &str, text: &str| json!({"method":"session/update","params":{"update":{"sessionUpdate":kind,"content":{"type":"text","text":text}}}});
        let exe = fake("ok", &[
            json!({"id":1,"result":{}}),
            json!({"id":2,"result":{"sessionId":"s1"}}),
            say("agent_thought_chunk", "不是答案"), say("agent_message_chunk", "Total "), say("agent_message_chunk", "tokens: 0"),
            json!({"id":3,"result":{"stopReason":"end_turn"}}),
            json!({"id":9,"method":"session/request_permission"}),
            say("agent_message_chunk", "第二次"),
            json!({"id":4,"result":{}}),
            json!({"id":5,"error":{"message":"壞了"}}),
        ]);
        let mut s = Session::open(&exe, exe.parent().unwrap()).unwrap();
        assert_eq!(s.usage().unwrap(), "Total tokens: 0");
        assert_eq!(s.usage().unwrap(), "第二次");
        assert_eq!(s.usage().unwrap_err().detail.as_deref(), Some("壞了"));
        assert!(Session::open(&fake("bad", &[json!({"id":1,"error":{"message":"no acp"}})]), exe.parent().unwrap()).is_err());
    }
}
