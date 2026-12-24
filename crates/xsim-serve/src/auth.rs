//! Bearer token, `HS256` `OAuth2` JWT verification, and `/oauth/token` exchange (`#[forbid(unsafe_code)]`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::codec_ffi::CodecPreference;
pub use crate::codec_ffi::{DEFAULT_H264_FPS, DEFAULT_STREAM_H264_FPS};
use crate::config::{ServeConfig, parse_serve_args_with_codec_fallback};
use crate::prefetch::prefetch_enabled;
use crate::websocket::base64_encode;

/// Runtime options extending `ServeConfig` without breaking literal struct initializers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeOptions {
    pub auth: AuthConfig,
    pub codec_preference: CodecPreference,
    /// Default `H.264` stream frame rate (`1..=240`); `?fps=` overrides it per connection.
    ///
    /// Defaults to [`DEFAULT_STREAM_H264_FPS`] regardless of display refresh unless
    /// `XSIM_SERVE_H264_FPS` is set explicitly.
    pub target_fps: u32,
    pub state_dir: Option<PathBuf>,
    pub mcp_enabled: bool,
    /// Only an explicit `pipewire` or `pulse` source enables live microphone input.
    pub mic_source: Option<String>,
    /// Warm the configured dyld cache in the background unless opted out.
    pub dyld_prefetch_enabled: bool,
    /// Host TCP loopback ports explicitly bridged into an isolated container.
    pub allow_host_ports: Vec<u16>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            auth: AuthConfig::default(),
            codec_preference: CodecPreference::Auto,
            target_fps: DEFAULT_STREAM_H264_FPS,
            state_dir: None,
            mcp_enabled: true,
            mic_source: None,
            dyld_prefetch_enabled: true,
            allow_host_ports: Vec::new(),
        }
    }
}

impl ServeOptions {
    /// Parse daemon arguments with defaults supplied by an explicit variable lookup.
    ///
    /// # Errors
    /// Returns the usage text or validation error from the command-line parser.
    pub fn from_args_and_lookup(
        args: impl IntoIterator<Item = String>,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<(ServeConfig, Self), String> {
        // Apply defaults through the existing parser so repeated tokens accumulate,
        // explicit flags win (even --codec auto), and control paths remain fallbacks.
        let mut combined = Vec::new();
        for (key, flag) in [
            ("XSIM_SERVE_AUTH_TOKEN", "--auth-token"),
            ("XSIM_SERVE_OAUTH_SECRET", "--oauth-secret"),
            ("XSIM_SERVE_OAUTH_ISSUER", "--oauth-issuer"),
            ("XSIM_SERVE_OAUTH_AUDIENCE", "--oauth-audience"),
            ("XSIM_STATE_DIR", "--state-dir"),
            ("XSIM_ALLOW_HOST_PORTS", "--allow-host-port"),
        ] {
            if let Some(raw) = lookup(key)
                && !raw.trim().is_empty()
            {
                combined.extend([flag.to_owned(), raw.trim().to_owned()]);
            }
        }
        if lookup("XSIM_SERVE_DISABLE_MCP")
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
        {
            combined.push("--disable-mcp".to_owned());
        }
        combined.extend(args);
        let (config, mut opts) = parse_serve_args_with_codec_fallback(&combined, || {
            lookup("XSIM_H264_CODEC")
                .filter(|raw| !raw.trim().is_empty())
                .or_else(|| {
                    // Only the legacy variable silently ignores unsupported values.
                    lookup("XSIM_SERVE_CODEC").filter(|raw| CodecPreference::parse(raw).is_ok())
                })
        })?;
        if let Some(fps) = target_fps_from_vars(lookup("XSIM_SERVE_H264_FPS").as_deref()) {
            opts.target_fps = fps;
        }
        opts.mic_source = lookup("XSIM_SERVE_MIC_SOURCE");
        opts.dyld_prefetch_enabled = prefetch_enabled(lookup("XSIM_DYLD_PREFETCH").as_deref());
        Ok((config, opts))
    }
}

/// Resolve the `H.264` stream fps from an explicit `XSIM_SERVE_H264_FPS`, clamped `1..=240`.
///
/// The display refresh (`XSIM_REFRESH_CENTIHZ`) deliberately does not influence the stream rate.
fn target_fps_from_vars(fps_raw: Option<&str>) -> Option<u32> {
    fps_raw
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map(|fps| fps.clamp(1, 240))
}

/// Parse a `?fps=` query value: `None` keeps `default_fps`; otherwise it must be `1..=240`.
///
/// # Errors
/// Returns `"invalid_fps"` when the value is not an integer in `1..=240`.
pub fn parse_stream_fps(raw: Option<&str>, default_fps: u32) -> Result<u32, &'static str> {
    match raw {
        None => Ok(default_fps),
        Some(text) => match text.parse::<u32>() {
            Ok(fps) if (1..=240).contains(&fps) => Ok(fps),
            _ => Err("invalid_fps"),
        },
    }
}

