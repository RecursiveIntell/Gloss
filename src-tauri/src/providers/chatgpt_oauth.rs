//! OpenAI "Sign in with ChatGPT" (SIWC) OAuth protocol for Gloss.
//!
//! Implements the account-based OAuth flow contracted in
//! `docs/PROVIDER_CONNECTIONS.md`: dynamic public-client registration, loopback
//! PKCE S256 callback, RS256 ID-token verification against the issuer JWKS,
//! rotating refresh tokens with terminal-error classification, and remote
//! revocation on disconnect. The bearer token is never used as a Chat
//! Completions API key — inference lives in `openai_chatgpt.rs` and uses the
//! public Responses API.
//!
//! Tokens live in the existing encrypted `SecretStore` under one JSON record.
//! The account/client registration (client id, host id, subject, email)
//! survives sign-out so a returning sign-in reuses the issued client id.

use crate::error::GlossError;
use crate::provider_config_store::SecretStore;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::signature::{RsaPublicKeyComponents, RSA_PKCS1_2048_8192_SHA256};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

/// Provider identifier for OpenAI — Sign in with ChatGPT.
pub const PROVIDER_ID: &str = "openai-chatgpt";
/// Secret-store key holding the single serialized token record.
pub const SECRET_STORE_KEY: &str = "openai_chatgpt_oauth";
/// Secret-store key holding the stable per-install `ext_agent_host_id`.
const HOST_ID_KEY: &str = "openai_chatgpt_host_id";

pub const ISSUER: &str = "https://auth.openai.com";
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub const DISCOVERY_URL: &str = "https://auth.openai.com/.well-known/openid-configuration";
pub const RESOURCE: &str = "https://api.openai.com/v1";
/// Only an explicit grant of this scope authorizes plan-funded inference.
pub const DIRECT_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const SCOPES: &[&str] = &[
    "openid",
    "profile",
    "email",
    "offline_access",
    "resource.invoke",
    DIRECT_SCOPE,
];
const CALLBACK_PATH: &str = "/auth/callback";
const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
const AGENT_NAME_HINT: &str = "Gloss";
const SIGN_IN_TIMEOUT_SECS: u64 = 300;
/// Refresh errors that mean the session is gone for good; never retry them.
const TERMINAL_REFRESH_ERRORS: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

// ---------------------------------------------------------------------------
// Typed errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGptAuthError {
    pub code: String,
    pub message: String,
    pub relogin_required: bool,
}

impl ChatGptAuthError {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        relogin_required: bool,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            relogin_required,
        }
    }
}

impl std::fmt::Display for ChatGptAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for ChatGptAuthError {}

impl From<ChatGptAuthError> for GlossError {
    fn from(err: ChatGptAuthError) -> Self {
        GlossError::Provider {
            provider: PROVIDER_ID.to_string(),
            source: anyhow::anyhow!(err.to_string()),
        }
    }
}

fn auth_error(code: &str, message: impl Into<String>, relogin_required: bool) -> ChatGptAuthError {
    ChatGptAuthError::new(code, message, relogin_required)
}

fn store_error(context: &str, error: GlossError) -> ChatGptAuthError {
    auth_error(
        "chatgpt_secret_store_failed",
        format!("{context}: {error}"),
        false,
    )
}

// ---------------------------------------------------------------------------
// Persisted token record
// ---------------------------------------------------------------------------

/// The single token record persisted in the `SecretStore`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatGptTokenRecord {
    pub client_id: String,
    pub ext_agent_host_id: String,
    pub subject: String,
    pub email: String,
    pub issuer: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_ms: i64,
    pub scopes: Vec<String>,
    pub id_token: Option<String>,
}

impl ChatGptTokenRecord {
    pub fn signed_in(&self) -> bool {
        !self.access_token.is_empty()
    }

    pub fn has_direct_scope(&self) -> bool {
        self.scopes.iter().any(|scope| scope == DIRECT_SCOPE)
    }

    /// Expired or within the 30-second refresh margin.
    pub fn is_expired(&self) -> bool {
        now_ms().saturating_add(30_000) >= self.expires_at_ms
    }

    pub fn registered(&self) -> bool {
        !self.client_id.is_empty() && self.client_id != DYNAMIC_CLIENT_ID
    }
}

pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// Load the persisted record (if any). A malformed record is a typed error,
/// never a silently ignored sign-in.
pub fn status(store: &SecretStore) -> Result<Option<ChatGptTokenRecord>, GlossError> {
    load_record(store)
}

fn load_record(store: &SecretStore) -> Result<Option<ChatGptTokenRecord>, GlossError> {
    let Some(raw) = store.get(SECRET_STORE_KEY)? else {
        return Ok(None);
    };
    let record: ChatGptTokenRecord = serde_json::from_str(&raw).map_err(|error| {
        GlossError::Config(format!(
            "The stored ChatGPT sign-in record could not be read ({error}); sign in again"
        ))
    })?;
    Ok(Some(record))
}

fn save_record(store: &SecretStore, record: &ChatGptTokenRecord) -> Result<(), GlossError> {
    let raw = serde_json::to_string(record).map_err(|error| {
        GlossError::Other(format!("Unable to serialize ChatGPT sign-in: {error}"))
    })?;
    store.set(SECRET_STORE_KEY, Some(&raw))
}

fn ensure_host_id(store: &SecretStore) -> Result<String, GlossError> {
    if let Some(existing) = store.get(HOST_ID_KEY)? {
        let trimmed = existing.trim();
        if trimmed.starts_with("urn:uuid:") && trimmed.len() > "urn:uuid:".len() {
            return Ok(trimmed.to_string());
        }
    }
    let host_id = format!("urn:uuid:{}", Uuid::new_v4());
    store.set(HOST_ID_KEY, Some(&host_id))?;
    Ok(host_id)
}

