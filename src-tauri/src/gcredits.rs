//! Google 抵免額計算、同步狀態及提醒。
//! 計算部分是純函式（日期由呼叫端傳入），方便用 §0 fixture 測試。
use crate::gbilling::{self, BillingRow, SyncError};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::{AppHandle, Manager};

// 依 TASK-031 §0 與 TASK-031C（2026-11-30 實測）：
// 抵免額發放後約 12 個月到期、GCP 全部服務共用；匯出表沒有發放日／到期日／原始金額，
// 沒用過的抵免額也不會出現。所以不推到期日；剩多少一律以美元算（12-04）：
// 每筆固定 US$10，已扣的台幣用「該列自己的」帳單匯率換回美元。
const GEMINI_SERVICE: &str = "Gemini API";
const MONTHLY_CREDIT_TYPE: &str = "PROMOTION";
const MONTHLY_CREDIT_MARKER: &str = "CREDIT_TYPE_MONTHLY";
/// AI Pro 每月抵免額（美元）；匯出表沒有總額，只能寫死
const GRANT_USD: f64 = 10.0;
const GRANT_LABEL: &str = "Google AI Pro";
const DAILY_SYNC_SECONDS: i64 = 86_400;
const STALE_ALERT_SECONDS: i64 = 3 * 86_400;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Grant {
    pub label: String,
    /// 舊版存檔欄位；TASK-031C 起不再推算到期日
    #[serde(default)]
    pub expires: String,
    pub left: f64,
    #[serde(default)]
    pub total: f64,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub month: String,
}

/// google-credits.json（不含 token）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Store {
    table: Option<String>,
    grants: Vec<Grant>,
    currency: String,
    rate: f64,
    month_used: f64,
    month_used_gemini: f64,
    synced_through: Option<String>,
    last_sync: Option<i64>,
    last_success: Option<i64>,
    /// 上次同步失敗原因：auth／api／network；成功或等資料是 None
    last_error: Option<String>,
    failed_days: u32,
    last_fail_date: Option<String>,
    state: String,
    alerted: Vec<String>,
}
impl Default for Store {
    fn default() -> Self {
        Self {
            table: None,
            grants: vec![],
            currency: "USD".into(),
            rate: 1.0,
            month_used: 0.0,
            month_used_gemini: 0.0,
            synced_through: None,
            last_sync: None,
            last_success: None,
            last_error: None,
            failed_days: 0,
            last_fail_date: None,
            state: String::new(),
            alerted: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct GCreditsView {
    enabled: bool,
    state: String,
    currency: String,
    total: f64,
    remaining: f64,
    estimated: bool,
    month_used: f64,
    /// 本月用量裡 Gemini API 佔多少
    month_used_gemini: f64,
    /// 本月用量的幣別（帳單原幣）；total／remaining／grants／today_extra 是 currency（美元）
    bill_currency: String,
    prepaid_left: Option<f64>,
    synced_through: Option<String>,
    today_extra: f64,
    failed_days: u32,
    last_sync: Option<i64>,
    last_error: Option<String>,
    has_table: bool,
    outlook: Outlook,
    grants: Vec<ViewGrant>,
}
// OnPrepaid／Paused 保留給約定 §4；匯出表沒有預付餘額，待有資料來源再開
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Outlook {
    Ok,
    OnPrepaid { prepaid_left: f64 },
    Paused,
    Waiting,
}
#[derive(Debug, Clone, Serialize)]
struct ViewGrant {
    label: String,
    /// 第一次出現在帳單的月份 "2026-11"
    since: String,
    left: f64,
}

/// 同步資料推出來的結果
#[derive(Debug, Clone, PartialEq)]
struct Inferred {
    grants: Vec<Grant>,
    currency: String,
    rate: f64,
    month_used: f64,
    month_used_gemini: f64,
    synced_through: Option<String>,
}

fn path(app: &AppHandle) -> Option<PathBuf> {
    // 測試時跟著 AITOKEN_DATA_DIR（同 config.rs），不碰真正的資料
    std::env::var_os("AITOKEN_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("tools.aixai.token-usage"))
        })
        .or_else(|| app.path().app_config_dir().ok())
        .map(|d| d.join("google-credits.json"))
}
fn spend_file() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("AItoken").join("gemini-spend.jsonl"))
}
fn load(p: &PathBuf) -> Store {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
fn save(p: &PathBuf, s: &Store) {
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(v) = serde_json::to_vec_pretty(s) {
        let _ = std::fs::write(p, v);
    }
}
fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}
fn local_today() -> NaiveDate {
    chrono::Local::now().date_naive()
}
fn ymd(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}
fn month_key(d: NaiveDate) -> String {
    d.format("%Y%m").to_string()
}
fn is_monthly(c: &gbilling::Credit) -> bool {
    c.r#type == MONTHLY_CREDIT_TYPE
        && [c.id.as_str(), c.name.as_str()]
            .iter()
            .any(|s| s.contains(MONTHLY_CREDIT_MARKER))
}
fn new_grant(month: &str, id: &str) -> Grant {
    Grant {
        label: GRANT_LABEL.into(),
        expires: String::new(),
        left: GRANT_USD,
        total: GRANT_USD,
        id: id.into(),
        month: month.into(),
    }
}
/// 剩多少美元。0.2.19 以前的存檔是台幣（總額＝US$10 × 匯率），照比例換回來
fn left_usd(g: &Grant) -> f64 {
    if g.total > 0.0 {
        (g.left / g.total * GRANT_USD).max(0.0)
    } else {
        GRANT_USD
    }
}
/// 使用中這筆：最早出現、還有剩的；都用完就是最後一筆
fn active_left(grants: &[Grant]) -> f64 {
    grants.iter().map(left_usd).find(|l| *l > 0.0).unwrap_or(if grants.is_empty() { GRANT_USD } else { 0.0 })
}

