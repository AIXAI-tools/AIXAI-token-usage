//! Gemini 網頁版額度：使用者按「看用量頁並讀取」後，擷取 Gemini 用量頁視窗＋Windows 文字辨識（ADR-016）。
//! 不讀 cookie、不碰登入 token；圖片只在 PowerShell 記憶體中，Rust 只收到文字行與位置。
//! 讀到的數字存 `gemini-usage.json`，雲端助理頁顯示。
use crate::winocr::{self, OcrLine, OcrSpec};
use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const FILE: &str = "gemini-usage.json";
const WAIT_SECS: u32 = 60;
pub(crate) const SPEC: OcrSpec = OcrSpec {
    titles: &["用量", "Usage"],
    procs: winocr::BROWSERS,
    match_groups: &[&["用量限制", "每週上限"], &["usagelimits", "weekly"]],
    secs: WAIT_SECS,
};
static READING: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GeminiReading {
    pub plan: Option<String>,
    pub five_hour_pct: Option<u8>,
    pub five_hour_reset: Option<i64>,
    pub weekly_pct: u8,
    pub weekly_reset: Option<i64>,
    pub checked_at: i64,
}

fn norm(s: &str) -> String { s.chars().filter(|c| !c.is_whitespace()).collect() }
fn is_title_label(n: &str) -> bool { n.chars().count() <= 32 && (n.contains("用量限制") || n.to_lowercase().contains("usagelimits")) }
fn is_five_label(n: &str) -> bool { n.chars().count() <= 24 && (n.contains("目前用量") || n.to_lowercase().contains("currentusage")) }
fn is_weekly_label(n: &str) -> bool { n.chars().count() <= 24 && (n.contains("每週上限") || n.contains("每周上限") || n.to_lowercase().contains("weeklylimit")) }
fn is_reset_line(n: &str) -> bool { n.contains("重設") || n.contains("重设") || n.to_lowercase().contains("reset") }

/// 擷取 `%` 或 `％` 前的整數（不含 % 的數字如「5 倍」會回傳 None）
fn extract_pct_raw(n: &str) -> Option<u32> {
    let idx = n.find('%').or_else(|| n.find('％'))?;
    let digits: String = n[..idx].chars().rev().take_while(|c| c.is_ascii_digit()).collect::<String>().chars().rev().collect();
    if digits.is_empty() { None } else { digits.parse().ok() }
}

/// 從標題同列找 2～8 個大寫英文字母的方案名（例 PRO、ULTRA）
fn extract_plan(lines: &[OcrLine], title: &OcrLine, tol: i64) -> Option<String> {
    let mut near: Vec<&OcrLine> = lines.iter().filter(|l| ((l.y - title.y) as i64).abs() <= tol).collect();
    near.sort_by_key(|l| (l.y - title.y).abs());
    for l in near {
        let mut run = String::new();
        for c in l.t.chars().chain(std::iter::once(' ')) {
            if c.is_ascii_alphabetic() {
                run.push(c);
            } else {
                if (2..=8).contains(&run.len()) && run.chars().all(|ch| ch.is_ascii_uppercase()) {
                    return Some(run);
                }
                run.clear();
            }
        }
    }
    None
}