// ---------------------------------------------------------------------------
// Discovery + JWKS
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct DiscoveryMetadata {
    pub issuer: String,
    pub jwks_uri: String,
    pub revocation_endpoint: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Jwk {
    pub kty: String,
    pub kid: Option<String>,
    pub n: Option<String>,
    pub e: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwksResponse {
    keys: Vec<Jwk>,
}

fn endpoint_is_issuer_origin(endpoint: &str) -> bool {
    match url::Url::parse(endpoint) {
        Ok(parsed) => parsed.scheme() == "https" && parsed.host_str() == Some("auth.openai.com"),
        Err(_) => false,
    }
}

/// Fetch and validate the issuer's OpenID discovery document.
pub async fn fetch_discovery(
    client: &reqwest::Client,
) -> Result<DiscoveryMetadata, ChatGptAuthError> {
    let response = client
        .get(DISCOVERY_URL)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| {
            auth_error(
                "chatgpt_discovery_failed",
                "Could not load OpenAI's sign-in configuration.",
                false,
            )
        })?;
    if !response.status().is_success() {
        return Err(auth_error(
            "chatgpt_discovery_failed",
            "Could not load OpenAI's sign-in configuration.",
            false,
        ));
    }
    let metadata: DiscoveryMetadata = response.json().await.map_err(|_| {
        auth_error(
            "chatgpt_discovery_failed",
            "Could not load OpenAI's sign-in configuration.",
            false,
        )
    })?;
    if metadata.issuer != ISSUER {
        return Err(auth_error(
            "chatgpt_issuer_mismatch",
            "OpenAI sign-in configuration has an unexpected issuer.",
            false,
        ));
    }
    if !endpoint_is_issuer_origin(&metadata.jwks_uri) {
        return Err(auth_error(
            "chatgpt_endpoint_mismatch",
            "OpenAI sign-in configuration has an unexpected endpoint.",
            false,
        ));
    }
    if metadata
        .revocation_endpoint
        .as_deref()
        .is_some_and(|endpoint| !endpoint_is_issuer_origin(endpoint))
    {
        return Err(auth_error(
            "chatgpt_endpoint_mismatch",
            "OpenAI sign-in configuration has an unexpected endpoint.",
            false,
        ));
    }
    Ok(metadata)
}

async fn fetch_jwks(
    client: &reqwest::Client,
    jwks_uri: &str,
) -> Result<Vec<Jwk>, ChatGptAuthError> {
    let response = client
        .get(jwks_uri)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| {
            auth_error(
                "chatgpt_discovery_failed",
                "Could not load OpenAI's identity verification keys.",
                false,
            )
        })?;
    if !response.status().is_success() {
        return Err(auth_error(
            "chatgpt_discovery_failed",
            "Could not load OpenAI's identity verification keys.",
            false,
        ));
    }
    let jwks: JwksResponse = response.json().await.map_err(|_| {
        auth_error(
            "chatgpt_discovery_failed",
            "Could not load OpenAI's identity verification keys.",
            false,
        )
    })?;
    Ok(jwks.keys)
}

// ---------------------------------------------------------------------------
// ID token verification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityClaims {
    pub issuer: String,
    pub subject: String,
    pub email: String,
}

fn invalid_identity() -> ChatGptAuthError {
    auth_error(
        "chatgpt_invalid_identity",
        "OpenAI's ID token could not be verified.",
        false,
    )
}

fn claim_i64(claims: &serde_json::Value, key: &str) -> Option<i64> {
    claims.get(key).and_then(serde_json::Value::as_i64)
}

/// Verify an RS256 ID token against a JWKS document and return its identity.
///
/// Pure/synchronous so tests can pin the signature and claim checks without
/// network access.
pub fn verify_id_token_with_jwks(
    id_token: &str,
    jwks: &[Jwk],
    client_id: &str,
    nonce: Option<&str>,
    expected_subject: Option<&str>,
) -> Result<IdentityClaims, ChatGptAuthError> {
    let mut parts = id_token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(signature_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid_identity());
    };
    let header: serde_json::Value = URL_SAFE_NO_PAD
        .decode(header_b64)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(invalid_identity)?;
    if header.get("alg").and_then(serde_json::Value::as_str) != Some("RS256") {
        return Err(invalid_identity());
    }
    let kid = header.get("kid").and_then(serde_json::Value::as_str);
    let jwk = jwks
        .iter()
        .filter(|key| key.kty == "RSA")
        .find(|key| match (kid, key.kid.as_deref()) {
            (Some(kid), Some(candidate)) => candidate == kid,
            (None, _) => true,
            (Some(_), None) => false,
        })
        .ok_or_else(invalid_identity)?;
    let modulus = jwk
        .n
        .as_deref()
        .and_then(|value| URL_SAFE_NO_PAD.decode(value).ok())
        .ok_or_else(invalid_identity)?;
    let exponent = jwk
        .e
        .as_deref()
        .and_then(|value| URL_SAFE_NO_PAD.decode(value).ok())
        .ok_or_else(invalid_identity)?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature_b64)
        .map_err(|_| invalid_identity())?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    RsaPublicKeyComponents {
        n: modulus.as_slice(),
        e: exponent.as_slice(),
    }
    .verify(
        &RSA_PKCS1_2048_8192_SHA256,
        signing_input.as_bytes(),
        &signature,
    )
    .map_err(|_| invalid_identity())?;

    let claims: serde_json::Value = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(invalid_identity)?;

    if claims.get("iss").and_then(serde_json::Value::as_str) != Some(ISSUER) {
        return Err(invalid_identity());
    }
    let audience_ok = match claims.get("aud") {
        Some(serde_json::Value::String(aud)) => aud == client_id,
        Some(serde_json::Value::Array(aud)) => {
            aud.iter().any(|value| value.as_str() == Some(client_id))
        }
        _ => false,
    };
    if !audience_ok {
        return Err(invalid_identity());
    }
    let subject = claims
        .get("sub")
        .and_then(serde_json::Value::as_str)
        .filter(|subject| !subject.is_empty())
        .ok_or_else(|| {
            auth_error(
                "chatgpt_missing_subject",
                "OpenAI's ID token did not include an account identity.",
                false,
            )
        })?
        .to_string();
    let (Some(exp), Some(iat)) = (claim_i64(&claims, "exp"), claim_i64(&claims, "iat")) else {
        return Err(invalid_identity());
    };
    let now_seconds = now_ms() / 1000;
    if exp <= now_seconds - 5 || iat > now_seconds + 60 {
        return Err(invalid_identity());
    }
    if let Some(expected) = nonce {
        let token_nonce = claims
            .get("nonce")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if !bool::from(token_nonce.as_bytes().ct_eq(expected.as_bytes())) {
            return Err(auth_error(
                "chatgpt_nonce_mismatch",
                "OpenAI's ID token did not match this sign-in attempt.",
                false,
            ));
        }
    }
    if let Some(expected) = expected_subject {
        if subject != expected {
            return Err(auth_error(
                "chatgpt_account_mismatch",
                "The signed-in ChatGPT account differs from the selected registration.",
                false,
            ));
        }
    }
    let email = claims
        .get("email")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(IdentityClaims {
        issuer: ISSUER.to_string(),
        subject,
        email,
    })
}

