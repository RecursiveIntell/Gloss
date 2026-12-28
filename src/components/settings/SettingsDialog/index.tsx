import { useModalFocus } from "../../../lib/useModalFocus";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type React from "react";
import { ChatTemperatureControl } from "./ChatTemperatureControl";
import { useSettingsStore } from "../../../stores/settingsStore";
import { useToastStore } from "../../../stores/toastStore";
import { useNotebookStore } from "../../../stores/notebookStore";
import { memoryHealthError, type MemoryHealthState } from "../../../stores/healthStore";
import * as api from "../../../lib/tauri";
import {
  canUseSemanticMemoryPreview,
  EXPERIMENTAL_FEATURES_ENABLED,
  featureById,
  featureSections,
  FEATURE_SEMANTIC_MEMORY_PREVIEW_ENABLED,
  FEATURE_SEMANTIC_MEMORY_TURBO_QUANT_ENABLED,
} from "../../../lib/features";
import type {
  ChatAttemptTraceV1,
  DbDoctorReceipt,
  EmbeddingDiagnosticsReceipt,
  FeatureFlagStatus,
  MemoryBackendStatus,
  SemanticMemoryProfileStatus,
  SemanticMemoryLinkStatus,
  ChatGptOAuthStatus,
} from "../../../lib/types";
import {
  AlertCircle,
  BookOpen,
  Check,
  Copy,
  Cpu,
  Database,
  Eye,
  EyeOff,
  Image,
  Key,
  Loader2,
  RefreshCw,
  Server,
  Settings2,
  ShieldCheck,
  Smartphone,
  TestTube2,
  Wrench,
  X,
} from "lucide-react";

interface SettingsDialogProps {
  open: boolean;
  onClose: () => void;
}

type TestStatus = "idle" | "testing" | "success" | "error";

function isVisionCapableModel(model: {
  id: string;
  display_name: string;
  capabilities?: string;
}) {
  if (model.capabilities) {
    const caps = model.capabilities
      .split(",")
      .map((cap) => cap.trim().toLowerCase());
    if (caps.includes("vision") || caps.includes("image") || caps.includes("multimodal")) {
      return true;
    }
  }

  const fingerprint = `${model.id} ${model.display_name}`.toLowerCase();
  return [
    "llava",
    "bakllava",
    "moondream",
    "minicpm-v",
    "qwen-vl",
    "qwen2-vl",
    "qwen2.5-vl",
    "gemma3",
    "gemma4",
    "vision",
    "vl",
  ].some((needle) => fingerprint.includes(needle));
}

function providerUrlClass(rawUrl: string | undefined): string {
  if (!rawUrl?.trim()) return "default";
  try {
    const parsed = new URL(rawUrl);
    const host = parsed.hostname.toLowerCase();
    if (host === "localhost" || host === "127.0.0.1" || host === "::1") return "loopback";
    if (
      host.startsWith("10.") ||
      host.startsWith("192.168.") ||
      /^172\.(1[6-9]|2\d|3[0-1])\./.test(host)
    ) {
      return "lan";
    }
    return parsed.protocol === "https:" ? "cloud_https" : "remote";
  } catch {
    return "invalid";
  }
}


export function settingsSectionId(title: string): string {
  return `settings-section-${title.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "")}`;
}

const SETTINGS_SECTIONS = [
  "Providers", "Phone & iPad", "Models", "Chat", "Memory & Retrieval", "Sources & Ingestion", "Summaries",
  "Vision & Media", "External Tools", "Diagnostics", "Experimental Features", "Release / Validation",
] as const;

function SettingsSection({
  title,
  icon,
  children,
  className = "",
}: {
  title: string;
  icon: React.ReactNode;
  children: React.ReactNode;
  className?: string;
}) {
  return (
    <section id={settingsSectionId(title)} className={`scroll-mt-14 space-y-3 rounded-[var(--radius-lg)] border border-border bg-bg-primary/40 p-4 ${className}`.trim()}>
      <div className="flex items-center gap-2.5">
        <span className="flex h-7 w-7 items-center justify-center rounded-[var(--radius-md)] bg-accent/12 text-accent">{icon}</span>
        <h3 className="text-[13px] font-semibold text-text">{title}</h3>
      </div>
      {children}
    </section>
  );
}

export function ProviderSection({
  id,
  label,
  urlKey,
  urlDefault,
  apiKeyKey,
  fixedEndpoint = false,
  settings,
  onSave,
}: {
  id: string;
  label: string;
  urlKey: string;
  urlDefault: string;
  apiKeyKey?: string;
  fixedEndpoint?: boolean;
  settings: Record<string, string>;
  onSave: (updates: Record<string, string>) => Promise<void>;
}) {
  const { testProvider, refreshModels } = useSettingsStore();
  const [url, setUrl] = useState(urlDefault);
  const [apiKey, setApiKey] = useState("");
  const [showKey, setShowKey] = useState(false);
  const [testStatus, setTestStatus] = useState<TestStatus>("idle");
  const [dirty, setDirty] = useState(false);
  const [saving, setSaving] = useState(false);
  const busy = saving || testStatus === "testing";
  const configuredKey = apiKeyKey ? `${apiKeyKey}_configured` : null;
  const hasStoredSecret = configuredKey ? settings[configuredKey] === "1" : false;

  useEffect(() => {
    if (dirty) return;
    setUrl(settings[urlKey] || urlDefault);
    if (apiKeyKey) setApiKey("");
    setDirty(false);
  }, [settings[urlKey], hasStoredSecret, urlKey, urlDefault, apiKeyKey, dirty]);

  useEffect(() => {
    if (testStatus !== "success" && testStatus !== "error") return;
    const timeout = setTimeout(() => setTestStatus("idle"), 3000);
    return () => clearTimeout(timeout);
  }, [testStatus]);

  const handleSave = async () => {
    if (!dirty || busy || (fixedEndpoint && !apiKey.trim())) return;
    setTestStatus("idle");
    setSaving(true);
    const updates: Record<string, string> = fixedEndpoint ? {} : { [urlKey]: url.trim() };
    if (apiKeyKey && apiKey.trim()) {
      updates[apiKeyKey] = apiKey.trim();
    }
    try {
      await onSave(updates);
      if (apiKeyKey) setApiKey("");
      setDirty(false);
    } finally { setSaving(false); }
  };

  const handleClearKey = async () => {
    if (!apiKeyKey || busy) return;
    setTestStatus("idle");
    setSaving(true);
    try {
      await onSave({ [apiKeyKey]: "" });
      setApiKey("");
      setDirty(false);
    } finally { setSaving(false); }
  };

  const handleTest = async () => {
    // Tests exercise the persisted connection, never an unsaved draft.
    if (dirty || busy || (fixedEndpoint && !hasStoredSecret)) return;
    setTestStatus("testing");
    const ok = await testProvider(id);
    if (ok && apiKeyKey) await refreshModels(id);
    setTestStatus(ok ? "success" : "error");
    useToastStore.getState().addToast({
      type: ok ? "success" : "error",
      title: ok ? `${label} Connected` : `${label} Failed`,
      message: ok ? "Provider accepted the connection test" : "Check the API key, provider access and connection",
      duration: ok ? 3000 : 5000,
    });
  };

  const handleOpenConsole = async () => {
    try {
      await api.openProviderConsole(id);
    } catch {
      useToastStore.getState().addToast({
        type: "error", title: "Could not open the provider console",
        message: "Open the provider's developer console in your browser and return with an API key.",
        duration: 5000,
      });
    }
  };

  return (
    <div className="space-y-2 rounded border border-border bg-bg-tertiary/40 p-3">
      <div className="flex items-center justify-between gap-2">
        <p className="text-xs font-medium text-text">{label}</p>
        <button
          onClick={handleTest}
          disabled={dirty || busy || (fixedEndpoint && !hasStoredSecret)}
          aria-describedby={dirty ? `${id}-connection-test-note` : undefined}
          className="flex items-center gap-1.5 rounded bg-bg-tertiary px-2 py-1 text-xs text-text-secondary hover:bg-border hover:text-text disabled:opacity-50"
        >
          {testStatus === "testing" && <Loader2 className="h-3 w-3 animate-spin" />}
          {testStatus === "success" && <Check className="h-3 w-3 text-success" />}
          {testStatus === "error" && <AlertCircle className="h-3 w-3 text-error" />}
          {testStatus === "idle" && <Server className="h-3 w-3" />}
          {testStatus === "testing"
            ? "Testing..."
            : testStatus === "success"
              ? "Connected"
              : testStatus === "error"
                ? "Failed"
                : "Test saved connection"}
        </button>
      </div>
      {dirty && (
        <p id={`${id}-connection-test-note`} className="text-xs text-text-secondary">
          Save your changes before testing the connection.
        </p>
      )}
      {apiKeyKey && (
        <div className="space-y-1">
          <button type="button" onClick={() => { void handleOpenConsole(); }}
            className="rounded border border-border px-2 py-1 text-xs text-accent hover:bg-border">
            Get {label} API key
          </button>
          <p className="text-xs text-text-secondary">
            Sign in to the provider in your browser, create a key, then paste and save it before testing.
            API usage may be billed separately from your chat subscription.
          </p>
        </div>
      )}
      {!fixedEndpoint && <label className="block text-xs text-text-secondary">Server URL</label>}
      <div className="flex gap-2">
        {!fixedEndpoint && <input
          type="text"
          value={url}
          disabled={busy}
          onChange={(e) => {
            setUrl(e.target.value);
            setTestStatus("idle");
            setDirty(true);
          }}
          className="min-w-0 flex-1 rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text placeholder:text-text-muted focus:border-accent focus:outline-none"
          placeholder={urlDefault}
          aria-label={`${label} server URL`}
        />}
        <button
          onClick={() => { void handleSave().catch(() => {}); }}
          disabled={!dirty || busy || (fixedEndpoint && !apiKey.trim())}
          className="rounded bg-accent px-3 py-1.5 text-xs text-white hover:bg-accent-hover disabled:cursor-not-allowed disabled:opacity-40"
        >
          {saving ? "Saving…" : "Save"}
        </button>
      </div>
      {apiKeyKey && (
        <>
          <label className="block text-xs text-text-secondary">
            <Key className="mr-1 inline h-3 w-3" />
            API Key
          </label>
          <div className="flex gap-2">
            <div className="relative min-w-0 flex-1">
              <input
                type={showKey ? "text" : "password"}
                aria-label={`${label} API key`}
                value={apiKey}
                disabled={busy}
                onChange={(e) => {
                  setApiKey(e.target.value);
                  setTestStatus("idle");
                  setDirty(true);
                }}
                className="w-full rounded border border-border bg-bg-tertiary px-2 py-1.5 pr-8 text-sm text-text placeholder:text-text-muted focus:border-accent focus:outline-none"
                placeholder={hasStoredSecret ? "Key saved on this device" : "Paste the API key"}
              />
              <button
                onClick={() => setShowKey(!showKey)}
                aria-label={showKey ? `Hide ${label} API key` : `Show ${label} API key`}
                className="absolute right-2 top-1/2 -translate-y-1/2 text-text-muted hover:text-text"
              >
                {showKey ? <EyeOff className="h-3.5 w-3.5" /> : <Eye className="h-3.5 w-3.5" />}
              </button>
            </div>
            {hasStoredSecret && (
              <button
                onClick={() => { void handleClearKey().catch(() => {}); }}
                disabled={busy}
                className="rounded bg-bg-tertiary px-3 py-1.5 text-xs text-text-secondary hover:bg-border hover:text-text"
              >
                Clear
              </button>
            )}
          </div>
        </>
      )}
    </div>
  );
}

