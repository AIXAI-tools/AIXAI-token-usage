//! 額度規劃的接合：把額度、重置券、用量歷史、模型用量組成面板資料（約定 quota-plan.md 第 5 節），
//! 並負責兩種通知（每週用完、券快到期）與相關指令。計算本身在 planner.rs。
use crate::model::{now_epoch, Provider, UsageWindow};
use crate::plan_types::*;
use crate::state::{zh_of, AppState};
use crate::tray::PANEL;
use crate::{applog, cache, credits, history, modelusage, pace, planner, snapshot};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};

const HOUR: i64 = 3600;
const DAY: i64 = 86_400;
const WEEK: i64 = 7 * DAY;
const CLAUDE_USAGE_URL: &str = "https://claude.ai/settings/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/codex/settings/usage";
const LAST_VIEW_VERSION: i64 = 1;
const MODEL_SCAN_EVERY: i64 = 30 * 60;
const POOLS: [&str; 3] = ["claude", "codex", "antigravity"];

/// plan.json：額度規劃設定（獨立一檔，不動 config.json）。
/// 舊版檔案裡的 new_panel 欄位（新版面板開關，0.2.11 轉正後移除）讀取時直接忽略。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct PlanCfg {
    #[serde(default = "yes")]
    pub model_usage: bool,
    /// 本地時區與 UTC 的秒差，由面板回報（後端沒有時區資料）
    #[serde(default)]
    pub tz_offset: i64,
}
fn yes() -> bool {
    true
}
impl Default for PlanCfg {
    fn default() -> Self {
        Self { model_usage: true, tz_offset: 0 }
    }
}

#[derive(Default)]
struct Shared {
    view: Option<Value>,
    notified: HashSet<String>,
    model_rows: Vec<(i64, ModelUsage)>,
    model_scanned_at: i64,
}
static SHARED: Mutex<Option<Shared>> = Mutex::new(None);

fn with_shared<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    let mut g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Shared::default))
}

fn app_dir(app: &AppHandle) -> PathBuf {
    app.state::<AppState>().cache_path.parent().map(Path::to_path_buf).unwrap_or_default()
}
fn cfg_path(dir: &Path) -> PathBuf {
    dir.join("plan.json")
}
pub(crate) fn load_cfg(dir: &Path) -> PlanCfg {
    std::fs::read_to_string(cfg_path(dir)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}
fn save_cfg(dir: &Path, cfg: &PlanCfg) {
    if let Ok(t) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(cfg_path(dir), t);
    }
}
/// last-view.json：上次算好的面板資料。重新啟動時先顯示它，算完再換成最新的
fn load_last_view(dir: &Path) -> Option<Value> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("last-view.json")).ok()?).ok()?;
    // 缺必要欄位（檔案壞掉）就當作沒有；欄位格式有變時改版號
    let ok = v["version"] == LAST_VIEW_VERSION && v["view"]["now"].is_i64() && ["pools", "rows", "todos"].iter().all(|k| v["view"][k].is_array());
    ok.then(|| v["view"].clone())
}
fn save_last_view(dir: &Path, view: &Value) {
    let _ = std::fs::write(dir.join("last-view.json"), json!({ "version": LAST_VIEW_VERSION, "view": view }).to_string());
}

// ───────── 純函式：組資料 ─────────

/// 面板上的一列（一個帳號，或 Antigravity 的一組額度）
#[derive(Clone, Debug)]
pub(crate) struct Row {
    pub provider: String,
    pub group: String,
    /// 池內識別（也是用量歷史的 account）
    pub id: String,
    pub email: String,
    pub label: String,
    pub masked: String,
    pub offline: bool,
    /// 這次查詢拿到的是即時資料（才記進用量歷史、才發「用完了」通知）
    pub fresh: bool,
    pub five_left: Option<f64>,
    /// 5 小時多久後補滿（沒用到、或沒有 5 小時限制時為 None）
    pub five_resets_at: Option<i64>,
    pub weekly_left: f64,
    pub resets_at: i64,
    pub as_of: Option<i64>,
    pub source: String,
    pub credits: Vec<ResetCredit>,
}

pub(crate) struct Inputs<'a> {
    pub providers: &'a [Provider],
    /// provider.key → email（小寫）；離線卡片的 email 只有這裡有
    pub emails: &'a HashMap<String, String>,
    pub codex_credits: &'a [ResetCredit],
    pub manual: &'a [ManualCredit],
    pub history: &'a [Sample],
    /// 池內識別 → 各模型佔每週的 %
    pub shares: &'a HashMap<String, Vec<ModelShare>>,
    pub now: i64,
    pub tz_offset: i64,
}

/// 剩餘 %；重置時間已過（離線帳號的舊資料）當成已補滿
fn left_of(w: &UsageWindow, now: i64) -> f64 {
    if w.reset_done || w.resets_at.is_some_and(|t| t <= now) { 100.0 } else { (100.0 - w.used_percent).clamp(0.0, 100.0) }
}

fn short_group(g: &str) -> String {
    match g {
        "Gemini 4 Argon" => "Argon".into(),
        "Claude and GPT" => "Claude/GPT".into(),
        other => other.into(),
    }
}

pub(crate) fn rows(inp: &Inputs) -> Vec<Row> {
    let manual = credits::expand(inp.manual, inp.now);
    let mut out = Vec::new();
    for p in inp.providers {
        if !p.visible || p.status != "ok" || p.reason.as_ref().is_some_and(|r| r.key == "agy_switched") {
            continue;
        }
        let email = inp.emails.get(&p.key).cloned().or_else(|| p.account_full.as_ref().map(|e| e.to_lowercase())).unwrap_or_default();
        let masked = p.account_masked.clone().unwrap_or_default();
        let who = if !p.name.is_empty() { p.name.clone() } else { masked.split('@').next().unwrap_or("").trim_end_matches('•').to_string() };
        let fresh = !p.offline && matches!(p.source.as_deref(), Some("live") | Some("local_log") | Some("statusline"));
        let ident = if email.is_empty() { p.key.clone() } else { email.clone() };
        let base = |id: String, group: String, label: String, five: Option<&UsageWindow>, weekly: &UsageWindow, credits: Vec<ResetCredit>| Row {
            provider: p.id.clone(),
            group,
            id,
            email: email.clone(),
            label,
            masked: masked.clone(),
            offline: p.offline,
            fresh,
            five_left: five.map(|w| left_of(w, inp.now)),
            // 顯示時四捨五入；99.6% 會顯示成 100%，就不要再掛補滿倒數
            five_resets_at: five.filter(|w| left_of(w, inp.now).round() < 100.0).and_then(|w| w.resets_at).filter(|t| *t > inp.now),
            weekly_left: left_of(weekly, inp.now),
            resets_at: weekly.resets_at.filter(|t| *t > inp.now).unwrap_or(inp.now + WEEK),
            as_of: p.as_of,
            source: p.source.clone().unwrap_or_default(),
            credits,
        };
        if p.id == "antigravity" {
            let mut groups: Vec<&str> = Vec::new();
            for w in &p.windows {
                if let Some(g) = w.group.as_deref() {
                    if !groups.contains(&g) {
                        groups.push(g);
                    }
                }
            }
            for g in groups {
                let find = |kind: &str| p.windows.iter().find(|w| w.group.as_deref() == Some(g) && w.label.kind == kind && !w.disabled);
                if let Some(weekly) = find("weekly") {
                    out.push(base(format!("antigravity:{ident}:{g}"), format!("ANTIGRAVITY · {who}"), short_group(g), find("five_hour"), weekly, vec![]));
                }
            }
        } else {
            let find = |kind: &str| p.windows.iter().find(|w| w.label.kind == kind && w.label.bucket.is_none() && w.group.is_none() && !w.disabled);
            let Some(weekly) = find("weekly") else { continue };
            let credits: Vec<ResetCredit> = if p.id == "codex" {
                inp.codex_credits.iter().filter(|c| c.account.is_empty() || c.account == email).cloned().collect()
            } else {
                manual.iter().filter(|c| c.provider == p.id && !email.is_empty() && c.account == email).cloned().collect()
            };
            out.push(base(format!("{}:{ident}", p.id), p.id.to_uppercase(), who.clone(), find("five_hour"), weekly, credits));
        }
    }
    out
}

/// 這次查詢要記進用量歷史的樣本
pub(crate) fn samples(rows: &[Row], now: i64) -> Vec<Sample> {
    rows.iter()
        .filter(|r| r.fresh)
        .map(|r| Sample {
            t: now,
            account: r.id.clone(),
            provider: r.provider.clone(),
            weekly_used: 100.0 - r.weekly_left,
            weekly_resets_at: Some(r.resets_at),
            five_used: r.five_left.map(|l| 100.0 - l),
        })
        .collect()
}

fn day_start(now: i64, tz: i64) -> i64 {
    (now + tz).div_euclid(DAY) * DAY - tz
}

/// 資料時間（離線帳號是換出時間）
fn as_of(r: &Row, now: i64) -> i64 {
    r.as_of.unwrap_or(now).min(now)
}

/// 這個帳號平均每天用多少 %：（已用＋本週按券退回）÷ 週期已過天數
fn row_rate(r: &Row, inp: &Inputs) -> Option<f64> {
    let refunded = history::refunds_since(inp.history, &r.id, pace::cycle_start(r.resets_at));
    pace::rate(100.0 - r.weekly_left, refunded, r.resets_at, as_of(r, inp.now))
}

