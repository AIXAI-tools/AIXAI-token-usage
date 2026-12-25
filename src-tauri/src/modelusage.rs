use crate::plan_types::{ModelShare, ModelUsage, ResetCredit};
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub struct Weights {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

// 價格來源：https://platform.claude.com/docs/en/about-claude/pricing（核對日期 2026-12-23；對應 Opus／Sonnet 5.5 與 5.6、Fable 5.2、Haiku 5.5）
const WEIGHT_TABLE: [(&str, Weights); 5] = [
    ("haiku", Weights { input: 0.1, output: 0.5, cache_read: 0.01, cache_write: 0.125 }),
    ("sonnet", Weights { input: 2.0, output: 10.0, cache_read: 0.1, cache_write: 2.5 }),
    ("opus", Weights { input: 4.0, output: 20.0, cache_read: 0.2, cache_write: 5.0 }),
    ("fable", Weights { input: 8.0, output: 40.0, cache_read: 0.2, cache_write: 10.0 }),
    ("other", Weights { input: 1.0, output: 5.0, cache_read: 0.1, cache_write: 1.25 }),
];
const HAIKU_LONG_PROMPT_THRESHOLD: u64 = 100_000;
const HAIKU_LONG_PROMPT_WEIGHTS: Weights = Weights { input: 0.5, output: 2.5, cache_read: 0.05, cache_write: 0.625 };

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLine { timestamp: Option<String>, request_id: Option<String>, message: Option<RawMessage> }
#[derive(Deserialize)]
struct RawMessage { id: Option<String>, model: Option<String>, usage: Option<RawUsage> }
#[derive(Deserialize)]
struct RawUsage {
    input_tokens: Option<u64>, output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>, cache_creation_input_tokens: Option<u64>,
}

pub fn family(model: &str) -> &'static str {
    let model = model.to_ascii_lowercase();
    ["opus", "sonnet", "haiku", "fable"].into_iter().find(|f| model.contains(f)).unwrap_or("other")
}

pub fn weight(family: &str) -> Weights {
    WEIGHT_TABLE.iter().find(|(name, _)| *name == family).map(|(_, w)| *w).unwrap_or(WEIGHT_TABLE[4].1)
}

fn weighted(f: &str, input: u64, output: u64, cache_read: u64, cache_write: u64) -> f64 {
    let w = if f == "haiku" && input.saturating_add(cache_read).saturating_add(cache_write) > HAIKU_LONG_PROMPT_THRESHOLD {
        HAIKU_LONG_PROMPT_WEIGHTS
    } else {
        weight(f)
    };
    input as f64 * w.input + output as f64 * w.output + cache_read as f64 * w.cache_read + cache_write as f64 * w.cache_write
}

