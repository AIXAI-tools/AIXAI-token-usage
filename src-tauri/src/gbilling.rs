//! BigQuery 帳單匯出唯讀存取。
use serde::Deserialize;
use std::io::Read;
use std::time::Duration;

fn number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0.))
}

const API: &str = "https://bigquery.googleapis.com/bigquery/v2";
const PREFIX: &str = "gcp_billing_export_v1_";
/// 只選需要的欄位，全部轉成純量：REST 回傳的 RECORD／時間戳是 f/v 巢狀與浮點秒數，
/// 所以 credits 用 TO_JSON_STRING、時間用 FORMAT_TIMESTAMP，欄位順序要和 parse_row 一致
const COLUMNS: &str = "service.description, FORMAT_TIMESTAMP('%Y-%m-%dT%H:%M:%SZ', usage_start_time), cost, currency, currency_conversion_rate, TO_JSON_STRING(credits), invoice.month";
/// 抵免額是 GCP 全部服務共用（2026-11-30 實測）：取 Gemini API 的列，加上任何扣到每月抵免額的列
const ROW_FILTER: &str = "(service.description = 'Gemini API' OR EXISTS(SELECT 1 FROM UNNEST(credits) c WHERE c.id LIKE '%CREDIT_TYPE_MONTHLY%' OR c.name LIKE '%CREDIT_TYPE_MONTHLY%'))";

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct BillingRow {
    #[serde(default)]
    pub service: NestedService,
    #[serde(default)]
    pub usage_start_time: String,
    /// 計算改用抵免額扣抵金額（TASK-031C）；cost 仍用來驗證這列格式（解析不出數字就丟掉）
    #[allow(dead_code)]
    #[serde(default, deserialize_with = "number")]
    pub cost: f64,
    #[serde(default)]
    pub currency: String,
    #[serde(default, deserialize_with = "number")]
    pub currency_conversion_rate: f64,
    #[serde(default)]
    pub credits: Option<Vec<Credit>>,
    #[serde(default)]
    pub invoice: Invoice,
}
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct NestedService {
    #[serde(default)]
    pub description: String,
}
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Invoice {
    #[serde(default)]
    pub month: String,
}
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Credit {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub r#type: String,
    #[serde(default, deserialize_with = "number")]
    pub amount: f64,
}