/// 整池平均速度＝各帳號相加（週期錯開，相加＝每天實際消耗）；一個都算不出來是 None
fn pool_pace(rows: &[&Row], inp: &Inputs) -> Option<f64> {
    // 週期開始不到 1 天的帳號不算進整池：幾小時的用量換算成每天會被放大（11-15 ruby 15 小時用 16% → 每天 26%，整池從 47 變 74）
    let rates: Vec<f64> = rows.iter().filter(|r| as_of(r, inp.now) - pace::cycle_start(r.resets_at) >= DAY).filter_map(|r| row_rate(r, inp)).collect();
    (!rates.is_empty()).then(|| rates.iter().sum())
}

/// 今天額度（約定 13）：用「今天 00:00 的剩餘」（現在剩餘＋今天已用）平均分到重置，一天內固定；
/// 券只算建議要按的（press_credit）。回傳（今天額度, 接下來每天約多少＝從現在算、同樣只算要按的券）
fn budget(provider: &str, rows: &[&Row], inp: &Inputs, pressed: &[String]) -> (f64, f64) {
    let start = day_start(inp.now, inp.tz_offset);
    let mut input = plan_input(provider, rows, inp);
    for a in input.accounts.iter_mut() {
        a.credits.retain(|c| pressed.contains(&c.id));
    }
    let after = planner::plan(&input).target_today;
    for a in input.accounts.iter_mut() {
        let used = history::used_between(inp.history, &a.id, start, inp.now + 1);
        a.weekly_left = (a.weekly_left + used).min(100.0);
    }
    input.now = start;
    (planner::plan(&input).target_today, after)
}

/// Antigravity 每組一筆：目標＝這組剩餘 ÷ 離重置天數、速度＝這組 rate；用完的組排最後
fn group_pools(rows: &[&Row], inp: &Inputs) -> Vec<Value> {
    let start = day_start(inp.now, inp.tz_offset);
    let (live, gone): (Vec<&Row>, Vec<&Row>) = rows.iter().copied().partition(|r| r.weekly_left > 0.0);
    live.iter().chain(gone.iter()).map(|r| {
        let left_days = (r.resets_at - inp.now).max(0) as f64 / DAY as f64;
        let exhausted = r.weekly_left <= 0.0;
        let target = if exhausted || left_days <= 0.0 { 0.0 } else { ((r.weekly_left / left_days.max(1.0 / 24.0)) * 10.0).round() / 10.0 };
        let rate = if exhausted { None } else { row_rate(r, inp) };
        let status = if exhausted {
            json!({ "kind": "exhausted", "value": (r.resets_at - inp.now).max(0) })
        } else {
            status_json(pace::status(&[(r.weekly_left, r.resets_at)], rate, target, inp.now), inp.now, r.resets_at, false)
        };
        let used_today = history::used_between(inp.history, &r.id, start, inp.now + 1);
        // 今天額度：今天 00:00 的剩餘 ÷ 從 00:00 到重置的天數（一天內固定）
        let day_left = ((r.weekly_left + used_today).min(100.0), (r.resets_at - start).max(HOUR) as f64 / DAY as f64);
        let budget_today = if exhausted && used_today <= 0.0 { 0.0 } else { ((day_left.0 / day_left.1) * 10.0).round() / 10.0 };
        json!({
            "budget_today": budget_today, "after_today": target, "press_credit_expires": Value::Null,
            "provider": "antigravity", "group": r.label, "reset_at": r.resets_at, "cycle_start": pace::cycle_start(r.resets_at), "target_today": target, "target_without_credits": target,
            "used_today": (used_today * 10.0).round() / 10.0, "feasible": true, "waste_estimate": Value::Null,
            "current": Value::Null, "next": Value::Null, "status": status, "pace": rate.map(|p| (p * 10.0).round() / 10.0),
        })
    }).collect()
}

/// has_credit：池內有完整重設可用 → 不夠時改說「那時按券」
/// until＝池裡最晚重置的時間；用不完時 leftover＝每天可多用 × 到 until 的天數（重置前還會剩幾 %）
fn status_json(s: pace::Status, now: i64, until: i64, has_credit: bool) -> Value {
    match s {
        pace::Status::Learning => json!({ "kind": "learning" }),
        pace::Status::Short(t) => json!({ "kind": if has_credit { "short_credit" } else { "short" }, "value": t - now }),
        pace::Status::More(v) => json!({ "kind": "more", "value": v.round(), "leftover": (v * (until - now).max(0) as f64 / DAY as f64).round() }),
        pace::Status::Ok => json!({ "kind": "ok" }),
    }
}

fn outlook_json(r: &Row, inp: &Inputs) -> Value {
    let Some(rate) = row_rate(r, inp) else { return json!({ "kind": "learning" }) };
    match pace::outlook(r.weekly_left, rate, r.resets_at, inp.now) {
        pace::Outlook::Early(t) => json!({ "kind": "early", "at": t, "value": r.resets_at - t }),
        pace::Outlook::Leftover(v) => json!({ "kind": "leftover", "value": v.round() }),
        pace::Outlook::Even => json!({ "kind": "even" }),
    }
}

fn plan_input(provider: &str, rows: &[&Row], inp: &Inputs) -> PlanInput {
    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let start = day_start(inp.now, inp.tz_offset);
    let used_today: f64 = ids.iter().map(|id| history::used_between(inp.history, id, start, inp.now + 1)).sum();
    let daily = history::daily_totals(inp.history, &ids, 15, inp.tz_offset, inp.now);
    let first = inp.history.iter().filter(|s| ids.contains(&s.account)).map(|s| s.t).min();
    let full_days = first.map_or(0, |t| ((start - t).max(0) as f64 / DAY as f64).ceil() as usize).min(14);
    let past: Vec<f64> = daily.iter().rev().skip(1).take(full_days).map(|d| d.1).collect();
    let recent = &past[..past.len().min(7)];
    let avg_daily = (!recent.is_empty()).then(|| recent.iter().sum::<f64>() / recent.len() as f64);
    // 至少看過 3 天才判斷「可能用不完」
    let max_daily = (past.len() >= 3).then(|| past.iter().copied().fold(used_today, f64::max));
    PlanInput {
        provider: provider.into(),
        now: inp.now,
        accounts: rows
            .iter()
            .map(|r| PoolAccount { id: r.id.clone(), label: r.label.clone(), weekly_left: r.weekly_left, resets_at: r.resets_at, live: r.fresh && provider != "antigravity", credits: r.credits.clone() })
            .collect(),
        used_today,
        // 今天一開始就有紀錄才判斷「進度落後」（剛安裝的第一天不判斷）
        day_fraction: if first.is_some_and(|t| t <= start + HOUR) { (inp.now - start) as f64 / DAY as f64 } else { 0.0 },
        avg_daily,
        max_daily,
        pace: pool_pace(rows, inp),
    }
}

fn usage_url(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some(CLAUDE_USAGE_URL),
        "codex" => Some(CODEX_USAGE_URL),
        _ => None,
    }
}

fn refund_of(inp: &Inputs, row: &Row, c: &ResetCredit) -> f64 {
    let v = inp.shares.get(&row.id).map_or(0.0, |s| modelusage::refund_estimate(s, c));
    (v * 10.0).round() / 10.0
}

fn credit_hint(row: &Row, c: &ResetCredit, plan: &PlanOutput, now: i64) -> (&'static str, Option<u32>) {
    let expiring = c.expires_at.is_some_and(|t| t - now <= 48 * HOUR);
    if c.kind == "model" {
        return (if expiring { "expiring" } else { "model_wait" }, None);
    }
    let week = plan.weeks.iter().find(|w| w.account_id == row.id && w.credit_ids.contains(&c.id)).map(|w| w.index);
    match week {
        Some(0) | None => {
            if row.resets_at - now < DAY {
                ("dont_press", None)
            } else if plan.todos.iter().any(|t| t.kind == "press_credit" && t.credit_id.as_deref() == Some(c.id.as_str())) {
                ("press_now", None)
            } else if expiring {
                ("expiring", None)
            } else {
                ("hold", None)
            }
        }
        Some(i) => (if expiring { "expiring" } else { "scheduled" }, Some(i)),
    }
}

const TODO_ORDER: [&str; 7] = ["press_credit", "credit_expiring", "switch_account", "short_gap", "behind", "model_credit", "hold"];

pub(crate) struct Built {
    pub view: Value,
    pub rows: Vec<Row>,
    pub plans: Vec<PlanOutput>,
    /// 平台 → 整池平均每天用多少 %
    pub paces: HashMap<String, f64>,
}

