//! Subscription (OAuth) login for Claude Pro/Max and ChatGPT (Codex).
//!
//! Tokens live in `~/.hx/auth.json` (0600), never in config.toml. Providers
//! call `claude_access_token()` / `codex_access()` before every request; both
//! refresh the access token when it is close to expiry and write it back.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

// Claude (claude.ai subscription) — the public Claude Code OAuth client.
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_AUTHORIZE: &str = "https://claude.ai/oauth/authorize";
const CLAUDE_TOKEN: &str = "https://console.anthropic.com/v1/oauth/token";
const CLAUDE_REDIRECT: &str = "https://console.anthropic.com/oauth/code/callback";
const CLAUDE_SCOPE: &str = "org:create_api_key user:profile user:inference";

// ChatGPT (Codex subscription) — the public Codex CLI OAuth client.
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_ISSUER: &str = "https://auth.openai.com";
const CODEX_PORT: u16 = 1455;
const CODEX_SCOPE: &str = "openid profile email offline_access";

/// Refresh this many seconds before the token actually expires.
const REFRESH_SLACK: i64 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Claude,
    Codex,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Claude => "Claude subscription (Pro/Max)",
            Kind::Codex => "ChatGPT subscription (Codex)",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Token {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds; 0 = unknown (treated as expired).
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AuthFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<Token>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<Token>,
}

pub fn auth_path() -> PathBuf {
    if let Ok(p) = std::env::var("HX_AUTH_FILE") {
        return PathBuf::from(p);
    }
    crate::config::hx_dir().join("auth.json")
}

pub fn load() -> AuthFile {
    std::fs::read_to_string(auth_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save(file: &AuthFile) -> Result<()> {
    let path = auth_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(file)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub fn get(kind: Kind) -> Option<Token> {
    let f = load();
    match kind {
        Kind::Claude => f.claude,
        Kind::Codex => f.codex,
    }
}

fn put(kind: Kind, tok: Token) -> Result<()> {
    let mut f = load();
    match kind {
        Kind::Claude => f.claude = Some(tok),
        Kind::Codex => f.codex = Some(tok),
    }
    save(&f)
}

/// Short, non-secret description of a stored login.
pub fn describe(kind: Kind) -> Option<String> {
    let t = get(kind)?;
    let who = if t.email.is_empty() { "logged in".to_string() } else { t.email.clone() };
    Some(who)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("build http client")
}

// ---------------------------------------------------------------- PKCE

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn pkce() -> Pkce {
    let mut raw = Vec::with_capacity(48);
    for _ in 0..3 {
        raw.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    let verifier = b64url(&raw);
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    Pkce { challenge: b64url(digest.as_ref()), verifier }
}

fn random_state() -> String {
    b64url(uuid::Uuid::new_v4().as_bytes())
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect::<Vec<_>>().join("&")
}

/// Value of `key` in a URL or bare query string.
pub fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?').map(|(_, q)| q).unwrap_or(url);
    let q = q.split('#').next().unwrap_or(q);
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (decode(k) == key).then(|| decode(v))
    })
}

/// Decode the payload of a JWT without verifying it (only for display/ids).
pub fn jwt_claims(jwt: &str) -> Option<Value> {
    let part = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(not(target_os = "macos"))]
    let cmd = "xdg-open";
    let _ = std::process::Command::new(cmd)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn token_from(v: &Value, previous_refresh: &str) -> Result<Token> {
    let access = v["access_token"].as_str().unwrap_or("").to_string();
    if access.is_empty() {
        bail!("no access_token in response");
    }
    let refresh = v["refresh_token"].as_str().filter(|s| !s.is_empty()).unwrap_or(previous_refresh).to_string();
    let expires_in = v["expires_in"].as_i64().unwrap_or(3600);
    Ok(Token {
        access_token: access,
        refresh_token: refresh,
        expires_at: now() + expires_in,
        id_token: v["id_token"].as_str().unwrap_or("").to_string(),
        ..Default::default()
    })
}

async fn read_json(resp: reqwest::Response, what: &str) -> Result<Value> {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("{what} failed: HTTP {status}: {}", crate::provider::truncate(&body, 300));
    }
    serde_json::from_str(&body).with_context(|| format!("{what}: invalid JSON"))
}

// ---------------------------------------------------------------- Claude

pub struct ClaudeLogin {
    pub url: String,
    pkce: Pkce,
}