#[derive(Debug)]
pub(crate) enum SyncError {
    /// 401／403：要重新連結
    Revoked,
    /// Google 回其他錯誤碼，或回應格式看不懂
    Api,
    /// 連不上／逾時
    Network,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(45))
        .build()
}
fn allowed(url: &str) -> bool {
    url.strip_prefix("https://")
        .and_then(|s| s.split(['/', '?', '#']).next())
        == Some("bigquery.googleapis.com")
        && !url.contains('@')
        && !url.contains('\\')
}
/// 失敗時只記「哪一步、HTTP 狀態、Google 錯誤代碼」，不記 token、網址、錯誤全文
fn status_error(stage: &str, err: ureq::Error) -> SyncError {
    let kind = match err {
        ureq::Error::Status(401 | 403, _) => SyncError::Revoked,
        ureq::Error::Status(..) => SyncError::Api,
        ureq::Error::Transport(_) => SyncError::Network,
    };
    let detail = match err {
        ureq::Error::Status(code, resp) => {
            let v = resp
                .into_string()
                .ok()
                .and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok())
                .unwrap_or_default();
            let s = |p: &str| v.pointer(p).and_then(|r| r.as_str()).unwrap_or_default().to_string();
            let msg: String = s("/error/message").chars().take(160).collect();
            format!("http {code} {} {msg}", s("/error/errors/0/reason"))
        }
        ureq::Error::Transport(t) => format!("transport {:?}", t.kind()),
    };
    crate::applog::log(&format!("google billing {stage}: {detail}"));
    kind
}
fn parse_fail<E>(stage: &'static str) -> impl FnOnce(E) -> SyncError {
    move |_| {
        crate::applog::log(&format!("google billing {stage}: bad response"));
        SyncError::Api
    }
}
fn get(url: &str, token: &str) -> Result<String, SyncError> {
    if !allowed(url) {
        return Err(SyncError::Api);
    }
    let stage = if url.contains("/queries/") { "poll" }
        else if url.contains("/tables") { "list tables" }
        else if url.contains("/datasets") { "list datasets" }
        else { "list projects" };
    let response = match agent()
        .get(url)
        .set("Authorization", &format!("Bearer {token}"))
        .call()
    {
        Ok(r) => r,
        Err(e) => return Err(status_error(stage, e)),
    };
    let mut body = String::new();
    response
        .into_reader()
        .take(8 * 1024 * 1024)
        .read_to_string(&mut body)
        .map_err(|_| SyncError::Network)?;
    Ok(body)
}
fn pages<T: for<'de> Deserialize<'de>>(
    url: &str,
    token: &str,
    key: &str,
) -> Result<Vec<T>, SyncError> {
    let mut url = url.to_string();
    let mut all = Vec::new();
    for _ in 0..100 {
        let value: serde_json::Value =
            serde_json::from_str(&get(&url, token)?).map_err(parse_fail("list json"))?;
        all.extend(
            serde_json::from_value::<Vec<T>>(value.get(key).cloned().unwrap_or_default())
                .unwrap_or_default(),
        );
        match value.get("nextPageToken").and_then(|v| v.as_str()) {
            Some(next) if !next.is_empty() => {
                url.push_str(if url.contains('?') { "&" } else { "?" });
                url.push_str("pageToken=");
                url.push_str(
                    &url::form_urlencoded::byte_serialize(next.as_bytes()).collect::<String>(),
                );
            }
            _ => return Ok(all),
        }
    }
    Err(SyncError::Api)
}
/// projects.list 的 `id` 官方說是不透明 ID；組網址用 projectReference.projectId
#[derive(Deserialize)]
struct ProjectItem {
    #[serde(rename = "projectReference")]
    project_reference: ProjectRef,
}
#[allow(non_snake_case)]
#[derive(Deserialize)]
struct ProjectRef {
    projectId: String,
}
/// datasets.list 的 `id` 是「專案:資料集」，不能拿來組網址；要用 datasetReference.datasetId
#[derive(Deserialize)]
struct DatasetItem {
    #[serde(rename = "datasetReference")]
    dataset_reference: DatasetRef,
}
#[allow(non_snake_case)]
#[derive(Deserialize)]
struct DatasetRef {
    datasetId: String,
}
#[derive(Deserialize)]
struct TableItem {
    #[serde(rename = "tableReference")]
    table_reference: TableRef,
}
#[allow(non_snake_case)]
#[derive(Deserialize)]
struct TableRef {
    projectId: String,
    datasetId: String,
    tableId: String,
}

pub(crate) fn find_table(token: &str) -> Result<Option<String>, SyncError> {
    let projects: Vec<ProjectItem> = pages(
        &format!("{API}/projects?maxResults=1000"),
        token,
        "projects",
    )?;
    for project in projects {
        let datasets: Vec<DatasetItem> = pages(
            &format!("{API}/projects/{}/datasets?maxResults=1000", project.project_reference.projectId),
            token,
            "datasets",
        )?;
        for dataset in datasets {
            let tables: Vec<TableItem> = pages(
                &format!(
                    "{API}/projects/{}/datasets/{}/tables?maxResults=1000",
                    project.project_reference.projectId, dataset.dataset_reference.datasetId
                ),
                token,
                "tables",
            )?;
            if let Some(table) = tables
                .into_iter()
                .find(|t| t.table_reference.tableId.starts_with(PREFIX))
            {
                let r = table.table_reference;
                return Ok(Some(format!(
                    "{}.{}.{}",
                    r.projectId, r.datasetId, r.tableId
                )));
            }
        }
    }
    Ok(None)
}
#[allow(non_snake_case)]
#[derive(Deserialize)]
struct QueryResponse {
    #[serde(default)]
    rows: Vec<QueryRow>,
    #[serde(default)]
    pageToken: Option<String>,
    #[serde(default)]
    jobComplete: bool,
    #[serde(default)]
    jobReference: Option<JobRef>,
}
#[allow(non_snake_case)]
#[derive(Clone, Deserialize)]
struct JobRef {
    projectId: String,
    jobId: String,
    #[serde(default)]
    location: Option<String>,
}
#[derive(Deserialize)]
struct QueryRow {
    f: Vec<QueryCell>,
}
#[derive(Deserialize)]
struct QueryCell {
    v: serde_json::Value,
}

