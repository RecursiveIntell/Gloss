// Phone pairing overlay for the Tailscale web bridge.
// Never assign document.body.innerHTML — that deletes #root.

import {
  askToPair,
  checkPairing,
  decideAuth,
  deviceLabel,
  generateDeviceKey,
  indexedDbStore,
  isStandalone,
  pollPairingRequest,
  redeemPairingCode,
  requestPersistentStorage,
  signRequest,
  type Identity,
} from "./bridge-auth";

const store = indexedDbStore();
const identity: { current: Identity | null } = { current: null };

function showPairingScreen(html: string) {
  let overlay = document.getElementById("pair-overlay");
  if (!overlay) {
    overlay = document.createElement("div");
    overlay.id = "pair-overlay";
    overlay.setAttribute("role", "dialog");
    overlay.setAttribute("aria-modal", "true");
    overlay.style.cssText =
      "position:fixed;inset:0;z-index:2147483647;display:flex;align-items:center;justify-content:center;" +
      "padding:24px;box-sizing:border-box;overflow:auto;background:var(--bg,#0f1315);color:var(--fg-bright,#e6e6e6);font-family:inherit";
    overlay.innerHTML = '<div id="pair-box" style="max-width:420px;width:100%;line-height:1.5"></div>';
    document.body.appendChild(overlay);
  }
  (document.getElementById("pair-box") as HTMLElement).innerHTML = html;
}

function hidePairingScreen() {
  document.getElementById("pair-overlay")?.remove();
}

const esc = (t: string) =>
  t.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]!));

function pairingMessage(title: string, body: string, extra = "") {
  showPairingScreen(
    `<h1 style="font-size:20px;margin:0 0 12px">${esc(title)}</h1><p style="margin:0 0 12px">${esc(body)}</p>${extra}`,
  );
}

const never = () => new Promise<void>(() => {});
const wait = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

export function isPhoneBridge(): boolean {
  return typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window);
}

async function pairByApproval(baseUrl: string): Promise<void> {
  const key = await generateDeviceKey();
  const label = deviceLabel(navigator.userAgent, navigator.maxTouchPoints, isStandalone());
  let req;
  try {
    req = await askToPair(baseUrl, key.publicKey, label);
  } catch (err) {
    pairingMessage(
      "Could not reach Gloss",
      err instanceof Error ? err.message : String(err),
      `<button id="retry" style="padding:10px 16px">Try again</button>`,
    );
    document.getElementById("retry")!.onclick = () => location.reload();
    return never();
  }
  pairingMessage(
    "Approve this device on your computer",
    "Open Gloss on your computer, go to Settings → Phone & iPad, and approve this device. Make sure the code below matches.",
    `<div style="font:700 40px/1.2 ui-monospace,monospace;letter-spacing:.15em;margin:8px 0 12px">${esc(req.code)}</div>
     <p style="margin:0;opacity:.7;font-size:13px">Waiting for approval. This request expires in ${Math.round(req.expires_in_secs / 60)} minutes.</p>`,
  );
  const deadline = Date.now() + req.expires_in_secs * 1000;
  while (Date.now() < deadline) {
    await wait(2000);
    let state;
    try {
      state = await pollPairingRequest(baseUrl, req.id);
    } catch {
      continue;
    }
    if (state.status === "approved") {
      const id: Identity = { token: state.token, privateKey: key.privateKey, publicKey: key.publicKey };
      await store.save(id);
      identity.current = id;
      void requestPersistentStorage();
      hidePairingScreen();
      return;
    }
    if (state.status === "gone") break;
  }
  pairingMessage(
    "That request is over",
    "It expired or was declined on the computer.",
    `<button id="retry" style="padding:10px 16px">Try again</button>`,
  );
  document.getElementById("retry")!.onclick = () => location.reload();
  return never();
}

export async function ensurePhonePaired(): Promise<void> {
  if (!isPhoneBridge()) return;
  document.documentElement.classList.add("phone");
  const baseUrl = window.location.origin;
  identity.current = await store.load();
  const step = decideAuth(window.location.hash, identity.current);
  try {
    if (step.kind === "redeem") {
      const key = await generateDeviceKey();
      const result = await redeemPairingCode(baseUrl, step.code, key.publicKey);
      const id: Identity = { token: result.token, privateKey: key.privateKey, publicKey: key.publicKey };
      await store.save(id);
      identity.current = id;
      void requestPersistentStorage();
    } else if (step.kind === "have-identity" && identity.current) {
      const check = await checkPairing(baseUrl, identity.current);
      if (check === "revoked") {
        await store.clear();
        identity.current = null;
        await pairByApproval(baseUrl);
      } else if (check === "clock") {
        pairingMessage("Clock mismatch", "This device's clock is too far from the computer. Fix the time and reload.");
        return never();
      } else if (check === "ok") {
        void requestPersistentStorage();
      } else if (check === "offline") {
        pairingMessage("Gloss is offline", "The computer running Gloss is not reachable on Tailscale.");
        return never();
      }
    } else {
      await pairByApproval(baseUrl);
    }
  } finally {
    if (window.location.hash) history.replaceState(null, "", window.location.pathname + window.location.search);
  }
}

const COMMAND_PATH: Record<string, (args: Record<string, unknown>) => { method: string; path: string }> = {
  list_notebooks: () => ({ method: "GET", path: "/api/notebooks" }),
  get_providers: () => ({ method: "GET", path: "/api/providers" }),
  list_sources: (args) => ({ method: "GET", path: `/api/sources/${encodeURIComponent(String(args.notebookId))}` }),
  get_source_content: (args) => ({
    method: "GET",
    path: `/api/source-content/${encodeURIComponent(String(args.notebookId))}/${encodeURIComponent(String(args.sourceId))}`,
  }),
  list_conversations: (args) => ({
    method: "GET",
    path: `/api/conversations/${encodeURIComponent(String(args.notebookId))}`,
  }),
  load_messages: (args) => ({
    method: "GET",
    path: `/api/messages/${encodeURIComponent(String(args.notebookId))}/${encodeURIComponent(String(args.conversationId))}`,
  }),
  list_notes: (args) => ({ method: "GET", path: `/api/notes/${encodeURIComponent(String(args.notebookId))}` }),
};

export async function bridgeInvoke<T>(command: string, args: Record<string, unknown> = {}): Promise<T> {
  const id = identity.current;
  if (!id) throw new Error("This device is not paired.");
  const mapped = COMMAND_PATH[command];
  if (!mapped) throw new Error("desktop-only on phone");
  const { method, path } = mapped(args);
  const proof = await signRequest(id.privateKey, method, path);
  const res = await fetch(path, {
    method,
    headers: { Authorization: `Bearer ${id.token}`, ...proof },
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(text || `Bridge request failed (${res.status})`);
  }
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}
