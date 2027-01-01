use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Json, Redirect, Response},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::state::AppState;

const COOKIE_NAME: &str = "msm_session";
const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
/// The only endpoint `api_token` gives access to
const TOKEN_PATH: &str = "/api/homepage";
const LOGIN_HTML: &str = include_str!("ui/login.html");

/// Logged-in browser sessions: token → expiry. Kept in memory, so a restart logs everyone out.
#[derive(Default)]
pub struct Sessions(Mutex<HashMap<String, Instant>>);

const MAX_FAILED_LOGINS: u32 = 10;
const FAILED_LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);

/// Wrong-password counts per client address: address → (attempts, start of the window).
#[derive(Default)]
pub struct LoginLimiter(Mutex<HashMap<IpAddr, (u32, Instant)>>);

impl LoginLimiter {
    /// Counts an attempt and says whether it may go ahead. Counted before the password is
    /// checked, so parallel guesses can't slip past the limit.
    async fn try_attempt(&self, ip: IpAddr, now: Instant) -> bool {
        let mut attempts = self.0.lock().await;
        attempts.retain(|_, (_, since)| now.duration_since(*since) < FAILED_LOGIN_WINDOW);
        let (count, _) = attempts.entry(ip).or_insert((0, now));
        if *count >= MAX_FAILED_LOGINS {
            return false;
        }
        *count += 1;
        true
    }

    async fn reset(&self, ip: IpAddr) {
        self.0.lock().await.remove(&ip);
    }
}

fn password(state: &AppState) -> Option<&str> {
    state.global_config.web.as_ref()?.password.as_deref().filter(|p| !p.is_empty())
}

fn api_token(state: &AppState) -> Option<&str> {
    state.global_config.web.as_ref()?.api_token.as_deref().filter(|t| !t.is_empty())
}

/// Compares secrets without leaking their length or content through timing.
fn secrets_equal(a: &str, b: &str) -> bool {
    let (ha, hb) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    ha.iter().zip(hb.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .expect("failed to read /dev/urandom");
    hex::encode(bytes)
}

fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(COOKIE_NAME)?.strip_prefix('='))
}

async fn has_session(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(token) = session_cookie(headers) else { return false };
    let mut sessions = state.sessions.0.lock().await;
    match sessions.get(token) {
        Some(expiry) if *expiry > Instant::now() => true,
        Some(_) => {
            sessions.remove(token);
            false
        }
        None => false,
    }
}

fn has_api_token(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(expected) = api_token(state) else { return false };
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| secrets_equal(t.trim(), expected))
}

/// Anything that changes state must come from the dashboard itself or not from a web page at
/// all (curl/scripts) — this stops other sites from driving MSM through your browser.
/// Browsers send Sec-Fetch-Site only to https and localhost, so for plain-http LAN addresses
/// the Origin header has to match the address the request was sent to.
fn is_cross_site(req: &Request) -> bool {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    if let Some(site) = req.headers().get("sec-fetch-site") {
        return site != "same-origin" && site != "none";
    }
    let Some(origin) = req.headers().get(header::ORIGIN) else { return false };
    let origin_host = origin.to_str().ok().and_then(|o| o.split_once("://")).map(|(_, host)| host);
    let sent_to = request_host(req);
    !matches!((origin_host, sent_to), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b))
}

fn request_host(req: &Request) -> Option<&str> {
    match req.headers().get(header::HOST) {
        Some(host) => host.to_str().ok(),
        None => req.uri().authority().map(|a| a.as_str()),
    }
}

/// "example.com:8080" → "example.com", "[::1]:8080" → "::1"
fn without_port(host: &str) -> &str {
    if let Some(v6) = host.strip_prefix('[') {
        return v6.split(']').next().unwrap_or(v6);
    }
    host.split(':').next().unwrap_or(host)
}