/// 匯出列 → 抵免額。credits[].id 直接指出扣哪一筆（同一筆會跨月被扣），照 id 累計。
/// 只列帳單裡出現過的抵免額；本月用量＝本月扣掉的每月抵免額（全部服務），另拆出 Gemini API。
fn infer(rows: &[BillingRow], today: NaiveDate) -> Inferred {
    let current = month_key(today);
    let mut rows: Vec<&BillingRow> = rows.iter().collect();
    rows.sort_by(|a, b| a.usage_start_time.cmp(&b.usage_start_time));
    let mut grants: Vec<Grant> = vec![];
    let (mut currency, mut rate, mut through) = ("USD".to_string(), 1.0, None::<String>);
    let (mut month_used, mut month_used_gemini) = (0.0, 0.0);
    for row in rows {
        if !row.currency.is_empty() {
            currency = row.currency.clone();
        }
        if row.currency_conversion_rate > 0.0 {
            rate = row.currency_conversion_rate;
        }
        if let Some(day) = row.usage_start_time.get(..10) {
            if through.as_deref().is_none_or(|t| day > t) {
                through = Some(day.to_string());
            }
        }
        for c in row.credits.iter().flatten().filter(|c| is_monthly(c)) {
            let id = if c.id.is_empty() { &c.name } else { &c.id };
            let used = -c.amount.min(0.0); // amount 是負數
            if row.invoice.month == current {
                month_used += used;
                if row.service.description == GEMINI_SERVICE {
                    month_used_gemini += used;
                }
            }
            if !grants.iter().any(|g| &g.id == id) {
                grants.push(new_grant(&row.invoice.month, id));
            }
            if let Some(g) = grants.iter_mut().find(|g| &g.id == id) {
                let used_usd = if currency == "USD" { used } else { used / rate };
                g.left = (g.left - used_usd).max(0.0);
            }
        }
    }
    grants.sort_by(|a, b| a.month.cmp(&b.month));
    Inferred {
        grants,
        currency,
        rate,
        month_used,
        month_used_gemini,
        synced_through: through,
    }
}

fn outlook(store: &Store) -> Outlook {
    if store.state != "synced" && store.grants.is_empty() {
        return Outlook::Waiting;
    }
    Outlook::Ok
}