async fn verify_id_token(
    client: &reqwest::Client,
    id_token: &str,
    client_id: &str,
    nonce: Option<&str>,
    expected_subject: Option<&str>,
) -> Result<IdentityClaims, ChatGptAuthError> {
    let metadata = fetch_discovery(client).await?;
    let jwks = fetch_jwks(client, &metadata.jwks_uri).await?;
    verify_id_token_with_jwks(id_token, &jwks, client_id, nonce, expected_subject)
}

// ---------------------------------------------------------------------------
// Token endpoint
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ValidatedTokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: i64,
    scopes: Vec<String>,
    id_token: Option<String>,
}

fn invalid_token_response() -> ChatGptAuthError {
    auth_error(
        "chatgpt_token_response_invalid",
        "OpenAI returned an invalid token response.",
        false,
    )
}

async fn post_token(
    client: &reqwest::Client,
    form: &[(&str, &str)],
    is_refresh: bool,
) -> Result<serde_json::Value, ChatGptAuthError> {
    let response = client
        .post(TOKEN_URL)
        .header("Accept", "application/json")
        .form(form)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|_| {
            auth_error(
                "chatgpt_token_transport",
                "ChatGPT token exchange could not reach OpenAI. Try again later.",
                false,
            )
        })?;
    let status = response.status();
    let payload: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    if status != reqwest::StatusCode::OK {
        let provider_code = payload
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let terminal = is_refresh && TERMINAL_REFRESH_ERRORS.contains(&provider_code.as_str());
        let code = if provider_code.is_empty() {
            "chatgpt_token_exchange_failed".to_string()
        } else {
            provider_code.clone()
        };
        return Err(auth_error(
            if terminal {
                "chatgpt_refresh_terminal"
            } else {
                "chatgpt_token_exchange_failed"
            },
            format!(
                "ChatGPT token exchange failed (HTTP {}, {}).",
                status.as_u16(),
                code
            ),
            terminal,
        ));
    }
    if !payload.is_object() {
        return Err(invalid_token_response());
    }
    Ok(payload)
}

/// Validate token payload fields per the SIWC contract.
///
/// `initial` sign-ins must carry an explicit scope and an ID token; refreshes
/// may omit the scope (the previously granted scopes stay in force — grants are
/// never inferred) and may omit the ID token.
fn validate_token_payload(
    payload: &serde_json::Value,
    initial: bool,
) -> Result<ValidatedTokens, ChatGptAuthError> {
    let access_token = payload
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(invalid_token_response)?
        .to_string();
    let token_type = payload
        .get("token_type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if !token_type.eq_ignore_ascii_case("bearer") {
        return Err(invalid_token_response());
    }
    let expires_in = payload
        .get("expires_in")
        .and_then(serde_json::Value::as_i64)
        .filter(|ttl| *ttl > 0)
        .ok_or_else(invalid_token_response)?;
    let scope_field = payload
        .get("scope")
        .and_then(serde_json::Value::as_str)
        .map(|scope| {
            scope
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<String>>()
        });
    if initial && scope_field.is_none() {
        return Err(invalid_token_response());
    }
    let scopes = scope_field.unwrap_or_default();
    let refresh_token = payload
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_string);
    let scope_has_offline = scopes.iter().any(|scope| scope == "offline_access");
    if initial && scope_has_offline && refresh_token.is_none() {
        return Err(auth_error(
            "chatgpt_token_response_invalid",
            "OpenAI did not return the renewable session token.",
            false,
        ));
    }
    let id_token = payload
        .get("id_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_string);
    if initial && id_token.is_none() {
        return Err(auth_error(
            "chatgpt_missing_identity",
            "OpenAI did not return an ID token.",
            false,
        ));
    }
    let received_at_ms = now_ms();
    Ok(ValidatedTokens {
        access_token,
        refresh_token,
        expires_at_ms: received_at_ms.saturating_add(expires_in.saturating_mul(1000)),
        scopes,
        id_token,
    })
}

/// Exchange an authorization code for tokens.
pub async fn exchange_code(
    client: &reqwest::Client,
    client_id: &str,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> Result<serde_json::Value, ChatGptAuthError> {
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code),
        ("code_verifier", code_verifier),
        ("redirect_uri", redirect_uri),
        ("resource", RESOURCE),
    ];
    post_token(client, &form, false).await
}