pub(crate) fn query(token: &str, table: &str) -> Result<Vec<BillingRow>, SyncError> {
    let parts = table.splitn(3, '.').collect::<Vec<_>>();
    let [project, dataset, name] = parts.as_slice() else {
        return Err(SyncError::Api);
    };
    let sql = format!("SELECT {COLUMNS} FROM `{project}.{dataset}.{name}` WHERE usage_start_time >= TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 395 DAY) AND {ROW_FILTER}");
    let url = format!("{API}/projects/{project}/queries");
    let body =
        serde_json::json!({"query":sql,"useLegacySql":false,"maxResults":10000,"timeoutMs":30000})
            .to_string();
    let response = match agent()
        .post(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .send_string(&body)
    {
        Ok(r) => r,
        Err(e) => return Err(status_error("query", e)),
    };
    let mut text = String::new();
    response
        .into_reader()
        .take(8 * 1024 * 1024)
        .read_to_string(&mut text)
        .map_err(parse_fail("query read"))?;
    let initial: QueryResponse = serde_json::from_str(&text).map_err(parse_fail("query json"))?;
    let job = initial.jobReference.clone().ok_or(()).map_err(parse_fail("query no job"))?;
    let mut out = Vec::new();
    let mut next = initial.pageToken.clone();
    let mut result = initial;
    if result.jobComplete && next.is_none() {
        append_rows(&mut out, result.rows);
        return Ok(out);
    }
    for _ in 0..100 {
        append_rows(&mut out, result.rows);
        if !result.jobComplete {
            std::thread::sleep(Duration::from_millis(500));
        }
        let mut poll = format!(
            "{API}/projects/{}/queries/{}?maxResults=10000",
            job.projectId, job.jobId
        );
        if let Some(loc) = job.location.as_deref().filter(|l| !l.is_empty()) {
            poll.push_str("&location=");
            poll.push_str(
                &url::form_urlencoded::byte_serialize(loc.as_bytes()).collect::<String>(),
            );
        }
        if let Some(page) = next.take() {
            poll.push_str("&pageToken=");
            poll.push_str(
                &url::form_urlencoded::byte_serialize(page.as_bytes()).collect::<String>(),
            );
        }
        let data = get(&poll, token)?;
        result = serde_json::from_str(&data).map_err(parse_fail("poll json"))?;
        next = result.pageToken.clone();
        if result.jobComplete && next.is_none() {
            append_rows(&mut out, result.rows);
            return Ok(out);
        }
    }
    Err(SyncError::Api)
}

fn append_rows(out: &mut Vec<BillingRow>, rows: Vec<QueryRow>) {
    out.extend(
        rows.into_iter()
            .filter_map(|row| parse_row(row.f.into_iter().map(|c| c.v).collect())),
    );
}

/// 一列純量（順序同 COLUMNS）→ BillingRow；格式不對就丟掉該列
fn parse_row(vals: Vec<serde_json::Value>) -> Option<BillingRow> {
    let text = |i: usize| {
        vals.get(i)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let num = |i: usize| text(i).parse::<f64>().ok();
    let credits = match text(5).as_str() {
        "" | "null" => None,
        json => Some(serde_json::from_str::<Vec<Credit>>(json).ok()?),
    };
    Some(BillingRow {
        service: NestedService {
            description: text(0),
        },
        usage_start_time: text(1),
        cost: num(2)?,
        currency: text(3),
        currency_conversion_rate: num(4).unwrap_or(0.0),
        credits,
        invoice: Invoice { month: text(6) },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rest_scalar_row() {
        // jobs.query 回傳格式：每格 {"v": 字串}
        let credits = r#"[{"name":"a-CREDIT_TYPE_MONTHLY-b","amount":-0.000162,"full_name":"Google Developer Program premium benefit - CREDIT_TYPE_MONTHLY","id":"a-CREDIT_TYPE_MONTHLY-b","type":"PROMOTION"}]"#;
        let raw = serde_json::json!({"f":[{"v":"Gemini API"},{"v":"2026-11-29T15:00:00Z"},{"v":"0.000162"},{"v":"TWD"},{"v":"32.4209999"},{"v":credits},{"v":"202611"}]});
        let row: QueryRow = serde_json::from_value(raw).unwrap();
        let mut out = vec![];
        append_rows(&mut out, vec![row]);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.service.description, "Gemini API");
        assert_eq!(r.usage_start_time, "2026-11-29T15:00:00Z");
        assert!((r.cost - 0.000162).abs() < 1e-12);
        assert!((r.currency_conversion_rate - 32.4209999).abs() < 1e-12);
        let c = &r.credits.as_ref().unwrap()[0];
        assert_eq!(c.r#type, "PROMOTION");
        assert!((c.amount + 0.000162).abs() < 1e-12);
        assert_eq!(r.invoice.month, "202611");
    }

    #[test]
    fn empty_credits_and_bad_rows() {
        let ok = parse_row(
            [
                "Gemini API",
                "2026-11-29T15:00:00Z",
                "0",
                "TWD",
                "32.4",
                "[]",
                "202611",
            ]
            .map(|s| serde_json::json!(s))
            .to_vec(),
        )
        .unwrap();
        assert_eq!(ok.credits.map(|c| c.len()), Some(0));
        let null_credits = parse_row(vec![
            serde_json::json!("Gemini API"),
            serde_json::json!("t"),
            serde_json::json!("1"),
            serde_json::json!("TWD"),
            serde_json::Value::Null,
            serde_json::Value::Null,
            serde_json::json!("202611"),
        ])
        .unwrap();
        assert!(null_credits.credits.is_none());
        assert!(parse_row(vec![
            serde_json::json!("Gemini API"),
            serde_json::json!("t"),
            serde_json::json!("not-a-number")
        ])
        .is_none());
    }

    #[test]
    fn list_items_use_reference_ids_not_colon_ids() {
        // 2026-11-30 實測：datasets.list 的 id 是「專案:資料集」，拿來組網址會 400
        let p: ProjectItem = serde_json::from_value(serde_json::json!(
            {"kind":"bigquery#project","id":"proj-1","numericId":"1","projectReference":{"projectId":"proj-1"}}
        )).unwrap();
        assert_eq!(p.project_reference.projectId, "proj-1");
        let d: DatasetItem = serde_json::from_value(serde_json::json!(
            {"kind":"bigquery#dataset","id":"proj-1:billing_export","datasetReference":{"datasetId":"billing_export","projectId":"proj-1"},"location":"US"}
        )).unwrap();
        assert_eq!(d.dataset_reference.datasetId, "billing_export");
    }

    #[test]
    fn only_bigquery_host_allowed() {
        assert!(allowed(
            "https://bigquery.googleapis.com/bigquery/v2/projects"
        ));
        assert!(!allowed("https://bigquery.googleapis.com.evil.test/x"));
        assert!(!allowed("http://bigquery.googleapis.com/x"));
        assert!(!allowed("https://user@bigquery.googleapis.com/x"));
    }
}
