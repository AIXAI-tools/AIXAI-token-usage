//! Google 抵免額計算、同步狀態及提醒。
//! 計算部分是純函式（日期由呼叫端傳入），方便用 §0 fixture 測試。
use crate::gbilling::{self, BillingRow, SyncError};
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::{AppHandle, Manager};

// 依 TASK-031 §0 與 TASK-031C（2026-11-30 實測）：
// 抵免額發放後約 12 個月到期、GCP 全部服務共用；匯出表沒有發放日／到期日／原始金額，
// 沒用過的抵免額也不會出現。所以不推到期日，「不浪費」改看本月用量 vs 每月發放。
const GEMINI_SERVICE: &str = "Gemini API";
const MONTHLY_CREDIT_TYPE: &str = "PROMOTION";
const MONTHLY_CREDIT_MARKER: &str = "CREDIT_TYPE_MONTHLY";
/// AI Pro 每月抵免額（美元）；匯出表沒有總額，只能寫死
const GRANT_USD: f64 = 10.0;
const GRANT_LABEL: &str = "Google AI Pro";
const DAILY_SYNC_SECONDS: i64 = 86_400;
const STALE_ALERT_SECONDS: i64 = 3 * 86_400;
/// 每月這天（含）之後，本月用量還不到發放額就提醒一次
const UNDER_ALERT_DAY: u32 = 25;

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
    /// 每月發放額（換成顯示幣別）
    grant_month: f64,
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
    /// 本月已用到發放額，或抵免額已用完
    Ok,
    /// 本月用量比每月發放少 amount：沒用完的會累積，放 12 個月就過期
    Under { amount: f64 },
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
fn new_grant(month: &str, id: &str, rate: f64) -> Grant {
    let total = GRANT_USD * rate;
    Grant {
        label: GRANT_LABEL.into(),
        expires: String::new(),
        left: total,
        total,
        id: id.into(),
        month: month.into(),
    }
}
fn grant_month(store: &Store) -> f64 {
    GRANT_USD * if store.currency == "USD" { 1.0 } else { store.rate }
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
                grants.push(new_grant(&row.invoice.month, id, rate));
            }
            if let Some(g) = grants.iter_mut().find(|g| &g.id == id) {
                g.left = (g.left - used).max(0.0);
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
    // 看得到的抵免額都用完了＝沒有東西會浪費；預付餘額匯出表看不到，不報 on_prepaid／paused
    if !store.grants.is_empty() && store.grants.iter().all(|g| g.left <= 0.0) {
        return Outlook::Ok;
    }
    let short = grant_month(store) - store.month_used;
    if short > 0.01 {
        Outlook::Under { amount: short }
    } else {
        Outlook::Ok
    }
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
    let (mut currency, mut total, mut remaining, mut month_used) = (
        store.currency.clone(),
        store.grants.iter().map(|g| g.total).sum::<f64>(),
        store.grants.iter().map(|g| g.left).sum::<f64>().max(0.0),
        store.month_used,
    );
    let mut today_extra = spend_usd(spend_text, &ymd(today), store.synced_through.as_deref());
    if !connected && store.grants.is_empty() {
        // 未連結：只靠腳本記帳推估，美元
        currency = "USD".into();
        total = GRANT_USD;
        month_used = spend_usd(spend_text, &today.format("%Y-%m").to_string(), None);
        remaining = (total - month_used).max(0.0);
    } else {
        if store.grants.is_empty() {
            // 已同步但帳單裡還沒扣過任何抵免額：至少本月那筆還是整額
            total = grant_month(store);
            remaining = total;
        }
        if currency != "USD" {
            today_extra *= store.rate;
        }
    }
    let state = if !connected {
        "not_connected".to_string()
    } else if store.state.is_empty() {
        "waiting_export".to_string()
    } else {
        store.state.clone()
    };
    let grant_month = if currency == "USD" { GRANT_USD } else { grant_month(store) };
    GCreditsView {
        enabled,
        state,
        currency,
        total,
        remaining,
        estimated: !connected,
        month_used,
        month_used_gemini: store.month_used_gemini,
        grant_month,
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
                left: g.left,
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
    for (key, title, body) in due_alerts(&mut store, now, today) {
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
pub(crate) fn sync_daily(app: &AppHandle) {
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
fn due_alerts(s: &mut Store, now: i64, today: NaiveDate) -> Vec<(String, String, String)> {
    let mut events = vec![];
    if s.state == "synced" && today.day() >= UNDER_ALERT_DAY {
        if let Outlook::Under { .. } = outlook(s) {
            let money = |n: f64| {
                if s.currency == "USD" {
                    format!("US${n:.2}")
                } else {
                    format!("NT${}", n.round())
                }
            };
            events.push((
                format!("under:{}", month_key(today)),
                "Google 抵免額這個月還沒用完".to_string(),
                format!(
                    "這個月只用了 {}，每月會發 {}。沒用完的會累積，放 12 個月就過期。",
                    money(s.month_used),
                    money(grant_month(s))
                ),
            ));
        }
    }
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
        assert!((g.total - GRANT_USD * RATE).abs() < 1e-9);
        assert!((g.left - (GRANT_USD * RATE - 0.000298)).abs() < 1e-9);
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
        assert!((inf.grants[0].left - (GRANT_USD * RATE - 170.0)).abs() < 1e-9);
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
    fn under_when_month_used_below_grant() {
        let s = synced("2026-11-30");
        match make_view(&s, true, true, "", d("2026-11-30")).outlook {
            Outlook::Under { amount } => assert!((amount - (GRANT_USD * RATE - 0.000298)).abs() < 1e-6),
            o => panic!("應該是 under，拿到 {o:?}"),
        }
    }

    #[test]
    fn ok_when_month_used_reaches_grant() {
        let mut s = synced("2026-11-30");
        s.month_used = GRANT_USD * RATE;
        assert_eq!(outlook(&s), Outlook::Ok);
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
        assert!((v.total - GRANT_USD * RATE).abs() < 1e-9);
        assert!((v.remaining - v.total).abs() < 1e-9);
        assert!(v.has_table);
        assert!(matches!(v.outlook, Outlook::Under { .. }));
    }

    #[test]
    fn waiting_before_first_sync() {
        assert_eq!(outlook(&Store::default()), Outlook::Waiting);
    }

    #[test]
    fn under_alert_only_from_25th_once_per_month() {
        let mut s = synced("2026-11-30");
        let now = 1_796_000_000;
        s.last_success = Some(now);
        assert!(due_alerts(&mut s, now, d("2026-11-24")).is_empty(), "25 日前不跳");
        let first = due_alerts(&mut s, now, d("2026-11-25"));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, "under:202611");
        assert!(first[0].2.contains("NT$0") && first[0].2.contains("NT$324"));
        assert!(due_alerts(&mut s, now, d("2026-11-28")).is_empty(), "同月只跳一次");
        s.month_used = GRANT_USD * RATE;
        assert!(due_alerts(&mut s, now, d("2026-12-26")).is_empty(), "用到發放額不跳");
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
    fn today_extra_uses_stored_rate_and_skips_synced_days() {
        let line = r#"{"ts":"2026-11-30T10:00:00+08:00","model":"m","cost_usd":0.5,"source":"s"}"#;
        let text = format!("{line}\n{line}\n");
        let mut s = synced("2026-11-30");
        s.rate = 30.0;
        assert!(
            (make_view(&s, true, true, &text, d("2026-11-30")).today_extra - 15.0).abs() < 1e-9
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
        s.grants[0].left = 0.0; // 不觸發浪費提醒
        s.last_success = Some(0);
        assert!(due_alerts(&mut s, STALE_ALERT_SECONDS - 1, d("2026-11-30")).is_empty());
        let a = due_alerts(&mut s, STALE_ALERT_SECONDS, d("2026-11-30"));
        assert_eq!(a.len(), 1);
        assert!(a[0].0.starts_with("stale:"));
    }
}