pub fn claude_begin() -> ClaudeLogin {
    let pkce = pkce();
    let url = format!(
        "{CLAUDE_AUTHORIZE}?code=true&{}",
        query(&[
            ("client_id", CLAUDE_CLIENT_ID),
            ("response_type", "code"),
            ("redirect_uri", CLAUDE_REDIRECT),
            ("scope", CLAUDE_SCOPE),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("state", &pkce.verifier),
        ])
    );
    ClaudeLogin { url, pkce }
}

/// Exchange the `code#state` string shown on the callback page.
pub async fn claude_finish(login: &ClaudeLogin, pasted: &str) -> Result<Token> {
    let pasted = pasted.trim();
    let (code, state) = match pasted.split_once('#') {
        Some((c, s)) => (c.to_string(), s.to_string()),
        None => match query_param(pasted, "code") {
            Some(c) => (c, query_param(pasted, "state").unwrap_or_else(|| login.pkce.verifier.clone())),
            None => (pasted.to_string(), login.pkce.verifier.clone()),
        },
    };
    if code.is_empty() {
        bail!("empty authorization code");
    }
    let resp = http()?
        .post(CLAUDE_TOKEN)
        .json(&json!({
            "grant_type": "authorization_code",
            "code": code,
            "state": state,
            "client_id": CLAUDE_CLIENT_ID,
            "redirect_uri": CLAUDE_REDIRECT,
            "code_verifier": login.pkce.verifier,
        }))
        .send()
        .await
        .context("token request failed")?;
    let v = read_json(resp, "Claude token exchange").await?;
    let mut tok = token_from(&v, "")?;
    tok.email = v["account"]["email_address"].as_str().unwrap_or("").to_string();
    put(Kind::Claude, tok.clone())?;
    Ok(tok)
}

/// A valid Claude access token, refreshing it when needed.
pub async fn claude_access_token() -> Result<String> {
    let tok = get(Kind::Claude).ok_or_else(|| anyhow!("not logged in to Claude — run `hx init` (subscription)"))?;
    if tok.expires_at - REFRESH_SLACK > now() {
        return Ok(tok.access_token);
    }
    let resp = http()?
        .post(CLAUDE_TOKEN)
        .json(&json!({
            "grant_type": "refresh_token",
            "refresh_token": tok.refresh_token,
            "client_id": CLAUDE_CLIENT_ID,
        }))
        .send()
        .await
        .context("Claude token refresh failed")?;
    let v = read_json(resp, "Claude token refresh").await?;
    let mut next = token_from(&v, &tok.refresh_token)?;
    next.email = tok.email;
    put(Kind::Claude, next.clone())?;
    Ok(next.access_token)
}

// ---------------------------------------------------------------- Codex

pub struct CodexLogin {
    pub url: String,
    pkce: Pkce,
    state: String,
    redirect: String,
}

pub fn codex_begin() -> CodexLogin {
    let pkce = pkce();
    let state = random_state();
    let redirect = format!("http://localhost:{CODEX_PORT}/auth/callback");
    let url = format!(
        "{CODEX_ISSUER}/oauth/authorize?{}",
        query(&[
            ("response_type", "code"),
            ("client_id", CODEX_CLIENT_ID),
            ("redirect_uri", &redirect),
            ("scope", CODEX_SCOPE),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("state", &state),
            ("originator", "codex_cli_rs"),
        ])
    );
    CodexLogin { url, pkce, state, redirect }
}

const CALLBACK_PAGE: &str = "<!doctype html><meta charset=utf-8><title>hx</title>\
<body style=\"font-family:system-ui;padding:3em\"><h2>Helix: login complete</h2>\
<p>You can close this tab and return to the terminal.</p></body>";

/// Wait for the browser redirect on localhost:1455; returns the `code`.
/// Gives up after `timeout` so the caller can offer a paste fallback.
pub async fn codex_wait_callback(login: &CodexLogin, timeout: Duration) -> Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", CODEX_PORT))
        .await
        .with_context(|| format!("port {CODEX_PORT} is busy (another login running?)"))?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let accepted = tokio::time::timeout_at(deadline, listener.accept()).await;
        let (mut sock, _) = match accepted {
            Ok(r) => r?,
            Err(_) => bail!("timed out waiting for the browser"),
        };
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]);
        let target = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
        if !target.starts_with("/auth/callback") {
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n").await;
            continue;
        }
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{CALLBACK_PAGE}",
            CALLBACK_PAGE.len()
        );
        let _ = sock.write_all(reply.as_bytes()).await;
        if let Some(err) = query_param(&target, "error") {
            bail!("login refused: {err}");
        }
        if query_param(&target, "state").as_deref() != Some(login.state.as_str()) {
            bail!("state mismatch in callback (possible stale tab) — try again");
        }
        return query_param(&target, "code").ok_or_else(|| anyhow!("callback had no code"));
    }
}

