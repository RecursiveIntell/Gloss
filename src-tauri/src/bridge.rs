//! Tailscale web bridge: a small HTTP surface so Gloss's UI can run in a
//! browser on a paired tailnet device (iPad, phone).
//!
//! Security model, enforced here and tested below:
//! - Binds only to an address inside the Tailscale CGNAT range (100.64.0.0/10)
//!   or IPv6 `fd7a:115c:a1e0::/48`. Never 0.0.0.0 or a LAN address.
//! - Every request except `GET /api/health` needs `Authorization: Bearer <token>`.
//!   Tokens are random, shown once at pairing, and stored only as SHA-256 hashes.
//!   Comparison is constant-time.
//! - Request bodies are capped; unknown routes are 404, not forwarded anywhere.
//! - The bridge never reads or writes API keys. Provider keys stay on the PC.
//!
//! The bridge calls `Db` methods directly rather than the Tauri command
//! wrappers, because Tauri's `State` cannot be constructed outside its runtime.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

/// Tailscale's IPv4 CGNAT range, 100.64.0.0/10.
pub fn is_tailnet_ipv4(addr: Ipv4Addr) -> bool {
    let o = addr.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000
}

/// Tailscale's IPv6 ULA prefix, fd7a:115c:a1e0::/48.
pub fn is_tailnet_ipv6(addr: Ipv6Addr) -> bool {
    let s = addr.segments();
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}

/// True only for addresses inside the tailnet. Wildcards, loopback, and LAN
/// addresses are all refused.
pub fn is_allowed_bind(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => is_tailnet_ipv4(v4),
        IpAddr::V6(v6) => is_tailnet_ipv6(v6),
    }
}

/// SHA-256 hex of a token. Only hashes are stored, so a leaked file does not
/// reveal a usable credential.
pub fn hash_token(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    hex::encode(h.finalize())
}

/// Constant-time equality for two hex digests of the same length.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// One paired device. `token_hash` is the only credential material on disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedDevice {
    pub name: String,
    pub token_hash: String,
    /// The device's P-256 public key, hex of the 65-byte SEC1 uncompressed point.
    /// Its private half never leaves the device. A device with no key is not
    /// authenticated at all, so an old or hand-edited registry fails closed.
    #[serde(default)]
    pub public_key: String,
    pub created_at: String,
}

/// Registry of paired devices. Persisted as JSON with 0600 permissions.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DeviceRegistry {
    pub devices: Vec<PairedDevice>,
}

impl DeviceRegistry {
    /// The paired device holding this token, if any. A device without a bound
    /// public key never matches.
    pub fn find(&self, presented_token: &str) -> Option<&PairedDevice> {
        let presented = hash_token(presented_token);
        self.devices
            .iter()
            .find(|d| !d.public_key.is_empty() && constant_time_eq(&d.token_hash, &presented))
    }

    /// Pair a new device and bind it to its public key. The token itself is
    /// never stored, only its hash.
    pub fn pair(
        &mut self,
        name: &str,
        token: &str,
        public_key: &str,
        created_at: &str,
    ) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() || name.len() > 64 {
            return Err("device name must be 1-64 characters".into());
        }
        validate_public_key(public_key)?;
        // A device from before keys were bound has no public key and can no
        // longer authenticate. Re-pairing under the same name replaces it. A
        // device that IS bound is never replaced this way: revoke it first.
        self.devices
            .retain(|d| !(d.name == name && d.public_key.is_empty()));
        if self.devices.iter().any(|d| d.name == name) {
            return Err(format!("a device named {name} is already paired"));
        }
        self.devices.push(PairedDevice {
            name: name.to_string(),
            token_hash: hash_token(token),
            public_key: public_key.to_string(),
            created_at: created_at.to_string(),
        });
        Ok(())
    }

    /// Revoke a device by name. Returns whether anything was removed.
    pub fn revoke(&mut self, name: &str) -> bool {
        let before = self.devices.len();
        self.devices.retain(|d| d.name != name);
        self.devices.len() != before
    }
}

/// Maximum accepted request body, in bytes. Notes are text; 256 KiB is far
/// above any real capture and keeps a bad client from exhausting memory.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

/// Where the device registry lives, alongside the database.
pub fn registry_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("com", "sikmindz", "Gloss")
        .map(|p| p.data_dir().join("bridge-devices.json"))
}

/// Read the paired-device registry. A missing file is an empty registry
/// (nobody is paired yet). A malformed file is an error: the bridge must not
/// start with a registry it cannot trust.
pub fn load_registry() -> Result<DeviceRegistry, String> {
    let path = registry_path().ok_or("cannot locate the Gloss data directory")?;
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            serde_json::from_str(&text).map_err(|e| format!("device registry is malformed: {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DeviceRegistry::default()),
        Err(e) => Err(format!("cannot read device registry: {e}")),
    }
}

/// Write the registry with owner-only permissions. Written to a temp file and
/// renamed so a crash cannot leave a half-written credential file.
pub fn save_registry(reg: &DeviceRegistry) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = registry_path().ok_or("cannot locate the Gloss data directory")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create data dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(reg).map_err(|e| e.to_string())?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("cannot write device registry: {e}"))?;
    f.write_all(text.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("cannot write device registry: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot replace device registry: {e}"))
}