/// Bearer token + `OAuth2` (`HS256` JWT) configuration for remote `xsim-serve` sharing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AuthConfig {
    /// Restrict every client to viewing, even with a full-access token.
    pub watch_only: bool,
    pub static_token_sha256: Vec<[u8; 32]>,
    pub oauth_hs256_secret: Option<Vec<u8>>,
    pub oauth_issuer: Option<String>,
    pub oauth_audience: Option<String>,
    pub oauth_clients: Vec<(String, [u8; 32])>,
    pub token_ttl_secs: u64,
}

impl AuthConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.watch_only
            && self.static_token_sha256.is_empty()
            && self.oauth_hs256_secret.as_ref().is_none_or(Vec::is_empty)
        {
            return Err("--watch-only requires --auth-token or --oauth-secret".into());
        }
        Ok(())
    }

    /// Construct a disabled auth configuration (local development default).
    #[must_use]
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Add one static bearer sharing token stored as its `SHA-256` digest.
    pub fn add_static_token(&mut self, token: &str) {
        self.static_token_sha256
            .push(sha256_bytes(token.as_bytes()));
    }

    /// Add one `OAuth2` `client_credentials` client storing its secret as `SHA-256`.
    pub fn add_oauth_client(&mut self, client_id: &str, client_secret: &str) {
        self.oauth_clients
            .push((client_id.to_owned(), sha256_bytes(client_secret.as_bytes())));
    }

    /// Return `true` if either static tokens or `OAuth2` `HS256` validation are configured.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        !self.static_token_sha256.is_empty()
            || self.oauth_hs256_secret.is_some()
            || !self.oauth_clients.is_empty()
    }

    fn effective_ttl_secs(&self) -> u64 {
        if self.token_ttl_secs == 0 {
            3600
        } else {
            self.token_ttl_secs
        }
    }
}

/// Validated caller identity/scopes extracted from a static token or `HS256` JWT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthClaims {
    pub subject: String,
    pub scopes: Vec<String>,
    pub exp: u64,
}

#[derive(Debug, Deserialize, Serialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    typ: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct JwtPayload {
    sub: String,
    #[serde(default)]
    iss: Option<String>,
    #[serde(default)]
    aud: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    exp: u64,
    #[serde(default)]
    iat: u64,
}

/// Authorization decision for an incoming HTTP / WebSocket request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthDecision {
    Allow(Option<AuthClaims>),
    Unauthorized(&'static str),
    Forbidden(&'static str),
}

/// Current UNIX epoch seconds.
#[must_use]
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Authorize an HTTP request by method, path, headers, and optional `?token=` query param.
#[must_use]
pub fn authorize_request(
    cfg: &AuthConfig,
    method: &str,
    path: &str,
    headers: &BTreeMap<String, String>,
    query_token: Option<&str>,
    now_secs: u64,
) -> AuthDecision {
    if !cfg.is_enabled() {
        if cfg.watch_only && method != "GET" {
            return AuthDecision::Forbidden("watch-only viewer");
        }
        return AuthDecision::Allow(None);
    }
    if is_public_route(method, path) {
        return AuthDecision::Allow(None);
    }
    let Some(token) = extract_bearer_token(headers, query_token) else {
        return AuthDecision::Unauthorized("missing bearer or ?token= credential");
    };
    let Ok(claims) = verify_token(cfg, token, now_secs) else {
        return AuthDecision::Unauthorized("invalid or expired credential");
    };
    if cfg.watch_only && method != "GET" {
        return AuthDecision::Forbidden("watch-only viewer");
    }
    let required_scope = if cfg.watch_only {
        "read"
    } else {
        required_scope_for_route(method, path)
    };
    if !claims_have_scope(&claims, required_scope) {
        return AuthDecision::Forbidden("insufficient OAuth scope");
    }
    AuthDecision::Allow(Some(claims))
}

fn is_public_route(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/health" | "/" | "/hub") | ("POST", "/oauth/token")
    )
}

