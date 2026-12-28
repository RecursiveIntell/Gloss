//! Operator controls for the Tailscale web bridge.

use crate::bridge::{self, TailnetInfo};
use crate::bridge_routes::GlossData;
use crate::bridge_server::{self, AssetFn, BridgeState};
use crate::db::app_db::AppDb;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

pub const DEFAULT_PORT: u16 = 8444;
const BACKEND_OFFSET: u16 = 1;

static TASK: Mutex<Option<tauri::async_runtime::JoinHandle<()>>> = Mutex::new(None);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

fn set_last_error(e: Option<String>) {
    if let Ok(mut g) = LAST_ERROR.lock() {
        *g = e;
    }
}

fn last_error() -> Option<String> {
    LAST_ERROR.lock().ok().and_then(|g| g.clone())
}

static DEVICES: std::sync::OnceLock<Arc<RwLock<bridge::DeviceRegistry>>> =
    std::sync::OnceLock::new();

pub fn shared_devices() -> Result<Arc<RwLock<bridge::DeviceRegistry>>, String> {
    if let Some(d) = DEVICES.get() {
        return Ok(d.clone());
    }
    let loaded = Arc::new(RwLock::new(bridge::load_registry()?));
    Ok(DEVICES.get_or_init(|| loaded).clone())
}

static PAIRINGS: std::sync::OnceLock<Arc<Mutex<bridge::PendingPairings>>> =
    std::sync::OnceLock::new();

pub fn shared_pairings() -> Arc<Mutex<bridge::PendingPairings>> {
    PAIRINGS
        .get_or_init(|| Arc::new(Mutex::new(bridge::PendingPairings::default())))
        .clone()
}

static REQUESTS: std::sync::OnceLock<Arc<Mutex<bridge::PendingRequests>>> =
    std::sync::OnceLock::new();

pub fn shared_requests() -> Arc<Mutex<bridge::PendingRequests>> {
    REQUESTS
        .get_or_init(|| Arc::new(Mutex::new(bridge::PendingRequests::default())))
        .clone()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn pending_requests() -> Vec<bridge::RequestView> {
    shared_requests()
        .lock()
        .map(|mut r| r.list(now_secs()))
        .unwrap_or_default()
}

pub fn approve_request(id: &str, name: &str) -> Result<(), String> {
    let now = now_secs();
    let requests = shared_requests();
    let key = requests
        .lock()
        .map_err(|_| "pairing state unavailable".to_string())?
        .key_of(id, now)
        .ok_or("that request expired or no longer exists")?;
    let state = BridgeState {
        devices: shared_devices()?,
        pairings: shared_pairings(),
        requests: requests.clone(),
        nonces: Arc::new(Mutex::new(bridge::NonceCache::default())),
        save: Arc::new(bridge::save_registry),
    };
    let token = bridge_server::enroll(&state, name, &key).map_err(|(_, m)| m)?;
    let handed = requests
        .lock()
        .map_err(|_| "pairing state unavailable".to_string())?
        .approve(id, name.trim(), &token, now);
    if !handed {
        let _ = revoke(name.trim());
        return Err("that request expired before it could be approved".into());
    }
    Ok(())
}

pub fn deny_request(id: &str) -> bool {
    shared_requests()
        .lock()
        .map(|mut r| r.deny(id))
        .unwrap_or(false)
}

#[derive(Debug, Serialize)]
pub struct PairingOffer {
    pub url: String,
    pub qr_svg: String,
    pub expires_in_secs: u64,
}

pub fn pairing_url(info: &TailnetInfo, port: u16, code: &str) -> String {
    format!("https://{}:{}/#pair={}", info.dns_name, port, code)
}

pub fn qr_svg(data: &str) -> Result<String, String> {
    let code = qrcode::QrCode::with_error_correction_level(data.as_bytes(), qrcode::EcLevel::M)
        .map_err(|e| format!("could not build QR code: {e}"))?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(260, 260)
        .quiet_zone(true)
        .dark_color(qrcode::render::svg::Color("#000000"))
        .light_color(qrcode::render::svg::Color("#ffffff"))
        .build())
}

