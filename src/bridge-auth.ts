// Device identity for the Tailscale web bridge.
//
// Each phone or iPad holds a private key that cannot leave it. The key is made
// with WebCrypto as NON-EXTRACTABLE, stored in IndexedDB, and used to sign every
// request. The server records only the matching public key, so a copied token is
// useless on any other device: it cannot produce the signature.
//
// There is no "type your token" path. A device gets paired one of two ways:
//   1. scan the QR code on the desktop (it carries a one-time code), or
//   2. ask the desktop to approve it, matching a six-digit code on both screens.
// Path 2 is how an installed Home Screen app pairs: iOS gives each installed app
// its own storage, separate from Safari, so it has no key until it makes one.
//
// Once paired, a device stays paired. The token does not expire; it ends only
// when the operator revokes the device on the desktop. Installed apps are exempt
// from Safari's seven-day storage cleanup.

export interface Identity {
  token: string;
  privateKey: CryptoKey;
  /** Hex of the 65-byte uncompressed P-256 point. */
  publicKey: string;
}

export interface IdentityStore {
  load(): Promise<Identity | null>;
  save(identity: Identity): Promise<void>;
  clear(): Promise<void>;
}

export const PROOF_PREFIX = "gloss-proof-v1";

// --- encoding -------------------------------------------------------------

export function toHex(buf: ArrayBuffer | Uint8Array): string {
  const bytes = buf instanceof Uint8Array ? buf : new Uint8Array(buf);
  let out = "";
  for (const b of bytes) out += b.toString(16).padStart(2, "0");
  return out;
}

// --- key and signatures ----------------------------------------------------

export interface DeviceKey {
  privateKey: CryptoKey;
  publicKey: string;
}

/** Make a new device key. The private half is non-extractable: nothing, including
 *  this page's own script, can read its bytes. */
export async function generateDeviceKey(): Promise<DeviceKey> {
  const pair = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, false, ["sign", "verify"]);
  const raw = await crypto.subtle.exportKey("raw", pair.publicKey);
  return { privateKey: pair.privateKey, publicKey: toHex(raw) };
}

/** The exact bytes signed for one request. Must match the server byte for byte. */
export function proofMessage(method: string, pathAndQuery: string, ts: number, nonce: string): Uint8Array {
  return new TextEncoder().encode(`${PROOF_PREFIX}\n${method.toUpperCase()}\n${pathAndQuery}\n${ts}\n${nonce}`);
}

export function randomNonce(): string {
  return toHex(crypto.getRandomValues(new Uint8Array(16)));
}

/** Headers proving this request came from the holder of the device key. */
export async function signRequest(
  privateKey: CryptoKey,
  method: string,
  pathAndQuery: string,
  nowMs: number = Date.now(),
): Promise<Record<string, string>> {
  const ts = Math.floor(nowMs / 1000);
  const nonce = randomNonce();
  // WebCrypto returns the fixed-size r||s form, 64 bytes, which is what the server expects.
  const sig = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, privateKey, proofMessage(method, pathAndQuery, ts, nonce) as BufferSource);
  return { "X-Gloss-Ts": String(ts), "X-Gloss-Nonce": nonce, "X-Gloss-Sig": toHex(sig) };
}

// --- pairing flow ----------------------------------------------------------

/** Pull `pair=<code>` out of a URL fragment. Null if absent or malformed. */
export function pairingCodeFromHash(hash: string): string | null {
  const code = new URLSearchParams(hash.replace(/^#/, "")).get("pair");
  return code && /^[A-Za-z0-9_-]{32,128}$/.test(code) ? code : null;
}

/** The same URL without its fragment, so a one-time code is not left in history. */
export function withoutFragment(pathname: string, search: string): string {
  return pathname + search;
}

export type AuthStep = { kind: "redeem"; code: string } | { kind: "have-identity" } | { kind: "needs-pairing" };

/** What to do on page load. Pure, so every branch is testable. */
export function decideAuth(hash: string, identity: Identity | null): AuthStep {
  const code = pairingCodeFromHash(hash);
  // A fresh pairing code always wins, so a new scan can replace a stale pairing.
  if (code) return { kind: "redeem", code };
  return identity ? { kind: "have-identity" } : { kind: "needs-pairing" };
}

async function errorMessage(res: Response, fallback: string): Promise<string> {
  try {
    const data = await res.json();
    if (typeof data?.error === "string") return data.error;
  } catch { /* keep the fallback */ }
  return fallback;
}

/** Exchange a one-time QR code, plus this device's public key, for its token. */
export async function redeemPairingCode(
  baseUrl: string,
  code: string,
  publicKey: string,
  fetchImpl: typeof fetch = fetch,
): Promise<{ token: string; device: string }> {
  const res = await fetchImpl(baseUrl.replace(/\/$/, "") + "/api/pair/redeem", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ code, public_key: publicKey }),
  });
  if (!res.ok) {
    throw new Error(
      res.status === 401
        ? "This pairing link has expired or was already used. Make a new QR code on the desktop."
        : await errorMessage(res, `Pairing failed (${res.status}).`),
    );
  }
  const data = await res.json();
  if (typeof data?.token !== "string" || data.token.length < 32) throw new Error("Pairing returned no token.");
  return { token: data.token, device: String(data.device ?? "") };
}