/// 256 bits from the OS random source, hex-encoded.
pub fn new_token() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("OS randomness unavailable: {e}"))?;
    Ok(hex::encode(bytes))
}

// ---------------------------------------------------------------------------
// Device binding: proof of possession of a key that cannot leave the device.
// ---------------------------------------------------------------------------

/// How far a request's timestamp may differ from the server clock.
pub const PROOF_MAX_SKEW_SECS: u64 = 60;

/// Check that a string is a valid P-256 public key: hex of an uncompressed SEC1
/// point that lies on the curve. Rejects anything else before it is stored.
pub fn validate_public_key(hex_key: &str) -> Result<(), String> {
    use p256::ecdsa::VerifyingKey;
    let bytes = hex::decode(hex_key).map_err(|_| "public key is not hex".to_string())?;
    if bytes.len() != 65 || bytes[0] != 0x04 {
        return Err("public key must be an uncompressed P-256 point".into());
    }
    VerifyingKey::from_sec1_bytes(&bytes)
        .map(|_| ())
        .map_err(|_| "public key is not a valid P-256 point".to_string())
}

/// The exact bytes a device signs for one request. Binds the method, the path
/// and query, a timestamp and a single-use nonce, so a signature cannot be
/// reused for a different request or replayed later.
pub fn proof_message(method: &str, path_and_query: &str, ts: u64, nonce: &str) -> Vec<u8> {
    format!("gloss-proof-v1\n{method}\n{path_and_query}\n{ts}\n{nonce}").into_bytes()
}

#[derive(Debug, PartialEq, Eq)]
pub enum ProofError {
    /// A required header is missing or not well formed.
    Malformed,
    /// The timestamp is outside the allowed window (usually a wrong device clock).
    Stale,
    /// The signature does not match the device's key.
    BadSignature,
}

/// Verify one request's proof against the device's public key.
pub fn verify_proof(
    public_key_hex: &str,
    method: &str,
    path_and_query: &str,
    ts: u64,
    nonce: &str,
    signature_hex: &str,
    now: u64,
) -> Result<(), ProofError> {
    use p256::ecdsa::{signature::Verifier, Signature, VerifyingKey};
    let nonce_ok = (16..=64).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !nonce_ok {
        return Err(ProofError::Malformed);
    }
    if now.abs_diff(ts) > PROOF_MAX_SKEW_SECS {
        return Err(ProofError::Stale);
    }
    let key_bytes = hex::decode(public_key_hex).map_err(|_| ProofError::Malformed)?;
    let key = VerifyingKey::from_sec1_bytes(&key_bytes).map_err(|_| ProofError::Malformed)?;
    let sig_bytes = hex::decode(signature_hex).map_err(|_| ProofError::Malformed)?;
    // WebCrypto produces the fixed-size r||s form, 64 bytes.
    let sig = Signature::from_slice(&sig_bytes).map_err(|_| ProofError::Malformed)?;
    key.verify(&proof_message(method, path_and_query, ts, nonce), &sig)
        .map_err(|_| ProofError::BadSignature)
}

/// Remembers recently used nonces so a captured request cannot be replayed
/// inside the timestamp window. Bounded; when full of live entries it refuses
/// new ones rather than forgetting any, so it fails closed.
#[derive(Debug, Default)]
pub struct NonceCache {
    seen: std::collections::HashMap<String, u64>,
}

const NONCE_CACHE_MAX: usize = 20_000;

impl NonceCache {
    /// Record `(device, nonce)`. Returns false if it was already used or the
    /// cache is full.
    pub fn record(&mut self, device: &str, nonce: &str, ts: u64, now: u64) -> bool {
        let horizon = now.saturating_sub(PROOF_MAX_SKEW_SECS * 2);
        self.seen.retain(|_, t| *t >= horizon);
        if self.seen.len() >= NONCE_CACHE_MAX {
            return false;
        }
        let key = format!("{device}\n{nonce}");
        if self.seen.contains_key(&key) {
            return false;
        }
        self.seen.insert(key, ts);
        true
    }
}

/// Six digits both screens show, derived from the public key, so the person
/// approving on the desktop can confirm the request really came from the device
/// in their hand and was not swapped in transit.
pub fn short_code(public_key_hex: &str) -> String {
    let digest = Sha256::digest(public_key_hex.as_bytes());
    let n = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{n:06}")
}