/// 一行一筆的腳本記帳：只算指定前綴（某天／某月）的花費，同一行重複只算一次
fn spend_usd(text: &str, prefix: &str, synced_through: Option<&str>) -> f64 {
    let mut seen = std::collections::HashSet::new();
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|v| {
            let ts = v.get("ts")?.as_str()?;
            if !ts.starts_with(prefix)
                || synced_through.is_some_and(|d| ts.get(..10).is_some_and(|t| t <= d))
            {
                return None;
            }
            let key = format!(
                "{}|{}|{}|{}",
                ts,
                v.get("model")?,
                v.get("source")?,
                v.get("cost_usd")?
            );
            if !seen.insert(key) {
                return None;
            }
            v.get("cost_usd")?.as_f64()
        })
        .sum()
}
fn read_spend() -> String {
    spend_file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .unwrap_or_default()
}

fn make_view(
    store: &Store,
    enabled: bool,
    connected: bool,
    spend_text: &str,
    today: NaiveDate,
) -> GCreditsView {
    let (mut bill_currency, mut month_used) = (store.currency.clone(), store.month_used);
    let mut remaining = active_left(&store.grants);
    let today_extra = spend_usd(spend_text, &ymd(today), store.synced_through.as_deref());
    if !connected && store.grants.is_empty() {
        // 未連結：只靠腳本記帳推估，美元
        bill_currency = "USD".into();
        month_used = spend_usd(spend_text, &today.format("%Y-%m").to_string(), None);
        remaining = (GRANT_USD - month_used).max(0.0);
    }
    let state = if !connected {
        "not_connected".to_string()
    } else if store.state.is_empty() {
        "waiting_export".to_string()
    } else {
        store.state.clone()
    };
    GCreditsView {
        enabled,
        state,
        currency: "USD".into(),
        total: GRANT_USD,
        remaining,
        estimated: !connected,
        month_used,
        month_used_gemini: store.month_used_gemini,
        bill_currency,
        prepaid_left: None,
        synced_through: store.synced_through.clone(),
        today_extra,
        failed_days: store.failed_days,
        last_sync: store.last_sync,
        last_error: store.last_error.clone(),
        has_table: store.table.is_some(),
        outlook: outlook(store),
        grants: store
            .grants
            .iter()
            .map(|g| ViewGrant {
                label: g.label.clone(),
                since: g
                    .month
                    .get(..4)
                    .zip(g.month.get(4..6))
                    .map(|(y, m)| format!("{y}-{m}"))
                    .unwrap_or_default(),
                left: left_usd(g),
            })
            .collect(),
    }
}
fn current_view(store: &Store) -> GCreditsView {
    make_view(
        store,
        crate::gauth::enabled(),
        crate::gauth::is_connected(),
        &read_spend(),
        local_today(),
    )
}
pub(crate) fn view(app: &AppHandle) -> GCreditsView {
    current_view(&path(app).map(|p| load(&p)).unwrap_or_default())
}

/// 同一天失敗多次只算一天
fn mark_failed(store: &mut Store, today: NaiveDate) {
    store.state = "sync_failed".into();
    let d = ymd(today);
    if store.last_fail_date.as_deref() != Some(d.as_str()) {
        store.failed_days = store.failed_days.saturating_add(1);
        store.last_fail_date = Some(d);
    }
}
fn apply_rows(store: &mut Store, rows: &[BillingRow], today: NaiveDate) {
    let inf = infer(rows, today);
    if !rows.is_empty() {
        store.currency = inf.currency;
        store.rate = inf.rate;
        store.synced_through = inf.synced_through;
    }
    store.grants = inf.grants;
    store.month_used = inf.month_used;
    store.month_used_gemini = inf.month_used_gemini;
}

