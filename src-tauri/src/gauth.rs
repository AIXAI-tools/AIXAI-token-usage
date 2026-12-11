//! Google 電腦版 OAuth：PKCE、單次 loopback 回呼、記憶體 access token。
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::AppHandle;

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const SCOPE: &str = "https://www.googleapis.com/auth/bigquery.readonly";
const CLIENT_ID: Option<&str> = option_env!("AITOKEN_GOOGLE_CLIENT_ID");
const CLIENT_SECRET: Option<&str> = option_env!("AITOKEN_GOOGLE_CLIENT_SECRET");
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
/// 單一連線多久沒送資料就放棄、改等下一條（瀏覽器預連線可能一直閒置）
const CALLBACK_IDLE: Duration = Duration::from_secs(2);
static OPERATION: Mutex<()> = Mutex::new(());
static ACCESS: Mutex<Option<CachedToken>> = Mutex::new(None);

struct CachedToken { value: String, usable_until: Instant }

#[derive(Debug, PartialEq, Eq)]
pub enum AuthError { NotConnected, Revoked, Network(String) }

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConnected => f.write_str("尚未連結 Google"),
            Self::Revoked => f.write_str("Google 授權已失效，請重新連結"),
            Self::Network(category) => write!(f, "Google 連結失敗：{category}"),
        }
    }
}

fn failure(category: &str) -> AuthError { AuthError::Network(category.into()) }

pub fn enabled() -> bool { CLIENT_ID.is_some_and(|v| !v.trim().is_empty()) }

pub fn is_connected() -> bool {
    crate::credstore::read().ok().flatten().is_some_and(|v| !v.is_empty())
}

/// 與 feedback 相同：以原始 authority 完全比對，連顯式 :443 都拒絕。
pub fn url_allowed(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !url.chars().any(|c| c.is_control() || c == '\\')
        && ["oauth2.googleapis.com", "bigquery.googleapis.com", "accounts.google.com"].contains(&host)
}

fn random_value() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|_| "random_unavailable")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn challenge(verifier: &str) -> String { URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) }

fn authorization_url(client: &str, redirect: &str, verifier: &str, state: &str) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("client_id", client), ("redirect_uri", redirect), ("response_type", "code"),
            ("scope", SCOPE), ("access_type", "offline"), ("prompt", "consent"),
            ("code_challenge_method", "S256"), ("code_challenge", &challenge(verifier)), ("state", state),
        ]).finish();
    format!("{AUTH_URL}?{query}")
}

/// 只交給系統瀏覽器；程式本身不請求 accounts.google.com。
fn open_authorization(url: &str) -> bool {
    if !url_allowed(url) || url.split(['/', '?', '#']).nth(2) != Some("accounts.google.com") { return false; }
    open_long_url(url)
}

/// 授權網址很長又帶多個 `&`，`explorer.exe <url>` 會解析失敗改開「文件」資料夾（2026-11-30 實測）；
/// 改交給 url.dll 的 FileProtocolHandler，直接用預設瀏覽器開。
fn open_long_url(url: &str) -> bool {
    #[cfg(windows)] {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("rundll32.exe");
        cmd.args(["url.dll,FileProtocolHandler", url]);
        cmd.creation_flags(0x0800_0000);
        cmd.spawn().is_ok()
    }
    #[cfg(not(windows))] { open_browser(url) }
}

fn open_browser(url: &str) -> bool {
    let mut cmd = std::process::Command::new("explorer.exe");
    cmd.arg(url);
    #[cfg(windows)] {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.spawn().is_ok()
}

/// 控制台／AI Studio 是固定的瀏覽器目的地，不加入程式 HTTP 白名單。
pub(crate) fn open_setup() -> bool { open_browser("https://console.cloud.google.com/billing/export") }
pub(crate) fn open_billing() -> bool { open_browser("https://aistudio.google.com/usage?tab=billing") }
/// Cloud 抵免額頁：每筆的原始金額、剩餘、到期日（匯出表沒有）；不帶帳戶編號會自動導到使用者的帳單帳戶（2026-11-30 實測）
pub(crate) fn open_credits() -> bool { open_browser("https://console.cloud.google.com/billing/credits") }