/// Device-initiated pairing: a device asks to be paired, the desktop shows the
/// request with its short code, and the operator approves or denies it.
#[derive(Debug)]
struct PendingRequest {
    id: String,
    public_key: String,
    label: String,
    expires_at: u64,
    /// Set when approved: the token waiting to be collected once by the device.
    approved: Option<(String, String)>,
}

/// A pending request as the desktop displays it. Never contains the id's
/// secret use: the id is shown only to the desktop, which needs it to approve.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RequestView {
    pub id: String,
    pub code: String,
    pub label: String,
    pub expires_in_secs: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RequestPoll {
    Pending,
    Approved { token: String, device: String },
    Gone,
}

const MAX_PENDING_REQUESTS: usize = 5;

#[derive(Debug, Default)]
pub struct PendingRequests {
    entries: Vec<PendingRequest>,
}

fn clean_label(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).take(40).collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        "Unknown device".to_string()
    } else {
        cleaned
    }
}

impl PendingRequests {
    /// Register a request. `id` is a fresh random secret the device keeps.
    /// A repeat request from the same key replaces the earlier one.
    pub fn create(
        &mut self,
        id: &str,
        public_key: &str,
        label: &str,
        now: u64,
    ) -> Result<(), String> {
        validate_public_key(public_key)?;
        if id.len() < 32 {
            return Err("request id is too short".into());
        }
        self.entries
            .retain(|e| e.expires_at > now && e.public_key != public_key);
        if self.entries.len() >= MAX_PENDING_REQUESTS {
            return Err("too many pending requests; approve or deny some first".into());
        }
        self.entries.push(PendingRequest {
            id: id.to_string(),
            public_key: public_key.to_string(),
            label: clean_label(label),
            expires_at: now + PAIRING_TTL_SECS,
            approved: None,
        });
        Ok(())
    }

    /// Requests waiting for a decision, for the desktop to display.
    pub fn list(&mut self, now: u64) -> Vec<RequestView> {
        self.entries.retain(|e| e.expires_at > now);
        self.entries
            .iter()
            .filter(|e| e.approved.is_none())
            .map(|e| RequestView {
                id: e.id.clone(),
                code: short_code(&e.public_key),
                label: e.label.clone(),
                expires_in_secs: e.expires_at.saturating_sub(now),
            })
            .collect()
    }

    /// The public key of a pending request, so the registry can bind it.
    pub fn key_of(&self, id: &str, now: u64) -> Option<String> {
        self.entries
            .iter()
            .find(|e| e.id == id && e.expires_at > now && e.approved.is_none())
            .map(|e| e.public_key.clone())
    }

    /// Mark a request approved and hold its token for the device to collect.
    pub fn approve(&mut self, id: &str, device: &str, token: &str, now: u64) -> bool {
        match self
            .entries
            .iter_mut()
            .find(|e| e.id == id && e.expires_at > now && e.approved.is_none())
        {
            Some(e) => {
                e.approved = Some((device.to_string(), token.to_string()));
                e.expires_at = now + 120; // the device has two minutes to collect it
                true
            }
            None => false,
        }
    }

    pub fn deny(&mut self, id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.id != id);
        self.entries.len() != before
    }

    /// The device polls with its secret id. An approved token is handed over
    /// exactly once and then forgotten.
    pub fn poll(&mut self, id: &str, now: u64) -> RequestPoll {
        self.entries.retain(|e| e.expires_at > now);
        let Some(i) = self
            .entries
            .iter()
            .position(|e| constant_time_eq(&e.id, id))
        else {
            return RequestPoll::Gone;
        };
        if self.entries[i].approved.is_some() {
            let e = self.entries.remove(i);
            let (device, token) = e.approved.unwrap_or_default();
            return RequestPoll::Approved { token, device };
        }
        RequestPoll::Pending
    }
}

/// How long a pairing code stays valid after the desktop creates it.
pub const PAIRING_TTL_SECS: u64 = 300;
/// Wrong guesses allowed before every pending code is thrown away.
const MAX_REDEEM_FAILURES: u32 = 10;

#[derive(Debug)]
struct PendingPairing {
    code_hash: String,
    device_name: String,
    expires_at: u64,
}

/// One-time pairing codes. The desktop creates a code for a named device and
/// shows it as a QR link. The device redeems it once, within the time limit, in
/// exchange for its real token. The code is stored only as a hash, is consumed
/// by the first successful redeem, and is not itself a credential afterwards, so
/// a screenshot or browser history entry of the link is harmless once used.
#[derive(Debug, Default)]
pub struct PendingPairings {
    entries: Vec<PendingPairing>,
    failures: u32,
}