fn parse_hm(n: &str) -> Option<(u32, u32)> {
    let l = n.to_lowercase();
    for (idx, ch) in n.char_indices() {
        if ch != ':' && ch != '：' { continue; }
        let h_str: String = n[..idx].chars().rev().take_while(|c| c.is_ascii_digit()).collect::<String>().chars().rev().collect();
        let m_str: String = n[idx + ch.len_utf8()..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if h_str.is_empty() || h_str.len() > 2 || m_str.len() != 2 { continue; }
        let (raw_h, minute): (u32, u32) = (h_str.parse().ok()?, m_str.parse().ok()?);
        let pm = n.contains("下午") || n.contains("晚上") || l.contains("pm");
        let am = n.contains("上午") || n.contains("凌晨") || l.contains("am");
        let hour = match (pm, am, raw_h) {
            (true, _, h) if h < 12 => h + 12,
            (false, true, 12) => 0,
            (_, _, h) => h,
        };
        if hour <= 23 && minute <= 59 { return Some((hour, minute)); }
    }
    None
}

fn parse_md(n: &str) -> Option<(u32, u32)> {
    if let Some(i) = n.find('月') {
        let m_str: String = n[..i].chars().rev().take_while(|c| c.is_ascii_digit()).collect::<String>().chars().rev().collect();
        let d_str: String = n[i + '月'.len_utf8()..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if let (Ok(m), Ok(d)) = (m_str.parse::<u32>(), d_str.parse::<u32>()) {
            if (1..=12).contains(&m) && (1..=31).contains(&d) { return Some((m, d)); }
        }
    }
    let l = n.to_lowercase();
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    for (idx, mon) in MONTHS.iter().enumerate() {
        if let Some(pos) = l.find(mon) {
            let rest = l[pos + mon.len()..].trim_start_matches(|c: char| c.is_ascii_alphabetic());
            let d_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(d) = d_str.parse::<u32>() {
                if (1..=31).contains(&d) { return Some(((idx + 1) as u32, d)); }
            }
        }
    }
    None
}

/// 解析重設時間：支援上午/下午/凌晨/晚上、12 點、只有時間（下一個該時刻）、M月D日／Dec 15（跨年）
fn parse_reset(n: &str, checked_at: i64) -> Option<i64> {
    let (hour, minute) = parse_hm(n)?;
    let base = Local.timestamp_opt(checked_at, 0).single()?;
    if let Some((month, day)) = parse_md(n) {
        for year in [base.year(), base.year() + 1] {
            if let Some(at) = NaiveDate::from_ymd_opt(year, month, day)
                .and_then(|d| d.and_hms_opt(hour, minute, 0))
                .and_then(|dt| Local.from_local_datetime(&dt).earliest())
            {
                if at.timestamp() > checked_at { return Some(at.timestamp()); }
            }
        }
        return None;
    }
    let day = base.date_naive();
    let today = day.and_hms_opt(hour, minute, 0).and_then(|dt| Local.from_local_datetime(&dt).earliest())?;
    if today.timestamp() > checked_at { return Some(today.timestamp()); }
    (day + Duration::days(1)).and_hms_opt(hour, minute, 0).and_then(|dt| Local.from_local_datetime(&dt).earliest()).map(|at| at.timestamp())
}

/// 依位置配對：目前用量同列＝5 小時 %；每週上限同列＝每週 %；兩者下方各自配對重設時間
pub(crate) fn parse(lines: &[OcrLine], checked_at: i64) -> Option<GeminiReading> {
    let normed: Vec<(String, &OcrLine)> = lines.iter().map(|l| (norm(&l.t), l)).collect();
    let weekly_label = normed.iter().find(|(n, _)| is_weekly_label(n))?.1;
    let five_label = normed.iter().find(|(n, _)| is_five_label(n)).map(|(_, l)| *l);
    let title_label = normed.iter().find(|(n, _)| is_title_label(n)).map(|(_, l)| *l);
    let tol = |l: &OcrLine| (l.h.max(12) * 3) as i64;
    let pcts: Vec<(usize, u32, i32)> = normed.iter().enumerate().filter_map(|(i, (n, l))| extract_pct_raw(n).map(|p| (i, p, l.y))).collect();
    let nearest = |target: &OcrLine, skip: Option<usize>| {
        pcts.iter().filter(|p| Some(p.0) != skip && ((p.2 - target.y) as i64).abs() <= tol(target)).min_by_key(|p| (p.2 - target.y).abs()).copied()
    };
    let (w_idx, w_raw, _) = nearest(weekly_label, None)?;
    if w_raw > 100 { return None; }
    let five_hour_pct = match five_label.and_then(|fl| nearest(fl, Some(w_idx))) {
        Some((_, f_raw, _)) if f_raw > 100 => return None,
        Some((_, f_raw, _)) => Some(f_raw as u8),
        None => None,
    };
    let five_hour_reset = five_label.and_then(|fl| {
        normed.iter().filter(|(n, l)| l.y > fl.y && l.y < weekly_label.y && is_reset_line(n)).min_by_key(|(_, l)| l.y).and_then(|(n, _)| parse_reset(n, checked_at))
    });
    let weekly_reset = normed
        .iter()
        .filter(|(n, l)| l.y >= weekly_label.y && (l.y - weekly_label.y) as i64 <= tol(weekly_label) && is_reset_line(n))
        .min_by_key(|(_, l)| l.y)
        .and_then(|(n, _)| parse_reset(n, checked_at));
    let plan = title_label.and_then(|tl| extract_plan(lines, tl, tol(tl)));
    Some(GeminiReading { plan, five_hour_pct, five_hour_reset, weekly_pct: w_raw as u8, weekly_reset, checked_at })
}

pub(crate) fn read_from(dir: &Path) -> Option<GeminiReading> {
    let text = std::fs::read_to_string(dir.join(FILE)).ok()?;
    serde_json::from_str::<GeminiReading>(text.trim_start_matches('\u{feff}'))
        .ok()
        .filter(|r| r.weekly_pct <= 100 && r.five_hour_pct.is_none_or(|p| p <= 100) && r.checked_at >= 1_600_000_000)
}

fn write_to(dir: &Path, r: &GeminiReading) -> bool {
    let Ok(text) = serde_json::to_string_pretty(r) else { return false };
    std::fs::create_dir_all(dir).is_ok() && std::fs::write(dir.join(FILE), text).is_ok()
}

pub(crate) fn view() -> Option<GeminiReading> { crate::config::local_dir().and_then(|d| read_from(&d)) }
fn run() -> Result<GeminiReading, String> { winocr::run_ocr(&SPEC, parse) }

/// 雲端助理頁「看用量頁並讀取」：前端先開 Gemini 用量頁，再呼叫這裡（最多約 60 秒）
#[tauri::command]
pub(crate) async fn gemini_read() -> Result<GeminiReading, String> {
    if READING.swap(true, Ordering::SeqCst) { return Err("busy".into()); }
    let res = tauri::async_runtime::spawn_blocking(run).await.unwrap_or_else(|_| Err("spawn".into()));
    READING.store(false, Ordering::SeqCst);
    match &res {
        Ok(r) => {
            let saved = crate::config::local_dir().map(|d| write_to(&d, r)).unwrap_or(false);
            crate::applog::log(&format!("gemini read ok saved={saved} reset={}", r.weekly_reset.is_some()));
        }
        Err(e) => crate::applog::log(&format!("gemini read failed: {e}")),
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    fn l(t: &str, y: i32) -> OcrLine { OcrLine { t: t.into(), y, h: 22 } }

    #[test]
    fn parses_real_zh_screen() {
        let now = Local.with_ymd_and_hms(2026, 12, 13, 15, 0, 0).unwrap().timestamp();
        let lines = vec![
            l("用量限制", 120), l("PRO", 120),
            l("目前用量", 240), l("已使用 0%", 240), l("重設時間：上午2:44", 275),
            l("每週上限", 400), l("已使用 0%", 400), l("重設時間：12月15日下午1:44", 435),
            l("訂閱 AI Ultra 即享 5 倍用量", 560),
        ];
        let r = parse(&lines, now).unwrap();
        assert_eq!(r.plan.as_deref(), Some("PRO"));
        assert_eq!((r.five_hour_pct, r.weekly_pct), (Some(0), 0));
        let f = Local.timestamp_opt(r.five_hour_reset.unwrap(), 0).unwrap();
        assert_eq!((f.month(), f.day(), f.hour(), f.minute()), (12, 14, 2, 44));
        let w = Local.timestamp_opt(r.weekly_reset.unwrap(), 0).unwrap();
        assert_eq!((w.year(), w.month(), w.day(), w.hour(), w.minute()), (2026, 12, 15, 13, 44));
    }

    #[test]
    fn parses_spaced_cjk_ocr() {
        let now = Local.with_ymd_and_hms(2026, 12, 13, 1, 0, 0).unwrap().timestamp();
        let lines = vec![
            l("用 量 限 制", 120), l("PRO", 122),
            l("目 前 用 量", 240), l("已 使 用 35 %", 242), l("重 設 時 間 ： 上 午 2 : 44", 275),
            l("每 週 上 限", 400), l("已 使 用 12 %", 402), l("重 設 時 間 ： 12 月 15 日 下 午 1 : 44", 435),
        ];
        let r = parse(&lines, now).unwrap();
        assert_eq!(r.plan.as_deref(), Some("PRO"));
        assert_eq!((r.five_hour_pct, r.weekly_pct), (Some(35), 12));
        let f = Local.timestamp_opt(r.five_hour_reset.unwrap(), 0).unwrap();
        assert_eq!((f.month(), f.day(), f.hour(), f.minute()), (12, 13, 2, 44));
    }

    #[test]
    fn parses_english_screen() {
        let now = Local.with_ymd_and_hms(2026, 12, 13, 10, 0, 0).unwrap().timestamp();
        let lines = vec![
            l("Usage limits", 120), l("PRO", 120),
            l("Current usage", 240), l("35% used", 240), l("Resets 2:44 AM", 275),
            l("Weekly limit", 400), l("12% used", 400), l("Resets Dec 15, 1:44 PM", 435),
        ];
        let r = parse(&lines, now).unwrap();
        assert_eq!(r.plan.as_deref(), Some("PRO"));
        assert_eq!((r.five_hour_pct, r.weekly_pct), (Some(35), 12));
        let f = Local.timestamp_opt(r.five_hour_reset.unwrap(), 0).unwrap();
        assert_eq!((f.month(), f.day(), f.hour(), f.minute()), (12, 14, 2, 44));
        let w = Local.timestamp_opt(r.weekly_reset.unwrap(), 0).unwrap();
        assert_eq!((w.month(), w.day(), w.hour(), w.minute()), (12, 15, 13, 44));
    }

    #[test]
    fn invalid_cases_return_none() {
        let now = 1_800_000_000;
        assert!(parse(&[l("每週上限", 400), l("訂閱 AI Ultra 即享 5 倍用量", 405)], now).is_none());
        assert!(parse(&[l("每週上限", 400), l("已使用 101%", 400)], now).is_none());
        assert!(parse(&[l("目前用量", 240), l("已使用 120%", 240), l("每週上限", 400), l("已使用 10%", 400)], now).is_none());
    }

    #[test]
    fn reset_time_edge_cases() {
        let dec13_pm = Local.with_ymd_and_hms(2026, 12, 13, 15, 0, 0).unwrap().timestamp();
        let t1 = Local.timestamp_opt(parse_reset("重設時間：上午2:44", dec13_pm).unwrap(), 0).unwrap();
        assert_eq!((t1.month(), t1.day(), t1.hour(), t1.minute()), (12, 14, 2, 44));
        let dec31 = Local.with_ymd_and_hms(2026, 12, 31, 14, 0, 0).unwrap().timestamp();
        let t2 = Local.timestamp_opt(parse_reset("重設時間：1月2日下午3:00", dec31).unwrap(), 0).unwrap();
        assert_eq!((t2.year(), t2.month(), t2.day(), t2.hour(), t2.minute()), (2027, 1, 2, 15, 0));
        let t3 = Local.timestamp_opt(parse_reset("重設時間：上午12:05", dec13_pm).unwrap(), 0).unwrap();
        assert_eq!((t3.day(), t3.hour(), t3.minute()), (14, 0, 5));
        let t4 = Local.timestamp_opt(parse_reset("重設時間：下午12:30", dec13_pm).unwrap(), 0).unwrap();
        assert_eq!((t4.day(), t4.hour(), t4.minute()), (14, 12, 30));
    }

    #[test]
    fn file_roundtrip_and_invalid() {
        let dir = std::env::temp_dir().join(format!("aitoken-gemini-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read_from(&dir).is_none());
        let r = GeminiReading { plan: Some("PRO".into()), five_hour_pct: Some(35), five_hour_reset: Some(1_800_003_600), weekly_pct: 12, weekly_reset: Some(1_800_100_000), checked_at: 1_800_000_000 };
        assert!(write_to(&dir, &r));
        assert_eq!(read_from(&dir), Some(r));
        std::fs::write(dir.join(FILE), "{bad").unwrap();
        assert!(read_from(&dir).is_none());
        let bad = GeminiReading { plan: None, five_hour_pct: None, five_hour_reset: None, weekly_pct: 101, weekly_reset: None, checked_at: 1_800_000_000 };
        assert!(write_to(&dir, &bad));
        assert!(read_from(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 實機：瀏覽器開著 https://gemini.google.com/usage 時執行 `cargo test -- --ignored gemini_live`
    #[test]
    #[ignore]
    fn gemini_live() {
        let r = run();
        println!("{r:?}");
        assert!(r.is_ok());
    }
}