async fn refresh_token_request(
    client: &reqwest::Client,
    client_id: &str,
    refresh_token: &str,
) -> Result<serde_json::Value, ChatGptAuthError> {
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh_token),
        ("resource", RESOURCE),
    ];
    post_token(client, &form, true).await
}

async fn revoke_refresh_token(
    client: &reqwest::Client,
    revocation_endpoint: &str,
    client_id: &str,
    refresh_token: &str,
) -> bool {
    let form = [
        ("token", refresh_token),
        ("token_type_hint", "refresh_token"),
        ("client_id", client_id),
    ];
    for attempt in 0..2 {
        let response = client
            .post(revocation_endpoint)
            .form(&form)
            .timeout(Duration::from_secs(15))
            .send()
            .await;
        match response {
            Ok(response) if response.status() == reqwest::StatusCode::OK => return true,
            Ok(response) if !response.status().is_server_error() => return false,
            _ => {}
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// PKCE / state / callback helpers
// ---------------------------------------------------------------------------

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    // getrandom fails only when the OS entropy source is unavailable; fall
    // back to two independent UUID v4 draws (also OS-random) rather than
    // panicking or emitting a short value.
    if getrandom::getrandom(&mut bytes).is_err() {
        bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    }
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn pkce_code_verifier() -> String {
    random_token()
}

pub fn pkce_code_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = hex_value(bytes[index + 1]);
                let low = hex_value(bytes[index + 2]);
                match (high, low) {
                    (Some(high), Some(low)) => {
                        out.push((high << 4) | low);
                        index += 3;
                    }
                    _ => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn encode_query(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", url_encode(key), url_encode(value)))
        .collect::<Vec<String>>()
        .join("&")
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(key), percent_decode(value));
    }
    out
}

// ---------------------------------------------------------------------------
// Sign-in flow
// ---------------------------------------------------------------------------

/// A sign-in attempt waiting for the browser callback.
pub struct PendingSignIn {
    pub authorize_url: String,
    pub redirect_uri: String,
    saved_client_id: Option<String>,
    listener: TcpListener,
    state: String,
    nonce: String,
    code_verifier: String,
}

/// Build the authorize URL and bind the loopback callback listener.
pub async fn begin_sign_in(store: &SecretStore) -> Result<PendingSignIn, ChatGptAuthError> {
    let record =
        load_record(store).map_err(|error| store_error("Unable to read sign-in", error))?;
    let host_id =
        ensure_host_id(store).map_err(|error| store_error("Unable to read host id", error))?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|_| {
        auth_error(
            "chatgpt_callback_bind_failed",
            "Could not start the ChatGPT sign-in callback listener.",
            false,
        )
    })?;
    let port = listener
        .local_addr()
        .map_err(|_| {
            auth_error(
                "chatgpt_callback_bind_failed",
                "Could not determine the ChatGPT sign-in callback port.",
                false,
            )
        })?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let code_verifier = pkce_code_verifier();
    let code_challenge = pkce_code_challenge(&code_verifier);
    let state = random_token();
    let nonce = random_token();

    let saved_client_id = record
        .as_ref()
        .filter(|record| record.registered())
        .map(|record| record.client_id.clone());
    let client_id = saved_client_id
        .clone()
        .unwrap_or_else(|| DYNAMIC_CLIENT_ID.to_string());

    let mut authorize_url = build_authorize_url(
        &client_id,
        &host_id,
        &redirect_uri,
        &state,
        &nonce,
        &code_challenge,
    );
    if client_id != DYNAMIC_CLIENT_ID {
        if let Some(previous) = record.as_ref() {
            let mut extra: Vec<(&str, String)> = Vec::new();
            if !previous.email.is_empty() {
                extra.push(("login_hint", previous.email.clone()));
            }
            if let Some(id_token) = previous.id_token.as_ref().filter(|value| !value.is_empty()) {
                extra.push(("id_token_hint", id_token.clone()));
            }
            if !previous.has_direct_scope() {
                extra.push(("prompt", "consent".to_string()));
            }
            if !extra.is_empty() {
                authorize_url.push('&');
                authorize_url.push_str(&encode_query(&extra));
            }
        }
    }

    Ok(PendingSignIn {
        authorize_url,
        redirect_uri,
        saved_client_id,
        listener,
        state,
        nonce,
        code_verifier,
    })
}

fn html_page(title: &str, message: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title></head>\
         <body style=\"font-family:sans-serif;max-width:32rem;margin:4rem auto\"><h1>{title}</h1>\
         <p>{message}</p></body></html>"
    )
}

