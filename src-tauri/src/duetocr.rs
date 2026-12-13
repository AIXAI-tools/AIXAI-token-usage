//! Claude Duet 額度：使用者按「看用量頁並讀取」後，擷取 Claude 用量頁視窗＋Windows 文字辨識（ADR-016）。
//! 不讀 cookie、不碰登入 token；圖片只在 PowerShell 記憶體中，Rust 只收到文字行與位置。
//! 讀到的數字存 `duet-usage.json`，雲端助理頁顯示。
use crate::winocr::{self, OcrLine, OcrSpec};
#[cfg(test)]
use crate::winocr::SCRIPT;
use chrono::{Datelike, Duration, Local, TimeZone};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const FILE: &str = "duet-usage.json";
/// 按下後最多等多久（秒）：讓使用者有時間捲到 Duet 那一區
const WAIT_SECS: u32 = 60;
pub(crate) const SPEC: OcrSpec = OcrSpec {
    titles: &["Claude"],
    procs: winocr::BROWSERS_AND_CLAUDE,
    match_groups: &[&["duet"]],
    secs: WAIT_SECS,
};
static READING: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DuetReading {
    pub weekly_used: f64,
    pub weekly_limit: f64,
    pub day_used: Option<f64>,
    pub day_limit: Option<f64>,
    pub weekly_reset: Option<i64>,
    pub checked_at: i64,
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 「已使用 US 1.67 / US 500」→ (1.67, 500)
fn amount_pair(s: &str) -> Option<(f64, f64)> {
    let n = norm(s);
    if !n.contains('/') || !n.to_uppercase().contains("US") {
        return None;
    }
    let kept: String = n.chars().filter(|c| c.is_ascii_digit() || *c == '.' || *c == '/').collect();
    let mut parts = kept.split('/').filter(|p| !p.is_empty());
    let used: f64 = parts.next()?.trim_matches('.').parse().ok()?;
    let limit: f64 = parts.next()?.trim_matches('.').parse().ok()?;
    if parts.next().is_some() || limit <= 0.0 || used < 0.0 || used > limit * 1.5 {
        return None;
    }
    Some((used, limit))
}

fn is_duet_label(n: &str) -> bool {
    let l = n.to_lowercase();
    n.chars().count() <= 24 && !n.contains('/') && l.contains("duet") && (n.contains("額度") || l.contains("credit") || l.contains("usage"))
}

fn is_day_label(n: &str) -> bool {
    let l = n.to_lowercase();
    n.chars().count() <= 24 && !n.contains('/') && (n.contains("24小時") || l.contains("24-hour") || l.contains("24hour"))
}

/// 「週四上午5:00重設」或「Resets Thu 5:00 AM」→ checked_at 之後最近的那個時刻（本機時區）
fn parse_reset(s: &str, checked_at: i64) -> Option<i64> {
    let n = norm(s);
    let l = n.to_lowercase();
    let zh = ['一', '二', '三', '四', '五', '六', '日'];
    let en = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    let wd = n
        .find('週')
        .or_else(|| n.find('周'))
        .and_then(|i| n[i..].chars().nth(1))
        .and_then(|c| if c == '天' { Some(6) } else { zh.iter().position(|z| *z == c) })
        .or_else(|| en.iter().position(|e| l.contains(e)))? as i64;
    let colon = n.find(':')?;
    let hour: u32 = n[..colon].chars().rev().take_while(|c| c.is_ascii_digit()).collect::<String>().chars().rev().collect::<String>().parse().ok()?;
    let minute: u32 = n[colon + 1..].chars().take(2).collect::<String>().parse().ok()?;
    let pm = n.contains("下午") || n.contains("晚上") || l.contains("pm");
    let am = n.contains("上午") || n.contains("凌晨") || l.contains("am");
    let hour = match (pm, am, hour) {
        (true, _, h) if h < 12 => h + 12,
        (false, true, 12) => 0,
        (_, _, h) => h,
    };
    if hour > 23 || minute > 59 {
        return None;
    }
    let base = Local.timestamp_opt(checked_at, 0).single()?;
    let days_ahead = (wd - base.weekday().num_days_from_monday() as i64).rem_euclid(7);
    let day = base.date_naive() + Duration::days(days_ahead);
    let mut at = Local.from_local_datetime(&day.and_hms_opt(hour, minute, 0)?).earliest()?;
    if at.timestamp() <= checked_at {
        at += Duration::days(7);
    }
    Some(at.timestamp())
}

/// 依位置配對：Duet 標籤同列的金額＝每週；「24 小時上限」同列＝24 小時；Duet 標籤下方最近的「重設」＝每週重設
pub(crate) fn parse(lines: &[OcrLine], checked_at: i64) -> Option<DuetReading> {
    let normed: Vec<(String, &OcrLine)> = lines.iter().map(|l| (norm(&l.t), l)).collect();
    let tol = |l: &OcrLine| (l.h.max(12) * 3) as i64;
    let pairs: Vec<(f64, f64, i32)> = lines.iter().filter_map(|l| amount_pair(&l.t).map(|(u, m)| (u, m, l.y))).collect();
    // OCR 偶爾把「額度」讀錯（12-14 實測讀成「客頁度」）→ 認不到時，退而找「含 Duet 的短行＋旁邊就有金額」
    let label = normed.iter().find(|(n, _)| is_duet_label(n)).map(|(_, l)| *l).or_else(|| {
        normed
            .iter()
            .find(|(n, l)| {
                n.chars().count() <= 24 && !n.contains('/') && n.to_lowercase().contains("duet") && pairs.iter().any(|p| ((p.2 - l.y) as i64).abs() <= tol(l))
            })
            .map(|(_, l)| *l)
    })?;
    let day_label = normed.iter().find(|(n, l)| is_day_label(n) && l.y > label.y).map(|(_, l)| *l);
    let nearest = |target: &OcrLine, skip: Option<i32>| {
        pairs
            .iter()
            .filter(|p| Some(p.2) != skip && ((p.2 - target.y) as i64).abs() <= tol(target))
            .min_by_key(|p| (p.2 - target.y).abs())
            .copied()
    };
    let weekly = nearest(label, None)?;
    let day = day_label.and_then(|d| nearest(d, Some(weekly.2)));
    let reset_limit = day_label.map(|d| d.y).unwrap_or(label.y + label.h.max(12) * 4);
    let weekly_reset = normed
        .iter()
        .filter(|(n, l)| l.y > label.y && l.y <= reset_limit && (n.contains("重設") || n.to_lowercase().contains("reset")))
        .min_by_key(|(_, l)| l.y)
        .and_then(|(n, _)| parse_reset(n, checked_at));
    Some(DuetReading {
        weekly_used: weekly.0,
        weekly_limit: weekly.1,
        day_used: day.map(|d| d.0),
        day_limit: day.map(|d| d.1),
        weekly_reset,
        checked_at,
    })
}

pub(crate) fn read_from(dir: &Path) -> Option<DuetReading> {
    let text = std::fs::read_to_string(dir.join(FILE)).ok()?;
    serde_json::from_str::<DuetReading>(text.trim_start_matches('\u{feff}')).ok().filter(|r| r.weekly_limit > 0.0 && r.checked_at > 1_600_000_000)
}

fn write_to(dir: &Path, r: &DuetReading) -> bool {
    let Ok(text) = serde_json::to_string_pretty(r) else { return false };
    std::fs::create_dir_all(dir).is_ok() && std::fs::write(dir.join(FILE), text).is_ok()
}

pub(crate) fn view() -> Option<DuetReading> {
    crate::config::local_dir().and_then(|d| read_from(&d))
}

#[cfg(test)]
fn encoded_script() -> String {
    winocr::encoded_script(&SPEC)
}

/// 執行辨識腳本，讀到第一筆可解析的結果就停。錯誤碼：busy／no_ocr／spawn／not_found
fn run() -> Result<DuetReading, String> {
    winocr::run_ocr(&SPEC, parse)
}

/// 雲端助理頁「看用量頁並讀取」：前端先開用量頁，再呼叫這裡（最多約 60 秒）
#[tauri::command]
pub(crate) async fn duet_read() -> Result<DuetReading, String> {
    if READING.swap(true, Ordering::SeqCst) {
        return Err("busy".into());
    }
    let res = tauri::async_runtime::spawn_blocking(run).await.unwrap_or_else(|_| Err("spawn".into()));
    READING.store(false, Ordering::SeqCst);
    match &res {
        Ok(r) => {
            let saved = crate::config::local_dir().map(|d| write_to(&d, r)).unwrap_or(false);
            crate::applog::log(&format!("duet read ok saved={saved} reset={}", r.weekly_reset.is_some()));
        }
        Err(e) => crate::applog::log(&format!("duet read failed: {e}")),
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    fn l(t: &str, y: i32) -> OcrLine {
        OcrLine { t: t.into(), y, h: 22 }
    }

    /// 12-12 實測：Edge 2584x1380，OCR 行序不照版面
    fn real_lines() -> Vec<OcrLine> {
        vec![
            l("C E) https://claude.ai/new#settings/usage", 100),
            l("46 %", 660),
            l("已 使 用 US 1.67 / US 500", 1390),
            l("已 使 用 US 1.67 / US 75", 1585),
            l(", ‧ Claude Duet", 1190),
            l("Claude Duet 額 度", 1360),
            l("週 四 上 午 5 : 00 重 設", 1430),
            l("24 小 時 上 限", 1555),
            l("週 日 上 午 11 : 30 重 設", 1625),
            l("涵 蓋 大 部 分 CIaude Duet 工 作 。 每 週 US 500 的 贈 送 額 度 , 至 2027 年 1 月 8 日", 1700),
        ]
    }

    #[test]
    fn parses_real_ocr_lines() {
        let now = Local.with_ymd_and_hms(2026, 12, 12, 14, 0, 0).unwrap().timestamp();
        let r = parse(&real_lines(), now).unwrap();
        assert_eq!((r.weekly_used, r.weekly_limit), (1.67, 500.0));
        assert_eq!((r.day_used, r.day_limit), (Some(1.67), Some(75.0)));
        let reset = Local.timestamp_opt(r.weekly_reset.unwrap(), 0).unwrap();
        assert_eq!((reset.weekday(), reset.hour(), reset.minute()), (chrono::Weekday::Thu, 5, 0));
        assert!(r.weekly_reset.unwrap() > now && r.weekly_reset.unwrap() - now < 7 * 86400);
    }

    /// 12-14 實測：版面沒有 24 小時上限、OCR 把「額度」讀成「客頁度」，左側欄也有含 Claude 的字
    #[test]
    fn parses_misread_label_20261214() {
        let now = Local.with_ymd_and_hms(2026, 12, 14, 0, 30, 0).unwrap().timestamp();
        let lines = vec![
            l("星 期 二 下 午 9 : 00 重 設", 694),
            l("此 使 用 量 來 自 優 惠 額 度 , 因 此 不 計 入 您 的 5 小 時 或 每 週 上 限 。", 878),
            l("Claude Duet 客 頁 度", 939),
            l("已 使 用 US 8.59 / US 500", 956),
            l("週 二 下 午 9 : 00 重 設", 976),
            l("涵 蓋 大 部 分 Claude Duet 工 作 。 適 用 於 符 合 資 格 的 帳 戶 。 每 週 US 500 的 贈 送 額 度", 1029),
            l("上 限 重 設", 1180),
        ];
        let r = parse(&lines, now).unwrap();
        assert_eq!((r.weekly_used, r.weekly_limit), (8.59, 500.0));
        assert_eq!((r.day_used, r.day_limit), (None, None));
        let reset = Local.timestamp_opt(r.weekly_reset.unwrap(), 0).unwrap();
        assert_eq!((reset.weekday(), reset.hour(), reset.minute()), (chrono::Weekday::Tue, 21, 0));
    }

    #[test]
    fn no_duet_section_returns_none() {
        let lines = vec![l("Claude Duet", 100), l("已 使 用 US 1.67 / US 500", 900)];
        assert!(parse(&lines, 1_800_000_000).is_none());
        assert!(parse(&[], 1_800_000_000).is_none());
    }

    #[test]
    fn amount_far_from_label_is_ignored() {
        let lines = vec![l("Claude Duet 額 度", 100), l("已 使 用 US 1.67 / US 500", 400)];
        assert!(parse(&lines, 1_800_000_000).is_none());
    }

    #[test]
    fn amount_pair_variants() {
        assert_eq!(amount_pair("已使用 US$1,234.50 / US$5,000"), Some((1234.5, 5000.0)));
        assert_eq!(amount_pair("Used US$0 / US$500"), Some((0.0, 500.0)));
        assert_eq!(amount_pair("已 使 用 US 999 / US 75"), None);
        assert_eq!(amount_pair("46 %"), None);
    }

    #[test]
    fn english_layout_and_pm_reset() {
        let now = Local.with_ymd_and_hms(2026, 12, 12, 14, 0, 0).unwrap().timestamp();
        let lines = vec![l("Claude Duet credit", 500), l("Used US$12.50 / US$500", 505), l("Resets Sun 3:30 PM", 530)];
        let r = parse(&lines, now).unwrap();
        assert_eq!(r.weekly_used, 12.5);
        assert_eq!(r.day_used, None);
        let reset = Local.timestamp_opt(r.weekly_reset.unwrap(), 0).unwrap();
        assert_eq!((reset.weekday(), reset.hour(), reset.minute()), (chrono::Weekday::Sun, 15, 30));
    }

    #[test]
    fn reset_same_day_already_passed_goes_next_week() {
        let thu6 = Local.with_ymd_and_hms(2026, 12, 17, 6, 0, 0).unwrap().timestamp();
        let r = parse_reset("週四上午5:00重設", thu6).unwrap();
        assert_eq!(r - thu6, 7 * 86400 - 3600);
    }

    #[test]
    fn file_roundtrip_and_corrupt() {
        let dir = std::env::temp_dir().join(format!("aitoken-duet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read_from(&dir).is_none());
        let r = DuetReading { weekly_used: 1.0, weekly_limit: 500.0, day_used: None, day_limit: None, weekly_reset: None, checked_at: 1_800_000_000 };
        assert!(write_to(&dir, &r));
        assert_eq!(read_from(&dir), Some(r));
        std::fs::write(dir.join(FILE), "{bad").unwrap();
        assert!(read_from(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 實機：Edge／Claude app 開著用量頁並捲到 Duet 區時執行 `cargo test real_duet_ocr -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_duet_ocr() {
        let r = run();
        println!("{r:?}");
        assert!(r.is_ok());
    }

    #[test]
    fn script_is_encodable_and_has_no_placeholder_left() {
        assert!(!SCRIPT.replace("__SECS__", "60").contains("__SECS__"));
        assert!(encoded_script().len() < 30_000);
    }
}