fn parse_callback(line: &str, expected_state: &str) -> Result<String, String> {
    let parts: Vec<_> = line.split_whitespace().collect();
    if parts.len() != 3 || parts[0] != "GET" || !["HTTP/1.0", "HTTP/1.1"].contains(&parts[2])
        || !parts[1].starts_with("/?") || parts[1].contains('#') {
        return Err("callback_request".into());
    }
    let query = &parts[1][2..];
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let field = match key.as_ref() {
            "code" => &mut code, "state" => &mut state, "error" => &mut error, _ => continue,
        };
        if field.replace(value.into_owned()).is_some() { return Err("callback_duplicate".into()); }
    }
    if state.as_deref() != Some(expected_state) { return Err("state_mismatch".into()); }
    if code.is_some() && error.is_some() { return Err("callback_conflict".into()); }
    if let Some(error) = error {
        return Err(if error == "access_denied" { "access_denied" } else { "authorization_error" }.into());
    }
    code.filter(|v| !v.is_empty()).ok_or_else(|| "callback_missing_code".into())
}

fn read_request_line(stream: &mut TcpStream, deadline: Instant) -> Result<String, String> {
    let mut line = Vec::new();
    while line.len() < 8192 {
        let remaining = deadline.checked_duration_since(Instant::now()).ok_or("login_timeout")?;
        stream.set_read_timeout(Some(remaining.min(CALLBACK_IDLE))).map_err(|_| "callback_io")?;
        let mut byte = [0];
        if stream.read(&mut byte).map_err(|_| "callback_io")? == 0 { return Err("callback_closed".into()); }
        line.push(byte[0]);
        if byte[0] == b'\n' { return String::from_utf8(line).map_err(|_| "callback_encoding".into()); }
    }
    Err("callback_too_large".into())
}

fn receive_callback(listener: TcpListener, state: &str, timeout: Duration) -> Result<String, String> {
    listener.set_nonblocking(true).map_err(|_| "callback_io")?;
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline { return Err("login_timeout".into()); }
        match listener.accept() {
            Ok((mut stream, _)) => {
                // Windows 上接受的連線會繼承監聽端的非阻塞模式，不改回來 read 會立刻 WouldBlock
                if stream.set_nonblocking(false).is_err() { continue; }
                let result = read_callback(&mut stream, deadline, state);
                // 瀏覽器預連線（沒送資料就閒置或關閉）不是回呼，略過繼續等真正的請求
                if matches!(result.as_ref().map_err(String::as_str), Err("callback_io" | "callback_closed")) { continue; }
                let status = if result.is_ok() { "200 OK" } else { "400 Bad Request" };
                let body = "<!doctype html><meta charset=\"utf-8\"><title>AItoken</title><p>可以關閉此分頁，返回 AItoken。<br>You can close this tab and return to AItoken.</p>";
                let response = format!("HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                let _ = stream.write_all(response.as_bytes());
                return result;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => return Err("callback_io".into()),
        }
    }
}

fn read_callback(stream: &mut TcpStream, deadline: Instant, state: &str) -> Result<String, String> {
    let request = read_request_line(stream, deadline)?;
    let mut size = request.len();
    // 收完有上限的 HTTP 標頭再回覆，避免帶著未讀資料關閉 socket 而使瀏覽器收到 reset。
    loop {
        let header = read_request_line(stream, deadline)?;
        size += header.len();
        if size > 16384 { return Err("callback_too_large".into()); }
        if header == "\r\n" || header == "\n" { break; }
    }
    parse_callback(&request, state)
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
    token_type: String,
    refresh_token: Option<String>,
}

fn parse_token(body: &str, successful: bool) -> Result<TokenResponse, AuthError> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| failure("token_json"))?;
    if value.get("error").and_then(|v| v.as_str()) == Some("invalid_grant") { return Err(AuthError::Revoked); }
    if !successful || value.get("error").is_some() { return Err(failure("token_rejected")); }
    let token: TokenResponse = serde_json::from_value(value).map_err(|_| failure("token_fields"))?;
    if token.access_token.is_empty() || token.expires_in == 0 || !token.token_type.eq_ignore_ascii_case("Bearer")
        || token.refresh_token.as_ref().is_some_and(|v| v.is_empty()) {
        return Err(failure("token_fields"));
    }
    Ok(token)
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(30)).build()
}