export interface PairingRequest { id: string; code: string; expires_in_secs: number; }

/** Ask the desktop to pair this device. The desktop shows `code`; the operator approves it. */
export async function askToPair(
  baseUrl: string,
  publicKey: string,
  label: string,
  fetchImpl: typeof fetch = fetch,
): Promise<PairingRequest> {
  const res = await fetchImpl(baseUrl.replace(/\/$/, "") + "/api/pair/request", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ public_key: publicKey, label }),
  });
  if (!res.ok) throw new Error(await errorMessage(res, `Could not ask the desktop (${res.status}).`));
  return (await res.json()) as PairingRequest;
}

export type RequestState = { status: "pending" } | { status: "approved"; token: string; device: string } | { status: "gone" };

/** Check whether the desktop has approved a pairing request. */
export async function pollPairingRequest(baseUrl: string, id: string, fetchImpl: typeof fetch = fetch): Promise<RequestState> {
  const res = await fetchImpl(baseUrl.replace(/\/$/, "") + "/api/pair/request/" + encodeURIComponent(id));
  if (res.status === 404) return { status: "gone" };
  if (!res.ok) throw new Error(`Could not check the request (${res.status}).`);
  const data = await res.json();
  if (data?.status === "approved" && typeof data.token === "string") {
    return { status: "approved", token: data.token, device: String(data.device ?? "") };
  }
  return { status: "pending" };
}

export type PairingCheck = "ok" | "revoked" | "clock" | "offline" | "error";

/** Is this device still paired? A signed request to the server answers it. */
export async function checkPairing(
  baseUrl: string,
  identity: Identity,
  fetchImpl: typeof fetch = fetch,
  nowMs: number = Date.now(),
): Promise<PairingCheck> {
  const path = "/api/whoami";
  let res: Response;
  try {
    const proof = await signRequest(identity.privateKey, "GET", path, nowMs);
    res = await fetchImpl(baseUrl.replace(/\/$/, "") + path, { headers: { Authorization: `Bearer ${identity.token}`, ...proof } });
  } catch {
    return "offline"; // no network is not the same as being revoked
  }
  if (res.ok) return "ok";
  if (res.status !== 401) return "error";
  let reason = "";
  try { reason = (await res.json())?.reason ?? ""; } catch { /* no body */ }
  if (reason === "clock") return "clock";
  // Only an outright refusal means revoked. A missing-proof reply is a bug, not a revocation.
  return reason === "unauthorized" ? "revoked" : "error";
}

/** A short, honest name for the device, shown on the desktop next to the code. */
export function deviceLabel(userAgent: string, maxTouchPoints: number, standalone: boolean): string {
  let base = "Phone";
  if (/iPad/.test(userAgent) || (/Macintosh/.test(userAgent) && maxTouchPoints > 1)) base = "iPad";
  else if (/iPhone/.test(userAgent)) base = "iPhone";
  else if (/Android/.test(userAgent)) base = /Mobile/.test(userAgent) ? "Android phone" : "Android tablet";
  return standalone ? `${base} app` : base;
}

// --- storage ---------------------------------------------------------------

/** IndexedDB holds the CryptoKey. Structured clone keeps it non-extractable. */
export function indexedDbStore(): IdentityStore {
  const DB = "gloss-device";
  const STORE = "identity";
  const KEY = "self";
  const open = () =>
    new Promise<IDBDatabase>((resolve, reject) => {
      const req = indexedDB.open(DB, 1);
      req.onupgradeneeded = () => req.result.createObjectStore(STORE);
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => reject(req.error);
    });
  const run = async <T>(mode: IDBTransactionMode, fn: (s: IDBObjectStore) => IDBRequest<T>): Promise<T> => {
    const db = await open();
    try {
      return await new Promise<T>((resolve, reject) => {
        const req = fn(db.transaction(STORE, mode).objectStore(STORE));
        req.onsuccess = () => resolve(req.result);
        req.onerror = () => reject(req.error);
      });
    } finally {
      db.close();
    }
  };
  return {
    async load() {
      const v = (await run("readonly", (s) => s.get(KEY))) as Identity | undefined;
      return v && typeof v.token === "string" && v.privateKey && typeof v.publicKey === "string" ? v : null;
    },
    async save(identity) { await run("readwrite", (s) => s.put(identity, KEY)); },
    async clear() { await run("readwrite", (s) => s.delete(KEY)); },
  };
}

/** True when running as an installed Home Screen / standalone app. */
export function isStandalone(): boolean {
  return (navigator as unknown as { standalone?: boolean }).standalone === true ||
    window.matchMedia?.("(display-mode: standalone)").matches === true;
}

/** Ask the browser not to evict this device's storage. Best effort. */
export async function requestPersistentStorage(): Promise<void> {
  try { await navigator.storage?.persist?.(); } catch { /* not supported */ }
}