pub(crate) fn sync(app: &AppHandle) -> GCreditsView {
    let Some(p) = path(app) else {
        return current_view(&Store::default());
    };
    let mut store = load(&p);
    let (now, today) = (now_ts(), local_today());
    store.last_sync = Some(now);
    if !crate::gauth::enabled() {
        save(&p, &store);
        return current_view(&store);
    }
    let result = crate::gauth::access_token()
        .map_err(|e| {
            if e == crate::gauth::AuthError::Revoked {
                SyncError::Revoked
            } else {
                // 換 token 失敗：多半是連不上 Google
                SyncError::Network
            }
        })
        .and_then(|token| {
            let table = match store.table.clone() {
                Some(t) => Some(t),
                None => gbilling::find_table(&token)?,
            };
            match table {
                Some(t) => {
                    store.table = Some(t.clone());
                    gbilling::query(&token, &t).map(Some)
                }
                None => Ok(None),
            }
        });
    match result {
        Ok(Some(rows)) => {
            apply_rows(&mut store, &rows, today);
            store.state = "synced".into();
            store.last_success = Some(now);
            store.last_error = None;
            store.failed_days = 0;
            store.last_fail_date = None;
        }
        Ok(None) => {
            store.state = "waiting_export".into();
            store.last_success = Some(now);
            store.last_error = None;
        }
        Err(e) => {
            let (code, msg) = match e {
                SyncError::Revoked => ("auth", "reconnect required"),
                SyncError::Api => ("api", "google rejected request"),
                SyncError::Network => ("network", "network error"),
            };
            mark_failed(&mut store, today);
            store.last_error = Some(code.into());
            crate::applog::log(&format!("google billing sync failed: {msg}"));
        }
    }
    for (key, title, body) in due_alerts(&mut store, now) {
        crate::alert::show(
            app,
            crate::planview::Notice {
                key,
                title,
                body,
                stay: true,
                buttons: vec![],
            },
        );
    }
    save(&p, &store);
    current_view(&store)
}

/// 每日帳單同步：自己一條執行緒，網路慢也不會拖到額度更新。開程式一分鐘後看一次，之後每半小時看滿一天了沒
pub(crate) fn spawn_daily(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(60));
        loop {
            sync_daily(&app);
            std::thread::sleep(std::time::Duration::from_secs(30 * 60));
        }
    });
}

fn sync_daily(app: &AppHandle) {
    if !crate::gauth::is_connected() {
        return;
    }
    let Some(p) = path(app) else { return };
    if load(&p)
        .last_sync
        .is_none_or(|t| now_ts() - t >= DAILY_SYNC_SECONDS)
    {
        let _ = sync(app);
    }
}