impl PendingPairings {
    /// Register a code for `device_name`. Replaces any earlier pending code for
    /// the same name, and drops expired ones. `now` is Unix seconds.
    pub fn create(&mut self, device_name: &str, code: &str, now: u64) -> Result<(), String> {
        let name = device_name.trim();
        if name.is_empty() || name.len() > 64 {
            return Err("device name must be 1-64 characters".into());
        }
        if code.len() < 32 {
            return Err("pairing code is too short".into());
        }
        self.entries
            .retain(|e| e.expires_at > now && e.device_name != name);
        self.failures = 0;
        self.entries.push(PendingPairing {
            code_hash: hash_token(code),
            device_name: name.to_string(),
            expires_at: now + PAIRING_TTL_SECS,
        });
        Ok(())
    }

    /// Consume a code, returning the device name it was created for. A wrong,
    /// expired, or already-used code returns None. Too many wrong guesses wipe
    /// every pending code, so guessing cannot continue.
    pub fn redeem(&mut self, code: &str, now: u64) -> Option<String> {
        self.entries.retain(|e| e.expires_at > now);
        let presented = hash_token(code);
        let found = self
            .entries
            .iter()
            .position(|e| constant_time_eq(&e.code_hash, &presented));
        match found {
            Some(i) => {
                self.failures = 0;
                Some(self.entries.remove(i).device_name)
            }
            None => {
                self.failures += 1;
                if self.failures >= MAX_REDEEM_FAILURES {
                    self.entries.clear();
                }
                None
            }
        }
    }
}

/// This machine's tailnet identity, read from the local Tailscale daemon.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TailnetInfo {
    /// A tailnet IPv4 address to bind to.
    pub ip: String,
    /// The MagicDNS name phones use, without the trailing dot.
    pub dns_name: String,
}

/// Parse `tailscale status --json`. Only an address inside the tailnet range is
/// accepted as the bind address, so a malformed or hostile status document can
/// never widen where the bridge listens.
pub fn parse_tailnet_info(json: &str) -> Result<TailnetInfo, String> {
    let doc: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("unreadable tailscale status: {e}"))?;
    let me = doc
        .get("Self")
        .ok_or("tailscale status has no Self entry")?;
    let dns_name = me
        .get("DNSName")
        .and_then(|v| v.as_str())
        .map(|s| s.trim_end_matches('.').to_string())
        .filter(|s| !s.is_empty())
        .ok_or("tailscale did not report this machine's DNS name")?;
    let ip = me
        .get("TailscaleIPs")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .filter_map(|s| s.parse::<std::net::Ipv4Addr>().ok())
        .find(|ip| is_tailnet_ipv4(*ip))
        .ok_or("tailscale reported no tailnet IPv4 address")?;
    Ok(TailnetInfo {
        ip: ip.to_string(),
        dns_name,
    })
}

/// Ask the local Tailscale daemon who this machine is on the tailnet.
pub fn tailnet_info() -> Result<TailnetInfo, String> {
    let out = run_with_timeout(
        std::process::Command::new("tailscale").args(["status", "--json"]),
        std::time::Duration::from_secs(5),
    )
    .map_err(|e| format!("tailscale is not available: {e}"))?;
    match out.status {
        Some(s) if s.success() => {}
        Some(_) => return Err("tailscale is not running or not logged in".into()),
        None => return Err("tailscale did not answer within 5 seconds".into()),
    }
    parse_tailnet_info(&out.stdout)
}

/// Output of a child process run with a deadline.
pub struct TimedOutput {
    /// `None` when the deadline passed and the child was killed.
    pub status: Option<std::process::ExitStatus>,
    pub stdout: String,
    pub stderr: String,
}

