//! HTTP listener for the Tailscale web bridge.
//!
//! Binds only to a tailnet address, requires a paired bearer token plus a
//! device-bound P-256 proof on every `/api/*` data route, and never serves
//! `/api/*` as a static file.

use crate::bridge::{self, DeviceRegistry, MAX_BODY_BYTES};
use crate::bridge_routes::GlossData;
use axum::{
    extract::Request,
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};

pub type AssetFn = Arc<dyn Fn(&str) -> Option<(Vec<u8>, String)> + Send + Sync>;
pub type SaveFn = Arc<dyn Fn(&DeviceRegistry) -> Result<(), String> + Send + Sync>;

#[derive(Clone)]
pub struct BridgeState {
    pub devices: Arc<RwLock<DeviceRegistry>>,
    pub pairings: Arc<std::sync::Mutex<crate::bridge::PendingPairings>>,
    pub requests: Arc<std::sync::Mutex<crate::bridge::PendingRequests>>,
    pub nonces: Arc<std::sync::Mutex<crate::bridge::NonceCache>>,
    pub save: SaveFn,
}

pub fn check_bind(addr: IpAddr) -> Result<SocketAddr, String> {
    if !bridge::is_allowed_bind(addr) {
        return Err(format!(
            "refusing to bind {addr}: the bridge only listens on a Tailscale address"
        ));
    }
    Ok(SocketAddr::new(addr, 0))
}

pub fn bearer_token(value: &str) -> Option<&str> {
    let token = value.strip_prefix("Bearer ")?;
    (!token.is_empty() && !token.contains(' ')).then_some(token)
}

fn unauthorized(reason: &'static str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(json!({ "error": "unauthorized", "reason": reason })),
    )
        .into_response()
}

fn authenticate(state: &BridgeState, req: &Request) -> Result<String, &'static str> {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token)
        .ok_or("unauthorized")?;
    let (name, key) = {
        let reg = state.devices.read().map_err(|_| "unauthorized")?;
        let d = reg.find(token).ok_or("unauthorized")?;
        (d.name.clone(), d.public_key.clone())
    };
    let header_str = |n: &str| req.headers().get(n).and_then(|v| v.to_str().ok());
    let ts: u64 = header_str("x-gloss-ts")
        .and_then(|v| v.parse().ok())
        .ok_or("proof_required")?;
    let nonce = header_str("x-gloss-nonce").ok_or("proof_required")?;
    let sig = header_str("x-gloss-sig").ok_or("proof_required")?;
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let now = now_secs();
    match bridge::verify_proof(
        &key,
        req.method().as_str(),
        path_and_query,
        ts,
        nonce,
        sig,
        now,
    ) {
        Ok(()) => {}
        Err(bridge::ProofError::Stale) => return Err("clock"),
        Err(_) => return Err("unauthorized"),
    }
    let fresh = state
        .nonces
        .lock()
        .map(|mut c| c.record(&name, nonce, ts, now))
        .unwrap_or(false);
    if fresh {
        Ok(name)
    } else {
        Err("unauthorized")
    }
}

async fn require_device(
    axum::extract::State(state): axum::extract::State<BridgeState>,
    request: Request,
    next: Next,
) -> Response {
    match authenticate(&state, &request) {
        Ok(name) => {
            let mut request = request;
            request.extensions_mut().insert(DeviceName(name));
            next.run(request).await
        }
        Err(reason) => unauthorized(reason),
    }
}

#[derive(Clone)]
pub struct DeviceName(pub String);

#[derive(serde::Deserialize)]
struct RedeemBody {
    code: String,
    public_key: String,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn fail(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

async fn redeem_pairing(
    axum::extract::State(state): axum::extract::State<BridgeState>,
    Json(body): Json<RedeemBody>,
) -> Response {
    if let Err(e) = bridge::validate_public_key(&body.public_key) {
        return fail(StatusCode::BAD_REQUEST, &e);
    }
    let name = match state.pairings.lock() {
        Ok(mut p) => p.redeem(body.code.trim(), now_secs()),
        Err(_) => None,
    };
    let Some(name) = name else {
        return fail(StatusCode::UNAUTHORIZED, "invalid or expired pairing code");
    };
    match enroll(&state, &name, &body.public_key) {
        Ok(token) => Json(json!({ "token": token, "device": name })).into_response(),
        Err((status, msg)) => fail(status, &msg),
    }
}

pub fn enroll(
    state: &BridgeState,
    name: &str,
    public_key: &str,
) -> Result<String, (StatusCode, String)> {
    let token = bridge::new_token().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not create a token".to_string(),
        )
    })?;
    let stamp = now_secs().to_string();
    let mut live = state.devices.write().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "device registry unavailable".to_string(),
        )
    })?;
    let mut next = DeviceRegistry {
        devices: live.devices.clone(),
    };
    next.pair(name, &token, public_key, &stamp)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    (state.save)(&next).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not save the paired device".to_string(),
        )
    })?;
    *live = next;
    Ok(token)
}