function PhoneBridgeSection() {
  const [status, setStatus] = useState<api.BridgeStatus | null>(null);
  const [devices, setDevices] = useState<string[]>([]);
  const [name, setName] = useState("iPad");
  const [offer, setOffer] = useState<api.PairingOffer | null>(null);
  const [pending, setPending] = useState<api.BridgePendingRequest[]>([]);
  const [busy, setBusy] = useState(false);

  const refresh = async () => {
    try {
      const next = await api.bridgeStatus();
      setStatus(next);
      setDevices(await api.bridgeListDevices());
      setPending(await api.bridgeListPending());
    } catch (error) {
      useToastStore.getState().addToast({
        type: "error",
        title: "Phone access",
        message: error instanceof Error ? error.message : String(error),
        duration: 5000,
      });
    }
  };

  useEffect(() => {
    void refresh();
    const id = window.setInterval(() => { void refresh(); }, 4000);
    return () => window.clearInterval(id);
  }, []);

  const run = async (fn: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    try {
      await fn();
      await refresh();
    } catch (error) {
      useToastStore.getState().addToast({
        type: "error",
        title: "Phone access",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="space-y-3 desktop-only">
      <p className="text-xs text-text-secondary">
        Pair a phone or iPad on your Tailscale network. Off by default. The long-lived token never
        appears in a link; scan a QR code or approve a six-digit code.
      </p>
      <label className="flex items-center gap-2 text-xs text-text-secondary">
        <input
          type="checkbox"
          checked={status?.enabled === true}
          disabled={busy}
          onChange={(e) => {
            void run(async () => {
              const next = await api.bridgeSetEnabled(e.target.checked);
              setStatus(next);
            });
          }}
          className="rounded border-border"
        />
        Allow phone and iPad access over Tailscale
      </label>
      {status?.url && <p className="text-xs text-text-muted break-all">{status.url}</p>}
      {status?.problem && <p className="text-xs text-warning">{status.problem}</p>}
      {status?.running ? (
        <p className="text-xs text-success">Bridge is listening.</p>
      ) : (
        <p className="text-xs text-text-muted">Bridge is not listening.</p>
      )}
      <div className="flex flex-wrap items-center gap-2">
        <input
          aria-label="Device name"
          value={name}
          disabled={busy}
          onChange={(e) => setName(e.target.value)}
          className="min-w-0 flex-1 rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text"
          placeholder="iPad"
        />
        <button
          type="button"
          disabled={busy || !status?.enabled}
          onClick={() => {
            void run(async () => {
              setOffer(await api.bridgeOfferPairing(name.trim() || "iPad"));
            });
          }}
          className="rounded bg-accent px-3 py-1.5 text-xs text-white hover:bg-accent-hover disabled:opacity-40"
        >
          Show QR code
        </button>
      </div>
      {offer && (
        <div className="space-y-2 rounded border border-border bg-bg-tertiary/40 p-3">
          <div className="mx-auto max-w-[260px]" dangerouslySetInnerHTML={{ __html: offer.qr_svg }} />
          <p className="break-all text-[11px] text-text-muted">{offer.url}</p>
          <p className="text-[11px] text-text-muted">Expires in {offer.expires_in_secs}s. Scan once.</p>
        </div>
      )}
      {devices.length > 0 && (
        <div className="space-y-1">
          <p className="text-xs font-medium text-text">Paired devices</p>
          {devices.map((device) => (
            <div key={device} className="flex items-center justify-between gap-2 text-xs">
              <span className="text-text-secondary">{device}</span>
              <button
                type="button"
                disabled={busy}
                onClick={() => {
                  void run(async () => {
                    await api.bridgeRevokeDevice(device);
                  });
                }}
                className="rounded bg-bg-tertiary px-2 py-1 text-text-secondary hover:bg-border"
              >
                Revoke
              </button>
            </div>
          ))}
        </div>
      )}
      {pending.length > 0 && (
        <div className="space-y-2">
          <p className="text-xs font-medium text-text">Waiting for approval</p>
          {pending.map((request) => (
            <div key={request.id} className="rounded border border-border bg-bg-tertiary/40 p-2 text-xs">
              <p className="font-mono text-lg tracking-widest text-text">{request.code}</p>
              <p className="text-text-secondary">{request.label}</p>
              <div className="mt-2 flex gap-2">
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => {
                    void run(async () => {
                      await api.bridgeApproveRequest(request.id, request.label || name || "phone");
                    });
                  }}
                  className="rounded bg-accent px-2 py-1 text-white"
                >
                  Approve
                </button>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => {
                    void run(async () => {
                      await api.bridgeDenyRequest(request.id);
                    });
                  }}
                  className="rounded bg-bg-tertiary px-2 py-1 text-text-secondary"
                >
                  Deny
                </button>
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

const UNSIGNED_CHATGPT: ChatGptOAuthStatus = {
  signed_in: false,
  email: "",
  subject: "",
  plan_usage_enabled: false,
  expires_at_ms: null,
  client_id: "",
};

export function ChatGptOAuthSection() {
  const { testProvider, refreshModels, loadProviders, loadSettings } = useSettingsStore();
  const [status, setStatus] = useState<ChatGptOAuthStatus>(UNSIGNED_CHATGPT);
  const [busy, setBusy] = useState(false);
  const [testStatus, setTestStatus] = useState<TestStatus>("idle");

  useEffect(() => {
    let cancelled = false;
    void api.chatgptOauthStatus()
      .then((next) => { if (!cancelled) setStatus(next); })
      .catch(() => { if (!cancelled) setStatus(UNSIGNED_CHATGPT); });
    return () => { cancelled = true; };
  }, []);

  useEffect(() => {
    if (testStatus !== "success" && testStatus !== "error") return;
    const timeout = setTimeout(() => setTestStatus("idle"), 3000);
    return () => clearTimeout(timeout);
  }, [testStatus]);

  const handleSignIn = async () => {
    if (busy) return;
    setBusy(true);
    setTestStatus("idle");
    try {
      const next = await api.chatgptOauthSignIn();
      setStatus(next);
      await loadProviders();
      await loadSettings();
      if (next.plan_usage_enabled) await refreshModels("openai-chatgpt");
      useToastStore.getState().addToast({
        type: next.plan_usage_enabled ? "success" : "error",
        title: next.plan_usage_enabled ? "ChatGPT connected" : "ChatGPT signed in without plan usage",
        message: next.plan_usage_enabled
          ? `${next.email || "ChatGPT account"} can use eligible plan models.`
          : "Identity signed in, but chatgpt.tokens.use.direct was not granted. Sign in again and approve plan usage.",
        duration: 5000,
      });
    } catch (error) {
      useToastStore.getState().addToast({
        type: "error",
        title: "ChatGPT sign-in failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      setBusy(false);
    }
  };

  const handleSignOut = async () => {
    if (busy) return;
    setBusy(true);
    setTestStatus("idle");
    try {
      const confirmed = await api.chatgptOauthSignOut();
      setStatus(UNSIGNED_CHATGPT);
      await loadProviders();
      await loadSettings();
      useToastStore.getState().addToast({
        type: confirmed ? "success" : "error",
        title: confirmed ? "ChatGPT signed out" : "ChatGPT signed out locally",
        message: confirmed
          ? "Remote revocation confirmed. Tokens were cleared; the client registration was kept."
          : "Local tokens were cleared, but remote revocation was not confirmed.",
        duration: 5000,
      });
    } catch (error) {
      useToastStore.getState().addToast({
        type: "error",
        title: "ChatGPT sign-out failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      setBusy(false);
    }
  };

  const handleTest = async () => {
    if (busy || !status.signed_in || !status.plan_usage_enabled) return;
    setTestStatus("testing");
    const ok = await testProvider("openai-chatgpt");
    if (ok) await refreshModels("openai-chatgpt");
    setTestStatus(ok ? "success" : "error");
    useToastStore.getState().addToast({
      type: ok ? "success" : "error",
      title: ok ? "ChatGPT Connected" : "ChatGPT Failed",
      message: ok
        ? "Provider accepted the connection test"
        : "Check the ChatGPT session and that plan usage was granted",
      duration: ok ? 3000 : 5000,
    });
  };

  return (
    <div className="space-y-2 rounded border border-border bg-bg-tertiary/40 p-3">
      <div className="flex items-center justify-between gap-2">
        <p className="text-xs font-medium text-text">OpenAI — Sign in with ChatGPT</p>
        <button
          onClick={() => { void handleTest().catch(() => {}); }}
          disabled={busy || !status.signed_in || !status.plan_usage_enabled}
          className="flex items-center gap-1.5 rounded bg-bg-tertiary px-2 py-1 text-xs text-text-secondary hover:bg-border hover:text-text disabled:opacity-50"
        >
          {testStatus === "testing" && <Loader2 className="h-3 w-3 animate-spin" />}
          {testStatus === "success" && <Check className="h-3 w-3 text-success" />}
          {testStatus === "error" && <AlertCircle className="h-3 w-3 text-error" />}
          {testStatus === "idle" && <Server className="h-3 w-3" />}
          {testStatus === "testing"
            ? "Testing..."
            : testStatus === "success"
              ? "Connected"
              : testStatus === "error"
                ? "Failed"
                : "Test saved connection"}
        </button>
      </div>
      <p className="text-xs text-text-secondary">
        Uses your eligible ChatGPT plan through the Responses API. This is not an API key and cannot
        be pointed at a custom endpoint. Messages and included notebook context leave this device.
      </p>
      {status.signed_in ? (
        <p className="text-xs text-text">
          Signed in as {status.email || status.subject || "ChatGPT account"}
          {status.plan_usage_enabled ? " · plan usage granted" : " · plan usage not granted"}
        </p>
      ) : (
        <p className="text-xs text-text-muted">Not signed in</p>
      )}
      <div className="flex flex-wrap gap-2">
        <button
          type="button"
          onClick={() => { void handleSignIn().catch(() => {}); }}
          disabled={busy}
          className="rounded bg-accent px-3 py-1.5 text-xs text-white hover:bg-accent-hover disabled:cursor-not-allowed disabled:opacity-40"
        >
          {busy ? "Working…" : status.signed_in ? "Sign in again" : "Sign in with ChatGPT"}
        </button>
        <button
          type="button"
          onClick={() => { void handleSignOut().catch(() => {}); }}
          disabled={busy || !status.signed_in}
          className="rounded bg-bg-tertiary px-3 py-1.5 text-xs text-text-secondary hover:bg-border hover:text-text disabled:opacity-40"
        >
          Sign out
        </button>
      </div>
    </div>
  );
}

function FeatureToggleRow({
  flag,
  onToggle,
  mutable,
}: {
  flag: FeatureFlagStatus;
  onToggle: (id: string, enabled: boolean) => Promise<void>;
  mutable: boolean;
}) {
  const disabled = !mutable || !flag.available;
  return (
    <div className="flex items-center justify-between gap-3 rounded border border-border bg-bg-tertiary/40 px-3 py-2">
      <div className="min-w-0">
        <p className="truncate text-xs font-medium text-text">{flag.label}</p>
        <p className="truncate text-[11px] text-text-muted">
          {flag.unavailable_reason || (flag.active ? "Active" : flag.enabled ? "Enabled" : "Off")}
        </p>
      </div>
      <input
        type="checkbox"
        aria-label={flag.label}
        checked={flag.enabled}
        disabled={disabled}
        onChange={(e) => onToggle(flag.id, e.target.checked)}
        className="h-4 w-4 shrink-0 accent-accent disabled:opacity-40"
      />
    </div>
  );
}

export function SettingsDialog({ open, onClose }: SettingsDialogProps) {
  const dialogRef = useModalFocus(open, onClose);
  const {
    models,
    settings,
    featureFlags,
    activeModel,
    loading,
    externalTools,
    providers,
    loadSettings,
    loadProviders,
    loadModels,
    loadFeatureFlags,
    refreshModels: refreshAllModels,
    updateSetting,
    applyEmbeddingSettings,
    updateProvider,
    updateFeatureFlag,
    selectModel,
    loadExternalTools,
  } = useSettingsStore();
  const activeNotebookId = useNotebookStore((s) => s.activeNotebookId);
  const [memoryStatus, setMemoryStatus] = useState<MemoryBackendStatus | null>(null);
  const [memoryState, setMemoryState] = useState<MemoryHealthState>("checking");
  const [memoryError, setMemoryError] = useState<string | null>(null);
  const [linkStatus, setLinkStatus] = useState<SemanticMemoryLinkStatus | null>(null);
  const [profileStatus, setProfileStatus] = useState<SemanticMemoryProfileStatus | null>(null);
  const [reindexingSemanticMemory, setReindexingSemanticMemory] = useState(false);
  const memoryReadEpoch = useRef(0);
  const memoryScope = useMemo(() => ({ notebookId: activeNotebookId, open }), [activeNotebookId, open]);
  const currentMemoryScope = useRef<typeof memoryScope | null>(memoryScope);
  useLayoutEffect(() => {
    currentMemoryScope.current = memoryScope;
    setMemoryStatus(null);
    setMemoryState("checking");
    setMemoryError(null);
    setLinkStatus(null);
    setProfileStatus(null);
    setReindexingSemanticMemory(false);
    return () => {
      if (currentMemoryScope.current === memoryScope) currentMemoryScope.current = null;
      ++memoryReadEpoch.current;
    };
  }, [memoryScope]);
  const refreshMemoryEvidence = useCallback(async () => {
    const ownsScope = () => memoryScope.open && currentMemoryScope.current === memoryScope;
    // A retired action closure must not claim the current session's read epoch.
    if (!ownsScope()) return false;
    const requestEpoch = ++memoryReadEpoch.current;
    const ownsRead = () => ownsScope() && requestEpoch === memoryReadEpoch.current;
    setMemoryStatus(null);
    setMemoryState("checking");
    setMemoryError(null);
    setLinkStatus(null);
    setProfileStatus(null);
    try {
      const status = await api.memoryBackendStatus(memoryScope.notebookId);
      if (!ownsRead()) return false;
      setMemoryStatus(status);
      setMemoryState("ready");
    } catch (error) {
      if (!ownsRead()) return false;
      setMemoryStatus(null);
      setMemoryState("unavailable");
      setMemoryError(memoryHealthError(error));
    }
    if (!ownsRead()) return false;
    if (!memoryScope.notebookId) return true;
    try {
      const links = await api.semanticMemoryLinkStatus(memoryScope.notebookId);
      if (!ownsRead()) return false;
      setLinkStatus(links);
    } catch (error) {
      if (!ownsRead()) return false;
      console.warn("linkStatus failed:", error);
      setLinkStatus(null);
    }
    // Do not start a profile read after this refresh's notebook/session retires
    // or a newer refresh takes ownership of the evidence.
    if (!ownsRead()) return false;
    try {
      const profile = await api.getSemanticMemoryProfileStatus(memoryScope.notebookId, { kind: "all" });
      if (!ownsRead()) return false;
      setProfileStatus(profile);
    } catch (error) {
      if (!ownsRead()) return false;
      console.warn("profileStatus failed:", error);
      setProfileStatus(null);
    }
    return true;
  }, [memoryScope]);
  const [rebuildingTurboQuant, setRebuildingTurboQuant] = useState(false);
  const [runningRetrievalProbe, setRunningRetrievalProbe] = useState(false);
  const [repairingMemoryProfile, setRepairingMemoryProfile] = useState<string | null>(null);
  const [runningEmbeddingDiagnostics, setRunningEmbeddingDiagnostics] = useState(false);
  const [embeddingDiagnostics, setEmbeddingDiagnostics] =
    useState<EmbeddingDiagnosticsReceipt | null>(null);
  const [runningDbDoctor, setRunningDbDoctor] = useState<"check" | "repair" | null>(null);
  const [dbDoctorReceipt, setDbDoctorReceipt] = useState<DbDoctorReceipt | null>(null);
  const [runningChatSmoke, setRunningChatSmoke] = useState(false);
  const [lastTrace, setLastTrace] = useState<ChatAttemptTraceV1 | null>(null);
  const allowCustomCloudEndpoints =
    settings["allow_custom_cloud_endpoints"] === "true" ||
    settings["allow_custom_cloud_endpoints"] === "1";

  const [embeddingProvider, setEmbeddingProvider] = useState("ollama");
  const [embeddingUrl, setEmbeddingUrl] = useState("");
  const [embeddingModel, setEmbeddingModel] = useState("");
  const [embeddingTimeout, setEmbeddingTimeout] = useState("10");
  const [downloadConsent, setDownloadConsent] = useState(false);
  const [searchTimeout, setSearchTimeout] = useState("60000");
  const [chunkTargetTokens, setChunkTargetTokens] = useState("1100");
  const [embeddingDirty, setEmbeddingDirty] = useState(false);
  const [savingEmbedding, setSavingEmbedding] = useState(false);
  const [embeddingSaveError, setEmbeddingSaveError] = useState<string | null>(null);
  useEffect(() => {
    if (!open) { setEmbeddingDirty(false); return; }
    if (embeddingDirty) return;
    setEmbeddingProvider(settings.semantic_memory_embedding_provider || "ollama");
    setEmbeddingUrl(settings.semantic_memory_embedding_url || "http://localhost:11434");
    setEmbeddingModel(settings.semantic_memory_embedding_model || "bge-m3");
    setEmbeddingTimeout(settings.semantic_memory_embedding_timeout_secs || "10");
    setDownloadConsent(settings.fastembed_download_consent === "true");
    setSearchTimeout(settings.semantic_memory_search_timeout_ms || "60000");
    setChunkTargetTokens(settings.chunk_target_tokens || "1100");
  }, [open, settings, embeddingDirty]);
  const editEmbedding = (setter: (value: string) => void, value: string) => {
    setter(value); setEmbeddingDirty(true); setEmbeddingSaveError(null);
  };
  const minimumSearchTimeoutMs = embeddingProvider === "ollama"
    ? Math.max(100, Math.trunc(Number(embeddingTimeout) * 1000) + 5000)
    : 100;
  const editEmbeddingTimeout = (value: string) => {
    setEmbeddingTimeout(value);
    const timeoutSeconds = Number(value);
    if (embeddingProvider === "ollama" && Number.isFinite(timeoutSeconds) && timeoutSeconds >= 2 && timeoutSeconds <= 300) {
      const minimum = Math.trunc(timeoutSeconds * 1000) + 5000;
      if (!Number.isFinite(Number(searchTimeout)) || Number(searchTimeout) < minimum) {
        setSearchTimeout(String(minimum));
      }
    }
    setEmbeddingDirty(true);
    setEmbeddingSaveError(null);
  };
  const handleApplyEmbedding = async () => {
    setSavingEmbedding(true); setEmbeddingSaveError(null);
    try {
      const warnings = await applyEmbeddingSettings({
        provider: embeddingProvider, url: embeddingUrl.trim(), model: embeddingModel.trim(),
        timeout_secs: Number(embeddingTimeout), download_consent: downloadConsent,
        search_timeout_ms: Number(searchTimeout), chunk_target_tokens: Number(chunkTargetTokens),
      });
      setEmbeddingDirty(false);
      useToastStore.getState().addToast({ type: warnings.length ? "warning" : "success", title: "Embedding settings saved", message: warnings.length ? warnings.join("; ") : "New embedding identities require Rebuild notebook index. Chunk size applies to future imports or reimports.", duration: 7000 });
      await refreshMemoryEvidence();
    } catch (error) { setEmbeddingSaveError(String(error)); }
    finally { setSavingEmbedding(false); }
  };

  useEffect(() => {
    if (open) {
      loadSettings();
      loadProviders();
      loadModels();
      loadFeatureFlags();
      loadExternalTools();
      void refreshMemoryEvidence();
    }
    return () => { ++memoryReadEpoch.current; };
  }, [
    activeNotebookId,
    open,
    refreshMemoryEvidence,
    loadSettings,
    loadProviders,
    loadModels,
    loadFeatureFlags,
    loadExternalTools,
  ]);

  const sections = useMemo(() => featureSections(featureFlags), [featureFlags]);
  const experimentalMaster = featureById(featureFlags, EXPERIMENTAL_FEATURES_ENABLED);
  const semanticPreview = featureById(featureFlags, FEATURE_SEMANTIC_MEMORY_PREVIEW_ENABLED);
  const turboQuant = featureById(featureFlags, FEATURE_SEMANTIC_MEMORY_TURBO_QUANT_ENABLED);
  const semanticPreviewSelectable = canUseSemanticMemoryPreview(featureFlags);

  const providerGroups: Record<string, typeof models> = {};
  for (const m of models) {
    const group = m.provider_id || "unknown";
    if (!providerGroups[group]) providerGroups[group] = [];
    providerGroups[group].push(m);
  }

  const providerLabels: Record<string, string> = {
    ollama: "Ollama",
    openai: "OpenAI",
    anthropic: "Anthropic",
    gemini: "Google Gemini",
    grok: "Grok (xAI)",
    llamacpp: "llama.cpp",
  };
  // Summary and vision models may be served by any enabled provider — not
  // just Ollama. Filter on `provider.enabled` rather than hardcoding a
  // provider id so OpenAI, Anthropic, and llama.cpp are selectable too.
  const enabledProviderIds = new Set(
    providers.filter((p) => p.enabled).map((p) => p.id)
  );
  const summaryModels = models.filter(
    (model) =>
      model.provider_id === "ollama" && model.available && !model.stale &&
      enabledProviderIds.has(model.provider_id)
  );
  const visionModels = summaryModels.filter(isVisionCapableModel);
  const configuredProviderId = settings["default_provider"] ?? "ollama";
  const activeModelRow = models.find(
    (model) => model.id === activeModel && model.provider_id === configuredProviderId
  );
  const activeProviderId = activeModelRow?.provider_id ?? configuredProviderId;

  // Discovery is a cache, not authority to erase configured model intent.

  const handleProviderSave = async (updates: Record<string, string>) => {
    if ("ollama_url" in updates) {
      await updateProvider("ollama", true, updates["ollama_url"]);
    }
    if ("openai_api_key" in updates || "openai_base_url" in updates) {
      await updateProvider("openai", true, updates["openai_base_url"], updates["openai_api_key"]);
    }
    if ("anthropic_api_key" in updates || "anthropic_base_url" in updates) {
      await updateProvider(
        "anthropic",
        true,
        updates["anthropic_base_url"],
        updates["anthropic_api_key"]
      );
    }
    for (const id of ["gemini", "grok"]) {
      const key = `${id}_api_key`;
      if (key in updates) {
        await updateProvider(id, Boolean(updates[key]?.trim()), undefined, updates[key]);
      }
    }
    if ("llamacpp_url" in updates) {
      await updateProvider("llamacpp", true, updates["llamacpp_url"]);
    }
    await loadSettings();
  };

  const handleSelectModel = async (providerId: string, modelId: string) => {
    await selectModel(providerId, modelId);
  };

  const handleSelectMemoryBackend = async (backendId: string) => {
    await handleMemoryProfile(
      backendId === "semantic-memory-preview" ? "semantic-memory-safe" : "gloss-local"
    );
  };

  const handleMemoryProfile = async (profile: string) => {
    if (repairingMemoryProfile) return;
    setRepairingMemoryProfile(profile);
    try {
      const workflow = profile !== "gloss-local" && activeNotebookId
        ? await api.repairAndSetMemoryProfile(profile, activeNotebookId)
        : null;
      const receipt = workflow?.final_profile
        ?? await api.setMemoryBackendProfile(profile, activeNotebookId);
      await loadSettings();
      await loadFeatureFlags();
      await refreshMemoryEvidence();
      useToastStore.getState().addToast({
        type: receipt.blocked ? "error" : "success",
        title: receipt.blocked ? "Memory profile blocked" : "Memory profile applied",
        message: receipt.blocked
          ? `${receipt.blocking_reasons.join(", ")}`
          : workflow
            ? `${receipt.profile}: ${receipt.backend_used}. Repair receipt ${workflow.receipt_id.slice(0, 8)}.${workflow.search_timeout_adjusted ? ` Search timeout tuned from ${workflow.configured_search_timeout_ms} ms to ${workflow.effective_search_timeout_ms} ms using the successful retrieval probe.` : ""}`
            : `${receipt.profile}: ${receipt.backend_used}`,
        duration: 5000,
      });
    } catch (error) {
      await loadSettings();
      await loadFeatureFlags();
      await refreshMemoryEvidence();
      useToastStore.getState().addToast({
        type: "error",
        title: "Memory profile not applied",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      setRepairingMemoryProfile(null);
    }
  };

  const handleReindexSemanticMemoryNotebook = async () => {
    const ownsScope = () => memoryScope.open && currentMemoryScope.current === memoryScope;
    if (!memoryScope.notebookId || !ownsScope() || reindexingSemanticMemory) return;
    setReindexingSemanticMemory(true);
    try {
      const receipt = await api.semanticMemoryBackfillNotebook(memoryScope.notebookId);
      if (!ownsScope()) return;
      const evidenceRead = refreshMemoryEvidence();
      const evidenceEpoch = memoryReadEpoch.current;
      if (!(await evidenceRead) || !ownsScope() || evidenceEpoch !== memoryReadEpoch.current) return;
      const incomplete = receipt.failed_sources > 0 || receipt.stale_sources > 0
        || receipt.errors.length > 0 || receipt.projection_summary.partial_sources > 0
        || receipt.projection_summary.projecting_sources > 0
        || receipt.projection_summary.projection_required;
      const sourceErrors = receipt.errors
        .map(({ source_id, title, error }) => `${title} (${source_id}): ${error}`)
        .join("; ");
      useToastStore.getState().addToast({
        type: incomplete ? "warning" : "success",
        title: incomplete ? "Projection backfill needs attention" : "Projection backfill complete",
        message: `${receipt.projected_sources} fully projected, ${receipt.skipped_no_chunks} skipped, ${receipt.failed_sources} incomplete or failed, ${receipt.stale_sources} stale; ${receipt.projected_chunks} chunks projected.${sourceErrors ? ` ${sourceErrors}` : ""}`,
        duration: incomplete ? 7000 : 5000,
      });
    } catch (error) {
      if (!ownsScope()) return;
      const evidenceRead = refreshMemoryEvidence();
      const evidenceEpoch = memoryReadEpoch.current;
      if (!(await evidenceRead) || !ownsScope() || evidenceEpoch !== memoryReadEpoch.current) return;
      useToastStore.getState().addToast({
        type: "error",
        title: "semantic-memory reindex failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      if (ownsScope()) setReindexingSemanticMemory(false);
    }
  };

  const handleRebuildTurboQuantArtifacts = async () => {
    if (!activeNotebookId) return;
    setRebuildingTurboQuant(true);
    try {
      await api.semanticMemoryRebuildVectorArtifacts(activeNotebookId);
      await refreshMemoryEvidence();
      useToastStore.getState().addToast({
        type: "success",
        title: "TurboQuant artifacts rebuilt",
        message: "Fresh artifact receipt recorded.",
        duration: 5000,
      });
    } catch (error) {
      await refreshMemoryEvidence();
      useToastStore.getState().addToast({
        type: "error",
        title: "TurboQuant rebuild failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      setRebuildingTurboQuant(false);
    }
  };

  const handleRunRetrievalProbe = async () => {
    if (!activeNotebookId) return;
    setRunningRetrievalProbe(true);
    try {
      const probe = await api.runRetrievalProbe(activeNotebookId, "GLOSS_SM_TQ_SENTINEL_20260523", { kind: "all" }, 8);
      await refreshMemoryEvidence();
      useToastStore.getState().addToast({
        type: probe.fallback_used ? "error" : "success",
        title: "Retrieval probe complete",
        message: `${probe.backend_used}: ${probe.bm25_candidates} BM25, ${probe.vector_candidates} semantic, exact rerank ${probe.exact_rerank_count}.`,
        duration: 7000,
      });
    } catch (error) {
      await refreshMemoryEvidence();
      useToastStore.getState().addToast({
        type: "error",
        title: "Retrieval probe failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      setRunningRetrievalProbe(false);
    }
  };

  const handleRunEmbeddingDiagnostics = async () => {
    setRunningEmbeddingDiagnostics(true);
    try {
      const receipt = await api.runEmbeddingDiagnostics();
      setEmbeddingDiagnostics(receipt);
      const native = receipt.native_fastembed;
      const semantic = receipt.semantic_memory_provider;
      const nativePassed = native.init_ok && native.embed_one_ok;
      const nativeResult = nativePassed ? "passed" : native.init_ok ? "failed" : "not run";
      const semanticResult = semantic.probe_ok === true ? "passed" : semantic.probe_ok === false ? "failed" : "not run";
      useToastStore.getState().addToast({
        type: nativePassed && semantic.probe_ok === true
          ? "success"
          : (native.init_ok && !native.embed_one_ok) || semantic.probe_ok === false
            ? "error"
            : "warning",
        title: "Embedding diagnostics complete",
        message: `Native probe: ${nativeResult}. Semantic probe (${semantic.provider}, ${semantic.model}): ${semanticResult}.`,
        duration: 6000,
      });
    } catch (error) {
      useToastStore.getState().addToast({
        type: "error",
        title: "Embedding diagnostics failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      setRunningEmbeddingDiagnostics(false);
    }
  };

  const handleRunDatabaseDoctor = async (repair: boolean) => {
    setRunningDbDoctor(repair ? "repair" : "check");
    try {
      const receipt = await api.runDatabaseDoctor(repair);
      setDbDoctorReceipt(receipt);
      useToastStore.getState().addToast({
        type: receipt.findings.some((finding) => finding.severity === "error") ? "error" : "success",
        title: repair ? "Database repair complete" : "Database check complete",
        message: `${receipt.findings.length} findings, ${receipt.repaired_source_count_mismatches + receipt.repaired_orphan_rows + receipt.quarantined_failed_import_sources + receipt.repaired_stale_queue_jobs} repairs.`,
        duration: 7000,
      });
    } catch (error) {
      useToastStore.getState().addToast({
        type: "error",
        title: repair ? "Database repair failed" : "Database check failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      setRunningDbDoctor(null);
    }
  };
  const handleCheckDatabaseDoctor = () => handleRunDatabaseDoctor(false);
  const handleRepairDatabaseDoctor = () => handleRunDatabaseDoctor(true);

  const handleFeatureToggle = async (id: string, enabled: boolean) => {
    try {
      await updateFeatureFlag(id, enabled);
    } catch (error) {
      useToastStore.getState().addToast({
        type: "error",
        title: "Feature flag not changed",
        message: error instanceof Error ? error.message : String(error),
        duration: 6000,
      });
      await loadFeatureFlags();
    }
  };

  const handleRunChatProviderSmoke = async () => {
    setRunningChatSmoke(true);
    try {
      const trace = await api.debugChatProviderSmoke(activeProviderId, activeModel);
      setLastTrace(trace);
      await navigator.clipboard.writeText(JSON.stringify(trace, null, 2));
      const summary = `${trace.provider}:${trace.model} first=${trace.first_token_seen} done=${trace.done_seen} persisted=${trace.assistant_persisted} error=${trace.error ?? "none"}`;
      useToastStore.getState().addToast({
        type: trace.error ? "error" : trace.first_token_seen && trace.done_seen ? "success" : "warning",
        title: "Chat smoke trace copied",
        message: summary,
        duration: 7000,
      });
    } catch (error) {
      useToastStore.getState().addToast({
        type: "error",
        title: "Chat smoke failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    } finally {
      setRunningChatSmoke(false);
    }
  };

  const handleCopyLastChatTrace = async () => {
    try {
      const trace = await api.getLastChatAttemptTrace();
      if (!trace) {
        setLastTrace(null);
        useToastStore.getState().addToast({
          type: "warning",
          title: "No chat trace found",
          message: "Run a chat or provider smoke first.",
          duration: 5000,
        });
        return;
      }
      setLastTrace(trace);
      const summary = `${trace.provider}:${trace.model} first=${trace.first_token_seen} done=${trace.done_seen} persisted=${trace.assistant_persisted} error=${trace.error ?? "none"}`;
      await navigator.clipboard.writeText(JSON.stringify(trace, null, 2));
      useToastStore.getState().addToast({
        type: "success",
        title: "Chat trace copied",
        message: summary,
        duration: 5000,
      });
    } catch (error) {
      useToastStore.getState().addToast({
        type: "error",
        title: "Could not copy chat trace",
        message: error instanceof Error ? error.message : String(error),
        duration: 7000,
      });
    }
  };

  const handleCopyProviderConfigSummary = async () => {
    // Redact base URLs — only include classification, not full URLs,
    // to avoid leaking internal network topology via clipboard.
    const summary = {
      schema: "ProviderConfigSummaryV1",
      active_provider: activeProviderId,
      active_model: activeModel,
      selected_model_available: activeModelRow?.available ?? null,
      selected_model_stale: activeModelRow?.stale ?? null,
      providers: [
        { id: "ollama", base_url_class: providerUrlClass(settings["ollama_url"] || "http://localhost:11434") },
        { id: "openai", base_url_class: providerUrlClass(settings["openai_base_url"] || "https://api.openai.com/v1"), api_key_configured: settings["openai_api_key_configured"] === "1" },
        { id: "anthropic", base_url_class: providerUrlClass(settings["anthropic_base_url"] || "https://api.anthropic.com/v1"), api_key_configured: settings["anthropic_api_key_configured"] === "1" },
        { id: "llamacpp", base_url_class: providerUrlClass(settings["llamacpp_url"] || "http://localhost:8080/v1") },
        { id: "openai-chatgpt", oauth: true, base_url_class: "official" },
      ],
    };
    try {
      await navigator.clipboard.writeText(JSON.stringify(summary, null, 2));
      useToastStore.getState().addToast({
        type: "success",
        title: "Provider config copied",
        message: `${summary.active_provider}:${summary.active_model}`,
        duration: 4000,
      });
    } catch (err) {
      console.warn("Failed to copy provider config summary:", err);
    }
  };

  const handleBackdropClick = (e: React.MouseEvent) => {
    if (e.target === e.currentTarget) onClose();
  };

  if (!open) return null;

  return (
    <div
      className="gloss-modal-backdrop"
      onClick={handleBackdropClick}
    >
      <div ref={dialogRef} role="dialog" aria-modal="true" aria-label="Settings" tabIndex={-1} className="gloss-modal flex max-h-[88vh] w-[760px] max-w-[calc(100vw-24px)] flex-col overflow-hidden">
        {/* The live desktop harness closes Settings via the <h2>'s parent button. */}
        <div className="flex items-center gap-3 border-b border-border px-4 py-3">
          <h2 className="gloss-serif text-[22px] leading-none text-text">Settings</h2>
          <span className="gloss-eyebrow mr-auto hidden sm:inline">Saved locally · applied per field</span>
          <button
            onClick={onClose}
            aria-label="Close settings"
            className="gloss-icon-btn"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="flex-1 space-y-4 overflow-y-auto p-4">
          <nav aria-label="Settings sections" className="sticky -top-4 z-10 -mx-4 -mt-4 mb-1 flex gap-1 overflow-x-auto border-b border-border bg-bg-secondary/95 px-4 py-2 backdrop-blur">
            {SETTINGS_SECTIONS.map((title) => (
              <button
                key={title}
                type="button"
                className={`shrink-0 rounded-full px-2.5 py-1 text-[11.5px] text-text-muted transition-colors hover:bg-bg-tertiary hover:text-text${title === "Phone & iPad" ? " desktop-only" : ""}`}
                onClick={() => document.getElementById(settingsSectionId(title))?.scrollIntoView({ behavior: "smooth", block: "start" })}
              >
                {title}
              </button>
            ))}
          </nav>
          <SettingsSection title="Providers" icon={<Server className="h-4 w-4" />}>
            <div className="grid gap-3 sm:grid-cols-2">
              <ProviderSection
                id="ollama"
                label="Ollama"
                urlKey="ollama_url"
                urlDefault="http://localhost:11434"
                settings={settings}
                onSave={handleProviderSave}
              />
              <ProviderSection
                id="openai"
                label="OpenAI"
                urlKey="openai_base_url"
                urlDefault="https://api.openai.com/v1"
                apiKeyKey="openai_api_key"
                settings={settings}
                onSave={handleProviderSave}
              />
              <ProviderSection
                id="anthropic"
                label="Anthropic"
                urlKey="anthropic_base_url"
                urlDefault="https://api.anthropic.com/v1"
                apiKeyKey="anthropic_api_key"
                settings={settings}
                onSave={handleProviderSave}
              />
              <ProviderSection
                id="gemini"
                label="Google Gemini"
                urlKey="gemini_base_url"
                urlDefault="https://generativelanguage.googleapis.com/v1beta/openai"
                apiKeyKey="gemini_api_key"
                fixedEndpoint
                settings={settings}
                onSave={handleProviderSave}
              />
              <ProviderSection
                id="grok"
                label="Grok"
                urlKey="grok_base_url"
                urlDefault="https://api.x.ai/v1"
                apiKeyKey="grok_api_key"
                fixedEndpoint
                settings={settings}
                onSave={handleProviderSave}
              />
              <ProviderSection
                id="llamacpp"
                label="llama.cpp"
                urlKey="llamacpp_url"
                urlDefault="http://localhost:8080/v1"
                settings={settings}
                onSave={handleProviderSave}
              />
              <ChatGptOAuthSection />
            </div>
            <label className="mt-3 flex items-center gap-2 text-xs text-text-secondary">
              <input
                type="checkbox"
                checked={settings["allow_lan_local_providers"] === "true" || settings["allow_lan_local_providers"] === "1"}
                onChange={(e) => {
                  void updateSetting("allow_lan_local_providers", e.target.checked ? "true" : "false").catch(() => {});
                }}
                className="rounded border-border"
              />
              Allow LAN local providers (RFC1918)
              <span className="text-text-tertiary">— permits Ollama/llama.cpp on private-network IPs (e.g. 192.168.x.x, 10.x.x.x). Default: loopback only.</span>
            </label>
            <label className="mt-2 flex items-start gap-2 text-xs text-text-secondary">
              <input
                type="checkbox"
                checked={allowCustomCloudEndpoints}
                onChange={(e) => {
                  void updateSetting(
                    "allow_custom_cloud_endpoints",
                    e.target.checked ? "true" : "false"
                  ).catch(() => {});
                }}
                className="mt-0.5 rounded border-border"
              />
              <div className="leading-tight">
                Allow custom OpenAI/Anthropic cloud endpoints
                <p className="mt-0.5 text-text-tertiary">
                  Warning: this permits non-default HTTPS cloud endpoints (for example
                  OpenAI-compatible/OpenRouter/Azure endpoints). Credentials, query strings,
                  and fragments remain blocked. Default: off.
                </p>
              </div>
            </label>
          </SettingsSection>

          <SettingsSection title="Phone & iPad" icon={<Smartphone className="h-4 w-4" />} className="desktop-only">
            <PhoneBridgeSection />
          </SettingsSection>

          <SettingsSection title="Models" icon={<Cpu className="h-4 w-4" />}>
            <div className="flex items-center justify-between gap-2">
              <p className="text-xs text-text-secondary">Default chat model</p>
              <button
                onClick={() => void refreshAllModels()}
                disabled={loading}
                className="flex items-center gap-1 rounded bg-bg-tertiary px-2 py-1 text-xs text-text-secondary hover:bg-border hover:text-text disabled:opacity-50"
              >
                <RefreshCw className={`h-3 w-3 ${loading ? "animate-spin" : ""}`} />
                Refresh
              </button>
            </div>
            {models.length === 0 ? (
              <p className="rounded border border-border bg-bg-tertiary/40 px-3 py-3 text-center text-xs text-text-muted">
                No models found.
              </p>
            ) : (
              <div className="max-h-64 space-y-1 overflow-y-auto">
                {Object.entries(providerGroups).map(([providerId, groupModels]) => (
                  <div key={providerId}>
                    <div className="px-3 py-1 text-[10px] font-semibold uppercase tracking-wider text-text-muted">
                      {providerLabels[providerId] || providerId}
                    </div>
                    {groupModels.map((model) => (
                      <button
                        key={`${model.provider_id}:${model.id}`}
                        onClick={() => handleSelectModel(model.provider_id, model.id)}
                        className={`flex w-full items-center gap-3 rounded border px-3 py-2 text-left ${
                          activeModel === model.id && activeProviderId === model.provider_id
                            ? "border-accent/30 bg-accent/10"
                            : "border-transparent hover:bg-bg-tertiary"
                        }`}
                      >
                        <div
                          className={`h-3 w-3 shrink-0 rounded-full border-2 ${
                            activeModel === model.id && activeProviderId === model.provider_id ? "border-accent bg-accent" : "border-text-muted"
                          }`}
                        />
                        <p className="min-w-0 flex-1 truncate text-xs text-text">{model.display_name}</p>
                        {model.parameter_size && (
                          <span className="shrink-0 rounded bg-bg-tertiary px-1.5 py-0.5 text-[10px] text-text-muted">
                            {model.parameter_size}
                          </span>
                        )}
                      </button>
                    ))}
                  </div>
                ))}
              </div>
            )}
          </SettingsSection>

          <SettingsSection title="Chat" icon={<Settings2 className="h-4 w-4" />}>
            <ChatTemperatureControl providerId={activeProviderId} />
            <div className="grid gap-2 sm:grid-cols-2">
              <HealthCard
                title="Provider"
                status={activeModel}
                detail={`Chat provider: ${activeProviderId}`}
                tone="neutral"
              />
              <HealthCard
                title="Diagnostics"
                status={featureById(featureFlags, "feature_chat_diagnostics_enabled")?.active ? "active" : "off"}
                detail={
                  lastTrace
                    ? `${lastTrace.provider}:${lastTrace.model} first=${lastTrace.first_token_seen} done=${lastTrace.done_seen} persisted=${lastTrace.assistant_persisted}`
                    : "ChatAttemptTraceV1 evidence is copyable."
                }
                tone={
                  lastTrace
                    ? lastTrace.error
                      ? "error"
                      : lastTrace.first_token_seen && lastTrace.done_seen
                        ? "success"
                        : "warning"
                    : featureById(featureFlags, "feature_chat_diagnostics_enabled")?.active
                      ? "success"
                      : "warning"
                }
              />
            </div>
            {lastTrace && (
              <div className="mt-2 rounded border border-border bg-bg-tertiary p-3 text-xs font-mono">
                <div className="mb-1 font-semibold text-text-secondary">Last ChatAttemptTraceV1</div>
                <div className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1">
                  <span className="text-text-secondary">provider:</span>
                  <span>{lastTrace.provider}</span>
                  <span className="text-text-secondary">base_url:</span>
                  <span>{lastTrace.provider_base_url ?? "(default)"}</span>
                  <span className="text-text-secondary">model:</span>
                  <span>{lastTrace.model}</span>
                  <span className="text-text-secondary">first_token_seen:</span>
                  <span className={lastTrace.first_token_seen ? "text-green-500" : "text-red-500"}>
                    {String(lastTrace.first_token_seen)}
                  </span>
                  <span className="text-text-secondary">done_seen:</span>
                  <span className={lastTrace.done_seen ? "text-green-500" : "text-red-500"}>
                    {String(lastTrace.done_seen)}
                  </span>
                  <span className="text-text-secondary">assistant_persisted:</span>
                  <span className={lastTrace.assistant_persisted ? "text-green-500" : "text-red-500"}>
                    {String(lastTrace.assistant_persisted)}
                  </span>
                  {lastTrace.error && (
                    <>
                      <span className="text-text-secondary">error:</span>
                      <span className="text-red-500">{lastTrace.error}</span>
                    </>
                  )}
                  {lastTrace.events && lastTrace.events.length > 0 && (
                    <>
                      <span className="text-text-secondary">phase:</span>
                      <span>{lastTrace.events[lastTrace.events.length - 1].phase}</span>
                    </>
                  )}
                </div>
              </div>
            )}
            <div className="flex flex-wrap gap-2">
              <button
                type="button"
                onClick={handleRunChatProviderSmoke}
                disabled={runningChatSmoke}
                className="flex items-center gap-1.5 rounded border border-border bg-bg-tertiary px-2 py-1 text-xs text-text-secondary hover:bg-border hover:text-text disabled:opacity-50"
              >
                {runningChatSmoke ? <Loader2 className="h-3 w-3 animate-spin" /> : <TestTube2 className="h-3 w-3" />}
                Run Chat Provider Smoke
              </button>
              <button
                type="button"
                onClick={handleCopyLastChatTrace}
                className="flex items-center gap-1.5 rounded border border-border bg-bg-tertiary px-2 py-1 text-xs text-text-secondary hover:bg-border hover:text-text"
              >
                <Copy className="h-3 w-3" />
                Copy Last ChatAttemptTraceV1
              </button>
              <button
                type="button"
                onClick={handleCopyProviderConfigSummary}
                className="flex items-center gap-1.5 rounded border border-border bg-bg-tertiary px-2 py-1 text-xs text-text-secondary hover:bg-border hover:text-text"
              >
                <ShieldCheck className="h-3 w-3" />
                Copy Provider Config Summary
              </button>
            </div>
          </SettingsSection>

          <SettingsSection title="Memory & Retrieval" icon={<Database className="h-4 w-4" />}>
            <div className="grid gap-2 sm:grid-cols-2">
              <HealthCard
                title="Memory"
                status={memoryStatus ? `${memoryStatus.backend_used}${memoryStatus.available ? "" : " (unavailable)"}` : memoryState}
                detail={
                  memoryStatus
                    ? `Requested ${memoryStatus.active_backend}; used ${memoryStatus.backend_used}${memoryStatus.backend_used !== memoryStatus.active_backend ? "; fallback disclosed" : ""}; default ${memoryStatus.default_backend}`
                    : `Requested ${settings["memory_backend"] || "unknown"}; used unknown${memoryError ? `; ${memoryError}` : "; checking memory status"}`
                }
                tone={memoryState === "unavailable" ? "error" : !memoryStatus ? "neutral" : memoryStatus.degraded || !memoryStatus.available ? "warning" : "success"}
              />
              <HealthCard
                title="Embedding / Index"
                status={memoryStatus?.index_sync_status ?? "unknown"}
                detail={
                  linkStatus
                    ? `${linkStatus.synced_links}/${linkStatus.total_links} semantic links synced`
                    : "Index availability not checked"
                }
                tone={
                  memoryStatus?.index_sync_status === "failed"
                    ? "error"
                    : memoryStatus?.index_sync_status === "degraded"
                      ? "warning"
                      : "neutral"
                }
              />
            </div>
            {linkStatus && (
              <div className="rounded border border-border bg-bg-tertiary/40 px-3 py-2 text-xs text-text-secondary">
                <div className="grid gap-1 sm:grid-cols-3">
                  <span>Stale {linkStatus.stale_links}</span>
                  <span>Failed {linkStatus.failed_links}</span>
                  <span>Degraded {linkStatus.degraded_links}</span>
                </div>
                {linkStatus.reason_codes.length > 0 && (
                  <p className="mt-1 text-[11px] text-text-muted">
                    {linkStatus.reason_codes.join(", ")}
                  </p>
                )}
                {linkStatus.last_sync_error && (
                  <p className="mt-1 text-[11px] text-warning">{linkStatus.last_sync_error}</p>
                )}
              </div>
            )}
            {memoryStatus?.embedding_index_metadata?.length ? (
              <div className="rounded border border-border bg-bg-tertiary/40 px-3 py-2 text-xs text-text-secondary">
                <div className="grid gap-1 sm:grid-cols-2">
                  {memoryStatus.embedding_index_metadata.map((metadata) => (
                    <div key={metadata.index_id} className="min-w-0">
                      <span className="text-text-muted">{metadata.index_id}</span>{" "}
                      <span>{metadata.status}</span>{" "}
                      <span>{metadata.provider}:{metadata.model}</span>{" "}
                      <span>{metadata.dimensions ? `${metadata.dimensions}d` : "dims unknown"}</span>
                      {metadata.status_reason && (
                        <p className="truncate text-[11px] text-warning">{metadata.status_reason}</p>
                      )}
                    </div>
                  ))}
                </div>
              </div>
            ) : null}
            {memoryStatus?.fallback_reason && (
              <p className="rounded border border-warning/30 bg-warning/5 px-2 py-1 text-xs text-warning">
                {memoryStatus.fallback_reason}
              </p>
            )}
            <button
              onClick={handleRunEmbeddingDiagnostics}
              disabled={runningEmbeddingDiagnostics}
              className="inline-flex items-center gap-2 rounded border border-border bg-bg-tertiary px-3 py-2 text-xs text-text hover:bg-border disabled:opacity-50"
            >
              {runningEmbeddingDiagnostics ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <TestTube2 className="h-3.5 w-3.5" />
              )}
              Run embedding diagnostics
            </button>
            {embeddingDiagnostics && (
              <div role="status" className="space-y-2 rounded border border-border bg-bg-tertiary/40 px-3 py-2 text-xs text-text-secondary">
                <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                  <span>Native embedding probe</span>
                  <span
                    className={
                      embeddingDiagnostics.native_fastembed.init_ok &&
                      embeddingDiagnostics.native_fastembed.embed_one_ok
                        ? "text-success"
                        : "text-warning"
                    }
                  >
                    {embeddingDiagnostics.native_fastembed.init_ok &&
                    embeddingDiagnostics.native_fastembed.embed_one_ok
                      ? "Passed"
                      : embeddingDiagnostics.native_fastembed.init_ok ? "Failed" : "Not run"}
                  </span>
                  {embeddingDiagnostics.native_fastembed.dims != null && (
                    <span>
                      {embeddingDiagnostics.native_fastembed.embed_one_ok ? "Dimensions" : "Declared dimensions"}:{" "}
                      {embeddingDiagnostics.native_fastembed.dims}
                    </span>
                  )}
                </div>
                {embeddingDiagnostics.native_fastembed.error && (
                  <p className="break-words text-[11px] text-warning">
                    {embeddingDiagnostics.native_fastembed.error}
                  </p>
                )}
                <p className="text-[11px] text-text-muted">
                  Local Candle model cached: {embeddingDiagnostics.native_fastembed.model_cached ? "yes" : "no"}
                </p>
                <div className="space-y-1 border-t border-border pt-2">
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                    <span>Semantic embedding probe</span>
                    <span className={embeddingDiagnostics.semantic_memory_provider.probe_ok === true
                      ? "text-success"
                      : embeddingDiagnostics.semantic_memory_provider.probe_ok === false ? "text-warning" : "text-text-muted"}>
                      {embeddingDiagnostics.semantic_memory_provider.probe_ok === true
                        ? "Passed"
                        : embeddingDiagnostics.semantic_memory_provider.probe_ok === false ? "Failed" : "Not run"}
                    </span>
                  </div>
                  <p className="break-words">
                    {embeddingDiagnostics.semantic_memory_provider.provider} · {embeddingDiagnostics.semantic_memory_provider.model}
                  </p>
                  <p>
                    {(embeddingDiagnostics.semantic_memory_provider.dimensions ?? embeddingDiagnostics.semantic_memory_provider.dims) != null
                      ? `${embeddingDiagnostics.semantic_memory_provider.probe_ok === true ? "Dimensions" : "Declared dimensions"}: ${embeddingDiagnostics.semantic_memory_provider.dimensions ?? embeddingDiagnostics.semantic_memory_provider.dims}`
                      : "Dimensions unknown"}
                  </p>
                  {embeddingDiagnostics.semantic_memory_provider.probe_ok == null && (
                    <p className="text-[11px] text-text-muted">This semantic provider has not been probed.</p>
                  )}
                  {embeddingDiagnostics.semantic_memory_provider.error && (
                    <p className="break-words text-[11px] text-warning">
                      {embeddingDiagnostics.semantic_memory_provider.error}
                    </p>
                  )}
                </div>
              </div>
            )}
            {profileStatus?.projection_summary && (
              <div className="rounded border border-border bg-bg-tertiary/40 px-3 py-2 text-xs text-text-secondary">
                <div className="grid gap-1 sm:grid-cols-4">
                  <span>Sources {profileStatus.projection_summary.total_sources}</span>
                  <span>Chunks {profileStatus.projection_summary.total_chunks}</span>
                  <span>Healthy {profileStatus.projection_summary.healthy_links}</span>
                  <span>Missing {profileStatus.projection_summary.missing_links}</span>
                </div>
                <div className="mt-1 grid gap-1 sm:grid-cols-3">
                  <span>Skipped {profileStatus.projection_summary.skipped_no_chunks}</span>
                  <span>Failed {profileStatus.projection_summary.failed_sources}</span>
                  <span>Fallback {profileStatus.fallback_allowed ? "on" : "off"}</span>
                </div>
                {profileStatus.blocking_reasons.length > 0 && (
                  <p className="mt-1 text-[11px] text-warning">
                    {profileStatus.blocking_reasons.join(", ")}
                  </p>
                )}
              </div>
            )}
            {profileStatus?.turbo_quant_status && (
              <div className="rounded border border-border bg-bg-tertiary/40 px-3 py-2 text-xs text-text-secondary">
                <div className="grid gap-1 sm:grid-cols-3">
                  <span>Compiled TQ {profileStatus.turbo_quant_status.compiled_turbo_quant ? "yes" : "no"}</span>
                  <span>Runtime TQ {profileStatus.turbo_quant_status.runtime_turbo_quant_enabled ? "on" : "off"}</span>
                  <span>Exact rerank {profileStatus.turbo_quant_status.exact_rerank ? "yes" : "no"}</span>
                </div>
                <p className="mt-1 truncate text-[11px] text-text-muted">
                  {profileStatus.turbo_quant_status.vector_artifact_manifest_digest || "No vector artifact digest"}
                </p>
              </div>
            )}
            <div className="grid gap-2 sm:grid-cols-3">
              {[
                ["gloss-local", "Gloss local", true],
                ["semantic-memory-safe", "Semantic memory (safe)", semanticPreviewSelectable],
              ].map(([profile, label, enabled]) => (
                <button
                  key={String(profile)}
                  onClick={() => handleMemoryProfile(String(profile))}
                  disabled={!enabled || repairingMemoryProfile !== null}
                  className="inline-flex items-center justify-center gap-1 rounded border border-border bg-bg-tertiary px-2 py-1.5 text-xs text-text-secondary hover:border-accent hover:text-text disabled:cursor-not-allowed disabled:opacity-50"
                >
                  <Database className="h-3.5 w-3.5" />
                  {repairingMemoryProfile === profile ? "Repairing memory..." : label}
                </button>
              ))}
            </div>
            <div className="grid gap-2 sm:grid-cols-2">
              <button
                onClick={() => handleMemoryProfile(turboQuant?.available ? "semantic-memory-turbo-quant-strict" : "semantic-memory-strict")}
                disabled={!activeNotebookId || !semanticPreviewSelectable || repairingMemoryProfile !== null}
                className="inline-flex items-center justify-center gap-1 rounded border border-border bg-bg-tertiary px-2 py-1.5 text-xs text-text-secondary hover:border-accent hover:text-text disabled:cursor-not-allowed disabled:opacity-50"
              >
                <ShieldCheck className="h-3.5 w-3.5" />
                {repairingMemoryProfile?.includes("strict")
                  ? "Repairing and proving..."
                  : `Strict retrieval ${turboQuant?.available ? "with TurboQuant proof" : ""}`}
              </button>
            </div>
            <select
              value={settings["memory_backend"] || "gloss-local"}
              onChange={(e) => handleSelectMemoryBackend(e.target.value)}
              className="w-full rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text focus:border-accent focus:outline-none"
            >
              <option value="gloss-local">Gloss local</option>
              <option value="semantic-memory-preview" disabled={!semanticPreviewSelectable}>
                semantic-memory preview
                {semanticPreviewSelectable ? "" : ` (${semanticPreview?.unavailable_reason || "unavailable"})`}
              </option>
            </select>
            <label className="flex items-center gap-2 text-xs text-text-secondary">
              <input
                type="checkbox"
                checked={(settings["memory_backend_fallback"] || "true") !== "false"}
                readOnly
                disabled
                className="accent-accent"
              />
              Fallback to Gloss local when preview retrieval fails
            </label>
            <label className="flex items-center gap-2 text-xs text-text-secondary">
              <input
                type="checkbox"
                checked={(settings["semantic_memory_auto_project"] || "false") === "true"}
                readOnly
                disabled
                className="accent-accent"
              />
              Auto-project imports into semantic-memory
            </label>
            <label className="flex items-center gap-2 text-xs text-text-secondary">
              <input
                type="checkbox"
                checked={
                  (settings["semantic_memory_turbo_quant_require_fresh_artifacts"] || "true") !==
                  "false"
                }
                readOnly
                disabled
                className="accent-accent"
              />
              Require fresh TurboQuant artifact evidence
            </label>
            <label className="flex items-center gap-2 text-xs text-text-secondary">
              <input
                type="checkbox"
                checked={
                  (settings["semantic_memory_provekv_pool_candidates_enabled"] || "false") ===
                  "true"
                }
                onChange={(e) =>
                  updateSetting(
                    "semantic_memory_provekv_pool_candidates_enabled",
                    e.target.checked ? "true" : "false"
                  ).catch(() => {})
                }
                disabled={!turboQuant?.available}
                className="accent-accent"
              />
              Use proveKV pool candidates; exact f32 rerank stays mandatory
            </label>
            <div className="rounded border border-border bg-bg-tertiary/40 px-3 py-2">
              <div className="mb-1 flex items-center gap-1.5 text-xs font-medium text-text">
                <Cpu className="h-3.5 w-3.5 text-accent" />
                Embedding backend
              </div>
              <select
                value={embeddingProvider}
                disabled={savingEmbedding}
                onChange={(e) =>
                  editEmbedding(setEmbeddingProvider, e.target.value)
                }
                aria-label="Embedding backend"
                className="w-full rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text focus:border-accent focus:outline-none"
              >
                <option value="fastembed">
                  Built-in CPU embedder (model download required)
                </option>
                <option value="ollama">Ollama (external server)</option>
              </select>
              <p className="mt-1 text-[11px] text-text-muted">
                Gloss uses exactly the selected embedding backend. The built-in CPU model is nomic-embed-text-v1.5; Ollama uses the server and model below.
              </p>
            </div>
            <label className="flex items-center gap-2 text-xs text-text-secondary">
              <input
                type="checkbox"
                checked={downloadConsent}
                disabled={savingEmbedding}
                onChange={(e) =>
                  { setDownloadConsent(e.target.checked); setEmbeddingDirty(true); }
                }
                className="accent-accent"
              />
              Automatically download the embedding model on first use (~550MB)
            </label>
            <div className="flex flex-wrap items-center gap-2">
              <button
                onClick={handleReindexSemanticMemoryNotebook}
                disabled={
                  !activeNotebookId ||
                  !semanticPreview?.active ||
                  reindexingSemanticMemory
                }
                className="inline-flex items-center gap-1 rounded border border-border bg-bg-tertiary px-2 py-1.5 text-xs text-text-secondary hover:border-accent hover:text-text disabled:cursor-not-allowed disabled:opacity-50"
              >
                {reindexingSemanticMemory ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <RefreshCw className="h-3.5 w-3.5" />
                )}
                Run projection backfill
              </button>
              <button
                onClick={handleRebuildTurboQuantArtifacts}
                disabled={
                  !activeNotebookId ||
                  !turboQuant?.active ||
                  rebuildingTurboQuant
                }
                className="inline-flex items-center gap-1 rounded border border-border bg-bg-tertiary px-2 py-1.5 text-xs text-text-secondary hover:border-accent hover:text-text disabled:cursor-not-allowed disabled:opacity-50"
              >
                {rebuildingTurboQuant ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <Database className="h-3.5 w-3.5" />
                )}
                Rebuild TurboQuant artifacts
              </button>
              <button
                onClick={handleRunRetrievalProbe}
                disabled={!activeNotebookId || runningRetrievalProbe}
                className="inline-flex items-center gap-1 rounded border border-border bg-bg-tertiary px-2 py-1.5 text-xs text-text-secondary hover:border-accent hover:text-text disabled:cursor-not-allowed disabled:opacity-50"
              >
                {runningRetrievalProbe ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <TestTube2 className="h-3.5 w-3.5" />
                )}
                Run retrieval probe
              </button>
              <button
                onClick={refreshMemoryEvidence}
                className="inline-flex items-center gap-1 rounded border border-border bg-bg-tertiary px-2 py-1.5 text-xs text-text-secondary hover:border-accent hover:text-text"
              >
                <RefreshCw className="h-3.5 w-3.5" />
                Refresh evidence
              </button>
            </div>
            <div className="grid gap-2 sm:grid-cols-2">
              <div className="relative">
                <input
                  value={embeddingUrl}
                  onChange={(e) => editEmbedding(setEmbeddingUrl, e.target.value)}
                  className="rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text focus:border-accent focus:outline-none w-full"
                  disabled={savingEmbedding || embeddingProvider !== "ollama"}
                  aria-label="Embedding URL"
                />
                {(() => {
                  const urlClass = providerUrlClass(embeddingUrl);
                  if (urlClass === "lan" || urlClass === "remote" || urlClass === "cloud_https") {
                    return (
                      <p className="text-xs text-yellow-400 mt-1">
                        ⚠ Non-loopback embedding URL ({urlClass}) — ensure provider authority is explicit.
                      </p>
                    );
                  }
                  return null;
                })()}
              </div>
              <input
                value={embeddingModel}
                onChange={(e) => editEmbedding(setEmbeddingModel, e.target.value)}
                className="rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text focus:border-accent focus:outline-none"
                disabled={savingEmbedding || embeddingProvider !== "ollama"}
                aria-label="Embedding model"
              />
              <input
                type="number"
                value={embeddingTimeout}
                disabled={savingEmbedding || embeddingProvider !== "ollama"}
                onChange={(e) => editEmbeddingTimeout(e.target.value)}
                className="rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text focus:border-accent focus:outline-none"
                min="2" max="300"
                aria-label="Embedding timeout seconds"
              />
              <input
                type="number"
                min={minimumSearchTimeoutMs} max="305000"
                value={searchTimeout}
                disabled={savingEmbedding}
                onChange={(e) => editEmbedding(setSearchTimeout, e.target.value)}
                className="rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text focus:border-accent focus:outline-none"
                aria-label="Search timeout milliseconds"
              />
              <input
                type="number"
                min="100"
                max="3000"
                value={chunkTargetTokens}
                disabled={savingEmbedding}
                onChange={(e) => editEmbedding(setChunkTargetTokens, e.target.value)}
                className="rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text focus:border-accent focus:outline-none"
                aria-label="Chunk target tokens"
              />
            </div>
            <button onClick={handleApplyEmbedding} disabled={!embeddingDirty || savingEmbedding} className="rounded bg-accent px-3 py-2 text-sm text-white disabled:opacity-40">{savingEmbedding ? "Saving…" : "Apply embedding and ingestion settings"}</button>
            {embeddingDirty && <p className="text-xs text-warning">Unsaved changes. Apply before rebuilding or importing sources.</p>}
            {embeddingSaveError && <p role="alert" className="text-xs text-error">{embeddingSaveError}</p>}
          </SettingsSection>

          <SettingsSection title="Sources & Ingestion" icon={<BookOpen className="h-4 w-4" />}>
            <FeatureStatusGrid flags={sections["Sources & Ingestion"] || []} />
          </SettingsSection>

          <SettingsSection title="Summaries" icon={<BookOpen className="h-4 w-4" />}>
            <FeatureStatusGrid flags={sections["Summaries"] || []} />
            <p className="text-xs text-text-muted">Background summaries use Ollama. Select an installed model or use an Ollama chat model.</p>
            {!settings.summary_model && configuredProviderId !== "ollama" && <p role="alert" className="text-xs text-warning">Choose an Ollama summary model; the current chat provider cannot run background summaries.</p>}
            <select
              value={settings["summary_model"] || ""}
              onChange={(e) => { void updateSetting("summary_model", e.target.value).catch(() => {}); }}
              aria-label="summary model"
              className="w-full rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text focus:border-accent focus:outline-none"
            >
              <option value="" disabled={configuredProviderId !== "ollama"}>Same as chat model ({activeModel}){configuredProviderId !== "ollama" ? " — requires Ollama" : ""}</option>
              {settings.summary_model && !summaryModels.some(model => model.id === settings.summary_model) && <option value={settings.summary_model} disabled>{settings.summary_model} — unavailable Ollama model</option>}
              {summaryModels.map((model) => (
                <option key={model.provider_id + ":" + model.id} value={model.id}>
                  {model.display_name} · Ollama
                  {model.parameter_size ? ` (${model.parameter_size})` : ""}
                </option>
              ))}
            </select>
          </SettingsSection>

          <SettingsSection title="Vision & Media" icon={<Image className="h-4 w-4" />}>
            <FeatureStatusGrid flags={sections["Vision & Media"] || []} />
            {!settings.vision_model && (configuredProviderId !== "ollama" || !visionModels.some(model => model.id === activeModel)) && <p role="alert" className="text-xs text-warning">Choose an installed Ollama vision model before importing images or video.</p>}
            <select
              value={settings["vision_model"] || ""}
              onChange={(e) => { void updateSetting("vision_model", e.target.value).catch(() => {}); }}
              aria-label="vision model"
              className="w-full rounded border border-border bg-bg-tertiary px-2 py-1.5 text-sm text-text focus:border-accent focus:outline-none"
            >
              <option value="" disabled={configuredProviderId !== "ollama" || !visionModels.some(model => model.id === activeModel)}>Same as chat model ({activeModel}){configuredProviderId !== "ollama" || !visionModels.some(model => model.id === activeModel) ? " — requires an Ollama vision model" : ""}</option>
              {settings.vision_model && !visionModels.some(model => model.id === settings.vision_model) && <option value={settings.vision_model} disabled>{settings.vision_model} — unavailable vision model</option>}
              {visionModels.map((model) => (
                <option key={model.provider_id + ":" + model.id} value={model.id}>
                  {model.display_name} · Ollama
                  {model.parameter_size ? ` (${model.parameter_size})` : ""}
                </option>
              ))}
            </select>
          </SettingsSection>

          <SettingsSection title="External Tools" icon={<Wrench className="h-4 w-4" />}>
            <FeatureStatusGrid flags={sections["External Tools"] || []} />
            <ToolStatus name="ffmpeg" ready={externalTools["ffmpeg"]?.available ?? false} />
            <ToolStatus name="ffprobe" ready={externalTools["ffprobe"]?.available ?? false} />
          </SettingsSection>

          <SettingsSection title="Diagnostics" icon={<TestTube2 className="h-4 w-4" />}>
            <FeatureStatusGrid flags={sections["Diagnostics"] || []} />
            <div className="space-y-3 rounded border border-border bg-bg-tertiary/40 p-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="min-w-0">
                  <p className="text-xs font-medium text-text">Database doctor</p>
                  <p className="truncate text-[11px] text-text-muted">
                    {dbDoctorReceipt
                      ? `${dbDoctorReceipt.schema} ${dbDoctorReceipt.receipt_id}`
                      : "Check first; repair writes provenance receipts only for material fixes."}
                  </p>
                </div>
                <div className="flex shrink-0 gap-2">
                  <button
                    onClick={handleCheckDatabaseDoctor}
                    disabled={runningDbDoctor !== null}
                    className="inline-flex items-center gap-1 rounded border border-border bg-bg-tertiary px-2 py-1.5 text-xs text-text-secondary hover:border-accent hover:text-text disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    {runningDbDoctor === "check" ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <TestTube2 className="h-3.5 w-3.5" />
                    )}
                    Check
                  </button>
                  <button
                    onClick={handleRepairDatabaseDoctor}
                    disabled={runningDbDoctor !== null}
                    className="inline-flex items-center gap-1 rounded border border-warning/40 bg-warning/10 px-2 py-1.5 text-xs text-warning hover:border-warning disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    {runningDbDoctor === "repair" ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <Wrench className="h-3.5 w-3.5" />
                    )}
                    Repair
                  </button>
                </div>
              </div>
              {dbDoctorReceipt && (
                <div className="grid gap-2 sm:grid-cols-4">
                  <HealthCard
                    title="Notebooks"
                    status={String(dbDoctorReceipt.notebooks_checked)}
                    detail={dbDoctorReceipt.repair ? "repair mode" : "check mode"}
                    tone="neutral"
                  />
                  <HealthCard
                    title="Findings"
                    status={String(dbDoctorReceipt.findings.length)}
                    detail={
                      dbDoctorReceipt.findings[0]?.code || "No database findings"
                    }
                    tone={
                      dbDoctorReceipt.findings.some((finding) => finding.severity === "error")
                        ? "error"
                        : dbDoctorReceipt.findings.length > 0
                          ? "warning"
                          : "success"
                    }
                  />
                  <HealthCard
                    title="Source counts"
                    status={String(dbDoctorReceipt.repaired_source_count_mismatches)}
                    detail="source-count drift repairs"
                    tone={dbDoctorReceipt.repaired_source_count_mismatches > 0 ? "warning" : "success"}
                  />
                  <HealthCard
                    title="Orphans"
                    status={String(dbDoctorReceipt.repaired_orphan_rows)}
                    detail="auxiliary rows repaired"
                    tone={dbDoctorReceipt.repaired_orphan_rows > 0 ? "warning" : "success"}
                  />
                  <HealthCard
                    title="Failed imports"
                    status={String(dbDoctorReceipt.failed_import_sources)}
                    detail={`${dbDoctorReceipt.quarantined_failed_import_sources} quarantined`}
                    tone={dbDoctorReceipt.failed_import_sources > 0 ? "warning" : "success"}
                  />
                  <HealthCard
                    title="Queue jobs"
                    status={String(dbDoctorReceipt.queue_jobs_checked)}
                    detail={`${dbDoctorReceipt.repaired_stale_queue_jobs}/${dbDoctorReceipt.stale_queue_jobs} stale repaired`}
                    tone={dbDoctorReceipt.stale_queue_jobs > 0 ? "warning" : "success"}
                  />
                </div>
              )}
              {dbDoctorReceipt?.findings.length ? (
                <div className="max-h-32 space-y-1 overflow-y-auto rounded border border-border bg-bg-secondary/70 p-2">
                  {dbDoctorReceipt.findings.slice(0, 8).map((finding, index) => (
                    <div key={`${finding.notebook_id}:${finding.code}:${index}`} className="text-[11px] text-text-secondary">
                      <span className="font-medium text-text">{finding.code}</span>{" "}
                      <span className="text-text-muted">x{finding.count}</span>{" "}
                      <span className={finding.repaired ? "text-success" : "text-warning"}>
                        {finding.repaired ? "repaired" : finding.severity}
                      </span>
                    </div>
                  ))}
                </div>
              ) : null}
            </div>
          </SettingsSection>

          <SettingsSection title="Experimental Features" icon={<ShieldCheck className="h-4 w-4" />}>
            {experimentalMaster && (
              <p className="text-xs text-text-muted">Experimental switches are unavailable until their controls are implemented. Memory capabilities included in this build are listed above.</p>
            )}
            {[semanticPreview, turboQuant, ...(sections["Experimental Features"] || [])]
              .filter((flag): flag is FeatureFlagStatus => Boolean(flag))
              .filter((flag, index, flags) => flags.findIndex((item) => item.id === flag.id) === index)
              .filter((flag) => flag.id !== EXPERIMENTAL_FEATURES_ENABLED)
              .map((flag) => (
                <FeatureToggleRow key={flag.id} flag={flag} mutable={flag.available && flag.requires_experimental} onToggle={handleFeatureToggle} />
              ))}
          </SettingsSection>

          <SettingsSection title="Release / Validation" icon={<ShieldCheck className="h-4 w-4" />}>
            {(sections["Release / Validation"] || []).map((flag) => (
              <FeatureToggleRow key={flag.id} flag={flag} mutable={flag.available} onToggle={handleFeatureToggle} />
            ))}
          </SettingsSection>
        </div>
      </div>
    </div>
  );
}

function FeatureStatusGrid({ flags }: { flags: FeatureFlagStatus[] }) {
  if (flags.length === 0) {
    return (
      <p className="rounded border border-border bg-bg-tertiary/40 px-3 py-2 text-xs text-text-muted">
        No backend feature flags registered for this section.
      </p>
    );
  }
  return (
    <div className="grid gap-2 sm:grid-cols-2">
      {flags.map((flag) => (
        <HealthCard
          key={flag.id}
          title={flag.label}
          status={flag.active ? "active" : flag.enabled ? "enabled" : "off"}
          detail={flag.unavailable_reason || (flag.stable ? "Release default surface" : "Experimental surface")}
          tone={flag.active ? "success" : flag.available ? "neutral" : "warning"}
        />
      ))}
    </div>
  );
}

function ToolStatus({ name, ready }: { name: string; ready?: boolean }) {
  return (
    <div className="flex items-center gap-2 text-xs">
      {ready ? <Check className="h-3.5 w-3.5 text-success" /> : <AlertCircle className="h-3.5 w-3.5 text-warning" />}
      <span className="text-text">{name}</span>
      <span className="text-text-muted">{ready ? "Installed" : "Not found"}</span>
    </div>
  );
}

function HealthCard({
  title,
  status,
  detail,
  tone,
}: {
  title: string;
  status: string;
  detail: string;
  tone: "success" | "warning" | "error" | "neutral";
}) {
  const toneClass =
    tone === "success"
      ? "border-success/30 bg-success/5"
      : tone === "warning"
        ? "border-warning/30 bg-warning/5"
        : tone === "error"
          ? "border-error/30 bg-error/5"
          : "border-border bg-bg-tertiary";
  return (
    <div className={`rounded border px-3 py-2 ${toneClass}`}>
      <p className="text-[10px] uppercase tracking-wide text-text-muted">{title}</p>
      <p className="truncate text-xs font-medium text-text">{status}</p>
      <p className="mt-1 line-clamp-2 text-[11px] text-text-secondary">{detail}</p>
    </div>
  );
}