fn required_scope_for_route(method: &str, path: &str) -> &'static str {
    if path == "/mcp" {
        return "mcp";
    }
    if path == "/input" || path == "/ws" {
        return "input";
    }
    if path.starts_with("/control/")
        || path == "/shutdown"
        || (path == "/clipboard" && method == "POST")
    {
        return "control";
    }
    "read"
}

fn claims_have_scope(claims: &AuthClaims, required: &str) -> bool {
    claims
        .scopes
        .iter()
        .any(|s| s == required || s == "*" || s == "admin")
}

/// Extract bearer token from `Authorization: Bearer ...`, `X-Xsim-Token`, or `?token=`.
#[must_use]
pub fn extract_bearer_token<'a>(
    headers: &'a BTreeMap<String, String>,
    query_token: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(auth) = headers.get("authorization") {
        let trimmed = auth.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let tok = rest.trim();
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    if let Some(xsim_tok) = headers.get("x-xsim-token") {
        let tok = xsim_tok.trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    query_token.map(str::trim).filter(|s| !s.is_empty())
}

/// Verify either a configured static token or a signed `HS256` `OAuth2` JWT.
///
/// # Errors
/// Returns an error string when verification fails or the token is expired.
pub fn verify_token(cfg: &AuthConfig, token: &str, now_secs: u64) -> Result<AuthClaims, String> {
    let digest = sha256_bytes(token.as_bytes());
    if cfg
        .static_token_sha256
        .iter()
        .any(|expected| ct_eq(&digest, expected))
    {
        return Ok(AuthClaims {
            subject: "static-token".to_owned(),
            scopes: vec![
                "read".to_owned(),
                "input".to_owned(),
                "control".to_owned(),
                "mcp".to_owned(),
            ],
            exp: u64::MAX,
        });
    }
    let Some(secret) = cfg.oauth_hs256_secret.as_deref() else {
        return Err("token mismatch".to_owned());
    };
    verify_jwt_hs256(token, secret, cfg, now_secs)
}

/// Handle `POST /oauth/token` (`grant_type=client_credentials`) returning `(status, json)`.
#[must_use]
pub fn handle_oauth_token_request(
    cfg: &AuthConfig,
    body: &[u8],
    content_type: Option<&str>,
    now_secs: u64,
) -> (u16, String) {
    let Some(secret) = cfg.oauth_hs256_secret.as_deref() else {
        return (
            503,
            r#"{"error":"unsupported_grant_type","error_description":"OAuth HS256 secret is not configured"}"#.to_owned(),
        );
    };
    let Ok(params) = parse_token_params(body, content_type) else {
        return (400, r#"{"error":"invalid_request"}"#.to_owned());
    };
    if params.get("grant_type").map(String::as_str) != Some("client_credentials") {
        return (400, r#"{"error":"unsupported_grant_type"}"#.to_owned());
    }
    let client_id = params.get("client_id").map_or("", String::as_str);
    let client_secret = params.get("client_secret").map_or("", String::as_str);
    if !validate_client_credentials(cfg, client_id, client_secret) {
        return (401, r#"{"error":"invalid_client"}"#.to_owned());
    }
    let scope = params
        .get("scope")
        .map_or("read input control mcp", String::as_str);
    let ttl = cfg.effective_ttl_secs();
    let exp = now_secs.saturating_add(ttl);
    match issue_jwt_hs256(
        secret,
        client_id,
        scope,
        cfg.oauth_issuer.as_deref(),
        cfg.oauth_audience.as_deref(),
        now_secs,
        exp,
    ) {
        Ok(jwt) => {
            let json = serde_json::json!({
                "access_token": jwt,
                "token_type": "Bearer",
                "expires_in": ttl,
                "scope": scope,
            });
            (200, json.to_string())
        }
        Err(_) => (500, r#"{"error":"server_error"}"#.to_owned()),
    }
}

fn validate_client_credentials(cfg: &AuthConfig, client_id: &str, client_secret: &str) -> bool {
    if client_id.is_empty() || client_secret.is_empty() {
        return false;
    }
    let secret_sha = sha256_bytes(client_secret.as_bytes());
    if cfg
        .oauth_clients
        .iter()
        .any(|(id, expected_sha)| id == client_id && ct_eq(&secret_sha, expected_sha))
    {
        return true;
    }
    cfg.static_token_sha256
        .iter()
        .any(|expected| ct_eq(&secret_sha, expected))
}

fn parse_token_params(
    body: &[u8],
    content_type: Option<&str>,
) -> Result<BTreeMap<String, String>, String> {
    let text = std::str::from_utf8(body).map_err(|_| "non-utf8 token body".to_owned())?;
    let is_json = content_type
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"))
        || text.trim_start().starts_with('{');
    if is_json {
        let map: BTreeMap<String, String> =
            serde_json::from_str(text).map_err(|e| format!("bad json: {e}"))?;
        return Ok(map);
    }
    let mut out = BTreeMap::new();
    for pair in text.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    Ok(out)
}

/// Issue a signed `HS256` `JWT` token for tests and `POST /oauth/token`.
///
/// # Errors
/// Returns an error if header or payload JSON serialization fails.
pub fn issue_jwt_hs256(
    secret: &[u8],
    subject: &str,
    scope: &str,
    issuer: Option<&str>,
    audience: Option<&str>,
    iat: u64,
    exp: u64,
) -> Result<String, String> {
    let hdr = JwtHeader {
        alg: "HS256".to_owned(),
        typ: Some("JWT".to_owned()),
    };
    let payload = JwtPayload {
        sub: subject.to_owned(),
        iss: issuer.map(str::to_owned),
        aud: audience.map(str::to_owned),
        scope: Some(scope.to_owned()),
        exp,
        iat,
    };
    let hdr_b64 = base64url_encode(
        serde_json::to_string(&hdr)
            .map_err(|e| e.to_string())?
            .as_bytes(),
    );
    let pay_b64 = base64url_encode(
        serde_json::to_string(&payload)
            .map_err(|e| e.to_string())?
            .as_bytes(),
    );
    let signing_input = format!("{hdr_b64}.{pay_b64}");
    let sig = hmac_sha256(secret, signing_input.as_bytes());
    let sig_b64 = base64url_encode(&sig);
    Ok(format!("{signing_input}.{sig_b64}"))
}

fn verify_jwt_hs256(
    token: &str,
    secret: &[u8],
    cfg: &AuthConfig,
    now_secs: u64,
) -> Result<AuthClaims, String> {
    let mut parts = token.split('.');
    let hdr_b64 = parts
        .next()
        .ok_or_else(|| "missing jwt header".to_owned())?;
    let pay_b64 = parts
        .next()
        .ok_or_else(|| "missing jwt payload".to_owned())?;
    let sig_b64 = parts
        .next()
        .ok_or_else(|| "missing jwt signature".to_owned())?;
    if parts.next().is_some() {
        return Err("unexpected extra jwt segment".to_owned());
    }
    let hdr_bytes = base64url_decode(hdr_b64)?;
    let hdr: JwtHeader = serde_json::from_slice(&hdr_bytes).map_err(|e| e.to_string())?;
    if hdr.alg != "HS256" {
        return Err(format!("unsupported jwt alg {}", hdr.alg));
    }
    let sig_bytes = base64url_decode(sig_b64)?;
    let signing_input = format!("{hdr_b64}.{pay_b64}");
    let expected = hmac_sha256(secret, signing_input.as_bytes());
    if !ct_eq(&sig_bytes, &expected) {
        return Err("invalid jwt signature".to_owned());
    }
    let pay_bytes = base64url_decode(pay_b64)?;
    let payload: JwtPayload = serde_json::from_slice(&pay_bytes).map_err(|e| e.to_string())?;
    if payload.exp <= now_secs {
        return Err("jwt expired".to_owned());
    }
    if let Some(expected_iss) = &cfg.oauth_issuer
        && payload.iss.as_deref() != Some(expected_iss.as_str())
    {
        return Err("jwt issuer mismatch".to_owned());
    }
    if let Some(expected_aud) = &cfg.oauth_audience
        && payload.aud.as_deref() != Some(expected_aud.as_str())
    {
        return Err("jwt audience mismatch".to_owned());
    }
    let scopes = payload
        .scope
        .as_deref()
        .unwrap_or("read")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    Ok(AuthClaims {
        subject: payload.sub,
        scopes,
        exp: payload.exp,
    })
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut block_key = [0_u8; 64];
    if key.len() > 64 {
        let hashed = sha256_bytes(key);
        if let Some(slot) = block_key.get_mut(..32) {
            slot.copy_from_slice(&hashed);
        }
    } else if let Some(slot) = block_key.get_mut(..key.len()) {
        slot.copy_from_slice(key);
    }
    let mut i_pad = [0x36_u8; 64];
    let mut o_pad = [0x5c_u8; 64];
    for (idx, &kb) in block_key.iter().enumerate() {
        if let Some(s) = i_pad.get_mut(idx) {
            *s ^= kb;
        }
        if let Some(s) = o_pad.get_mut(idx) {
            *s ^= kb;
        }
    }
    let mut inner = Sha256::new();
    inner.update(i_pad);
    inner.update(msg);
    let inner_digest: [u8; 32] = inner.finalize().into();

    let mut outer = Sha256::new();
    outer.update(o_pad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// Compare secrets without revealing by timing where they differ.
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

fn base64url_encode(data: &[u8]) -> String {
    base64_encode(data)
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_owned()
}

fn base64url_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4 + 3);
    let bytes = input.as_bytes();
    let mut acc = 0_u32;
    let mut bits = 0_u8;
    for &b in bytes {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a' + 26),
            b'0'..=b'9' => u32::from(b - b'0' + 52),
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return Err("invalid base64url character".to_owned()),
        };
        acc = (acc << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((acc >> bits) & 0xff).unwrap_or(0));
        }
    }
    Ok(out)
}

/// Percent-decode `application/x-www-form-urlencoded` or query parameter text cleanly.
#[must_use]
pub fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0_usize;
    while idx < bytes.len() {
        let Some(&b) = bytes.get(idx) else {
            break;
        };
        if b == b'+' {
            out.push(b' ');
            idx += 1;
        } else if b == b'%'
            && let (Some(&h), Some(&l)) = (bytes.get(idx + 1), bytes.get(idx + 2))
            && let (Some(hv), Some(lv)) = (hex_nibble(h), hex_nibble(l))
        {
            out.push((hv << 4) | lv);
            idx += 3;
        } else {
            out.push(b);
            idx += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_requires_credentials_and_allows_only_reads() {
        let args = [
            "--display-socket",
            "/d",
            "--input-socket",
            "/i",
            "--serve-socket",
            "/s",
            "--watch-only",
        ];
        let parse = |token: Option<&str>| {
            ServeOptions::from_args_and_lookup(args.map(str::to_owned), |key| {
                token
                    .filter(|_| key == "XSIM_SERVE_AUTH_TOKEN")
                    .map(str::to_owned)
            })
        };
        assert!(parse(None).is_err());
        let (_, opts) = parse(Some("view")).unwrap();
        assert!(opts.auth.watch_only);
        for path in [
            "/stream.mjpeg",
            "/stream.xsf0",
            "/screenshot.png",
            "/a11y/snapshot",
            "/ws",
        ] {
            assert!(matches!(
                authorize_request(&opts.auth, "GET", path, &BTreeMap::new(), Some("view"), 0),
                AuthDecision::Allow(_)
            ));
        }
        assert!(matches!(
            authorize_request(
                &opts.auth,
                "PUT",
                "/future",
                &BTreeMap::new(),
                Some("view"),
                0
            ),
            AuthDecision::Forbidden(_)
        ));
    }

    #[test]
    fn explicit_lookup_preserves_cli_precedence_and_additive_tokens() {
        let vars = BTreeMap::from([
            ("XSIM_SERVE_AUTH_TOKEN", " env-token "),
            ("XSIM_SERVE_OAUTH_SECRET", " env-secret "),
            ("XSIM_SERVE_OAUTH_ISSUER", " issuer "),
            ("XSIM_SERVE_OAUTH_AUDIENCE", " audience "),
            ("XSIM_SERVE_CODEC", "vaapi"),
            ("XSIM_SERVE_H264_FPS", "999"),
            ("XSIM_STATE_DIR", " /state "),
            ("XSIM_SERVE_DISABLE_MCP", "yes"),
            ("XSIM_SERVE_MIC_SOURCE", "pulse"),
            ("XSIM_DYLD_PREFETCH", " OFF "),
        ]);
        let args = [
            "--display-socket",
            "/display",
            "--input-socket",
            "/input",
            "--serve-socket",
            "/serve",
            "--auth-token",
            "cli-token",
            "--oauth-secret",
            "cli-secret",
            "--codec",
            "auto",
            "--state-dir",
            "/cli",
        ];
        let (_, opts) = ServeOptions::from_args_and_lookup(args.map(str::to_owned), |key| {
            vars.get(key).map(|s| (*s).to_owned())
        })
        .unwrap();
        for token in ["env-token", "cli-token"] {
            assert!(verify_token(&opts.auth, token, 0).is_ok());
        }
        assert_eq!(opts.auth.oauth_hs256_secret, Some(b"cli-secret".to_vec()));
        assert_eq!(opts.auth.oauth_issuer.as_deref(), Some("issuer"));
        assert_eq!(opts.auth.oauth_audience.as_deref(), Some("audience"));
        assert_eq!(opts.codec_preference, CodecPreference::Auto);
        assert_eq!(opts.target_fps, 240);
        assert_eq!(opts.state_dir, Some(PathBuf::from("/cli")));
        assert!(!opts.mcp_enabled);
        assert_eq!(opts.mic_source.as_deref(), Some("pulse"));
        assert!(!opts.dyld_prefetch_enabled);
    }

    fn codec_from_lookup(
        extra: &[&str],
        primary: Option<&str>,
        legacy: Option<&str>,
    ) -> Result<CodecPreference, String> {
        let args = [
            "--display-socket",
            "/display",
            "--input-socket",
            "/input",
            "--serve-socket",
            "/serve",
        ];
        let args = args
            .into_iter()
            .chain(extra.iter().copied())
            .map(str::to_owned);
        ServeOptions::from_args_and_lookup(args, |key| {
            match key {
                "XSIM_H264_CODEC" => primary,
                "XSIM_SERVE_CODEC" => legacy,
                _ => None,
            }
            .map(str::to_owned)
        })
        .map(|(_, opts)| opts.codec_preference)
    }

    #[test]
    fn codec_uses_only_injected_values_in_priority_order() {
        for (primary, legacy, expected) in [
            (None, None, CodecPreference::Auto),
            (None, Some("invalid"), CodecPreference::Auto),
            (None, Some("nvenc"), CodecPreference::Nvenc),
            (Some("  "), Some("vaapi"), CodecPreference::Vaapi),
            (Some(" openh264 "), Some("nvenc"), CodecPreference::Openh264),
            (Some("auto"), Some("vaapi"), CodecPreference::Auto),
        ] {
            assert_eq!(codec_from_lookup(&[], primary, legacy), Ok(expected));
        }
    }

    #[test]
    fn invalid_primary_codec_is_an_error_even_with_valid_legacy_codec() {
        for extra in [
            &[][..],
            &["--auth-token", "--codec"],
            &["--auth-token", "--codec=auto"],
        ] {
            let err = codec_from_lookup(extra, Some("bad"), Some("nvenc")).unwrap_err();
            assert!(err.contains("XSIM_H264_CODEC") && err.contains("bad"));
        }
    }

    #[test]
    fn explicit_codec_overrides_both_variables_and_rejects_bad_flags() {
        let parse = |extra: &[&str]| codec_from_lookup(extra, Some("invalid"), Some("vaapi"));
        assert_eq!(parse(&["--codec", "auto"]), Ok(CodecPreference::Auto));
        assert_eq!(parse(&["--codec=nvenc"]), Ok(CodecPreference::Nvenc));
        assert!(parse(&["--codec=invalid"]).is_err());
        assert!(parse(&["--codec"]).is_err());
    }

    #[test]
    fn absent_or_invalid_settings_keep_defaults() {
        let args = [
            "--display-socket",
            "/display",
            "--input-socket",
            "/input",
            "--serve-socket",
            "/serve",
        ];
        let (_, opts) =
            ServeOptions::from_args_and_lookup(args.map(str::to_owned), |key| match key {
                "XSIM_SERVE_CODEC" | "XSIM_SERVE_H264_FPS" => Some("invalid".into()),
                "XSIM_SERVE_AUTH_TOKEN" | "XSIM_SERVE_OAUTH_SECRET" => Some(" ".into()),
                _ => None,
            })
            .unwrap();
        assert_eq!(opts, ServeOptions::default());
        assert!(opts.dyld_prefetch_enabled);
        assert_eq!(opts.mic_source, None);
    }

    #[test]
    fn target_fps_uses_only_explicit_env_and_defaults_to_60() {
        assert_eq!(target_fps_from_vars(None), None);
        assert_eq!(target_fps_from_vars(Some("90")), Some(90));
        assert_eq!(target_fps_from_vars(Some("0")), Some(1));
        assert_eq!(target_fps_from_vars(Some("9999")), Some(240));
        assert_eq!(target_fps_from_vars(Some("junk")), None);
        assert_eq!(ServeOptions::default().target_fps, 60);
        assert_eq!(DEFAULT_STREAM_H264_FPS, 60);
        assert_eq!(parse_stream_fps(None, 60), Ok(60));
        assert_eq!(parse_stream_fps(Some("1"), 60), Ok(1));
        assert_eq!(parse_stream_fps(Some("240"), 60), Ok(240));
        for bad in ["0", "241", "-1", "abc", "", "30.5"] {
            assert_eq!(parse_stream_fps(Some(bad), 60), Err("invalid_fps"), "{bad}");
        }
    }

    #[test]
    fn oauth_token_exchange_issues_and_verifies_hs256_jwt_scopes() {
        let mut cfg = AuthConfig {
            oauth_hs256_secret: Some(b"super-secret-signing-key".to_vec()),
            oauth_issuer: Some("xsim-test".to_owned()),
            oauth_audience: Some("fleet-ui".to_owned()),
            ..AuthConfig::default()
        };
        cfg.add_oauth_client("ci-bot", "ci-pass");
        cfg.add_static_token("share-static-99");

        let (status, json_body) = handle_oauth_token_request(
            &cfg,
            b"grant_type=client_credentials&client_id=ci-bot&client_secret=ci-pass&scope=read+mcp",
            Some("application/x-www-form-urlencoded"),
            1000,
        );
        assert_eq!(status, 200);
        let parsed: serde_json::Value = serde_json::from_str(&json_body).unwrap();
        let jwt = parsed["access_token"].as_str().unwrap();

        let mut hdrs = BTreeMap::new();
        hdrs.insert("authorization".to_owned(), format!("Bearer {jwt}"));
        assert!(matches!(
            authorize_request(&cfg, "POST", "/mcp", &hdrs, None, 1010),
            AuthDecision::Allow(_)
        ));
        assert!(matches!(
            authorize_request(&cfg, "POST", "/control/shake", &hdrs, None, 1010),
            AuthDecision::Forbidden(_)
        ));
        // Expired JWT rejected
        assert!(matches!(
            authorize_request(&cfg, "GET", "/devices", &hdrs, None, 9999),
            AuthDecision::Unauthorized(_)
        ));
        // Static ?token= works for browser endpoints and rejects wrong token
        assert!(matches!(
            authorize_request(
                &cfg,
                "GET",
                "/stream.mjpeg",
                &BTreeMap::new(),
                Some("share-static-99"),
                1010
            ),
            AuthDecision::Allow(_)
        ));
        assert!(matches!(
            authorize_request(
                &cfg,
                "GET",
                "/stream.mjpeg",
                &BTreeMap::new(),
                Some("wrong"),
                1010
            ),
            AuthDecision::Unauthorized(_)
        ));
    }
}