/// 一行紀錄裡的用量。key：同一則回應會在紀錄裡出現多次（每個內容區塊一行），鍵相同的只算一次
pub struct Entry {
    pub time: i64,
    pub key: Option<String>,
    pub family: &'static str,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// 解析一行（含或不含換行都可以）；沒有用量、壞行、不是 UTF-8 都回 None
pub fn parse_line(line: &[u8]) -> Option<Entry> {
    let line = std::str::from_utf8(line).ok()?;
    if !line.contains("\"usage\"") { return None; }
    let row: RawLine = serde_json::from_str(line).ok()?;
    let time = parse_iso8601(row.timestamp.as_deref()?)?;
    let msg = row.message?;
    let key = msg.id.as_ref().map(|id| format!("{id}:{}", row.request_id.as_deref().unwrap_or("")));
    let model = msg.model?;
    if model == "<synthetic>" { return None; }
    let usage = msg.usage?;
    let number = |v: Option<u64>| v.unwrap_or(0);
    Some(Entry {
        time, key, family: family(&model),
        input: number(usage.input_tokens), output: number(usage.output_tokens),
        cache_read: number(usage.cache_read_input_tokens), cache_write: number(usage.cache_creation_input_tokens),
    })
}

pub fn usage_of(family: &str, input: u64, output: u64, cache_read: u64, cache_write: u64) -> ModelUsage {
    ModelUsage {
        family: family.to_string(), input, output, cache_read, cache_write,
        weighted: weighted(family, input, output, cache_read, cache_write),
    }
}

pub fn by_account(
    rows: &[(i64, ModelUsage)],
    account_at: &dyn Fn(i64) -> Option<String>,
    since_of: &dyn Fn(&str) -> i64,
) -> HashMap<String, Vec<ModelUsage>> {
    let mut out: HashMap<String, Vec<ModelUsage>> = HashMap::new();
    for (t, usage) in rows {
        if let Some(account) = account_at(*t) {
            if *t >= since_of(&account) { out.entry(account).or_default().push(usage.clone()); }
        }
    }
    out
}

pub fn shares(usages: &[ModelUsage], weekly_used: f64) -> Vec<ModelShare> {
    let total: f64 = usages.iter().map(|u| u.weighted).sum();
    if total <= 0.0 || !total.is_finite() { return Vec::new(); }
    let mut totals: HashMap<&str, f64> = HashMap::new();
    for u in usages { *totals.entry(&u.family).or_default() += u.weighted; }
    let mut result: Vec<_> = totals.into_iter().map(|(f, w)| ModelShare {
        family: f.to_string(), percent_of_week: weekly_used * w / total,
    }).collect();
    result.sort_by(|a, b| b.percent_of_week.total_cmp(&a.percent_of_week).then_with(|| a.family.cmp(&b.family)));
    result
}

pub fn summary(shares: &[ModelShare], credit_families: &[String]) -> Vec<ModelShare> {
    let Some(rep) = shares.iter().max_by(|a, b| a.percent_of_week.total_cmp(&b.percent_of_week)) else { return Vec::new() };
    let mut out = vec![rep.clone()];
    for s in shares {
        if s.family != rep.family && credit_families.iter().any(|f| f == &s.family) { out.push(s.clone()); }
    }
    out
}

pub fn refund_estimate(shares: &[ModelShare], credit: &ResetCredit) -> f64 {
    let percent = shares.iter().find(|s| Some(s.family.as_str()) == credit.model.as_deref()).map(|s| s.percent_of_week).unwrap_or(0.0);
    percent.min(credit.max_refund_percent.unwrap_or(f64::INFINITY)).max(0.0)
}

fn parse_iso8601(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' { return None; }
    let n = |a: usize, z: usize| std::str::from_utf8(b.get(a..z)?).ok()?.parse::<i64>().ok();
    let (y, m, d, hh, mm, ss) = (n(0,4)?, n(5,7)?, n(8,10)?, n(11,13)?, n(14,16)?, n(17,19)?);
    if !(1..=12).contains(&m) || !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=59).contains(&ss) { return None; }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if d < 1 || d > days[(m - 1) as usize] { return None; }
    // Gregorian calendar to days since 1970-01-01.
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146097 + doe - 719468;
    let mut tz_pos = 19;
    if b.get(tz_pos) == Some(&b'.') {
        tz_pos += 1;
        let fraction_start = tz_pos;
        while b.get(tz_pos).is_some_and(u8::is_ascii_digit) { tz_pos += 1; }
        if tz_pos == fraction_start { return None; }
    }
    let offset = match b.get(tz_pos) {
        Some(b'Z') if tz_pos + 1 == b.len() => 0,
        Some(sign @ (b'+' | b'-')) if tz_pos + 6 == b.len() && b[tz_pos+3] == b':' => {
            let oh = n(tz_pos+1, tz_pos+3)?; let om = n(tz_pos+4, tz_pos+6)?;
            if oh > 23 || om > 59 { return None; }
            (oh * 3600 + om * 60) * if *sign == b'+' { 1 } else { -1 }
        },
        _ => return None,
    };
    Some(days_since_epoch * 86400 + hh * 3600 + mm * 60 + ss - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn families_and_iso_times() {
        assert_eq!(family("claude-opus-5-5"), "opus"); assert_eq!(family("sonnet"), "sonnet");
        assert_eq!(family("haiku"), "haiku"); assert_eq!(family("fable"), "fable"); assert_eq!(family("unknown"), "other");
        assert_eq!(parse_iso8601("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601("1970-01-01T00:00:00.123Z"), Some(0));
        assert_eq!(parse_iso8601("2026-11-14T06:20:03.123Z"), Some(1794637203));
    }

    #[test]
    fn accounts_shares_summary_and_refund() {
        let u = ModelUsage { family:"opus".into(), input:1, weighted:2.0, ..Default::default() };
        let rows = vec![(10,u.clone()),(20,u.clone()),(30,u.clone())];
        let grouped = by_account(&rows, &|t| if t == 30 { None } else if t == 10 { Some("a".into()) } else { Some("b".into()) }, &|a| if a == "b" { 21 } else { 0 });
        assert_eq!(grouped.get("a").unwrap().len(),1); assert!(!grouped.contains_key("b"));
        let usages = vec![u, ModelUsage { family:"fable".into(), weighted:1.0, ..Default::default() }];
        let s = shares(&usages, 12.0); assert!((s.iter().map(|x| x.percent_of_week).sum::<f64>() - 12.0).abs() < 1e-9);
        assert!(shares(&[ModelUsage::default()], 12.0).is_empty());
        assert_eq!(summary(&s, &["fable".into()]).len(),2);
        let credit = ResetCredit { id:"x".into(), provider:"claude".into(), account:"a".into(), kind:"model".into(), model:Some("opus".into()), max_refund_percent:Some(1.0), refill_five_hour:false, expires_at:None, source:"manual".into(), title:None };
        assert_eq!(refund_estimate(&s, &credit),1.0);
    }

    #[test]
    fn family_5_6_models() {
        assert_eq!(family("claude-opus-5-6"), "opus");
        assert_eq!(family("claude-sonnet-5-6"), "sonnet");
    }

    #[test]
    fn weighted_matches_current_pricing() {
        let approx = |a: f64, b: f64| assert!((a - b).abs() < 1e-9, "got {a}, expected {b}");
        approx(weighted("haiku", 1_000, 1_000, 1_000, 1_000), 735.0);
        approx(weighted("sonnet", 1_000, 1_000, 1_000, 1_000), 14_600.0);
        approx(weighted("opus", 1_000, 1_000, 1_000, 1_000), 29_200.0);
        approx(weighted("fable", 1_000, 1_000, 1_000, 1_000), 58_200.0);
    }

    #[test]
    fn haiku_long_prompt_boundaries() {
        let approx = |a: f64, b: f64| assert!((a - b).abs() < 1e-9, "got {a}, expected {b}");
        // 剛好 100,000 用一般價
        approx(weighted("haiku", 100_000, 0, 0, 0), 10_000.0);
        // 100,001 用長提示價
        approx(weighted("haiku", 100_001, 0, 0, 0), 50_000.5);
        // 超過的部分放在 cache_read 也要算進提示
        approx(weighted("haiku", 100_000, 0, 1, 0), 50_000.05);
        // output 很大但提示小的仍用一般價
        approx(weighted("haiku", 1_000, 200_000, 0, 0), 100_100.0);
    }
}