fn post_token(fields: &[(&str, &str)]) -> Result<TokenResponse, AuthError> {
    if !url_allowed(TOKEN_URL) { return Err(failure("url_blocked")); }
    let (response, successful) = match agent().post(TOKEN_URL).send_form(fields) {
        Ok(response) => { let successful = response.status() == 200; (response, successful) },
        Err(ureq::Error::Status(_, response)) => (response, false),
        Err(_) => return Err(failure("token_network")),
    };
    let mut body = String::new();
    response.into_reader().take(65537).read_to_string(&mut body).map_err(|_| failure("token_body"))?;
    if body.len() > 65536 { return Err(failure("token_body")); }
    match parse_token(&body, successful) {
        Err(AuthError::Revoked) => {
            *ACCESS.lock().map_err(|_| failure("state_lock"))? = None;
            crate::credstore::delete().map_err(|_| failure("credential_delete"))?;
            Err(AuthError::Revoked)
        }
        result => result,
    }
}

fn cache_token(token: &TokenResponse) -> Result<(), AuthError> {
    let usable_until = cache_deadline(Instant::now(), token.expires_in)?;
    *ACCESS.lock().map_err(|_| failure("state_lock"))? = Some(CachedToken { value: token.access_token.clone(), usable_until });
    Ok(())
}

fn cache_deadline(now: Instant, expires_in: u64) -> Result<Instant, AuthError> {
    now.checked_add(Duration::from_secs(expires_in.saturating_sub(60)))
        .ok_or_else(|| failure("token_expiry"))
}

pub fn connect(_app: &AppHandle) -> Result<(), String> {
    if !enabled() { return Err("此版本未啟用 Google 連結".into()); }
    let _operation = OPERATION.try_lock().map_err(|_| "Google 連結作業進行中")?;
    crate::applog::log("google auth: 開始登入");
    let result = connect_inner();
    match &result {
        Ok(()) => crate::applog::log("google auth: 成功"),
        Err(category) => crate::applog::log(&format!("google auth: 失敗 {category}")),
    }
    result
}

fn connect_inner() -> Result<(), String> {
    let verifier = random_value()?;
    let state = random_value()?;
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| "callback_bind")?;
    let port = listener.local_addr().map_err(|_| "callback_bind")?.port();
    let redirect = format!("http://127.0.0.1:{port}");
    let url = authorization_url(CLIENT_ID.unwrap_or_default(), &redirect, &verifier, &state);
    if !open_authorization(&url) { return Err("browser_open".into()); }
    let code = receive_callback(listener, &state, LOGIN_TIMEOUT)?;
    let mut fields = vec![
        ("client_id", CLIENT_ID.unwrap_or_default()), ("code", &code),
        ("code_verifier", &verifier), ("redirect_uri", &redirect), ("grant_type", "authorization_code"),
    ];
    if let Some(secret) = CLIENT_SECRET.filter(|v| !v.is_empty()) { fields.push(("client_secret", secret)); }
    let token = post_token(&fields).map_err(|e| e.to_string())?;
    let refresh = token.refresh_token.as_deref().ok_or("missing_refresh_token")?;
    crate::credstore::write(refresh)?;
    cache_token(&token).map_err(|e| e.to_string())
}

/// TASK-031 的同步模組使用此介面；不把 token 傳給前端。
pub fn access_token() -> Result<String, AuthError> {
    let _operation = OPERATION.lock().map_err(|_| failure("state_lock"))?;
    let refresh = crate::credstore::read().map_err(|_| failure("credential_read"))?.ok_or(AuthError::NotConnected)?;
    if let Some(token) = ACCESS.lock().map_err(|_| failure("state_lock"))?.as_ref() {
        if Instant::now() < token.usable_until { return Ok(token.value.clone()); }
    }
    if !enabled() { return Err(failure("feature_disabled")); }
    let mut fields = vec![("client_id", CLIENT_ID.unwrap_or_default()), ("refresh_token", refresh.as_str()), ("grant_type", "refresh_token")];
    if let Some(secret) = CLIENT_SECRET.filter(|v| !v.is_empty()) { fields.push(("client_secret", secret)); }
    let token = post_token(&fields)?;
    if let Some(refresh) = &token.refresh_token { crate::credstore::write(refresh).map_err(|_| failure("credential_write"))?; }
    cache_token(&token)?;
    Ok(token.access_token)
}

fn clear_account_cache() -> Result<(), String> {
    let root = std::env::var_os("AITOKEN_DATA_DIR").map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("APPDATA").map(|p| std::path::PathBuf::from(p).join("tools.aixai.token-usage")))
        .ok_or("account_cache_path")?;
    let path = root.join("google-credits.json");
    clear_account_cache_at(&path)
}