pub fn offer_pairing(db: &AppDb, name: &str) -> Result<PairingOffer, String> {
    if db.get_setting("bridge_enabled").ok().flatten().as_deref() != Some("1") {
        return Err("turn phone access on before pairing a device".into());
    }
    let taken = shared_devices()?
        .read()
        .map(|r| {
            r.devices
                .iter()
                .any(|d| d.name == name.trim() && !d.public_key.is_empty())
        })
        .unwrap_or(false);
    if taken {
        return Err(format!(
            "a device named {} is already paired; pick another name or revoke it first",
            name.trim()
        ));
    }
    let info = bridge::tailnet_info()?;
    let code = bridge::new_token()?;
    let now = now_secs();
    shared_pairings()
        .lock()
        .map_err(|_| "pairing state unavailable".to_string())?
        .create(name, &code, now)?;
    let url = pairing_url(&info, port(db), &code);
    Ok(PairingOffer {
        qr_svg: qr_svg(&url)?,
        url,
        expires_in_secs: bridge::PAIRING_TTL_SECS,
    })
}

pub fn revoke(name: &str) -> Result<bool, String> {
    let shared = shared_devices()?;
    let mut reg = shared
        .write()
        .map_err(|_| "device registry lock poisoned")?;
    let mut next = bridge::DeviceRegistry {
        devices: reg.devices.clone(),
    };
    let removed = next.revoke(name);
    if removed {
        bridge::save_registry(&next)?;
        *reg = next;
    }
    Ok(removed)
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct BridgeStatus {
    pub enabled: bool,
    pub running: bool,
    pub url: Option<String>,
    pub devices: Vec<String>,
    pub problem: Option<String>,
}

pub fn port(db: &AppDb) -> u16 {
    db.get_setting("bridge_port")
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

pub fn phone_url(info: &TailnetInfo, port: u16) -> String {
    format!("https://{}:{}/", info.dns_name, port)
}

fn running() -> bool {
    TASK.lock()
        .map(|t| t.as_ref().is_some_and(|h| !h.inner().is_finished()))
        .unwrap_or(false)
}

pub fn status(db: &AppDb) -> BridgeStatus {
    let enabled = db.get_setting("bridge_enabled").ok().flatten().as_deref() == Some("1");
    let (url, problem) = match bridge::tailnet_info() {
        Ok(info) => (Some(phone_url(&info, port(db))), None),
        Err(e) => (None, Some(e)),
    };
    let running = running();
    let problem = problem.or_else(|| {
        if enabled && !running {
            last_error()
        } else {
            None
        }
    });
    BridgeStatus {
        enabled,
        running,
        url,
        devices: shared_devices()
            .ok()
            .and_then(|d| {
                d.read()
                    .ok()
                    .map(|r| r.devices.iter().map(|d| d.name.clone()).collect())
            })
            .unwrap_or_default(),
        problem,
    }
}

fn serve_cmd(args: &[&str]) -> Result<(), String> {
    let out = bridge::run_with_timeout(
        std::process::Command::new("tailscale")
            .arg("serve")
            .args(args),
        std::time::Duration::from_secs(20),
    )
    .map_err(|e| format!("tailscale is not available: {e}"))?;
    match out.status {
        Some(s) if s.success() => Ok(()),
        Some(_) => Err(format!("tailscale serve failed: {}", out.stderr.trim())),
        None => Err(serve_timeout_message(&format!(
            "{}\n{}",
            out.stdout, out.stderr
        ))),
    }
}

fn serve_timeout_message(output: &str) -> String {
    let link = output
        .split_whitespace()
        .find(|w| w.starts_with("https://login.tailscale.com/"));
    match link {
        Some(l) => format!(
            "Tailscale needs HTTPS certificates and Serve turned on for this tailnet. Open {l} to turn them on, then try again."
        ),
        None => "tailscale serve did not finish. Check that MagicDNS and HTTPS certificates are on in the Tailscale admin console, and that this user may run `tailscale serve` (sudo tailscale set --operator=$USER).".into(),
    }
}

pub fn start(
    data_dir: PathBuf,
    info: &TailnetInfo,
    port: u16,
    assets: AssetFn,
) -> Result<(), String> {
    stop();
    let ip: std::net::IpAddr = info
        .ip
        .parse()
        .map_err(|_| "bad tailnet address".to_string())?;
    let state = BridgeState {
        devices: shared_devices()?,
        pairings: shared_pairings(),
        requests: shared_requests(),
        nonces: Arc::new(Mutex::new(bridge::NonceCache::default())),
        save: Arc::new(bridge::save_registry),
    };
    let data = GlossData { data_dir };
    let backend = port + BACKEND_OFFSET;
    set_last_error(None);
    let handle = tauri::async_runtime::spawn(async move {
        if let Err(err) = bridge_server::serve(state, data, ip, backend, Some(assets)).await {
            tracing::error!("gloss-bridge: {err}");
            set_last_error(Some(err));
        }
    });
    *TASK.lock().map_err(|_| "bridge lock poisoned")? = Some(handle);
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if !running() {
            return Err(last_error().unwrap_or_else(|| "the bridge listener stopped".into()));
        }
    }
    Ok(())
}

pub fn stop() {
    if let Ok(mut t) = TASK.lock() {
        if let Some(h) = t.take() {
            h.abort();
        }
    }
}

pub fn enable(db: &AppDb, data_dir: &Path, assets: AssetFn) -> Result<BridgeStatus, String> {
    let info = bridge::tailnet_info()?;
    let port = port(db);
    start(data_dir.to_path_buf(), &info, port, assets)?;
    let backend = format!("http://{}:{}", info.ip, port + BACKEND_OFFSET);
    if let Err(e) = serve_cmd(&["--bg", &format!("--https={port}"), &backend]) {
        stop();
        return Err(e);
    }
    db.set_setting("bridge_bind", &info.ip)
        .map_err(|e| e.to_string())?;
    db.set_setting("bridge_port", &port.to_string())
        .map_err(|e| e.to_string())?;
    db.set_setting("bridge_enabled", "1")
        .map_err(|e| e.to_string())?;
    Ok(status(db))
}

pub fn disable(db: &AppDb) -> Result<BridgeStatus, String> {
    stop();
    let port = port(db);
    let _ = serve_cmd(&[&format!("--https={port}"), "off"]);
    db.set_setting("bridge_enabled", "0")
        .map_err(|e| e.to_string())?;
    Ok(status(db))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> TailnetInfo {
        TailnetInfo {
            ip: "100.83.204.11".into(),
            dns_name: "hp.tail445500.ts.net".into(),
        }
    }

    #[test]
    fn a_hung_serve_passes_on_the_admin_link() {
        let msg = serve_timeout_message(
            "Serve is not enabled on your tailnet.\nTo enable, visit:\n\n         https://login.tailscale.com/f/serve?node=abc\n",
        );
        assert!(
            msg.contains("https://login.tailscale.com/f/serve?node=abc"),
            "{msg}"
        );
        assert!(serve_timeout_message("").contains("tailscale set --operator"));
    }

    #[test]
    fn plain_phone_url_carries_no_credential() {
        assert_eq!(
            phone_url(&info(), 8444),
            "https://hp.tail445500.ts.net:8444/"
        );
    }

    #[test]
    fn pairing_url_puts_the_code_in_the_fragment_only() {
        let url = pairing_url(&info(), 8444, "abc123");
        assert_eq!(url, "https://hp.tail445500.ts.net:8444/#pair=abc123");
        let (before, _) = url.split_once('#').unwrap();
        assert!(!before.contains("abc123"));
    }

    #[test]
    fn the_qr_code_decodes_back_to_exactly_the_pairing_link() {
        let link = pairing_url(&info(), 8444, &"a1".repeat(32));
        let svg = qr_svg(&link).unwrap();
        let tmp = std::env::temp_dir().join(format!("gloss-qr-{}.svg", std::process::id()));
        let png = tmp.with_extension("png");
        std::fs::write(&tmp, &svg).unwrap();
        let ok = std::process::Command::new("rsvg-convert")
            .args(["-w", "600", "-o"])
            .arg(&png)
            .arg(&tmp)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            assert!(
                std::env::var("GLOSS_ALLOW_NO_RSVG").as_deref() == Ok("1"),
                "rsvg-convert is required for the QR round-trip test (librsvg2-bin)"
            );
            return;
        }
        let img = image::open(&png).expect("png").to_luma8();
        let mut prepared = rqrr::PreparedImage::prepare(img);
        let grids = prepared.detect_grids();
        assert_eq!(grids.len(), 1, "expected one QR code");
        let (_, content) = grids[0].decode().expect("QR must decode");
        assert_eq!(content, link);
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&png);
    }
}