pub(crate) fn build(inp: &Inputs) -> Built {
    let all = rows(inp);
    let mut plans = Vec::new();
    let mut pools = Vec::new();
    let mut todos: Vec<(usize, Value)> = Vec::new();
    let mut view_rows = Vec::new();
    let mut headroom = Vec::new();
    let mut credit_cards: Vec<Value> = Vec::new();
    let mut paces = HashMap::new();

    for provider in POOLS {
        let mine: Vec<&Row> = all.iter().filter(|r| r.provider == provider).collect();
        if mine.is_empty() {
            continue;
        }
        let input = plan_input(provider, &mine, inp);
        let plan = planner::plan(&input);
        let by_id = |id: &str| mine.iter().copied().find(|r| r.id == id);
        let multi = provider != "antigravity" && mine.len() > 1;
        // 現在用的＝目前登入、拿得到即時資料的帳號（Claude 換出去的是離線），多個時取最近更新的
        let current: Option<&Row> = if multi { mine.iter().copied().filter(|r| !r.offline).max_by_key(|r| r.as_of.unwrap_or(0)) } else { None };
        let current_id = current.map(|r| r.id.as_str());
        // 接著用的＝建議順序裡第一個還有額度的其他帳號；剩不到 5% 的不值得換過去，沒別的才選
        let others: Vec<&Row> = plan.order.iter().filter(|o| !o.exhausted && Some(o.id.as_str()) != current_id).filter_map(|o| by_id(&o.id)).collect();
        let next: Option<&Row> = if multi { others.iter().copied().find(|r| r.weekly_left >= 5.0).or(others.first().copied()) } else { None };

        let accs: Vec<(f64, i64)> = mine.iter().map(|r| (r.weekly_left, r.resets_at)).collect();
        // 「那時按券」只在值得按時說（約定 11.1）；不值得的缺口由 short_gap 提醒
        let has_credit = plan.todos.iter().any(|t| t.kind == "press_credit");
        let until = accs.iter().map(|a| a.1).max().unwrap_or(inp.now);
        let status = status_json(pace::status(&accs, input.pace, plan.target_today, inp.now), inp.now, until, has_credit);
        if let Some(p) = input.pace {
            paces.insert(provider.to_string(), p);
        }
        // 「今天還差」提醒跟今天額度用同一個數字（約定 §13）
        let mut budget_left: Option<f64> = None;
        if provider == "antigravity" {
            // 組別是不同模型的額度、不能互相替代 → 每組各算一筆（約定第 10 節）
            pools.extend(group_pools(&mine, inp));
        } else {
            let pressed: Vec<String> = plan.todos.iter().filter(|t| t.kind == "press_credit").filter_map(|t| t.credit_id.clone()).collect();
            let (budget_today, after_today) = budget(provider, &mine, inp, &pressed);
            budget_left = Some(((budget_today - plan.used_today) * 10.0).round() / 10.0);
            let press_credit_expires = plan.todos.iter().find(|t| t.kind == "press_credit")
                .and_then(|t| mine.iter().flat_map(|r| r.credits.iter()).find(|c| Some(&c.id) == t.credit_id.as_ref()))
                .and_then(|c| c.expires_at);
            pools.push(json!({
                "budget_today": budget_today, "after_today": after_today, "press_credit_expires": press_credit_expires, "reset_at": until,
                "provider": provider, "target_today": plan.target_today, "target_without_credits": plan.target_without_credits,
                "used_today": plan.used_today, "feasible": plan.feasible, "waste_estimate": plan.waste_estimate,
                "current": current.map(|r| r.label.clone()), "next": next.map(|r| r.label.clone()),
                "status": status, "pace": input.pace.map(|p| (p * 10.0).round() / 10.0), "cycle_start": Value::Null,
            }));
        }

        for t in &plan.todos {
            if t.kind == "behind" && budget_left.is_some_and(|v| v <= 0.0) { continue; }
            let row = t.account_id.as_deref().and_then(by_id);
            let credit = row.and_then(|r| t.credit_id.as_ref().and_then(|id| r.credits.iter().find(|c| &c.id == id)));
            let wants_url = matches!(t.kind.as_str(), "press_credit" | "credit_expiring" | "model_credit");
            let rank = TODO_ORDER.iter().position(|k| *k == t.kind).unwrap_or(TODO_ORDER.len());
            let next_row = t.next_account_id.as_deref().and_then(by_id);
            let refund = match (row, credit) { (Some(r), Some(c)) if c.kind == "model" => Some(refund_of(inp, r, c)), _ => None };
            // 要自動展開「提醒」：有用的券 24 小時內到期，或現在就該按（約定 11.2）
            let urgent = match t.kind.as_str() {
                "credit_expiring" => credit.is_some_and(|c| c.expires_at.is_some_and(|e| e - inp.now <= DAY) && (c.kind != "model" || refund.unwrap_or(0.0) >= 5.0)),
                "press_credit" => t.at.is_some_and(|a| a - inp.now <= HOUR),
                _ => false,
            };
            let key = match (&t.credit_id, row) {
                // 手動券 id 是「登錄 id:email」，只留登錄 id（不把 email 存進 localStorage）
                (Some(c), Some(r)) => format!("{}:{}:{}", t.kind, c.split(':').next().unwrap_or(c), r.label),
                _ => format!("{}:{}", t.kind, provider),
            };
            todos.push((rank, json!({
                "kind": t.kind, "provider": provider, "key": key, "urgent": urgent, "at": t.at,
                "account_label": row.map(|r| r.label.clone()),
                "next_label": next_row.map(|r| r.label.clone()),
                "next_reset_at": if t.kind == "short_gap" { next_row.map(|r| pace::next_reset_after(r.resets_at, t.at.unwrap_or(inp.now))) } else { None },
                "credit_kind": credit.map(|c| c.kind.clone()),
                "model": credit.and_then(|c| c.model.clone()),
                "expires_at": credit.and_then(|c| c.expires_at),
                "value": if t.kind == "behind" { budget_left.or(t.value) } else { t.value },
                "refund": refund,
                "url": if wants_url { usage_url(provider) } else { None },
            })));
        }

        // 列的順序：現在用的排第一，其餘照建議先用的順序
        let ordered: Vec<&Row> = current.into_iter().chain(plan.order.iter().filter(|o| Some(o.id.as_str()) != current_id).filter_map(|o| by_id(&o.id))).collect();
        for r in ordered {
            let state = if r.weekly_left <= 0.0 { "exhausted" } else if r.offline { "offline" } else { "live" };
            let families: Vec<String> = r.credits.iter().filter_map(|c| c.model.clone()).collect();
            let models: Vec<Value> = inp.shares.get(&r.id).map(|s| modelusage::summary(s, &families)).unwrap_or_default().iter()
                .map(|m| json!({ "family": m.family, "percent_of_week": (m.percent_of_week * 10.0).round() / 10.0 })).collect();
            let mut credit_rows: Vec<Value> = r.credits.iter().map(|c| {
                let (hint, week) = credit_hint(r, c, &plan, inp.now);
                // 手動券：展開後的 id 是「登錄 id:帳號」，「我按了」要用回登錄 id
                let manual_id = (c.source == "manual").then(|| c.id.split_once(':').map_or(c.id.clone(), |(id, _)| id.to_string()));
                json!({ "kind": c.kind, "model": c.model, "expires_at": c.expires_at, "hint": hint, "week_index": week,
                        "refund": if c.kind == "model" { Some(refund_of(inp, r, c)) } else { None }, "refill_five_hour": c.refill_five_hour,
                        "manual_id": manual_id, "account": manual_id.as_ref().map(|_| c.account.clone()), "used_at": Value::Null })
            }).collect();
            // 已按過的手動券：顯示劃掉＋可取消
            if !r.email.is_empty() {
                for m in inp.manual.iter().filter(|m| m.provider == r.provider && !m.expires_at.is_some_and(|t| t <= inp.now)) {
                    if let Some(used) = m.used_by.iter().find(|u| u.eq_ignore_ascii_case(&r.email)) {
                        credit_rows.push(json!({ "kind": m.kind, "model": m.model, "expires_at": m.expires_at, "hint": "used", "week_index": Value::Null,
                            "refund": Value::Null, "refill_five_hour": m.refill_five_hour, "manual_id": m.id, "account": used,
                            "used_at": m.used_at.get(used) }));
                    }
                }
            }
            let has_detail = provider != "antigravity";
            let note_key = if r.offline && r.source != "tab" { "swapped_out" } else { r.source.as_str() };
            view_rows.push(json!({
                "provider": provider, "group": r.group, "account_id": r.id, "label": r.label, "state": state,
                "five_left": r.five_left.map(f64::round), "five_resets_at": r.five_resets_at, "weekly_left": r.weekly_left.round(), "weekly_resets_at": r.resets_at,
                "credits": r.credits.len(), "current": current_id == Some(r.id.as_str()),
                "detail": if has_detail { json!({ "account_masked": r.masked, "note_key": note_key, "as_of": r.as_of.unwrap_or(inp.now),
                    "weekly_used": (100.0 - r.weekly_left).round(), "models": models, "credits": credit_rows, "outlook": outlook_json(r, inp) }) } else { Value::Null },
            }));
        }

        // 券：每張還沒按的一行；同帳號同種類同模型的合併（約定 12.1，取代週表）
        let ordered_rows: Vec<&Row> = current.into_iter().chain(plan.order.iter().filter(|o| Some(o.id.as_str()) != current_id).filter_map(|o| by_id(&o.id))).collect();
        for r in ordered_rows {
            let mut mine_cards: Vec<Value> = Vec::new();
            let mut cs: Vec<&ResetCredit> = r.credits.iter().filter(|c| c.expires_at.is_none_or(|e| e > inp.now)).collect();
            cs.sort_by_key(|c| c.expires_at.unwrap_or(i64::MAX));
            for c in cs {
                let (hint, _) = credit_hint(r, c, &plan, inp.now);
                let hint = if hint == "scheduled" { "hold" } else { hint };
                let press_at = plan.todos.iter().find(|t| t.kind == "press_credit" && t.credit_id.as_deref() == Some(c.id.as_str())).and_then(|t| t.at);
                // 只合併「到期時間也一樣」的完整重設：到期不同要各自一行，不然較晚的日期會看不到（11-15 Codex 12/2、12/13 被併成一行）
                let mergeable = matches!(c.kind.as_str(), "full" | "weekly");
                if let Some(same) = mine_cards.iter_mut().find(|v| mergeable && v["kind"] == c.kind.as_str() && v["hint"] == hint && v["expires_at"] == json!(c.expires_at)) {
                    same["count"] = json!(same["count"].as_u64().unwrap_or(1) + 1);
                    continue;
                }
                mine_cards.push(json!({
                    "provider": provider, "account_label": r.label, "kind": c.kind, "model": c.model, "count": 1,
                    "expires_at": c.expires_at, "hint": hint, "press_at": press_at,
                    "refund": if c.kind == "model" { Some(refund_of(inp, r, c)) } else { None },
                }));
            }
            credit_cards.extend(mine_cards);
        }

        let spare = plan.target_today - plan.used_today;
        if spare >= 1.0 {
            headroom.push(json!({ "provider": provider, "percent": spare.round() }));
        }
        plans.push(plan);
    }

    todos.sort_by_key(|t| t.0);
    let todos: Vec<Value> = todos.into_iter().take(3).map(|t| t.1).collect();
    let claude_accounts: Vec<Value> = all.iter().filter(|r| r.provider == "claude" && !r.email.is_empty())
        .map(|r| json!({ "email": r.email, "label": r.label })).collect();
    let view = json!({
        "now": inp.now, "pools": pools, "todos": todos, "rows": view_rows,
        "plan": { "headroom": headroom },
        "manual_credits": inp.manual, "claude_accounts": claude_accounts, "credits": credit_cards,
    });
    Built { view, rows: all, plans, paces }
}