impl PendingSignIn {
    /// Wait for the loopback callback, exchange the code, verify the ID token,
    /// and persist the token record.
    pub async fn finish(
        self,
        store: &SecretStore,
        client: &reqwest::Client,
    ) -> Result<ChatGptTokenRecord, ChatGptAuthError> {
        let (mut stream, _) = tokio::time::timeout(
            Duration::from_secs(SIGN_IN_TIMEOUT_SECS),
            self.listener.accept(),
        )
        .await
        .map_err(|_| {
            auth_error(
                "chatgpt_callback_timeout",
                "ChatGPT sign-in timed out.",
                false,
            )
        })?
        .map_err(|_| {
            auth_error(
                "chatgpt_callback_failed",
                "The ChatGPT sign-in callback could not be accepted.",
                false,
            )
        })?;

        let mut buffer = vec![0u8; 8192];
        let mut filled = 0usize;
        loop {
            if filled == buffer.len() {
                break;
            }
            let read =
                tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer[filled..]))
                    .await;
            match read {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(count)) => {
                    filled += count;
                    if buffer[..filled]
                        .windows(4)
                        .any(|window| window == b"\r\n\r\n")
                    {
                        break;
                    }
                }
                Ok(Err(_)) => break,
            }
        }
        let request = String::from_utf8_lossy(&buffer[..filled]);
        let target = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let params = parse_query(query);
        let state_ok = path == CALLBACK_PATH
            && params
                .get("state")
                .map(|state| bool::from(state.as_bytes().ct_eq(self.state.as_bytes())))
                .unwrap_or(false);

        let (status_line, body) = if state_ok {
            (
                "200 OK",
                html_page(
                    "Signed in to ChatGPT",
                    "Gloss is connected. You can close this window and return to Gloss.",
                ),
            )
        } else {
            (
                "400 Bad Request",
                html_page(
                    "Sign-in could not be verified",
                    "This callback did not match a sign-in started by Gloss. Return to Gloss and try again.",
                ),
            )
        };
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: text/html; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.flush().await;
        let _ = stream.shutdown().await;

        if !state_ok {
            return Err(auth_error(
                "chatgpt_state_mismatch",
                "The callback did not match this ChatGPT sign-in.",
                false,
            ));
        }
        if params.get("error").is_some_and(|error| !error.is_empty()) {
            return Err(auth_error(
                "chatgpt_authorization_denied",
                "ChatGPT authorization was declined or could not complete.",
                false,
            ));
        }
        let code = params
            .get("code")
            .filter(|code| !code.is_empty())
            .ok_or_else(|| {
                auth_error(
                    "chatgpt_code_missing",
                    "ChatGPT did not return an authorization code.",
                    false,
                )
            })?
            .clone();
        let callback_client_id = params
            .get("client_id")
            .filter(|value| !value.is_empty() && *value != DYNAMIC_CLIENT_ID)
            .cloned();
        let issued_client_id = match (callback_client_id, self.saved_client_id.as_deref()) {
            (Some(issued), Some(saved)) if issued != saved => {
                return Err(auth_error(
                    "chatgpt_client_mismatch",
                    "The callback changed the selected ChatGPT client registration.",
                    false,
                ));
            }
            (Some(issued), _) => issued,
            (None, Some(saved)) => saved.to_string(),
            (None, None) => {
                return Err(auth_error(
                    "chatgpt_registration_incomplete",
                    "ChatGPT registration did not return an issued client ID.",
                    false,
                ));
            }
        };

        let payload = exchange_code(
            client,
            &issued_client_id,
            &code,
            &self.code_verifier,
            &self.redirect_uri,
        )
        .await?;
        let tokens = validate_token_payload(&payload, true)?;
        let id_token = tokens.id_token.clone().ok_or_else(|| {
            auth_error(
                "chatgpt_missing_identity",
                "OpenAI did not return an ID token.",
                false,
            )
        })?;
        let identity = verify_id_token(
            client,
            &id_token,
            &issued_client_id,
            Some(&self.nonce),
            None,
        )
        .await?;
        let host_id =
            ensure_host_id(store).map_err(|error| store_error("Unable to read host id", error))?;
        let record = ChatGptTokenRecord {
            client_id: issued_client_id,
            ext_agent_host_id: host_id,
            subject: identity.subject,
            email: identity.email,
            issuer: identity.issuer,
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            expires_at_ms: tokens.expires_at_ms,
            scopes: tokens.scopes,
            id_token: Some(id_token),
        };
        save_record(store, &record)
            .map_err(|error| store_error("Unable to save sign-in", error))?;
        Ok(record)
    }
}

/// Complete sign-in: bind the callback, hand the authorize URL to `open_browser`,
/// then wait for the callback and persist the token record.
pub async fn sign_in<F>(
    store: &SecretStore,
    client: &reqwest::Client,
    open_browser: F,
) -> Result<ChatGptTokenRecord, ChatGptAuthError>
where
    F: FnOnce(&str) -> Result<(), ChatGptAuthError>,
{
    let pending = begin_sign_in(store).await?;
    open_browser(&pending.authorize_url)?;
    pending.finish(store, client).await
}

// ---------------------------------------------------------------------------
// Refresh / sign-out
// ---------------------------------------------------------------------------

/// Return a usable token record; refresh first when expired or forced.
///
/// Terminal refresh errors set `relogin_required` and never loop. There is no
/// fallback to an API-key provider from here.
pub async fn ensure_valid_token(
    store: &SecretStore,
    client: &reqwest::Client,
    force_refresh: bool,
) -> Result<ChatGptTokenRecord, ChatGptAuthError> {
    let record = load_record(store)
        .map_err(|error| store_error("Unable to read sign-in", error))?
        .ok_or_else(|| {
            auth_error(
                "chatgpt_registration_incomplete",
                "ChatGPT is not signed in; sign in from Settings.",
                true,
            )
        })?;
    if !record.registered() {
        return Err(auth_error(
            "chatgpt_registration_incomplete",
            "ChatGPT registration is incomplete; sign in again.",
            true,
        ));
    }
    if !record.signed_in() {
        return Err(auth_error(
            "chatgpt_registration_incomplete",
            "ChatGPT is signed out; sign in from Settings.",
            true,
        ));
    }
    if !force_refresh && !record.is_expired() {
        return Ok(record);
    }
    let refresh_token = record
        .refresh_token
        .as_deref()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            auth_error(
                "chatgpt_registration_incomplete",
                "ChatGPT session has no refresh token; sign in again.",
                true,
            )
        })?;
    let payload = refresh_token_request(client, &record.client_id, refresh_token).await?;
    let tokens = validate_token_payload(&payload, false)?;
    let scopes = if tokens.scopes.is_empty() {
        record.scopes.clone()
    } else {
        tokens.scopes.clone()
    };
    if scopes.iter().any(|scope| scope == "offline_access") && tokens.refresh_token.is_none() {
        return Err(auth_error(
            "chatgpt_token_response_invalid",
            "OpenAI did not return the renewed session token.",
            true,
        ));
    }
    let (subject, email, issuer) = match tokens.id_token.as_deref() {
        Some(id_token) => {
            let identity = verify_id_token(
                client,
                id_token,
                &record.client_id,
                None,
                Some(&record.subject),
            )
            .await?;
            (identity.subject, identity.email, identity.issuer)
        }
        None => (
            record.subject.clone(),
            record.email.clone(),
            record.issuer.clone(),
        ),
    };
    let next = ChatGptTokenRecord {
        client_id: record.client_id.clone(),
        ext_agent_host_id: record.ext_agent_host_id.clone(),
        subject,
        email,
        issuer,
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token.or(record.refresh_token.clone()),
        expires_at_ms: tokens.expires_at_ms,
        scopes,
        id_token: tokens.id_token.or(record.id_token.clone()),
    };
    save_record(store, &next)
        .map_err(|error| store_error("Unable to save refreshed sign-in", error))?;
    Ok(next)
}