/// 該發的提醒（每個 key 只發一次，記在 store.alerted）。
/// 開始扣預付／預付用完：匯出表沒有預付餘額，待有資料來源再開。
fn due_alerts(s: &mut Store, now: i64) -> Vec<(String, String, String)> {
    let mut events = vec![];
    if s.last_success
        .is_some_and(|t| now - t >= STALE_ALERT_SECONDS)
    {
        events.push((
            format!("stale:{}", s.last_success.unwrap_or_default()),
            "Google 帳單同步已中斷".to_string(),
            "已超過 3 天沒有成功同步，請檢查 Google 連結。".to_string(),
        ));
    }
    events.retain(|(key, _, _)| {
        if s.alerted.contains(key) {
            false
        } else {
            s.alerted.push(key.clone());
            true
        }
    });
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<BillingRow> {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/billing-sample.json")).unwrap();
        v["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| serde_json::from_value(r.clone()).unwrap())
            .collect()
    }
    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }
    fn synced(today: &str) -> Store {
        let mut s = Store::default();
        apply_rows(&mut s, &fixture(), d(today));
        s.state = "synced".into();
        s
    }
    const RATE: f64 = 32.4209999;

    /// 一列：某服務在某月扣了某筆每月抵免額
    fn row(service: &str, month: &str, credit_id: &str, used: f64) -> BillingRow {
        serde_json::from_value(serde_json::json!({
            "service": {"description": service},
            "usage_start_time": format!("{}-{}-10T00:00:00Z", &month[..4], &month[4..]),
            "cost": used, "currency": "TWD", "currency_conversion_rate": RATE,
            "credits": [{"id": format!("{credit_id}-CREDIT_TYPE_MONTHLY-x"), "name": "", "type": "PROMOTION", "amount": -used}],
            "invoice": {"month": month}
        }))
        .unwrap()
    }

    #[test]
    fn fixture_monthly_grant_is_reduced_by_credits() {
        let inf = infer(&fixture(), d("2026-11-30"));
        assert_eq!(inf.grants.len(), 1);
        let g = &inf.grants[0];
        assert_eq!(g.expires, ""); // 不再推到期日
        assert_eq!(g.month, "202611");
        assert_eq!(g.total, GRANT_USD);
        assert!((g.left - (GRANT_USD - 0.000298 / RATE)).abs() < 1e-9);
        assert_eq!(inf.currency, "TWD");
        assert!((inf.rate - RATE).abs() < 1e-12);
        assert!((inf.month_used - 0.000298).abs() < 1e-12); // Cloud Logging 沒扣抵免額，不算
        assert!((inf.month_used_gemini - 0.000298).abs() < 1e-12);
        assert_eq!(inf.synced_through.as_deref(), Some("2026-11-29"));
    }

    #[test]
    fn grant_spans_months_and_all_services_count() {
        // 同一筆抵免額 11、12 月都被扣；12 月 BigQuery 也扣到它（11-30 實測：全部服務共用）
        let rows = vec![
            row("Gemini API", "202611", "g1", 100.0),
            row("BigQuery", "202612", "g1", 50.0),
            row("Gemini API", "202612", "g1", 20.0),
        ];
        let inf = infer(&rows, d("2026-12-20"));
        assert_eq!(inf.grants.len(), 1, "同一個 id 跨月仍是同一筆");
        assert_eq!(inf.grants[0].month, "202611");
        assert!((inf.grants[0].left - (GRANT_USD - 170.0 / RATE)).abs() < 1e-9);
        assert!((inf.month_used - 70.0).abs() < 1e-9, "本月含全部服務");
        assert!((inf.month_used_gemini - 20.0).abs() < 1e-9);
    }

    #[test]
    fn old_grants_stay_no_expiry_guess() {
        // 11 月那筆到 12 月不可被當成過期丟掉；也不補沒出現過的「本月那筆」
        let inf = infer(&fixture(), d("2026-12-05"));
        assert_eq!(inf.grants.len(), 1);
        assert_eq!(inf.grants[0].month, "202611");
        assert_eq!(inf.month_used, 0.0);
    }

    #[test]
    fn each_row_uses_its_own_rate() {
        let mut a = row("Gemini API", "202611", "g1", 64.0);
        a.currency_conversion_rate = 32.0;
        let mut b = row("BigQuery", "202612", "g1", 60.0);
        b.currency_conversion_rate = 30.0;
        let inf = infer(&[a, b], d("2026-12-20"));
        assert!((inf.grants[0].left - 6.0).abs() < 1e-9);
    }

    #[test]
    fn usd_bill_is_not_converted() {
        let mut a = row("Gemini API", "202611", "g1", 3.0);
        a.currency = "USD".into();
        a.currency_conversion_rate = 1.0;
        assert!((infer(&[a], d("2026-11-30")).grants[0].left - 7.0).abs() < 1e-9);
    }

    #[test]
    fn old_twd_store_converts_by_ratio() {
        // 0.2.19 的真實存檔：剩 NT$210.09 / 324.21
        let g = Grant { left: 210.09393699914548, total: 324.20999999914545, ..new_grant("202611", "g1") };
        assert!((left_usd(&g) - 6.480).abs() < 0.001);
    }

    #[test]
    fn remaining_is_the_grant_in_use() {
        let mut s = synced("2026-11-30");
        s.grants = vec![new_grant("202611", "a"), new_grant("202612", "b")];
        s.grants[0].left = 0.0;
        s.grants[1].left = 4.0;
        let v = make_view(&s, true, true, "", d("2026-12-05"));
        assert_eq!((v.remaining, v.total), (4.0, GRANT_USD));
        assert_eq!((v.currency.as_str(), v.bill_currency.as_str()), ("USD", "TWD"));
    }

    #[test]
    fn used_up_credit_is_ok_never_prepaid_or_paused() {
        let mut s = synced("2026-11-30");
        s.grants[0].left = 0.0;
        assert_eq!(outlook(&s), Outlook::Ok);
        let v = make_view(&s, true, true, "", d("2026-11-30"));
        assert_eq!(v.remaining, 0.0);
        assert_eq!(v.prepaid_left, None);
    }

    #[test]
    fn synced_without_any_credit_shows_this_month_full() {
        let mut s = Store { state: "synced".into(), currency: "TWD".into(), rate: RATE, table: Some("p.d.t".into()), ..Store::default() };
        s.month_used = 0.0;
        let v = make_view(&s, true, true, "", d("2026-11-30"));
        assert_eq!(v.total, GRANT_USD);
        assert!((v.remaining - v.total).abs() < 1e-9);
        assert!(v.has_table);
        assert_eq!(v.outlook, Outlook::Ok);
    }

    #[test]
    fn waiting_before_first_sync() {
        assert_eq!(outlook(&Store::default()), Outlook::Waiting);
    }

    #[test]
    fn no_monthly_usage_alert() {
        let mut s = synced("2026-11-30");
        s.last_success = Some(1_796_000_000);
        assert!(due_alerts(&mut s, 1_796_000_000).is_empty());
    }

    #[test]
    fn view_reports_last_error_and_table() {
        let mut s = synced("2026-11-30");
        s.last_sync = Some(123);
        s.last_error = Some("api".into());
        let v = make_view(&s, true, true, "", d("2026-11-30"));
        assert_eq!(v.last_sync, Some(123));
        assert_eq!(v.last_error.as_deref(), Some("api"));
        assert!(!v.has_table);
        assert_eq!(v.grants[0].since, "2026-11");
    }

    #[test]
    fn monthly_credit_requires_promotion_and_marker() {
        let mut c: gbilling::Credit =
            serde_json::from_str(r#"{"id":"a-CREDIT_TYPE_MONTHLY-b","type":"PROMOTION"}"#).unwrap();
        assert!(is_monthly(&c));
        c.r#type = "FREE_TIER".into();
        assert!(!is_monthly(&c));
        c.r#type = "PROMOTION".into();
        c.id = "other".into();
        assert!(!is_monthly(&c));
    }

    #[test]
    fn today_extra_is_usd_and_skips_synced_days() {
        let line = r#"{"ts":"2026-11-30T10:00:00+08:00","model":"m","cost_usd":0.5,"source":"s"}"#;
        let text = format!("{line}\n{line}\n");
        let mut s = synced("2026-11-30");
        assert!(
            (make_view(&s, true, true, &text, d("2026-11-30")).today_extra - 0.5).abs() < 1e-9
        );
        s.synced_through = Some("2026-11-30".into());
        assert_eq!(
            make_view(&s, true, true, &text, d("2026-11-30")).today_extra,
            0.0
        );
    }

    #[test]
    fn not_connected_estimates_in_usd() {
        let text = r#"{"ts":"2026-11-03T10:00:00+08:00","model":"m","cost_usd":2.5,"source":"s"}"#;
        let v = make_view(&Store::default(), true, false, text, d("2026-11-30"));
        assert_eq!(v.state, "not_connected");
        assert_eq!(v.currency, "USD");
        assert!(v.estimated);
        assert!((v.remaining - 7.5).abs() < 1e-9);
    }

    #[test]
    fn failed_days_count_once_per_day() {
        let mut s = Store::default();
        mark_failed(&mut s, d("2026-11-30"));
        mark_failed(&mut s, d("2026-11-30"));
        assert_eq!(s.failed_days, 1);
        mark_failed(&mut s, d("2026-12-01"));
        assert_eq!(s.failed_days, 2);
    }

    #[test]
    fn stale_alert_after_three_days() {
        let mut s = synced("2026-11-30");
        s.last_success = Some(0);
        assert!(due_alerts(&mut s, STALE_ALERT_SECONDS - 1).is_empty());
        let a = due_alerts(&mut s, STALE_ALERT_SECONDS);
        assert_eq!(a.len(), 1);
        assert!(a[0].0.starts_with("stale:"));
    }
}