/// Accept a pasted redirect URL (or bare code) for headless machines.
pub fn codex_code_from_paste(login: &CodexLogin, pasted: &str) -> Result<String> {
    let pasted = pasted.trim();
    if pasted.contains("code=") {
        if let Some(st) = query_param(pasted, "state") {
            if st != login.state {
                bail!("state mismatch — use the URL from this login attempt");
            }
        }
        return query_param(pasted, "code").ok_or_else(|| anyhow!("no code in the pasted URL"));
    }
    if pasted.is_empty() {
        bail!("empty input");
    }
    Ok(pasted.to_string())
}

fn codex_identity(tok: &mut Token) {
    let claims = jwt_claims(&tok.id_token).or_else(|| jwt_claims(&tok.access_token));
    if let Some(c) = claims {
        let auth = &c["https://api.openai.com/auth"];
        if let Some(id) = auth["chatgpt_account_id"].as_str() {
            tok.account_id = id.to_string();
        }
        if let Some(e) = c["email"].as_str().or_else(|| c["https://api.openai.com/profile"]["email"].as_str()) {
            tok.email = e.to_string();
        }
    }
}

pub async fn codex_finish(login: &CodexLogin, code: &str) -> Result<Token> {
    let body = query(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &login.redirect),
        ("client_id", CODEX_CLIENT_ID),
        ("code_verifier", &login.pkce.verifier),
    ]);
    let resp = http()?
        .post(format!("{CODEX_ISSUER}/oauth/token"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .context("token request failed")?;
    let v = read_json(resp, "ChatGPT token exchange").await?;
    let mut tok = token_from(&v, "")?;
    codex_identity(&mut tok);
    if tok.account_id.is_empty() {
        bail!("login worked but no ChatGPT account id was returned (is this account on a Plus/Pro/Team plan?)");
    }
    put(Kind::Codex, tok.clone())?;
    Ok(tok)
}

/// (access token, ChatGPT account id), refreshing when needed.
pub async fn codex_access() -> Result<(String, String)> {
    let tok = get(Kind::Codex).ok_or_else(|| anyhow!("not logged in to ChatGPT — run `hx init` (subscription)"))?;
    if tok.expires_at - REFRESH_SLACK > now() {
        return Ok((tok.access_token, tok.account_id));
    }
    let resp = http()?
        .post(format!("{CODEX_ISSUER}/oauth/token"))
        .json(&json!({
            "client_id": CODEX_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": tok.refresh_token,
            "scope": "openid profile email",
        }))
        .send()
        .await
        .context("ChatGPT token refresh failed")?;
    let v = read_json(resp, "ChatGPT token refresh").await?;
    let mut next = token_from(&v, &tok.refresh_token)?;
    if next.id_token.is_empty() {
        next.id_token = tok.id_token.clone();
    }
    codex_identity(&mut next);
    if next.account_id.is_empty() {
        next.account_id = tok.account_id;
    }
    if next.email.is_empty() {
        next.email = tok.email;
    }
    put(Kind::Codex, next.clone())?;
    Ok((next.access_token, next.account_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_s256_of_verifier() {
        let p = pkce();
        assert!(p.verifier.len() >= 43);
        let d = ring::digest::digest(&ring::digest::SHA256, p.verifier.as_bytes());
        assert_eq!(p.challenge, b64url(d.as_ref()));
        assert!(!p.challenge.contains('='));
    }

    #[test]
    fn query_param_reads_urls_and_fragments() {
        let u = "http://localhost:1455/auth/callback?code=ab%2Fc&state=xyz#frag";
        assert_eq!(query_param(u, "code").as_deref(), Some("ab/c"));
        assert_eq!(query_param(u, "state").as_deref(), Some("xyz"));
        assert_eq!(query_param(u, "nope"), None);
    }

    #[test]
    fn jwt_claims_decodes_payload() {
        let payload = b64url(br#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acc-1"},"email":"a@b.c"}"#);
        let jwt = format!("e30.{payload}.sig");
        let mut t = Token { id_token: jwt, ..Default::default() };
        codex_identity(&mut t);
        assert_eq!(t.account_id, "acc-1");
        assert_eq!(t.email, "a@b.c");
    }

    #[test]
    fn authorize_urls_carry_pkce() {
        let c = claude_begin();
        assert!(c.url.starts_with(CLAUDE_AUTHORIZE));
        assert!(c.url.contains("code_challenge_method=S256"));
        let x = codex_begin();
        assert!(x.url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"));
        assert!(x.url.contains(&format!("state={}", x.state)));
    }
}