/// Revoke the refresh token remotely when possible and clear local tokens.
///
/// Returns `true` when remote revocation was confirmed (or no token existed).
/// The account/client registration fields are retained so a later sign-in
/// reuses the issued client id; tokens and the ID token are cleared.
pub async fn sign_out(
    store: &SecretStore,
    client: &reqwest::Client,
) -> Result<bool, ChatGptAuthError> {
    let Some(record) =
        load_record(store).map_err(|error| store_error("Unable to read sign-in", error))?
    else {
        return Ok(true);
    };
    let mut confirmed = true;
    if let Some(refresh_token) = record
        .refresh_token
        .as_deref()
        .filter(|token| !token.is_empty())
    {
        confirmed = false;
        if let Ok(metadata) = fetch_discovery(client).await {
            if let Some(endpoint) = metadata.revocation_endpoint.as_deref() {
                confirmed =
                    revoke_refresh_token(client, endpoint, &record.client_id, refresh_token).await;
            }
        }
    }
    let cleared = ChatGptTokenRecord {
        access_token: String::new(),
        refresh_token: None,
        expires_at_ms: 0,
        id_token: None,
        ..record
    };
    save_record(store, &cleared).map_err(|error| store_error("Unable to clear sign-in", error))?;
    Ok(confirmed)
}