/// Run a command, killing it if it outlives `limit`. Tailscale commands can
/// wait indefinitely (for example `serve` waiting for the tailnet admin to
/// enable HTTPS), and Gloss must never hang on them.
pub fn run_with_timeout(
    cmd: &mut std::process::Command,
    limit: std::time::Duration,
) -> std::io::Result<TimedOutput> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    // Its own process group, so a timeout also stops anything it started
    // (otherwise a grandchild keeps the output pipes open).
    let mut child = cmd
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let out_t = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = out.as_mut() {
            let _ = o.read_to_string(&mut s);
        }
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = err.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if std::time::Instant::now() >= deadline {
            // SAFETY: plain syscall on the group this function created.
            unsafe {
                libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    Ok(TimedOutput {
        status,
        stdout: out_t.join().unwrap_or_default(),
        stderr: err_t.join().unwrap_or_default(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fixed device key for tests, so signatures are reproducible.
    pub fn test_signing_key() -> p256::ecdsa::SigningKey {
        p256::ecdsa::SigningKey::from_slice(&[7u8; 32]).unwrap()
    }

    pub fn test_key() -> String {
        hex::encode(
            test_signing_key()
                .verifying_key()
                .to_encoded_point(false)
                .as_bytes(),
        )
    }

    /// A second, different valid key.
    pub fn other_test_key() -> String {
        let k = p256::ecdsa::SigningKey::from_slice(&[9u8; 32]).unwrap();
        hex::encode(k.verifying_key().to_encoded_point(false).as_bytes())
    }

    pub fn sign_hex(method: &str, path: &str, ts: u64, nonce: &str) -> String {
        use p256::ecdsa::signature::Signer;
        let sig: p256::ecdsa::Signature =
            test_signing_key().sign(&proof_message(method, path, ts, nonce));
        hex::encode(sig.to_bytes())
    }

    #[test]
    fn a_slow_command_is_killed_at_its_deadline() {
        let started = std::time::Instant::now();
        let out = run_with_timeout(
            std::process::Command::new("sh").args(["-c", "echo early; sleep 5"]),
            std::time::Duration::from_millis(300),
        )
        .unwrap();
        assert!(out.status.is_none());
        assert_eq!(out.stdout.trim(), "early");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    fn a_quick_command_reports_its_status_and_output() {
        let out = run_with_timeout(
            std::process::Command::new("sh").args(["-c", "echo hi; echo oops >&2; exit 3"]),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(out.status.and_then(|s| s.code()), Some(3));
        assert_eq!(out.stdout.trim(), "hi");
        assert_eq!(out.stderr.trim(), "oops");
    }

    #[test]
    fn binds_only_inside_the_tailnet() {
        assert!(is_allowed_bind("100.83.204.11".parse().unwrap()));
        assert!(is_allowed_bind("100.64.0.1".parse().unwrap()));
        assert!(is_allowed_bind("100.127.255.254".parse().unwrap()));
        assert!(is_allowed_bind(
            "fd7a:115c:a1e0::1730:cc0c".parse().unwrap()
        ));
    }

    #[test]
    fn refuses_wildcards_loopback_and_lan() {
        for addr in [
            "0.0.0.0",
            "127.0.0.1",
            "192.168.50.148",
            "10.0.0.5",
            "100.63.255.255",
            "100.128.0.0",
            "::",
            "::1",
            "2001:db8::1",
        ] {
            assert!(
                !is_allowed_bind(addr.parse().unwrap()),
                "{addr} must be refused"
            );
        }
    }

    #[test]
    fn tokens_are_stored_as_hashes_only() {
        let mut reg = DeviceRegistry::default();
        reg.pair("ipad", "secret-token-value", &test_key(), "2026-12-14")
            .unwrap();
        let json = serde_json::to_string(&reg).unwrap();
        assert!(!json.contains("secret-token-value"));
        assert_eq!(reg.devices[0].token_hash, hash_token("secret-token-value"));
    }

    #[test]
    fn authenticates_only_the_paired_token() {
        let mut reg = DeviceRegistry::default();
        reg.pair("ipad", "good-token", &test_key(), "2026-12-14")
            .unwrap();
        assert_eq!(
            reg.find("good-token").map(|d| d.name.as_str()),
            Some("ipad")
        );
        assert_eq!(reg.find("good-tokeN").map(|d| d.name.as_str()), None);
        assert_eq!(reg.find("").map(|d| d.name.as_str()), None);
        assert_eq!(reg.find("good-token ").map(|d| d.name.as_str()), None);
    }

    #[test]
    fn revoked_device_loses_access() {
        let mut reg = DeviceRegistry::default();
        reg.pair("ipad", "tok", &test_key(), "2026-12-14").unwrap();
        assert!(reg.revoke("ipad"));
        assert_eq!(reg.find("tok").map(|d| d.name.as_str()), None);
        assert!(!reg.revoke("ipad"));
    }

    #[test]
    fn rejects_duplicate_and_bad_device_names() {
        let mut reg = DeviceRegistry::default();
        reg.pair("ipad", "a", &test_key(), "t").unwrap();
        assert!(reg.pair("ipad", "b", &test_key(), "t").is_err());
        assert!(reg.pair("   ", "c", &test_key(), "t").is_err());
        assert!(reg.pair(&"x".repeat(65), "d", &test_key(), "t").is_err());
    }

    #[test]
    fn constant_time_eq_is_exact() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
    }

    #[test]
    fn parses_tailnet_identity_from_status_json() {
        let json = r#"{"Self":{"DNSName":"hp.tail445500.ts.net.","TailscaleIPs":["fd7a:115c:a1e0::1730:cc0c","100.83.204.11"]}}"#;
        let info = parse_tailnet_info(json).unwrap();
        assert_eq!(info.ip, "100.83.204.11");
        assert_eq!(info.dns_name, "hp.tail445500.ts.net");
    }

    #[test]
    fn refuses_a_non_tailnet_address_even_if_tailscale_claims_it() {
        let json = r#"{"Self":{"DNSName":"x.ts.net.","TailscaleIPs":["192.168.1.5","0.0.0.0"]}}"#;
        assert!(parse_tailnet_info(json).is_err());
    }

    #[test]
    fn rejects_incomplete_or_garbage_status() {
        assert!(parse_tailnet_info("not json").is_err());
        assert!(parse_tailnet_info("{}").is_err());
        assert!(parse_tailnet_info(r#"{"Self":{"TailscaleIPs":["100.1.1.1"]}}"#).is_err());
    }

    #[test]
    fn a_pairing_code_works_once() {
        let mut p = PendingPairings::default();
        let code = "a".repeat(32);
        p.create("ipad", &code, 1000).unwrap();
        assert_eq!(p.redeem(&code, 1001).as_deref(), Some("ipad"));
        assert_eq!(p.redeem(&code, 1002), None, "a used code must be dead");
    }

    #[test]
    fn a_pairing_code_expires() {
        let mut p = PendingPairings::default();
        let code = "b".repeat(32);
        p.create("ipad", &code, 1000).unwrap();
        assert_eq!(p.redeem(&code, 1000 + PAIRING_TTL_SECS), None);
    }

    #[test]
    fn a_wrong_code_is_refused_and_the_right_one_still_works() {
        let mut p = PendingPairings::default();
        let code = "c".repeat(32);
        p.create("ipad", &code, 1000).unwrap();
        assert_eq!(p.redeem(&"d".repeat(32), 1001), None);
        assert_eq!(p.redeem(&code, 1002).as_deref(), Some("ipad"));
    }

    #[test]
    fn repeated_wrong_guesses_wipe_every_pending_code() {
        let mut p = PendingPairings::default();
        let code = "e".repeat(32);
        p.create("ipad", &code, 1000).unwrap();
        for i in 0..MAX_REDEEM_FAILURES {
            assert_eq!(p.redeem(&format!("{i:0>32}"), 1001), None);
        }
        assert_eq!(
            p.redeem(&code, 1002),
            None,
            "guessing must lock the code out"
        );
    }

    #[test]
    fn creating_a_new_code_replaces_the_old_one_for_that_device() {
        let mut p = PendingPairings::default();
        let (old, new) = ("f".repeat(32), "9".repeat(32));
        p.create("ipad", &old, 1000).unwrap();
        p.create("ipad", &new, 1001).unwrap();
        assert_eq!(p.redeem(&old, 1002), None);
        assert_eq!(p.redeem(&new, 1003).as_deref(), Some("ipad"));
    }

    #[test]
    fn pending_codes_are_stored_hashed_and_names_are_validated() {
        let mut p = PendingPairings::default();
        let code = "1".repeat(32);
        p.create("ipad", &code, 1000).unwrap();
        assert!(
            !format!("{p:?}").contains(&code),
            "the raw code must not be kept"
        );
        assert!(p.create("  ", &code, 1000).is_err());
        assert!(p.create("ipad", "short", 1000).is_err());
    }

    const NOW: u64 = 1_800_000_000;
    const NONCE: &str = "abcdefghijklmnop1234";

    #[test]
    fn a_correct_signature_from_the_bound_key_verifies() {
        let sig = sign_hex("GET", "/api/ideas?limit=5", NOW, NONCE);
        assert_eq!(
            verify_proof(
                &test_key(),
                "GET",
                "/api/ideas?limit=5",
                NOW,
                NONCE,
                &sig,
                NOW
            ),
            Ok(())
        );
    }

    #[test]
    fn a_copied_token_is_useless_without_the_devices_private_key() {
        // An attacker has the token but signs with their own key.
        let sig = sign_hex("GET", "/api/ideas", NOW, NONCE);
        assert_eq!(
            verify_proof(
                &other_test_key(),
                "GET",
                "/api/ideas",
                NOW,
                NONCE,
                &sig,
                NOW
            ),
            Err(ProofError::BadSignature)
        );
    }

    #[test]
    fn a_signature_cannot_be_reused_for_a_different_request() {
        let sig = sign_hex("GET", "/api/ideas", NOW, NONCE);
        for (method, path) in [
            ("POST", "/api/ideas"),
            ("GET", "/api/settings"),
            ("GET", "/api/ideas?limit=1"),
        ] {
            assert_eq!(
                verify_proof(&test_key(), method, path, NOW, NONCE, &sig, NOW),
                Err(ProofError::BadSignature),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn a_tampered_nonce_or_timestamp_breaks_the_signature() {
        let sig = sign_hex("GET", "/x", NOW, NONCE);
        assert_eq!(
            verify_proof(
                &test_key(),
                "GET",
                "/x",
                NOW,
                "zzzzzzzzzzzzzzzzzzzz",
                &sig,
                NOW
            ),
            Err(ProofError::BadSignature)
        );
        assert_eq!(
            verify_proof(&test_key(), "GET", "/x", NOW + 5, NONCE, &sig, NOW),
            Err(ProofError::BadSignature)
        );
    }

    #[test]
    fn old_and_future_timestamps_are_refused() {
        for ts in [NOW - PROOF_MAX_SKEW_SECS - 1, NOW + PROOF_MAX_SKEW_SECS + 1] {
            let sig = sign_hex("GET", "/x", ts, NONCE);
            assert_eq!(
                verify_proof(&test_key(), "GET", "/x", ts, NONCE, &sig, NOW),
                Err(ProofError::Stale)
            );
        }
        let ts = NOW - PROOF_MAX_SKEW_SECS;
        let sig = sign_hex("GET", "/x", ts, NONCE);
        assert_eq!(
            verify_proof(&test_key(), "GET", "/x", ts, NONCE, &sig, NOW),
            Ok(())
        );
    }

    #[test]
    fn malformed_proof_inputs_are_refused_not_panicked_on() {
        let sig = sign_hex("GET", "/x", NOW, NONCE);
        assert_eq!(
            verify_proof(&test_key(), "GET", "/x", NOW, "short", &sig, NOW),
            Err(ProofError::Malformed)
        );
        assert_eq!(
            verify_proof(
                &test_key(),
                "GET",
                "/x",
                NOW,
                "bad nonce with spaces!!",
                &sig,
                NOW
            ),
            Err(ProofError::Malformed)
        );
        assert_eq!(
            verify_proof(&test_key(), "GET", "/x", NOW, NONCE, "nothex", NOW),
            Err(ProofError::Malformed)
        );
        assert_eq!(
            verify_proof(&test_key(), "GET", "/x", NOW, NONCE, "abcd", NOW),
            Err(ProofError::Malformed)
        );
        assert_eq!(
            verify_proof("zz", "GET", "/x", NOW, NONCE, &sig, NOW),
            Err(ProofError::Malformed)
        );
    }

    #[test]
    fn nonces_cannot_be_replayed_and_are_scoped_per_device() {
        let mut c = NonceCache::default();
        assert!(c.record("ipad", NONCE, NOW, NOW));
        assert!(
            !c.record("ipad", NONCE, NOW, NOW + 1),
            "replay must be refused"
        );
        assert!(
            c.record("phone", NONCE, NOW, NOW),
            "another device may reuse the string"
        );
    }

    #[test]
    fn old_nonces_are_forgotten_so_the_cache_stays_small() {
        let mut c = NonceCache::default();
        assert!(c.record("ipad", NONCE, NOW, NOW));
        assert!(c.record("ipad", "another-nonce-123456", NOW + 1000, NOW + 1000));
        assert_eq!(c.seen.len(), 1, "the expired entry was dropped");
    }

    #[test]
    fn only_real_p256_public_keys_are_accepted() {
        assert!(validate_public_key(&test_key()).is_ok());
        assert!(validate_public_key("").is_err());
        assert!(validate_public_key("nothex").is_err());
        assert!(
            validate_public_key(&"04".repeat(65)).is_err(),
            "right length, not on the curve"
        );
        assert!(
            validate_public_key(&format!("02{}", "ab".repeat(32))).is_err(),
            "compressed form is refused"
        );
        let mut off_curve = test_key();
        off_curve.replace_range(100..104, "ffff");
        assert!(validate_public_key(&off_curve).is_err());
    }

    #[test]
    fn a_device_with_no_bound_key_never_authenticates() {
        let mut reg = DeviceRegistry::default();
        reg.devices.push(PairedDevice {
            name: "legacy".into(),
            token_hash: hash_token("tok"),
            public_key: String::new(),
            created_at: "t".into(),
        });
        assert_eq!(
            reg.find("tok").map(|d| d.name.as_str()),
            None,
            "an unbound device must fail closed"
        );
        let json = r#"{"devices":[{"name":"old","token_hash":"x","created_at":"t"}]}"#;
        let loaded: DeviceRegistry = serde_json::from_str(json).unwrap();
        assert_eq!(
            loaded.devices[0].public_key, "",
            "a pre-binding file loads but cannot authenticate"
        );
    }

    #[test]
    fn pairing_refuses_an_invalid_key() {
        let mut reg = DeviceRegistry::default();
        assert!(reg.pair("ipad", "tok", "nonsense", "t").is_err());
        assert!(reg.devices.is_empty());
    }

    #[test]
    fn short_code_is_six_digits_and_follows_the_key() {
        let a = short_code(&test_key());
        assert_eq!(a.len(), 6);
        assert!(a.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(a, short_code(&test_key()));
        assert_ne!(a, short_code(&other_test_key()));
    }

    #[test]
    fn an_approval_request_flows_pending_to_approved_and_hands_over_once() {
        let mut r = PendingRequests::default();
        let id = "i".repeat(40);
        r.create(&id, &test_key(), "iPad", NOW).unwrap();
        assert_eq!(r.poll(&id, NOW + 1), RequestPoll::Pending);
        let shown = r.list(NOW + 1);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].code, short_code(&test_key()));
        assert_eq!(r.key_of(&id, NOW + 1).as_deref(), Some(test_key().as_str()));
        assert!(r.approve(&id, "iPad", "the-token", NOW + 2));
        assert!(
            r.list(NOW + 2).is_empty(),
            "an approved request is no longer awaiting a decision"
        );
        assert_eq!(
            r.poll(&id, NOW + 3),
            RequestPoll::Approved {
                token: "the-token".into(),
                device: "iPad".into()
            }
        );
        assert_eq!(
            r.poll(&id, NOW + 4),
            RequestPoll::Gone,
            "the token is handed over exactly once"
        );
    }

    #[test]
    fn a_denied_or_expired_request_never_yields_a_token() {
        let mut r = PendingRequests::default();
        let id = "d".repeat(40);
        r.create(&id, &test_key(), "iPad", NOW).unwrap();
        assert!(r.deny(&id));
        assert_eq!(r.poll(&id, NOW + 1), RequestPoll::Gone);
        r.create(&id, &test_key(), "iPad", NOW).unwrap();
        assert_eq!(r.poll(&id, NOW + PAIRING_TTL_SECS), RequestPoll::Gone);
        assert!(
            !r.approve(&id, "iPad", "t", NOW + PAIRING_TTL_SECS),
            "expired requests cannot be approved"
        );
    }

    #[test]
    fn pending_requests_are_capped_and_labels_are_cleaned() {
        let mut r = PendingRequests::default();
        for i in 0..MAX_PENDING_REQUESTS {
            let k = p256::ecdsa::SigningKey::from_slice(&[(i + 20) as u8; 32]).unwrap();
            let key = hex::encode(k.verifying_key().to_encoded_point(false).as_bytes());
            r.create(&format!("{i:0>40}"), &key, "x", NOW).unwrap();
        }
        assert!(
            r.create(&"z".repeat(40), &test_key(), "x", NOW).is_err(),
            "flooding is capped"
        );
        let mut r = PendingRequests::default();
        r.create(&"c".repeat(40), &test_key(), "  iPad\n<script>\u{7}  ", NOW)
            .unwrap();
        assert_eq!(r.list(NOW)[0].label, "iPad<script>");
        let mut r = PendingRequests::default();
        r.create(&"c".repeat(40), &test_key(), "   ", NOW).unwrap();
        assert_eq!(r.list(NOW)[0].label, "Unknown device");
    }

    #[test]
    fn a_second_request_from_the_same_key_replaces_the_first() {
        let mut r = PendingRequests::default();
        r.create(&"a".repeat(40), &test_key(), "iPad", NOW).unwrap();
        r.create(&"b".repeat(40), &test_key(), "iPad", NOW + 1)
            .unwrap();
        assert_eq!(r.poll(&"a".repeat(40), NOW + 2), RequestPoll::Gone);
        assert_eq!(r.poll(&"b".repeat(40), NOW + 2), RequestPoll::Pending);
    }

    #[test]
    fn a_signature_from_this_crate_matches_the_gloss_proof_prefix() {
        let msg = proof_message("GET", "/api/notebooks", NOW, NONCE);
        assert!(std::str::from_utf8(&msg)
            .unwrap()
            .starts_with("gloss-proof-v1\n"));
        let sig = sign_hex("GET", "/api/notebooks", NOW, NONCE);
        assert_eq!(
            verify_proof(&test_key(), "GET", "/api/notebooks", NOW, NONCE, &sig, NOW),
            Ok(())
        );
        assert_eq!(
            verify_proof(&test_key(), "POST", "/api/notebooks", NOW, NONCE, &sig, NOW),
            Err(ProofError::BadSignature)
        );
    }

    #[test]
    fn re_pairing_replaces_an_unbound_legacy_device_of_the_same_name() {
        let mut reg = DeviceRegistry::default();
        reg.devices.push(PairedDevice {
            name: "iPad".into(),
            token_hash: hash_token("old"),
            public_key: String::new(),
            created_at: "t".into(),
        });
        reg.pair("iPad", "new", &test_key(), "t2").unwrap();
        assert_eq!(reg.devices.len(), 1);
        assert_eq!(reg.find("new").map(|d| d.name.as_str()), Some("iPad"));
        assert!(reg.find("old").is_none(), "the old token must be gone");
    }

    #[test]
    fn a_bound_device_is_never_silently_replaced_by_pairing_the_same_name() {
        let mut reg = DeviceRegistry::default();
        reg.pair("iPad", "first", &test_key(), "t").unwrap();
        assert!(reg.pair("iPad", "second", &other_test_key(), "t").is_err());
        assert_eq!(
            reg.find("first").map(|d| d.name.as_str()),
            Some("iPad"),
            "the original must still work"
        );
    }
}