#[derive(serde::Deserialize)]
struct AskBody {
    public_key: String,
    label: Option<String>,
}

async fn ask_to_pair(
    axum::extract::State(state): axum::extract::State<BridgeState>,
    Json(body): Json<AskBody>,
) -> Response {
    let id = match bridge::new_token() {
        Ok(t) => t,
        Err(_) => {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not create a request",
            )
        }
    };
    let created = match state.requests.lock() {
        Ok(mut r) => r.create(
            &id,
            &body.public_key,
            body.label.as_deref().unwrap_or(""),
            now_secs(),
        ),
        Err(_) => Err("pairing unavailable".to_string()),
    };
    match created {
        Ok(()) => Json(json!({
            "id": id,
            "code": bridge::short_code(&body.public_key),
            "expires_in_secs": bridge::PAIRING_TTL_SECS,
        }))
        .into_response(),
        Err(e) if e.contains("too many") => fail(StatusCode::TOO_MANY_REQUESTS, &e),
        Err(e) => fail(StatusCode::BAD_REQUEST, &e),
    }
}

async fn poll_request(
    axum::extract::State(state): axum::extract::State<BridgeState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let outcome = match state.requests.lock() {
        Ok(mut r) => r.poll(&id, now_secs()),
        Err(_) => bridge::RequestPoll::Gone,
    };
    match outcome {
        bridge::RequestPoll::Pending => Json(json!({ "status": "pending" })).into_response(),
        bridge::RequestPoll::Approved { token, device } => {
            Json(json!({ "status": "approved", "token": token, "device": device })).into_response()
        }
        bridge::RequestPoll::Gone => {
            (StatusCode::NOT_FOUND, Json(json!({ "status": "gone" }))).into_response()
        }
    }
}

async fn whoami(axum::Extension(device): axum::Extension<DeviceName>) -> impl IntoResponse {
    Json(json!({ "ok": true, "device": device.0 }))
}

async fn health() -> impl IntoResponse {
    Json(json!({ "ok": true, "service": "gloss-bridge" }))
}

pub fn router_with_ui(state: BridgeState, data: GlossData, assets: Option<AssetFn>) -> Router {
    let protected = Router::new()
        .route("/api/whoami", get(whoami))
        .merge(crate::bridge_routes::read_routes().with_state(data))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_device,
        ));
    Router::new()
        .route("/api/health", get(health))
        .route("/api/pair/redeem", axum::routing::post(redeem_pairing))
        .route("/api/pair/request", axum::routing::post(ask_to_pair))
        .route("/api/pair/request/{id}", get(poll_request))
        .merge(protected)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .fallback(move |req: Request| {
            let assets = assets.clone();
            async move { static_response(req.uri().path(), assets.as_ref()) }
        })
        .layer(middleware::map_response(security_headers))
        .with_state(state)
}

pub const PHONE_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'";

async fn security_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    h.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    let is_html = h
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    if is_html {
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            header::HeaderValue::from_static(PHONE_CSP),
        );
    }
    resp
}

pub fn static_response(path: &str, assets: Option<&AssetFn>) -> Response {
    let not_found =
        || (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response();
    if path.starts_with("/api/") || path.contains("..") || path.contains('\\') {
        return not_found();
    }
    let Some(assets) = assets else {
        return not_found();
    };
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    let found = assets(rel);
    let is_page_fallback = |bytes: &[u8]| {
        rel != "index.html" && assets("index.html").is_some_and(|(index, _)| index == bytes)
    };
    match found {
        Some((bytes, _)) if is_page_fallback(&bytes) => not_found(),
        Some((bytes, _)) if rel.ends_with(".webmanifest") => (
            [
                (
                    header::CONTENT_TYPE,
                    "application/manifest+json".to_string(),
                ),
                (header::CACHE_CONTROL, "no-cache".to_string()),
            ],
            bytes,
        )
            .into_response(),
        Some((bytes, mime)) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "no-cache".to_string()),
            ],
            bytes,
        )
            .into_response(),
        None => not_found(),
    }
}