/// Guards against DNS rebinding, where a website points its own domain at MSM's address to pass
/// as same-origin. Only public domain names can be used for that, so IP addresses, single-word
/// names and suffixes reserved for local networks are always fine.
fn is_trusted_host(host: &str, allowed: &[String]) -> bool {
    const LOCAL_SUFFIXES: &[&str] = &[".localhost", ".local", ".lan", ".internal", ".home.arpa"];
    let host = without_port(host).trim_end_matches('.').to_ascii_lowercase();
    host.parse::<IpAddr>().is_ok()
        || !host.contains('.')
        || LOCAL_SUFFIXES.iter().any(|s| host.ends_with(s))
        || allowed.iter().any(|a| a.eq_ignore_ascii_case(&host))
}

fn has_trusted_host(state: &AppState, req: &Request) -> bool {
    let allowed = state.global_config.web.as_ref().map(|w| w.allowed_hosts.as_slice()).unwrap_or_default();
    // Browsers always send a host; a request without one isn't from a web page
    request_host(req).is_none_or(|host| is_trusted_host(host, allowed))
}

/// Headers for every page, including the public player pages.
pub async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    for (name, value) in [
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        // Player page addresses contain their secret token
        (header::REFERRER_POLICY, "same-origin"),
    ] {
        res.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    res
}

pub async fn require_auth(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if is_cross_site(&req) {
        return (StatusCode::FORBIDDEN, "Cross-site request refused").into_response();
    }
    let path = req.uri().path();
    // Player pages are public; their random token is the secret
    let is_player_page = path.starts_with("/pack/");
    if password(&state).is_none() {
        // With a password this isn't needed: another domain never gets the session cookie
        if !is_player_page && !has_trusted_host(&state, &req) {
            return (
                StatusCode::FORBIDDEN,
                "MSM doesn't recognise this address. Add its host name to allowed_hosts under [web] in config.toml, or set a password.",
            ).into_response();
        }
        return next.run(req).await;
    }

    let public = is_player_page || matches!(path, "/login" | "/api/login" | "/style.css");
    // The API token only covers the status summary: other GETs expose passwords, configs and backups
    let token_ok = *req.method() == Method::GET && path == TOKEN_PATH && has_api_token(&state, req.headers());

    if public || token_ok || has_session(&state, req.headers()).await {
        return next.run(req).await;
    }
    if path.starts_with("/api/") || path == "/events" {
        (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "Not logged in" }))).into_response()
    } else {
        Redirect::to("/login").into_response()
    }
}

pub fn has_password(state: &AppState) -> bool {
    password(state).is_some()
}

pub fn warn_if_open(state: &AppState) {
    if password(state).is_none() {
        tracing::warn!(
            "No [web] password set in config.toml — anyone who can reach the dashboard can control your servers"
        );
    }
}

pub async fn login_page(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if password(&state).is_none() || has_session(&state, &headers).await {
        return Redirect::to("/").into_response();
    }
    Html(LOGIN_HTML).into_response()
}

#[derive(Deserialize)]
pub struct LoginRequest {
    pub password: String,
}

/// `Secure` keeps the cookie off plain http; only possible when a proxy serves MSM over https.
fn session_cookie_header(headers: &HeaderMap, token: &str, max_age_secs: u64) -> String {
    let is_https = headers.get("x-forwarded-proto").is_some_and(|p| p == "https");
    let secure = if is_https { "; Secure" } else { "" };
    format!("{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age_secs}{secure}")
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Response {
    let Some(expected) = password(&state) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    if !state.login_limiter.try_attempt(client.ip(), Instant::now()).await {
        tracing::warn!("Dashboard login refused: too many wrong passwords");
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({ "error": "Too many wrong passwords. Try again in 15 minutes." })),
        ).into_response();
    }
    if !secrets_equal(&req.password, expected) {
        tracing::warn!("Failed dashboard login attempt");
        // Slow down password guessing
        tokio::time::sleep(Duration::from_secs(1)).await;
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "Wrong password" }))).into_response();
    }

    state.login_limiter.reset(client.ip()).await;
    let token = random_token();
    {
        let mut sessions = state.sessions.0.lock().await;
        let now = Instant::now();
        sessions.retain(|_, expiry| *expiry > now);
        sessions.insert(token.clone(), now + SESSION_TTL);
    }
    let cookie = session_cookie_header(&headers, &token, SESSION_TTL.as_secs());
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response()
}