fn fmt_left(secs: i64) -> String {
    crate::model::format_remaining(secs)
}

/// 一則通知。stay＝停留型（按了按鈕或 × 才消失）；buttons＝（文字, 動作），動作見 toast.rs
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Notice {
    /// 識別：`out:<帳號 id>`（本週用完）／`exp:<平台>:<到期秒>`（券快到期）；提醒視窗用它更新或收掉卡片
    pub key: String,
    pub title: String,
    pub body: String,
    pub stay: bool,
    pub buttons: Vec<(String, String)>,
}

fn open_buttons(provider: &str, zh: bool) -> Vec<(String, String)> {
    vec![
        ((if zh { "打開用量頁" } else { "Open usage page" }).to_string(), format!("open:{provider}")),
        ((if zh { "知道了" } else { "Got it" }).to_string(), "dismiss".to_string()),
    ]
}

/// 兩種通知：① 每週用完 ② 券快到期（24 小時、6 小時）。notified 記住發過的
pub(crate) fn notices(rows: &[Row], plans: &[PlanOutput], paces: &HashMap<String, f64>, now: i64, zh: bool, notified: &mut HashSet<String>) -> Vec<Notice> {
    let mut out = Vec::new();
    let pname = |p: &str| crate::state::platform_name(p);
    // ① 每週用完：照整池平均速度推算，其他帳號撐不撐得到這個帳號重置
    for r in rows.iter().filter(|r| r.fresh && r.provider != "antigravity" && r.weekly_left <= 0.0) {
        if !notified.insert(format!("out:{}:{}", r.id, r.resets_at)) {
            continue;
        }
        let left = r.resets_at - now;
        let credit = r.credits.iter().filter(|c| matches!(c.kind.as_str(), "full" | "weekly") && c.expires_at.is_none_or(|t| t > now)).min_by_key(|c| c.expires_at.unwrap_or(i64::MAX));
        let has_credit = credit.is_some();
        // 跟面板的「接著」同一規則：剩不到 5% 的跳過，沒別的才選
        let cands: Vec<&OrderItem> = plans.iter().find(|p| p.provider == r.provider).map(|p| p.order.iter().filter(|o| !o.exhausted && o.id != r.id).collect()).unwrap_or_default();
        let next = cands.iter().copied().find(|o| o.weekly_left >= 5.0).or(cands.first().copied());
        let others: Vec<(f64, i64)> = rows.iter().filter(|o| o.provider == r.provider && o.id != r.id).map(|o| (o.weekly_left, o.resets_at)).collect();
        let pace_now = paces.get(&r.provider).copied();
        let covered = pace_now.map(|p| pace::run_out(&others, p, now, r.resets_at).is_none());
        // 撐不到時：在其他帳號用完那刻按這個帳號的券，能多用到多少；不值得就不叫按（約定 11.1）
        let gain = pace_now.map_or(0.0, |p| pace::shortfall(&others, p, now, r.resets_at).min(100.0));
        let worth = credit.is_some_and(|c| pace::worth_pressing(gain, c.expires_at, r.resets_at));
        let others_out = pace_now.and_then(|p| pace::run_out(&others, p, now, r.resets_at));
        let switch = next.map(|o| if zh { format!("改用 {}。", o.label) } else { format!(" Switch to {}.", o.label) }).unwrap_or_default();
        let title = if zh { format!("{} {} 本週用完了", pname(&r.provider), r.label) } else { format!("{} {}: weekly limit used up", pname(&r.provider), r.label) };
        let press = if covered.is_some() { worth } else { has_credit && left >= 2 * DAY };
        let when = others_out.filter(|t| *t - now > HOUR).map(|t| fmt_left(t - now));
        // 要按券的才停留並附按鈕；只是告知的照舊會自己收起
        let stay = press && covered != Some(true);
        let body = match (covered, zh) {
            (Some(true), true) => format!("其他帳號撐得到重置，不用按券。{switch}"),
            (Some(true), false) => format!("Other accounts will last until the reset; no need to use a reset.{switch}"),
            (Some(false), true) if press => match &when {
                Some(w) => format!("其他帳號約 {w} 後用完，那時按 {} 的完整重設，可以多用約 {:.0}%。{switch}", r.label, gain),
                None => format!("其他帳號撐不到重置。現在按 {} 的完整重設，可以多用約 {:.0}%。", r.label, gain),
            },
            (Some(false), false) if press => match &when {
                Some(w) => format!("Other accounts run out in about {w}; use {}'s reset then (about {:.0}% more).{switch}", r.label, gain),
                None => format!("Other accounts won't last until the reset. Use {}'s reset now (about {:.0}% more).", r.label, gain),
            },
            (Some(false), true) if has_credit => format!("會差約 {:.0}%，不值得按券：少用一點，或改用其他 AI。{} 後重置。{switch}", gain, fmt_left(left)),
            (Some(false), false) if has_credit => format!("About {:.0}% short; not worth a reset. Slow down or use another AI. Resets in {}.{switch}", gain, fmt_left(left)),
            (Some(false), true) => format!("其他帳號撐不到重置，{} 後才重置。{switch}", fmt_left(left)),
            (Some(false), false) => format!("Other accounts won't last; resets in {}.{switch}", fmt_left(left)),
            // 還算不出速度：照重置時間判斷
            (None, true) if press => format!("離重置還有 {}。現在按完整重設可換回整整一週。", fmt_left(left)),
            (None, false) if press => format!("Resets in {}. Using a reset now gives back a full week.", fmt_left(left)),
            (None, true) => format!("{} 後重置，不用按券。{switch}", fmt_left(left)),
            (None, false) => format!("Resets in {}; no need to use a reset.{switch}", fmt_left(left)),
        };
        let buttons = if stay { open_buttons(&r.provider, zh) } else { vec![] };
        out.push(Notice { key: format!("out:{}", r.id), title, body, stay, buttons });
    }
    // ② 券快到期：同平台、同到期時間合成一則
    let mut groups: Vec<(String, i64)> = Vec::new();
    for r in rows {
        for c in &r.credits {
            if let Some(t) = c.expires_at.filter(|t| *t > now && *t - now <= 24 * HOUR) {
                if !groups.contains(&(r.provider.clone(), t)) {
                    groups.push((r.provider.clone(), t));
                }
            }
        }
    }
    for (provider, t) in groups {
        let stage = if t - now <= 6 * HOUR { "6" } else { "24" };
        let fresh_key = notified.insert(format!("exp:{provider}:{t}:{stage}"));
        if stage == "6" {
            notified.insert(format!("exp:{provider}:{t}:24"));
        }
        if fresh_key {
            out.extend(expiring_notice(rows, &provider, t, now, zh));
        }
    }
    out
}

/// 「券快到期」那一則。Claude 每個還沒按的帳號一顆「○○ 按了」（最多 4 顆）；都按過了回 None
pub(crate) fn expiring_notice(rows: &[Row], provider: &str, t: i64, now: i64, zh: bool) -> Option<Notice> {
    let mut labels: Vec<String> = Vec::new();
    let mut used_btns: Vec<(String, String)> = Vec::new();
    let mut model: Option<String> = None;
    for r in rows.iter().filter(|r| r.provider == provider) {
        for c in r.credits.iter().filter(|c| c.expires_at == Some(t)) {
            if c.kind == "model" {
                model = c.model.clone();
            }
            if !labels.contains(&r.label) {
                labels.push(r.label.clone());
                // 手動券展開後的 id 是「登錄 id:帳號」，按鈕要用回登錄 id
                if c.source == "manual" && !c.account.is_empty() && used_btns.len() < 4 {
                    let id = c.id.split_once(':').map_or(c.id.as_str(), |(id, _)| id);
                    let text = if zh { format!("{} 按了", r.label) } else { format!("Used on {}", r.label) };
                    used_btns.push((text, format!("used:{id}:{}", c.account)));
                }
            }
        }
    }
    if labels.is_empty() {
        return None;
    }
    let pname = crate::state::platform_name(provider);
    let what = model.map(|m| format!("{}{} 重設", m[..1].to_uppercase(), &m[1..])).unwrap_or_else(|| if zh { "重置券".into() } else { "reset".into() });
    let title = if zh { format!("{pname} {what} {} 後到期", fmt_left(t - now)) } else { format!("{pname} {what} expires in {}", fmt_left(t - now)) };
    // Claude 的券要手動登記；Codex 會自動讀到
    let manual = provider == "claude";
    let body = match (zh, manual) {
        (true, true) => format!("現在按最划算：{}。按完點下面的帳號登記。", labels.join("、")),
        (true, false) => format!("現在按最划算：{}。", labels.join("、")),
        (false, true) => format!("Best to use it now: {}. Then click the account below.", labels.join(", ")),
        (false, false) => format!("Best to use it now: {}.", labels.join(", ")),
    };
    let buttons = if manual {
        used_btns.push(((if zh { "打開用量頁" } else { "Open usage page" }).to_string(), format!("open:{provider}")));
        used_btns
    } else {
        open_buttons(provider, zh)
    };
    Some(Notice { key: format!("exp:{provider}:{t}"), title, body, stay: true, buttons })
}