pub async fn serve(
    state: BridgeState,
    data: GlossData,
    addr: IpAddr,
    port: u16,
    assets: Option<AssetFn>,
) -> Result<(), String> {
    let bind = check_bind(addr)?;
    let listener = tokio::net::TcpListener::bind(SocketAddr::new(bind.ip(), port))
        .await
        .map_err(|e| format!("could not bind bridge listener: {e}"))?;
    axum::serve(listener, router_with_ui(state, data, assets))
        .await
        .map_err(|e| format!("bridge server stopped: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn state_with(name: &str, token: &str) -> BridgeState {
        let mut reg = DeviceRegistry::default();
        reg.pair(name, token, &crate::bridge::tests::test_key(), "t")
            .unwrap();
        BridgeState {
            devices: Arc::new(RwLock::new(reg)),
            pairings: Arc::new(std::sync::Mutex::new(
                crate::bridge::PendingPairings::default(),
            )),
            requests: Arc::new(std::sync::Mutex::new(
                crate::bridge::PendingRequests::default(),
            )),
            nonces: Arc::new(std::sync::Mutex::new(crate::bridge::NonceCache::default())),
            save: Arc::new(|_| Ok(())),
        }
    }

    static NONCE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn proof_parts(method: &str, path_and_query: &str) -> (u64, String, String) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let n = NONCE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = format!("nonce-{n:024}");
        let sig = crate::bridge::tests::sign_hex(method, path_and_query, ts, &nonce);
        (ts, nonce, sig)
    }

    fn signed(method: &str, path: &str, token: &str) -> Request {
        let (ts, nonce, sig) = proof_parts(method, path);
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("x-gloss-ts", ts.to_string())
            .header("x-gloss-nonce", nonce)
            .header("x-gloss-sig", sig)
            .body(Body::empty())
            .unwrap()
    }

    fn data() -> GlossData {
        GlossData {
            data_dir: std::env::temp_dir()
                .join(format!("gloss-bridge-test-{}", std::process::id())),
        }
    }

    async fn body_json(resp: Response) -> serde_json::Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap_or(json!({}))
    }

    #[tokio::test]
    async fn health_and_ui_are_public() {
        let app = router_with_ui(state_with("phone", "tok"), data(), None);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn data_routes_need_token_and_proof() {
        let app = router_with_ui(state_with("phone", "tok"), data(), None);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/whoami")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let json = body_json(resp).await;
        assert_eq!(json["reason"], "unauthorized");

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/whoami")
                    .header(header::AUTHORIZATION, "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let json = body_json(resp).await;
        assert_eq!(json["reason"], "proof_required");

        let resp = app
            .oneshot(signed("GET", "/api/whoami", "tok"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn admin_paths_are_not_available_to_a_paired_device() {
        let app = router_with_ui(state_with("phone", "tok"), data(), None);
        for path in [
            "/api/pair",
            "/api/devices",
            "/api/bridge/enable",
            "/api/bridge/disable",
        ] {
            let resp = app
                .clone()
                .oneshot(signed("GET", path, "tok"))
                .await
                .unwrap();
            assert!(
                resp.status() == StatusCode::NOT_FOUND
                    || resp.status() == StatusCode::METHOD_NOT_ALLOWED,
                "{path} {}",
                resp.status()
            );
        }
        let resp = app
            .oneshot(signed("PUT", "/api/settings", "tok"))
            .await
            .unwrap();
        assert!(
            resp.status() == StatusCode::NOT_FOUND
                || resp.status() == StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[test]
    fn traversal_never_reaches_the_asset_fn() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let hit = Arc::new(AtomicBool::new(false));
        let hit2 = hit.clone();
        let assets: AssetFn = Arc::new(move |_| {
            hit2.store(true, Ordering::SeqCst);
            Some((b"x".to_vec(), "text/plain".into()))
        });
        for path in ["/../secret", "/foo\\bar", "/api/whoami"] {
            let _ = static_response(path, Some(&assets));
            assert!(!hit.load(Ordering::SeqCst), "{path}");
        }
    }

    #[test]
    fn check_bind_refuses_loopback() {
        assert!(check_bind("127.0.0.1".parse().unwrap()).is_err());
        assert!(check_bind("100.83.204.11".parse().unwrap()).is_ok());
    }
}