fn clear_account_cache_at(path: &std::path::Path) -> Result<(), String> {
    // 此檔所有資料都衍生自已連結帳號；清空內容同時移除帳號與帳單快取，保留檔案。
    match std::fs::metadata(path) {
        Ok(_) => std::fs::write(path, b"{}\n").map_err(|_| "account_cache_write".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("account_cache_read".into()),
    }
}

pub fn disconnect() -> Result<(), String> {
    let _operation = OPERATION.lock().map_err(|_| "state_lock")?;
    let refresh = crate::credstore::read();
    if let Ok(Some(refresh)) = &refresh {
        if url_allowed(REVOKE_URL) { let _ = agent().post(REVOKE_URL).send_form(&[("token", refresh.as_str())]); }
    }
    // 撤銷或讀取失敗也必須繼續全部本機清理。
    let removed = crate::credstore::delete();
    let cleared = ACCESS.lock().map(|mut token| *token = None).map_err(|_| "state_lock".to_string());
    let cache = clear_account_cache();
    removed.and(cleared).and(cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_rfc7636_appendix_b() {
        assert_eq!(challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let verifier = random_value().unwrap();
        let state = random_value().unwrap();
        assert_eq!(verifier.len(), 43);
        assert_eq!(URL_SAFE_NO_PAD.decode(&verifier).unwrap().len(), 32);
        assert_ne!(state, verifier);
        assert!(!verifier.contains('='));
    }

    #[test]
    fn authorization_parameters_are_exact_and_encoded() {
        let redirect = "http://127.0.0.1:54321";
        let url = authorization_url("fake-client", redirect, "fake-verifier", "fake&state");
        assert!(url_allowed(&url));
        let parsed = url::Url::parse(&url).unwrap();
        assert_eq!(parsed.host_str(), Some("accounts.google.com"));
        let params: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        for (key, expected) in [
            ("client_id", "fake-client"), ("redirect_uri", redirect), ("response_type", "code"),
            ("scope", SCOPE), ("access_type", "offline"), ("prompt", "consent"),
            ("code_challenge_method", "S256"), ("state", "fake&state"),
        ] { assert_eq!(params.get(key).map(String::as_str), Some(expected)); }
        assert_eq!(params.get("code_challenge"), Some(&challenge("fake-verifier")));
        assert_eq!(params.len(), 9);
    }

    #[test]
    fn callback_success_denial_and_state_validation() {
        assert_eq!(parse_callback("GET /?code=fake%2Bcode&state=test HTTP/1.1\r\n", "test"), Ok("fake+code".into()));
        assert_eq!(parse_callback("GET /?error=access_denied&state=test HTTP/1.1", "test"), Err("access_denied".into()));
        assert_eq!(parse_callback("GET /?code=fake&state=wrong HTTP/1.1", "test"), Err("state_mismatch".into()));
        assert_eq!(parse_callback("GET /?error=access_denied&state=wrong HTTP/1.1", "test"), Err("state_mismatch".into()));
        for request in [
            "POST /?code=fake&state=test HTTP/1.1", "GET /other?code=fake&state=test HTTP/1.1",
            "GET /?code=fake HTTP/1.1", "GET /?code=&state=test HTTP/1.1",
            "GET /?code=fake&state=test&state=test HTTP/1.1",
            "GET /?code=fake&state=test&code=second HTTP/1.1",
            "GET /?code=fake&error=access_denied&state=test HTTP/1.1",
            "GET /?code=fake&state=test#fragment HTTP/1.1",
        ] { assert!(parse_callback(request, "test").is_err()); }
        // Google 的 error_description 可能帶敏感資訊，不得原樣回傳或記錄。
        assert_eq!(parse_callback("GET /?error=fake-secret&error_description=fake-secret&state=test HTTP/1.1", "test"), Err("authorization_error".into()));
    }

    #[test]
    fn google_whitelist_rejects_lookalikes_ports_and_credentials() {
        for host in ["oauth2.googleapis.com", "bigquery.googleapis.com", "accounts.google.com"] {
            assert!(url_allowed(&format!("https://{host}/path?x=1")));
            for bad in [format!("https://{host}.evil.com/"), format!("http://{host}/"),
                format!("https://{host}:443/"), format!("https://{host}:8443/"),
                format!("https://user:pass@{host}/"), format!("https://{host}@evil.com/"),
                format!("https://{host}\\@evil.com/"), format!("https://{host}/\nheader")] {
                assert!(!url_allowed(&bad));
            }
        }
        assert!(!url_allowed("https://console.cloud.google.com/billing/export"));
        assert!(!url_allowed("https://aistudio.google.com/usage?tab=billing"));
        assert!(!url_allowed("https://evil.com/?u=https://accounts.google.com"));
    }

    #[test]
    fn token_response_validation_and_redaction() {
        let token = parse_token(r#"{"access_token":"fake-access","expires_in":3600,"token_type":"Bearer","refresh_token":"fake-refresh"}"#, true).unwrap();
        assert_eq!(token.access_token, "fake-access");
        assert_eq!(token.refresh_token.as_deref(), Some("fake-refresh"));
        assert_eq!(token.expires_in, 3600);
        assert!(parse_token(r#"{"access_token":"fake-access","expires_in":3600,"token_type":"Bearer"}"#, true).is_ok());
        for successful in [true, false] {
            assert!(matches!(parse_token(r#"{"error":"invalid_grant","error_description":"fake-secret"}"#, successful), Err(AuthError::Revoked)));
        }
        for body in ["bad-json", "{}", r#"{"error":"fake-secret","error_description":"fake-secret"}"#,
            r#"{"access_token":"","expires_in":3600,"token_type":"Bearer"}"#,
            r#"{"access_token":"fake-access","expires_in":0,"token_type":"Bearer"}"#,
            r#"{"access_token":"fake-access","expires_in":3600,"token_type":"Other"}"#,
            r#"{"access_token":"fake-access","expires_in":3600,"token_type":"Bearer","refresh_token":""}"#] {
            let error = parse_token(body, true).err().unwrap().to_string();
            assert!(!error.contains("fake-secret"));
            assert!(!error.contains("fake-access"));
        }
        assert!(parse_token(r#"{"access_token":"fake-access","expires_in":3600,"token_type":"Bearer"}"#, false).is_err());
    }

    #[test]
    fn access_cache_stops_sixty_seconds_before_expiry() {
        let now = Instant::now();
        assert_eq!(cache_deadline(now, 3600).unwrap(), now + Duration::from_secs(3540));
        for lifetime in [0, 1, 59, 60] { assert_eq!(cache_deadline(now, lifetime).unwrap(), now); }
        assert!(cache_deadline(now, u64::MAX).is_err());
    }

    #[test]
    fn loopback_responds_once_and_closes_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        let thread = std::thread::spawn(move || receive_callback(listener, "test", Duration::from_secs(3)));
        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        client.write_all(b"GET /?code=fake&state=test HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("可以關閉此分頁"));
        assert!(response.contains("You can close this tab"));
        assert!(!response.contains("code=fake"));
        assert_eq!(thread.join().unwrap(), Ok("fake".into()));
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_err());
    }

    #[test]
    fn loopback_ignores_browser_preconnect_and_late_data() {
        // Edge 會先開一條不送資料的預連線；真正的請求也可能晚幾十毫秒才送到（2026-12-11 callback_io）
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || receive_callback(listener, "test", Duration::from_secs(10)));
        let idle = TcpStream::connect(addr).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        drop(idle);
        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        client.write_all(b"GET /?code=fake&state=test HTTP/1.1\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        client.write_all(b"Host: 127.0.0.1\r\n\r\n").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(thread.join().unwrap(), Ok("fake".into()));
    }

    #[test]
    fn loopback_timeout_and_request_size_are_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        assert_eq!(receive_callback(listener, "test", Duration::from_millis(30)), Err("login_timeout".into()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || receive_callback(listener, "test", Duration::from_secs(3)));
        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(&vec![b'x'; 8192]).unwrap();
        assert_eq!(thread.join().unwrap(), Err("callback_too_large".into()));
    }

    #[test]
    fn disconnect_clears_all_account_derived_cache_without_removing_file() {
        let dir = std::env::temp_dir().join(format!("aitoken-google-test-{}", random_value().unwrap()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("google-credits.json");
        assert!(clear_account_cache_at(&path).is_ok());
        std::fs::write(&path, br#"{"account":"fake-account","table":"fake-table","remaining":123}"#).unwrap();
        clear_account_cache_at(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
        // 遵守專案不刪檔規則，僅保留系統暫存目錄裡的空白假資料快取。
    }
}