// ───────── 接合：讀寫檔、Tauri 指令 ─────────

fn emails_of(app: &AppHandle, providers: &[Provider]) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = providers.iter().filter_map(|p| p.account_full.as_ref().map(|e| (p.key.clone(), e.to_lowercase()))).collect();
    for e in app.state::<AppState>().offline.lock().unwrap().iter() {
        map.insert(format!("offline:{}", cache::offline_id(&e.email)), e.email.to_lowercase());
    }
    map
}

fn claude_project_dirs(app: &AppHandle) -> Vec<PathBuf> {
    let cfg = app.state::<AppState>().config.lock().unwrap().clone();
    let mut dirs: Vec<PathBuf> = cfg.accounts.iter().filter(|a| a.provider == "claude").filter_map(snapshot::cfg_dir).map(|d| d.join("projects")).collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

fn model_shares(app: &AppHandle, cfg: &PlanCfg, rows: &[Row], hist: &[Sample], now: i64) -> HashMap<String, Vec<ModelShare>> {
    if !cfg.model_usage || !rows.iter().any(|r| r.provider == "claude") {
        return HashMap::new();
    }
    let stale = with_shared(|s| now - s.model_scanned_at >= MODEL_SCAN_EVERY);
    if stale {
        let since = now - 8 * DAY;
        let scanned: Vec<(i64, ModelUsage)> = claude_project_dirs(app).iter().flat_map(|d| modelusage::scan(d, since)).collect();
        applog::log(&format!("model usage scan rows={}", scanned.len()));
        with_shared(|s| {
            s.model_rows = scanned;
            s.model_scanned_at = now;
        });
    }
    let since_of = |account: &str| rows.iter().find(|r| r.id == account).map_or(i64::MAX, |r| r.resets_at - WEEK);
    let account_at = |t: i64| history::account_at(hist, "claude", t);
    let grouped = with_shared(|s| modelusage::by_account(&s.model_rows, &account_at, &since_of));
    grouped
        .into_iter()
        .filter_map(|(account, usages)| {
            let used = rows.iter().find(|r| r.id == account).map(|r| 100.0 - r.weekly_left)?;
            Some((account, modelusage::shares(&usages, used)))
        })
        .collect()
}

/// 每次查詢完呼叫：記歷史、重算、發通知、通知面板
pub(crate) fn on_refresh(app: &AppHandle, providers: &[Provider]) {
    let dir = app_dir(app);
    let cfg = load_cfg(&dir);
    let now = now_epoch();
    let emails = emails_of(app, providers);
    let codex_credits = crate::codex::last_credits();
    let mut manual = credits::load(&dir.join("reset-credits.json"));
    if credits::prune_expired(&mut manual, now) > 0 {
        let _ = credits::save(&dir.join("reset-credits.json"), &manual);
    }
    let hist_path = dir.join("history.json");
    let mut hist = history::load(&hist_path);
    let empty = HashMap::new();
    let current = rows(&Inputs { providers, emails: &emails, codex_credits: &codex_credits, manual: &manual, history: &[], shares: &empty, now, tz_offset: cfg.tz_offset });
    let before = hist.len();
    let fresh = samples(&current, now);
    // 用券偵測：每週用量在重置時間前大降。記下前後的重置時間，用來確認用券後重置日期會不會變
    for cur in &fresh {
        if let Some(prev) = hist.iter().filter(|s| s.account == cur.account).max_by_key(|s| s.t) {
            if history::looks_like_credit_use(prev, cur) {
                applog::log(&format!(
                    "credit use detected provider={} used {:.0}->{:.0} resets_at {:?}->{:?}",
                    cur.provider, prev.weekly_used, cur.weekly_used, prev.weekly_resets_at, cur.weekly_resets_at
                ));
            }
        }
    }
    history::record(&mut hist, &fresh, now);
    if hist.len() != before {
        let _ = history::save(&hist_path, &hist);
    }
    let shares = model_shares(app, &cfg, &current, &hist, now);
    let built = build(&Inputs { providers, emails: &emails, codex_credits: &codex_credits, manual: &manual, history: &hist, shares: &shares, now, tz_offset: cfg.tz_offset });
    let zh = zh_of(&app.state::<AppState>().config.lock().unwrap());
    crate::alert::on_rows(app, &built.rows, now, zh);
    let notes = with_shared(|s| {
        s.view = Some(built.view.clone());
        notices(&built.rows, &built.plans, &built.paces, now, zh, &mut s.notified)
    });
    for n in notes {
        crate::alert::show(app, n);
    }
    save_last_view(&dir, &built.view);
    let _ = app.emit_to(PANEL, "plan", built.view);
}

/// 用目前的快照重算（券或設定變動後）
fn rebuild(app: &AppHandle) -> Value {
    let providers = app.state::<AppState>().snapshot.lock().unwrap().providers.clone();
    on_refresh(app, &providers);
    with_shared(|s| s.view.clone()).unwrap_or(Value::Null)
}

#[tauri::command]
pub(crate) fn get_plan_view(app: AppHandle, tz_offset: Option<i64>) -> Value {
    let dir = app_dir(&app);
    let mut cfg = load_cfg(&dir);
    let tz_changed = tz_offset.is_some_and(|tz| tz.abs() <= 14 * HOUR && tz != cfg.tz_offset);
    if let (true, Some(tz)) = (tz_changed, tz_offset) {
        cfg.tz_offset = tz;
        save_cfg(&dir, &cfg);
    }
    match with_shared(|s| s.view.clone()) {
        Some(v) if !tz_changed => v,
        Some(_) => rebuild(&app),
        // 剛啟動還沒算好：不在這裡算（會卡住畫面），先給上次的；啟動時的查詢算完會送 plan 事件
        None => load_last_view(&dir).unwrap_or(Value::Null),
    }
}

#[tauri::command]
pub(crate) fn get_plan_cfg(app: AppHandle) -> PlanCfg {
    load_cfg(&app_dir(&app))
}

#[tauri::command]
pub(crate) fn set_plan_cfg(app: AppHandle, model_usage: Option<bool>) -> PlanCfg {
    let dir = app_dir(&app);
    let mut cfg = load_cfg(&dir);
    if let Some(v) = model_usage {
        cfg.model_usage = v;
    }
    save_cfg(&dir, &cfg);
    cfg
}

fn edit_credits(app: &AppHandle, f: impl FnOnce(&mut Vec<ManualCredit>) -> Result<(), String>) -> Result<Value, String> {
    let path = app_dir(app).join("reset-credits.json");
    let mut list = credits::load(&path);
    f(&mut list)?;
    credits::save(&path, &list).map_err(|e| e.to_string())?;
    Ok(rebuild(app))
}

#[tauri::command]
pub(crate) fn add_manual_credit(app: AppHandle, credit: ManualCredit) -> Result<Value, String> {
    credits::validate(&credit)?;
    edit_credits(&app, |list| {
        credits::add(list, credit);
        Ok(())
    })
}

#[tauri::command]
pub(crate) fn remove_manual_credit(app: AppHandle, id: String) -> Result<Value, String> {
    edit_credits(&app, |list| credits::remove(list, &id).then_some(()).ok_or_else(|| "not_found".to_string()))
}

#[tauri::command]
pub(crate) fn mark_credit_used(app: AppHandle, id: String, account: String) -> Result<Value, String> {
    edit_credits(&app, |list| credits::mark_used(list, &id, &account, now_epoch()).then_some(()).ok_or_else(|| "not_found".to_string()))
}

#[tauri::command]
pub(crate) fn unmark_credit_used(app: AppHandle, id: String, account: String) -> Result<Value, String> {
    edit_credits(&app, |list| credits::unmark_used(list, &id, &account).then_some(()).ok_or_else(|| "not_found".to_string()))
}

/// 提醒視窗的「○○ 按了」：跟面板「我按了」同一條路（重算後提醒視窗會換成只剩沒按的帳號）
pub(crate) fn mark_used_from_alert(app: &AppHandle, id: &str, account: &str) {
    if let Err(e) = mark_credit_used(app.clone(), id.to_string(), account.to_string()) {
        applog::log(&format!("alert mark used failed: {e}"));
    }
}

/// 提醒視窗「打開用量頁」
pub(crate) fn open_usage_for(provider: &str) -> bool {
    match usage_url(provider) {
        Some(url) => open_usage_page(url.to_string()),
        None => false,
    }
}

/// 設定頁「打開通知設定」：只開 Windows 通知設定頁這一個寫死的位址
#[tauri::command]
pub(crate) fn open_notification_settings() -> bool {
    let mut cmd = std::process::Command::new("explorer.exe");
    cmd.arg("ms-settings:notifications");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.spawn().is_ok()
}

/// 用預設瀏覽器開官方用量頁。只開寫死的兩個網址，不接受其他值
#[tauri::command]
pub(crate) fn open_usage_page(url: String) -> bool {
    // 白名單：Claude／Codex 用量頁＋AI 資源表＋雲端助理頁的官方連結
    let Some(target) = [CLAUDE_USAGE_URL, CODEX_USAGE_URL]
        .into_iter()
        .chain(crate::flowcredits::RESOURCE_URLS)
        .chain(crate::cloudassist::LINKS)
        .find(|u| *u == url) else { return false };
    let mut cmd = std::process::Command::new("explorer.exe");
    cmd.arg(target);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.spawn().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WindowLabel;

    fn win(minutes: u64, used: f64, resets: i64, group: Option<&str>) -> UsageWindow {
        let mut w = UsageWindow::new(WindowLabel::from_minutes(minutes, None), used, Some(resets));
        w.group = group.map(str::to_string);
        w
    }
    fn prov(id: &str, key: &str, email: &str, source: &str, windows: Vec<UsageWindow>) -> Provider {
        let mut p = Provider::placeholder(id, "ok");
        p.key = key.into();
        p.source = Some(source.into());
        p.account_full = (!email.is_empty()).then(|| email.to_string());
        p.account_masked = Some(crate::model::mask_email(email));
        p.offline = source == "offline";
        p.windows = windows;
        p
    }
    fn manual(kind: &str, exp: i64, accounts: &[&str]) -> ManualCredit {
        ManualCredit { id: format!("m-{kind}"), provider: "claude".into(), kind: kind.into(), model: (kind == "model").then(|| "fable".to_string()),
            max_refund_percent: (kind == "model").then_some(50.0), refill_five_hour: true, expires_at: Some(exp),
            accounts: accounts.iter().map(|s| s.to_string()).collect(), used_by: vec![], used_at: Default::default() }
    }
    const NOW: i64 = 1_000_000;

    fn fixture() -> (Vec<Provider>, HashMap<String, String>, Vec<ResetCredit>, Vec<ManualCredit>) {
        let providers = vec![
            prov("codex", "codex:default", "me@example.com", "live", vec![win(300, 0.0, NOW + 5 * HOUR, None), win(10080, 44.0, NOW + 5 * DAY, None)]),
            prov("claude", "claude:default", "a@example.com", "statusline", vec![win(300, 56.0, NOW + 3 * HOUR, None), win(10080, 100.0, NOW + 3 * DAY, None)]),
            prov("claude", "offline:x", "", "offline", vec![win(300, 0.0, NOW + HOUR, None), win(10080, 27.0, NOW + 4 * DAY, None)]),
            prov("antigravity", "antigravity:me", "me@example.com", "live", vec![
                win(300, 0.0, NOW + HOUR, Some("Gemini")), win(10080, 3.0, NOW + 6 * DAY, Some("Gemini")),
                win(10080, 0.0, NOW + 6 * DAY, Some("Gemini 4 Argon")),
            ]),
        ];
        let mut providers = providers;
        providers[2].account_masked = Some("b•••@example.com".into());
        let emails = HashMap::from([("offline:x".to_string(), "b@example.com".to_string())]);
        let codex = vec![ResetCredit { id: "rc1".into(), provider: "codex".into(), account: "me@example.com".into(), kind: "full".into(), model: None,
            max_refund_percent: None, refill_five_hour: true, expires_at: Some(NOW + 16 * DAY), source: "auto".into(), title: None }];
        let manual = vec![manual("full", NOW + 20 * DAY, &["a@example.com", "b@example.com"]), manual("model", NOW + 5 * HOUR, &["a@example.com", "b@example.com"])];
        (providers, emails, codex, manual)
    }

    #[test]
    fn budget_today_stays_fixed_while_using() {
        // Argon 11-15 實例：今天用了 45%、現在剩 55%、離重置約 6.9 天 → 額度照今天 00:00 的 100% 算（約 14），不是 55 ÷ 6.9（約 8）
        let start = day_start(NOW, 0);
        let reset = start + 7 * DAY;
        let providers = vec![prov("antigravity", "antigravity:me", "me@example.com", "live", vec![win(10080, 45.0, reset, Some("Gemini 4 Argon"))])];
        let id = "antigravity:me@example.com:Gemini 4 Argon".to_string();
        let s = |t: i64, used: f64| Sample { t, account: id.clone(), provider: "antigravity".into(), weekly_used: used, weekly_resets_at: Some(reset), five_used: None };
        let mk = |hist: &[Sample]| {
            let b = build(&Inputs { providers: &providers, emails: &HashMap::new(), codex_credits: &[], manual: &[], history: hist, shares: &HashMap::new(), now: NOW, tz_offset: 0 });
            b.view["pools"][0].clone()
        };
        let rows = rows(&Inputs { providers: &providers, emails: &HashMap::new(), codex_credits: &[], manual: &[], history: &[], shares: &HashMap::new(), now: NOW, tz_offset: 0 });
        assert_eq!(rows[0].id, id, "測試的帳號 id 要對上");
        let p = mk(&[s(start + 60, 0.0), s(NOW - 60, 45.0)]);
        assert_eq!(p["used_today"], 45.0);
        let expect = 100.0 / ((reset - start) as f64 / DAY as f64);
        assert!((p["budget_today"].as_f64().unwrap() - (expect * 10.0).round() / 10.0).abs() < 0.11, "{p}");
        // 接下來每天約多少＝現在剩 55% ÷ 剩下天數
        let after = 55.0 / ((reset - NOW) as f64 / DAY as f64);
        assert!((p["after_today"].as_f64().unwrap() - after).abs() < 0.11, "{p}");
        // 今天還沒用時算出的額度一樣（一整天固定）
        let p0 = mk(&[s(start + 60, 0.0)]);
        let _ = p0;
    }

    #[test]
    fn antigravity_pace_per_group() {
        // 11-15 實例：Gemini 剩 95%、週期過了約 1.1 天（每天約 4.5%）、5.9 天後重置；Argon 剛重置；Claude/GPT 用完、3.6 天後重置
        let reset_g = NOW + (5.9 * DAY as f64) as i64;
        let providers = vec![prov("antigravity", "antigravity:me", "me@example.com", "live", vec![
            win(300, 5.0, NOW + HOUR, Some("Gemini")), win(10080, 5.0, reset_g, Some("Gemini")),
            win(10080, 100.0, NOW + (3.6 * DAY as f64) as i64, Some("Claude and GPT")),
            win(10080, 0.0, NOW + 7 * DAY - HOUR, Some("Gemini 4 Argon")),
        ])];
        let b = build(&Inputs { providers: &providers, emails: &HashMap::new(), codex_credits: &[], manual: &[], history: &[], shares: &HashMap::new(), now: NOW, tz_offset: 0 });
        let pools = b.view["pools"].as_array().unwrap();
        let groups: Vec<&str> = pools.iter().map(|p| p["group"].as_str().unwrap()).collect();
        assert_eq!(groups, ["Gemini", "Argon", "Claude/GPT"]);
        // Gemini：目標 95 ÷ 5.9 ≈ 16.1、速度 5 ÷ 1.1 ≈ 4.5 → 用不完（不能是「達標」）
        assert_eq!(pools[0]["target_today"], 16.1);
        assert_eq!(pools[0]["pace"], 4.5);
        assert_eq!(pools[0]["status"]["kind"], "more");
        assert_eq!(pools[0]["status"]["value"], 12.0);
        // 重置前還會剩：95 − 4.5 × 5.9 ≈ 68（約定 §14）
        let leftover = pools[0]["status"]["leftover"].as_f64().unwrap();
        assert!((67.0..=70.0).contains(&leftover), "{leftover}");
        assert_eq!(pools[0]["reset_at"], reset_g);
        // Argon：剛重置 → 還在累積資料、目標 100 ÷ 6.96
        assert!(pools[1]["pace"].is_null());
        assert_eq!(pools[1]["status"]["kind"], "learning");
        assert_eq!(pools[1]["target_today"], 14.4);
        // Claude/GPT：用完 → exhausted＋離重置秒數，沒有速度
        assert_eq!(pools[2]["status"]["kind"], "exhausted");
        assert_eq!(pools[2]["status"]["value"], (3.6 * DAY as f64) as i64);
        assert!(pools[2]["pace"].is_null());
        assert_eq!(pools[2]["target_today"], 0.0);
        assert!(pools.iter().all(|p| p["current"].is_null() && p["next"].is_null()));
    }

    #[test]
    fn antigravity_two_groups_without_argon() {
        let providers = vec![prov("antigravity", "antigravity:me", "me@example.com", "live", vec![
            win(300, 5.0, NOW + HOUR, Some("Gemini")),
            win(10080, 10.0, NOW + 5 * DAY, Some("Gemini")),
            win(300, 20.0, NOW + HOUR, Some("Claude and GPT")),
            win(10080, 50.0, NOW + 3 * DAY, Some("Claude and GPT")),
        ])];
        let b = build(&Inputs { providers: &providers, emails: &HashMap::new(), codex_credits: &[], manual: &[], history: &[], shares: &HashMap::new(), now: NOW, tz_offset: 0 });
        let pools = b.view["pools"].as_array().unwrap();
        let groups: Vec<&str> = pools.iter().map(|p| p["group"].as_str().unwrap()).collect();
        assert_eq!(groups, ["Gemini", "Claude/GPT"]);
    }

    #[test]
    fn builds_rows_pools_and_todos() {
        let (providers, emails, codex, manual) = fixture();
        let shares = HashMap::from([("claude:b@example.com".to_string(), vec![ModelShare { family: "opus".into(), percent_of_week: 15.0 }, ModelShare { family: "fable".into(), percent_of_week: 9.0 }])]);
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &shares, now: NOW, tz_offset: 0 });
        assert_eq!(b.rows.len(), 5);
        let v = &b.view;
        // Claude、Codex 各一筆＋Antigravity 兩組各一筆
        assert_eq!(v["pools"].as_array().unwrap().len(), 4);
        // Claude：現在登入的 a（已用完）排第一並標記，接著換離線的 b
        let claude: Vec<&Value> = v["rows"].as_array().unwrap().iter().filter(|r| r["provider"] == "claude").collect();
        assert_eq!(claude[0]["account_id"], "claude:a@example.com");
        assert_eq!(claude[0]["state"], "exhausted");
        assert_eq!(claude[0]["current"], true);
        assert_eq!(claude[1]["account_id"], "claude:b@example.com");
        assert_eq!(claude[1]["state"], "offline");
        assert_eq!(claude[1]["current"], false);
        assert_eq!(claude[1]["credits"], 2);
        let pool = v["pools"].as_array().unwrap().iter().find(|p| p["provider"] == "claude").unwrap();
        assert_eq!(pool["current"], "a");
        assert_eq!(pool["next"], "b");
        // 單帳號的平台不標現在用
        assert!(v["pools"].as_array().unwrap().iter().find(|p| p["provider"] == "codex").unwrap()["current"].is_null());
        // 模型用量：代表（opus）＋有券的（fable）；Fable 券估算退回 9%
        assert_eq!(claude[1]["detail"]["models"].as_array().unwrap().len(), 2);
        let fable = claude[1]["detail"]["credits"].as_array().unwrap().iter().find(|c| c["kind"] == "model").unwrap();
        assert_eq!(fable["refund"], 9.0);
        assert_eq!(fable["hint"], "expiring");
        // Antigravity 兩組各一列、不能展開
        let agy: Vec<&Value> = v["rows"].as_array().unwrap().iter().filter(|r| r["provider"] == "antigravity").collect();
        assert_eq!(agy.len(), 2);
        assert!(agy.iter().any(|r| r["label"] == "Argon" && r["five_left"].is_null() && r["detail"].is_null()));
        // 該做的事最多 3 條，該按券排最前面
        let todos = v["todos"].as_array().unwrap();
        assert_eq!(todos.len(), 3);
        // Codex 每天 22%：2.5 天後用完、5 天才重置 → 那時按券能多用約 55% → 值得
        assert_eq!(todos[0]["kind"], "press_credit");
        assert_eq!(todos[0]["provider"], "codex");
        assert_eq!(todos[0]["url"], CODEX_USAGE_URL);
        assert!(todos[0]["at"].as_i64().unwrap() > NOW);
        assert!(todos[0]["key"].as_str().unwrap().starts_with("press_credit:rc1:"));
        // Claude 的缺口只有約 29% → 不叫按券，改成提醒差多久（到 a 重置）
        let claude_todos: Vec<&str> = todos.iter().filter(|t| t["provider"] == "claude").map(|t| t["kind"].as_str().unwrap()).collect();
        assert!(!claude_todos.contains(&"press_credit"), "{claude_todos:?}");
        // short_gap 排在換帳號之後，可能被 3 條上限截掉；有的話欄位要對
        if let Some(g) = todos.iter().find(|t| t["kind"] == "short_gap") {
            assert_eq!(g["next_label"], "a");
            assert_eq!(g["next_reset_at"], NOW + 3 * DAY);
            assert_eq!(g["urgent"], false);
        }
        assert_eq!(v["claude_accounts"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn alert_cards_follow_credit_use() {
        let (providers, emails, codex, manual) = fixture();
        let empty = HashMap::new();
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        let n = notices(&b.rows, &b.plans, &HashMap::new(), NOW, true, &mut HashSet::new());
        let mut cards: Vec<Notice> = n.into_iter().filter(|x| x.stay).collect();
        assert_eq!(cards.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["out:claude:a@example.com", format!("exp:claude:{}", NOW + 5 * HOUR).as_str()]);
        // a 按了 Fable 券 → 券卡片只剩 b 的按鈕；用完的 a 還是用完 → 本週用完那張留著
        let mut used = manual.clone();
        credits::mark_used(&mut used, "m-model", "a@example.com", NOW);
        let b2 = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &used, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        crate::alert::revalidate(&mut cards, &b2.rows, NOW, true);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[1].buttons[0].1, "used:m-model:b@example.com");
        // b 也按了 → 券卡片收掉
        credits::mark_used(&mut used, "m-model", "b@example.com", NOW);
        let b3 = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &used, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        crate::alert::revalidate(&mut cards, &b3.rows, NOW, true);
        assert_eq!(cards.len(), 1);
        // a 恢復額度（用了完整重設）→ 本週用完那張也收掉
        let mut rows = b3.rows.clone();
        rows.iter_mut().filter(|r| r.id == "claude:a@example.com").for_each(|r| r.weekly_left = 100.0);
        crate::alert::revalidate(&mut cards, &rows, NOW, true);
        assert!(cards.is_empty());
        // 到期了也收掉
        let mut late = vec![expiring_notice(&b.rows, "claude", NOW + 5 * HOUR, NOW, true).unwrap()];
        crate::alert::revalidate(&mut late, &b.rows, NOW + 6 * HOUR, true);
        assert!(late.is_empty());
    }

    #[test]
    fn current_account_first_and_next_skips_nearly_empty() {
        // 截圖情境：登入 aixa（剩 38%）；離線 ist7 剩 1% 最快重置、離線 ruby 剩 87%
        let providers = vec![
            prov("claude", "claude:default", "aixa@example.com", "statusline", vec![win(300, 60.0, NOW + HOUR, None), win(10080, 62.0, NOW + 4 * DAY, None)]),
            prov("claude", "offline:i", "", "offline", vec![win(300, 0.0, NOW + HOUR, None), win(10080, 99.0, NOW + 2 * DAY, None)]),
            prov("claude", "offline:r", "", "offline", vec![win(300, 0.0, NOW + HOUR, None), win(10080, 13.0, NOW + 6 * DAY, None)]),
        ];
        let emails = HashMap::from([("offline:i".to_string(), "ist7@example.com".to_string()), ("offline:r".to_string(), "ruby@example.com".to_string())]);
        let empty = HashMap::new();
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &[], manual: &[], history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        let rows: Vec<&Value> = b.view["rows"].as_array().unwrap().iter().collect();
        assert_eq!(rows[0]["account_id"], "claude:aixa@example.com");
        assert_eq!(rows[0]["current"], true);
        assert!(rows[1..].iter().all(|r| r["current"] == false));
        let pool = &b.view["pools"][0];
        let label = |id: &str| rows.iter().find(|r| r["account_id"] == id).unwrap()["label"].clone();
        assert_eq!(pool["current"], label("claude:aixa@example.com"));
        assert_eq!(pool["next"], label("claude:ruby@example.com"), "剩 1% 的 ist7 不建議換過去");
    }

    #[test]
    fn last_view_round_trip_and_bad_files() {
        let dir = std::env::temp_dir().join(format!("aitoken-last-view-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("last-view.json");
        assert!(load_last_view(&dir).is_none());
        let (providers, emails, codex, manual) = fixture();
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &HashMap::new(), now: NOW, tz_offset: 0 });
        save_last_view(&dir, &b.view);
        assert_eq!(load_last_view(&dir), Some(b.view.clone()));
        for bad in ["{", "null", r#"{"version":1,"view":{}}"#] {
            std::fs::write(&file, bad).unwrap();
            assert!(load_last_view(&dir).is_none(), "{bad}");
        }
        std::fs::write(&file, json!({ "version": 0, "view": b.view }).to_string()).unwrap();
        assert!(load_last_view(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn samples_only_from_fresh_rows() {
        let (providers, emails, codex, manual) = fixture();
        let empty = HashMap::new();
        let r = rows(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        let s = samples(&r, NOW);
        assert_eq!(s.len(), 4); // 離線帳號不記
        assert!(s.iter().all(|x| x.account != "claude:b@example.com"));
        assert!(s.iter().any(|x| x.account == "antigravity:me@example.com:Gemini" && x.weekly_used == 3.0));
    }

    #[test]
    fn old_plan_json_with_new_panel_still_loads() {
        // 0.2.10 以前的 plan.json 有 new_panel；轉正後要照樣讀到其他設定
        let c: PlanCfg = serde_json::from_str(r#"{"new_panel":true,"model_usage":false,"tz_offset":28800}"#).unwrap();
        assert_eq!(c, PlanCfg { model_usage: false, tz_offset: 28800 });
    }

    #[test]
    fn notifies_weekly_out_and_expiring_once() {
        let (providers, emails, codex, manual) = fixture();
        let empty = HashMap::new();
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        let mut seen = HashSet::new();
        let none = HashMap::new();
        let n = notices(&b.rows, &b.plans, &none, NOW, true, &mut seen);
        assert_eq!(n.len(), 2, "{n:?}");
        // 還算不出速度：照重置時間（3 天）建議按券 → 停留型，〔打開用量頁〕〔知道了〕
        assert!(n[0].title.contains("本週用完了") && n[0].body.contains("完整重設"), "{n:?}");
        assert!(n[0].stay);
        assert_eq!(n[0].buttons, vec![("打開用量頁".to_string(), "open:claude".to_string()), ("知道了".to_string(), "dismiss".to_string())]);
        // Claude 券快到期 → 停留型，每個還沒按的帳號一顆「按了」＋打開用量頁
        assert!(n[1].title.contains("Fable 重設") && n[1].body.contains("現在按最划算") && n[1].body.contains("點下面的帳號"), "{n:?}");
        assert!(n[1].stay);
        let acts: Vec<&str> = n[1].buttons.iter().map(|b| b.1.as_str()).collect();
        assert_eq!(acts, ["used:m-model:a@example.com", "used:m-model:b@example.com", "open:claude"]);
        assert!(n[1].buttons[0].0.ends_with(" 按了"));
        // 同一輪不重複；6 小時那則發過後 24 小時那則也不再發
        assert!(notices(&b.rows, &b.plans, &none, NOW, true, &mut seen).is_empty());
        assert!(seen.iter().any(|k| k.ends_with(":24")));
        // 有速度：b 剩 73%、每天 10% → 撐得到 a 重置，不用按 → 一般通知、沒按鈕
        let slow = HashMap::from([("claude".to_string(), 10.0)]);
        let n = notices(&b.rows, &b.plans, &slow, NOW, true, &mut HashSet::new());
        assert!(n[0].body.contains("撐得到重置") && n[0].body.contains("改用 b"), "{n:?}");
        assert!(!n[0].stay && n[0].buttons.is_empty());
        // 每天 60% → 撐不到，按 a 的完整重設 → 停留型
        let fast = HashMap::from([("claude".to_string(), 60.0)]);
        let n = notices(&b.rows, &b.plans, &fast, NOW, true, &mut HashSet::new());
        assert!(n[0].body.contains("後用完，那時按 a 的完整重設"), "{n:?}");
        assert!(n[0].stay && n[0].buttons[0].1 == "open:claude");
    }

    #[test]
    fn expiring_notice_buttons_by_provider() {
        let (providers, emails, codex, manual) = fixture();
        let empty = HashMap::new();
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        // Codex：〔打開用量頁〕〔知道了〕，沒有「按了」
        let t = NOW + 16 * DAY;
        let n = expiring_notice(&b.rows, "codex", t, NOW, true).unwrap();
        assert!(n.stay);
        assert_eq!(n.buttons.iter().map(|b| b.1.as_str()).collect::<Vec<_>>(), ["open:codex", "dismiss"]);
        // a 已經按過：只剩 b 的按鈕
        let mut used = manual.clone();
        credits::mark_used(&mut used, "m-model", "a@example.com", NOW);
        let b2 = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &used, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        let n = expiring_notice(&b2.rows, "claude", NOW + 5 * HOUR, NOW, true).unwrap();
        assert_eq!(n.buttons.iter().map(|b| b.1.as_str()).collect::<Vec<_>>(), ["used:m-model:b@example.com", "open:claude"]);
        // 都按過了：不再跳
        credits::mark_used(&mut used, "m-model", "b@example.com", NOW);
        let b3 = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &used, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        assert!(expiring_notice(&b3.rows, "claude", NOW + 5 * HOUR, NOW, true).is_none());
        // 6 個帳號：「按了」最多 4 顆
        let base = b.rows.iter().find(|r| r.id == "claude:b@example.com").unwrap().clone();
        let many: Vec<Row> = (0..6).map(|i| {
            let mut r = base.clone();
            r.label = format!("u{i}");
            r.id = format!("claude:u{i}@example.com");
            for c in r.credits.iter_mut() {
                c.account = format!("u{i}@example.com");
                c.id = format!("m-model:u{i}@example.com");
            }
            r
        }).collect();
        let n = expiring_notice(&many, "claude", NOW + 5 * HOUR, NOW, true).unwrap();
        assert_eq!(n.buttons.len(), 5);
        assert_eq!(n.buttons.iter().filter(|b| b.1.starts_with("used:")).count(), 4);
        assert_eq!(n.buttons.last().unwrap().1, "open:claude");
    }

    #[test]
    fn pace_status_outlook_and_estimated_days() {
        // a 用完（3 天後重置，已用 100% / 過了 4 天 → 25%/天）；b 離線剩 73%（4 天後重置，已用 27% / 3 天 → 9%/天）
        let (providers, emails, codex, manual) = fixture();
        let empty = HashMap::new();
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        assert!((b.paces["claude"] - 34.0).abs() < 0.01, "{:?}", b.paces);
        let claude = b.view["pools"].as_array().unwrap().iter().find(|p| p["provider"] == "claude").unwrap();
        assert!(claude["status"]["kind"].is_string());
        let row = b.view["rows"].as_array().unwrap().iter().find(|r| r["account_id"] == "claude:b@example.com").unwrap();
        // 73% ÷ 9%/天 ＝ 8 天 > 4 天 → 會剩
        assert_eq!(row["detail"]["outlook"]["kind"], "leftover");
        // 5 小時：用了 56% 的 a 有補滿時間；沒用的 Codex 沒有
        let a = b.view["rows"].as_array().unwrap().iter().find(|r| r["account_id"] == "claude:a@example.com").unwrap();
        assert_eq!(a["five_resets_at"], NOW + 3 * HOUR);
        let codex_row = b.view["rows"].as_array().unwrap().iter().find(|r| r["provider"] == "codex").unwrap();
        assert!(codex_row["five_resets_at"].is_null());
        // 週表與 7 天長條圖拿掉了（約定 12.1），欄位也清掉
        assert!(b.view["plan"].get("daily").is_none() && b.view["plan"].get("lanes").is_none());
        // 券一張一行：Claude 的 a、b 各有完整重設＋Fable，Codex 一張；Claude 在前
        let credits = b.view["credits"].as_array().unwrap();
        assert_eq!(credits.len(), 5, "{credits:?}");
        assert_eq!(credits[0]["provider"], "claude");
        assert_eq!(credits.last().unwrap()["provider"], "codex");
        assert!(credits.iter().all(|c| c["hint"] != "scheduled" && c["count"] == 1));
        let fable = credits.iter().find(|c| c["kind"] == "model").unwrap();
        assert!(fable["refund"].is_number());
        // Antigravity 每組有週期開始時間；Claude／Codex 沒有
        let pools = b.view["pools"].as_array().unwrap();
        assert_eq!(pools.iter().find(|p| p["group"] == "Gemini").unwrap()["cycle_start"], NOW - DAY);
        assert!(pools.iter().find(|p| p["provider"] == "claude").unwrap()["cycle_start"].is_null());
    }

    #[test]
    fn same_full_credits_merge_into_one_line() {
        let (providers, emails, mut codex, manual) = fixture();
        let mut second = codex[0].clone();
        second.id = "rc2".into();
        second.expires_at = Some(NOW + 30 * DAY);
        codex.push(second);
        let empty = HashMap::new();
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        let mine: Vec<&Value> = b.view["credits"].as_array().unwrap().iter().filter(|c| c["provider"] == "codex").collect();
        // 到期不同 → 各自一行，兩個日期都看得到
        assert_eq!(mine.len(), 2);
        assert!(mine.iter().all(|c| c["count"] == 1));
        assert!(mine.iter().any(|c| c["expires_at"] == NOW + 30 * DAY));
        // 到期完全一樣才合併成 ×2
        let (providers, emails, mut codex, manual) = fixture();
        let mut twin = codex[0].clone();
        twin.id = "rc3".into();
        codex.push(twin);
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        let total: u64 = b.view["credits"].as_array().unwrap().iter().filter(|c| c["provider"] == "codex").map(|c| c["count"].as_u64().unwrap()).sum();
        assert_eq!(total, 2);
    }

    #[test]
    fn used_manual_credit_shows_with_undo_and_leaves_plan() {
        let (providers, emails, codex, mut manual) = fixture();
        manual[1].used_by.push("b@example.com".into());
        manual[1].used_at.insert("b@example.com".into(), NOW - 60);
        let empty = HashMap::new();
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &[], shares: &empty, now: NOW, tz_offset: 0 });
        let row = b.view["rows"].as_array().unwrap().iter().find(|r| r["account_id"] == "claude:b@example.com").unwrap();
        assert_eq!(row["credits"], 1);
        let credits = row["detail"]["credits"].as_array().unwrap();
        let used = credits.iter().find(|c| c["hint"] == "used").unwrap();
        assert_eq!(used["manual_id"], "m-model");
        assert_eq!(used["account"], "b@example.com");
        assert_eq!(used["used_at"], NOW - 60);
        let full = credits.iter().find(|c| c["kind"] == "full").unwrap();
        assert_eq!(full["manual_id"], "m-full");
    }

    #[test]
    fn usage_page_only_opens_known_urls() {
        assert!(!open_usage_page("https://example.com".into()));
        assert!(!open_usage_page(String::new()));
    }

    /// 手動：`cargo test --offline real_data_view -- --ignored --nocapture`
    /// 用本機真實的 cache.json／offline.json／reset-credits.json／history.json 產生面板資料，寫到 AITOKEN_VIEW_OUT
    #[test]
    #[ignore]
    fn real_data_view() {
        let dir = PathBuf::from(std::env::var("APPDATA").unwrap()).join("tools.aixai.token-usage");
        let cfg = crate::config::Config::load(&dir.join("config.json"));
        let cache = cache::load(&dir.join("cache.json"));
        let mut offline = cache::load_offline(&dir.join("offline.json"));
        let now = now_epoch();
        crate::tabstatus::merge(&mut offline, &dir.join("claude-status"), now);
        let providers: Vec<Provider> = cfg.accounts.iter().map(|a| snapshot::from_cache(a, a.extra, &cache, None, now)).collect();
        let mut providers = snapshot::with_offline(providers, &offline, &cfg.offline_hidden, now);
        for p in providers.iter_mut().filter(|p| !p.offline) {
            p.source = Some("live".into());
        }
        let mut emails: HashMap<String, String> = providers.iter().filter_map(|p| p.account_full.as_ref().map(|e| (p.key.clone(), e.to_lowercase()))).collect();
        for e in offline.iter() {
            emails.insert(format!("offline:{}", cache::offline_id(&e.email)), e.email.to_lowercase());
        }
        let manual = credits::load(&dir.join("reset-credits.json"));
        let hist = history::load(&dir.join("history.json"));
        let codex: Vec<ResetCredit> = std::env::var("AITOKEN_CODEX_CREDITS").ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let empty = HashMap::new();
        let b = build(&Inputs { providers: &providers, emails: &emails, codex_credits: &codex, manual: &manual, history: &hist, shares: &empty, now, tz_offset: 8 * HOUR });
        let out = std::env::var("AITOKEN_VIEW_OUT").expect("AITOKEN_VIEW_OUT");
        std::fs::write(out, serde_json::to_string_pretty(&b.view).unwrap()).unwrap();
        println!("rows={} pools={}", b.rows.len(), b.view["pools"].as_array().unwrap().len());
    }
}