pub async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(token) = session_cookie(&headers) {
        state.sessions.0.lock().await.remove(token);
    }
    let cookie = session_cookie_header(&headers, "", 0);
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response()
}

/// Tells the dashboard whether to show the log-out button.
pub async fn session_info(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "auth_enabled": password(&state).is_some() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_secrets() {
        assert!(secrets_equal("hunter2", "hunter2"));
        assert!(!secrets_equal("hunter2", "hunter3"));
        assert!(!secrets_equal("hunter2", "hunter22"));
        assert!(!secrets_equal("", "x"));
    }

    fn post(headers: &[(&str, &str)]) -> Request {
        let mut req = axum::http::Request::post("/api/x");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        req.body(axum::body::Body::empty()).unwrap()
    }

    #[test]
    fn refuses_cross_site_changes() {
        let host = ("host", "192.168.1.5:8080");
        assert!(!is_cross_site(&post(&[host])), "curl");
        assert!(!is_cross_site(&post(&[host, ("origin", "http://192.168.1.5:8080")])));
        assert!(is_cross_site(&post(&[host, ("origin", "http://evil.example")])));
        assert!(is_cross_site(&post(&[host, ("origin", "http://192.168.1.5:3000")])), "other port");
        assert!(is_cross_site(&post(&[host, ("origin", "null")])));
        assert!(is_cross_site(&post(&[host, ("sec-fetch-site", "cross-site")])));
        // A proxy may rewrite Host; the browser's own verdict wins
        assert!(!is_cross_site(&post(&[host, ("sec-fetch-site", "same-origin"), ("origin", "https://mc.example.com")])));
    }

    #[test]
    fn trusts_only_local_or_allowed_hosts() {
        let allowed = vec!["mc.example.com".to_string()];
        for ok in ["192.168.1.5:8080", "[fd00::1]:8080", "localhost:8080", "sol:8080", "msm", "sol.lan", "sol.local:80", "MC.example.com"] {
            assert!(is_trusted_host(ok, &allowed), "{ok}");
        }
        for bad in ["evil.example:8080", "192.168.1.5.evil.example", "mc.example.com.evil.example", "evillan.com"] {
            assert!(!is_trusted_host(bad, &allowed), "{bad}");
        }
    }

    #[tokio::test]
    async fn limits_failed_logins_per_address() {
        let limiter = LoginLimiter::default();
        let (a, b): (IpAddr, IpAddr) = ("10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap());
        let now = Instant::now();
        for _ in 0..MAX_FAILED_LOGINS {
            assert!(limiter.try_attempt(a, now).await);
        }
        assert!(!limiter.try_attempt(a, now).await);
        assert!(limiter.try_attempt(b, now).await, "other addresses unaffected");
        assert!(limiter.try_attempt(a, now + FAILED_LOGIN_WINDOW).await, "allowed again later");
    }

    #[test]
    fn cookie_is_secure_behind_https_proxy() {
        let mut h = HeaderMap::new();
        assert!(!session_cookie_header(&h, "t", 1).contains("Secure"));
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        assert!(session_cookie_header(&h, "t", 1).ends_with("; Secure"));
    }

    #[test]
    fn finds_session_cookie() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, "theme=dark; msm_session=abc123; other=1".parse().unwrap());
        assert_eq!(session_cookie(&h), Some("abc123"));
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, "msm_sessionx=nope".parse().unwrap());
        assert_eq!(session_cookie(&h), None);
    }
}