/// Build the authorize URL from explicit parts.
pub fn build_authorize_url(
    client_id: &str,
    host_id: &str,
    redirect_uri: &str,
    state: &str,
    nonce: &str,
    code_challenge: &str,
) -> String {
    let mut params: Vec<(&str, String)> = vec![
        ("client_id", client_id.to_string()),
        ("ext_agent_host_id", host_id.to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("scope", SCOPES.join(" ")),
        ("resource", RESOURCE.to_string()),
        ("response_type", "code".to_string()),
        ("state", state.to_string()),
        ("nonce", nonce.to_string()),
        ("code_challenge", code_challenge.to_string()),
        ("code_challenge_method", "S256".to_string()),
    ];
    if client_id == DYNAMIC_CLIENT_ID {
        params.push(("agent_name_hint", AGENT_NAME_HINT.to_string()));
    }
    format!("{AUTHORIZE_URL}?{}", encode_query(&params))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ephemeral 2048-bit RSA key generated only for this test (never a real
    /// credential). The matching JWK components are below.
    const TEST_KEY_PKCS8_B64: &str = "MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQDMPuKiJ1Zr9ugWhEMRdEtpRQ+OKZ9jKBp82PibyByt7pNxqHPVA1e0DEDFuyD1fOOqstnvGJ00i413hYJ/C35ykMmkGZnSpsXu6PjHwM9xDL/szrAHXZR5rHzy4G+oe8vGUChYidBje4nx+s/BIll9XGZNaWnZ2UX1HzVyEIklrlU8kcc0wYYM/XqZn9KY7sICkNzxRXb0O29I8cg+tQ+4+LB3YEYXnBZ61MOszIbe0/6gAjCEdXyPcZVMbxySFcaek7NHfx2iK4hK+QEDndgnZAyUrXLXnfrrLRLvmEsretS0gfoTkFuf5S/W/yvtKEAOOOGgaDLO0qH3cRnc7FrdAgMBAAECggEAGSvP2O2RqkUX1byPmm1TZOIYuGu7Q6hb2VKREvvOwwXBwJJi0hfzHVKcQfIdrftqAG3By4RkTWc8dEQtMLSNLRfYbeOk0C/y+U5XaKDDv/ozBf9z9Lhs9bDTBkiwIhq9oo9a5Yx4dOYy+jIvm+z8i+VRC03IOIudIkgqGUhd6plw9bDoBI9kx1qsEOZb8UXqu7dFaq/BCbJvzJKCgxE4r/M9T9v9tTKrD1I660f17wkQBsVPly6rHPaA4VidxUs5eXmcy36qvKkXd+443DWHJFkvhOTNtaPLCr21VkfqdsIem1EQEcAkXTL77ZWPL8ZxJCeKPzhf1LyEaQ9wsuED2QKBgQDk0uQW+qGJnabRvvJA0oIqJjoOVLtF4pJXqDTP2IY1tX/Pt9p5IXB0T1E8YB3uA39aaQd02aHXMGu9VKTXGiv+xxGm0VNdwN1m//y2rQNY0LiBY8iJ0Q5/0ah8m2vF28SOuLbs9zER8jSv0L68ynPQgI4MN2mycc476vg267LslQKBgQDkgLnEDc0PDmwAWz83mJSb7e4gifHanrNCRkKjInsmxpAYRLD9+zTC+8dJabQU5BQtjO+cuXAy13zFjKh0vud/eUX15AWw9PA2AWfDFAGJor7qA8XSOuoDtT90uTpzhkIOgHuV0jyXzldPyft4mBgxgW1MlBrL3AkTuVq6QB3bKQKBgApASGefIs1/epG69C9jPuGUhNVPhnRDCjtTFcqZ8KlHUEqF+gujK96KDyGdTLn0/ieWvPbHKTDywmDhAeGBEqd/U5MdnZZ9pW2P2kp0xcmc0Cc7ySgjbXrccafjbpiWl9+s9sT27gPXzfRybZkXmMimebaiZOHRp2OXyzbqqEFhAoGAGyIF7PfOj6kgvfIX0Zw2mUVpb0eyBkmt84KwSvq/MN2HIrqVYbNAkp6fDWKV1Z03oCkKEswaPI9F65dGMYaxqntWCVqoKlkLZP5JuepYPGWs0dDc3pfMTeBpxoxwGmOo2Fv9UM8EDuqbh4fuamV1CfvaZKt5exeHpGXwFgmjAfECgYAUwYa7edjzYlMxkEyj/QKFdKa5mtHX3BvlfQsup13yV1It5AOiHHs3uj/txd5DzHOIQbM80Z4aUoNBpmgrnhW2sFFmnhFD4yGg6SVHN2XsD6tRRznMJAsB2Vy9q68LX+GO/93MxBgSoHzv9wVEu6CKevzrrt1lzEULU6S3W5w6CQ==";
    const TEST_N_B64: &str = "zD7ioidWa_boFoRDEXRLaUUPjimfYygafNj4m8gcre6Tcahz1QNXtAxAxbsg9XzjqrLZ7xidNIuNd4WCfwt-cpDJpBmZ0qbF7uj4x8DPcQy_7M6wB12Ueax88uBvqHvLxlAoWInQY3uJ8frPwSJZfVxmTWlp2dlF9R81chCJJa5VPJHHNMGGDP16mZ_SmO7CApDc8UV29DtvSPHIPrUPuPiwd2BGF5wWetTDrMyG3tP-oAIwhHV8j3GVTG8ckhXGnpOzR38doiuISvkBA53YJ2QMlK1y15366y0S75hLK3rUtIH6E5Bbn-Uv1v8r7ShADjjhoGgyztKh93EZ3Oxa3Q";
    const TEST_E_B64: &str = "AQAB";

    fn test_jwk() -> Jwk {
        Jwk {
            kty: "RSA".to_string(),
            kid: Some("test-kid".to_string()),
            n: Some(TEST_N_B64.to_string()),
            e: Some(TEST_E_B64.to_string()),
        }
    }

    fn sign_token(claims: &serde_json::Value) -> String {
        use base64::engine::general_purpose::STANDARD;
        use ring::rand::SystemRandom;
        use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
        let der = STANDARD
            .decode(TEST_KEY_PKCS8_B64)
            .expect("fixture key decodes");
        let key_pair = RsaKeyPair::from_pkcs8(&der).expect("fixture key parses");
        let header = URL_SAFE_NO_PAD.encode(
            serde_json::json!({"alg": "RS256", "kid": "test-kid", "typ": "JWT"}).to_string(),
        );
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signing_input = format!("{header}.{payload}");
        let mut signature = vec![0u8; key_pair.public().modulus_len()];
        key_pair
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                signing_input.as_bytes(),
                &mut signature,
            )
            .expect("fixture sign");
        format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    fn valid_claims() -> serde_json::Value {
        let now = now_ms() / 1000;
        serde_json::json!({
            "iss": ISSUER,
            "aud": "issued-client-id",
            "sub": "user-123",
            "email": "person@example.com",
            "iat": now - 10,
            "exp": now + 600,
            "nonce": "nonce-value",
        })
    }

    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        assert_eq!(
            pkce_code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn authorize_url_uses_dynamic_registration_scopes_resource_and_pkce() {
        let url = build_authorize_url(
            "dynamic_agent_client",
            "urn:uuid:11111111-1111-4111-8111-111111111111",
            "http://127.0.0.1:4567/auth/callback",
            "state-1",
            "nonce-1",
            "challenge-1",
        );
        let parsed = url::Url::parse(&url).expect("authorize url parses");
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("auth.openai.com"));
        assert_eq!(parsed.path(), "/api/accounts/authorize");
        let params = parse_query(parsed.query().unwrap_or(""));
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("dynamic_agent_client")
        );
        assert_eq!(
            params.get("agent_name_hint").map(String::as_str),
            Some("Gloss")
        );
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(params.get("resource").map(String::as_str), Some(RESOURCE));
        assert_eq!(params.get("state").map(String::as_str), Some("state-1"));
        assert_eq!(params.get("nonce").map(String::as_str), Some("nonce-1"));
        assert!(params
            .get("ext_agent_host_id")
            .is_some_and(|value| value.starts_with("urn:uuid:")));
        let scope = params.get("scope").cloned().unwrap_or_default();
        for required in ["openid", "offline_access", "resource.invoke", DIRECT_SCOPE] {
            assert!(
                scope.split_whitespace().any(|value| value == required),
                "{required}"
            );
        }
        assert!(!params.contains_key("id_token_hint"));
    }

    #[test]
    fn parse_query_decodes_percent_and_plus() {
        let params = parse_query("code=a%2Fb%2Bc&state=x+y&empty=&flag");
        assert_eq!(params.get("code").map(String::as_str), Some("a/b+c"));
        assert_eq!(params.get("state").map(String::as_str), Some("x y"));
        assert_eq!(params.get("empty").map(String::as_str), Some(""));
        assert_eq!(params.get("flag").map(String::as_str), Some(""));
    }

    #[test]
    fn signed_id_token_verifies_and_pins_identity() {
        let token = sign_token(&valid_claims());
        let identity = verify_id_token_with_jwks(
            &token,
            &[test_jwk()],
            "issued-client-id",
            Some("nonce-value"),
            None,
        )
        .expect("valid token verifies");
        assert_eq!(identity.subject, "user-123");
        assert_eq!(identity.email, "person@example.com");
    }

    #[test]
    fn id_token_rejects_wrong_nonce_audience_issuer_and_tampering() {
        let good = sign_token(&valid_claims());
        let wrong_nonce = verify_id_token_with_jwks(
            &good,
            &[test_jwk()],
            "issued-client-id",
            Some("different"),
            None,
        )
        .unwrap_err();
        assert_eq!(wrong_nonce.code, "chatgpt_nonce_mismatch");
        let wrong_aud =
            verify_id_token_with_jwks(&good, &[test_jwk()], "other", Some("nonce-value"), None)
                .unwrap_err();
        assert_eq!(wrong_aud.code, "chatgpt_invalid_identity");
        let wrong_subject = verify_id_token_with_jwks(
            &good,
            &[test_jwk()],
            "issued-client-id",
            Some("nonce-value"),
            Some("someone-else"),
        )
        .unwrap_err();
        assert_eq!(wrong_subject.code, "chatgpt_account_mismatch");

        let mut tampered = valid_claims();
        tampered["iss"] = serde_json::json!("https://evil.example");
        let bad_issuer = sign_token(&tampered);
        assert_eq!(
            verify_id_token_with_jwks(
                &bad_issuer,
                &[test_jwk()],
                "issued-client-id",
                Some("nonce-value"),
                None
            )
            .unwrap_err()
            .code,
            "chatgpt_invalid_identity"
        );

        let parts: Vec<&str> = good.split('.').collect();
        let mut raw_signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap_or_default();
        raw_signature[0] ^= 0xff;
        let tampered_sig = format!(
            "{}.{}.{}",
            parts[0],
            parts[1],
            URL_SAFE_NO_PAD.encode(raw_signature)
        );
        assert_eq!(
            verify_id_token_with_jwks(
                &tampered_sig,
                &[test_jwk()],
                "issued-client-id",
                Some("nonce-value"),
                None
            )
            .unwrap_err()
            .code,
            "chatgpt_invalid_identity"
        );
    }

    #[test]
    fn token_payload_requires_bearer_expiry_scope_and_renewable_session() {
        let base = serde_json::json!({
            "access_token": "at-1",
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": "openid offline_access chatgpt.tokens.use.direct",
            "refresh_token": "rt-1",
            "id_token": "id-1",
        });
        let valid = validate_token_payload(&base, true).expect("valid initial payload");
        assert_eq!(valid.access_token, "at-1");
        assert!(valid.scopes.iter().any(|s| s == DIRECT_SCOPE));

        let mut missing_scope = base.clone();
        missing_scope.as_object_mut().unwrap().remove("scope");
        assert!(validate_token_payload(&missing_scope, true).is_err());
        // A refresh may omit the unchanged scope.
        assert!(validate_token_payload(&missing_scope, false).is_ok());

        let mut wrong_type = base.clone();
        wrong_type["token_type"] = serde_json::json!("Basic");
        assert!(validate_token_payload(&wrong_type, true).is_err());

        let mut no_expiry = base.clone();
        no_expiry.as_object_mut().unwrap().remove("expires_in");
        assert!(validate_token_payload(&no_expiry, true).is_err());

        let mut no_refresh = base.clone();
        no_refresh.as_object_mut().unwrap().remove("refresh_token");
        assert!(validate_token_payload(&no_refresh, true).is_err());

        let mut no_id_token = base.clone();
        no_id_token.as_object_mut().unwrap().remove("id_token");
        assert!(validate_token_payload(&no_id_token, true).is_err());
        // Refresh may omit the ID token.
        assert!(validate_token_payload(&no_id_token, false).is_ok());
    }

    #[test]
    fn discovery_endpoints_must_stay_on_the_issuer_origin() {
        assert!(endpoint_is_issuer_origin(
            "https://auth.openai.com/.well-known/jwks.json"
        ));
        assert!(!endpoint_is_issuer_origin("https://evil.example/jwks.json"));
        assert!(!endpoint_is_issuer_origin(
            "http://auth.openai.com/jwks.json"
        ));
        assert!(!endpoint_is_issuer_origin("not a url"));
    }

    #[test]
    fn authorize_url_for_returning_registration_carries_hints() {
        let url = format!(
            "{AUTHORIZE_URL}?{}",
            encode_query(&[
                ("client_id", "issued-client".to_string()),
                ("login_hint", "person@example.com".to_string()),
                ("prompt", "consent".to_string()),
            ])
        );
        let params = parse_query(url.split_once('?').map(|(_, q)| q).unwrap_or(""));
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("issued-client")
        );
        assert_eq!(params.get("prompt").map(String::as_str), Some("consent"));
    }

    #[test]
    fn token_record_reports_direct_scope_and_expiry() {
        let mut record = ChatGptTokenRecord {
            client_id: "issued-client".to_string(),
            ext_agent_host_id: "urn:uuid:test".to_string(),
            subject: "user-123".to_string(),
            email: "person@example.com".to_string(),
            issuer: ISSUER.to_string(),
            access_token: "at".to_string(),
            refresh_token: Some("rt".to_string()),
            expires_at_ms: now_ms() + 600_000,
            scopes: vec!["openid".to_string(), DIRECT_SCOPE.to_string()],
            id_token: None,
        };
        assert!(record.signed_in());
        assert!(record.has_direct_scope());
        assert!(!record.is_expired());
        record.scopes = vec!["openid".to_string()];
        assert!(!record.has_direct_scope());
        record.expires_at_ms = now_ms() - 1;
        assert!(record.is_expired());
    }
}
