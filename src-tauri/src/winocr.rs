//! 共用 Windows 視窗擷取＋內建 OCR（Duet、Gemini 網頁版共用，ADR-016）。
//! 只擷取符合標題與程序白名單的單一視窗；圖片只在 PowerShell 記憶體中，Rust 只收到文字行與位置。
use serde::Deserialize;

pub(crate) const SCRIPT: &str = include_str!("win_ocr.ps1");
pub(crate) const BROWSERS: &[&str] = &["msedge", "chrome", "firefox", "brave", "opera", "vivaldi"];
pub(crate) const BROWSERS_AND_CLAUDE: &[&str] = &["msedge", "chrome", "firefox", "brave", "opera", "vivaldi", "claude"];

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OcrLine {
    pub t: String,
    pub y: i32,
    #[serde(default)]
    pub h: i32,
}

#[derive(Deserialize)]
struct OcrOut {
    #[serde(default)]
    lines: Vec<OcrLine>,
}

pub(crate) struct OcrSpec {
    pub titles: &'static [&'static str],
    pub procs: &'static [&'static str],
    pub match_groups: &'static [&'static [&'static str]],
    pub secs: u32,
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn ps_list(items: &[&str]) -> String {
    items.iter().map(|s| ps_quote(s)).collect::<Vec<_>>().join(", ")
}

fn ps_match_groups(groups: &[&[&str]]) -> String {
    groups
        .iter()
        .map(|g| ps_quote(&g.iter().map(|k| k.to_lowercase()).collect::<Vec<_>>().join("|")))
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_script(spec: &OcrSpec) -> String {
    SCRIPT
        .replace("__SECS__", &spec.secs.to_string())
        .replace("__TITLES__", &ps_list(spec.titles))
        .replace("__PROCS__", &ps_list(spec.procs))
        .replace("__MATCH__", &ps_match_groups(spec.match_groups))
}

pub(crate) fn encoded_script(spec: &OcrSpec) -> String {
    use base64::Engine;
    let script = render_script(spec);
    let utf16: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

/// 執行辨識腳本，讀到第一筆可解析的結果就停。錯誤碼：no_ocr／spawn／not_found
pub(crate) fn run_ocr<T>(spec: &OcrSpec, parse: impl Fn(&[OcrLine], i64) -> Option<T>) -> Result<T, String> {
    use std::io::{BufRead, BufReader};
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded_script(spec)])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|_| "spawn".to_string())?;
    let mut result = Err("not_found".to_string());
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if line.contains("\"no_ocr\"") {
                result = Err("no_ocr".into());
                break;
            }
            let Ok(o) = serde_json::from_str::<OcrOut>(&line) else { continue };
            if let Some(r) = parse(&o.lines, chrono::Utc::now().timestamp()) {
                result = Ok(r);
                break;
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_placeholder(s: &str) -> bool {
        let mut rest = s;
        while let Some(i) = rest.find("__") {
            let after = &rest[i + 2..];
            if let Some(j) = after.find("__") {
                let name = &after[..j];
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                    return true;
                }
            }
            rest = after;
        }
        false
    }

    #[test]
    fn encoded_script_has_no_placeholders_left() {
        for spec in [&crate::duetocr::SPEC, &crate::geminiocr::SPEC] {
            let rendered = render_script(spec);
            assert!(!has_placeholder(&rendered), "placeholder left in rendered script");
            let b64 = encoded_script(spec);
            assert!(!b64.is_empty() && b64.len() < 30_000);
        }
    }
}
