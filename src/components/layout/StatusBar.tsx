import { findSelectedModel, useSettingsStore } from "../../stores/settingsStore";
import { useSourceStore } from "../../stores/sourceStore";
import { useNotebookStore } from "../../stores/notebookStore";
import { useToastStore } from "../../stores/toastStore";
import { onEmbeddingModelStatus } from "../../lib/events";
import * as api from "../../lib/tauri";
import {
  Wifi,
  WifiOff,
  Database,
  AlertTriangle,
  Pause,
  Play,
  Loader2,
  Sparkles,
} from "lucide-react";
import { useState, useEffect, useCallback } from "react";
import { useHealthStore } from "../../stores/healthStore";
import type { EmbeddingModelPayload } from "../../lib/types";

export function StatusBar() {
  const activeModel = useSettingsStore((s) => s.activeModel);
  const models = useSettingsStore((s) => s.models);
  const settings = useSettingsStore((s) => s.settings);
  const stats = useSourceStore((s) => s.stats);
  const activeNotebookId = useNotebookStore((s) => s.activeNotebookId);
  const chatConnected = useHealthStore((s) => s.chatConnected);
  const backgroundConnected = useHealthStore((s) => s.backgroundConnected);
  const [embeddingStatus, setEmbeddingStatus] = useState<EmbeddingModelPayload | null>(null);
  const queueStatus = useHealthStore((s) => s.queueStatus);
  const memoryStatus = useHealthStore((s) => s.memoryStatus);
  const memoryState = useHealthStore((s) => s.memoryState);
  const memoryError = useHealthStore((s) => s.memoryError);
  const profileStatus = useHealthStore((s) => s.profileStatus);
  const startHealthPolling = useHealthStore((s) => s.startPolling);
  const stopHealthPolling = useHealthStore((s) => s.stopPolling);
  const [generating, setGenerating] = useState(false);
  const [healthOpen, setHealthOpen] = useState(false);
  const selectedProviderId = settings["default_provider"] || null;
  const activeModelRecord = findSelectedModel(models, selectedProviderId, activeModel);
  const activeProviderId = selectedProviderId;
  const selectedModelPresent = Boolean(activeModelRecord);
  const selectedModelAvailable = Boolean(
    activeModelRecord && activeModelRecord.available && !activeModelRecord.stale,
  );
  const selectedModelIssue = !selectedModelPresent
    ? "Selected model missing"
    : !selectedModelAvailable
      ? activeModelRecord?.last_error || "Selected model unavailable"
      : null;
  // A saved URL/model/profile change invalidates prior health even when the
  // provider ID stays the same. Cleanup advances the health store's epoch.
  useEffect(() => {
    startHealthPolling(activeNotebookId, activeProviderId);
    return stopHealthPolling;
  }, [activeNotebookId, activeProviderId, settings, startHealthPolling, stopHealthPolling]);

  // Listen for embedding model status events
  useEffect(() => {
    const unlisten = onEmbeddingModelStatus((payload) => {
      // Native initialization and failure events also carry useful reasons.
      // Only a ready event clears the last non-ready state.
      setEmbeddingStatus(payload.state === "ready" ? null : { ...payload, message: payload.message.slice(0, 500) });
    });
    return () => {
      unlisten.then((fn) => fn());
    };
  }, []);

  const handleTogglePause = useCallback(async () => {
    try {
      if (queueStatus?.paused) {
        await api.resumeSummaries();
      } else {
        await api.pauseSummaries();
      }
      const status = await api.getQueueStatus();
      useHealthStore.setState({ queueStatus: status });
    } catch (e) {
      console.warn("Failed to toggle summary pause:", e);
    }
  }, [queueStatus]);

  const handleGenerate = useCallback(async () => {
    if (!activeNotebookId || generating) return;
    setGenerating(true);
    try {
      const result = await api.regenerateMissingSummaries(activeNotebookId);
      if (result.queued === 0 && result.diagnostics.length > 0) {
        useToastStore.getState().addToast({
          type: "error",
          title: "Summary Queue Blocked",
          message: result.diagnostics.join(" "),
          duration: 6000,
        });
      }
      // Refresh queue status immediately
      const status = await api.getQueueStatus();
      useHealthStore.setState({ queueStatus: status });
    } catch (e) {
      console.warn("Failed to generate summaries:", e);
    } finally {
      setGenerating(false);
    }
  }, [activeNotebookId, generating]);

  const pendingCount = queueStatus
    ? queueStatus.pending + queueStatus.processing
    : 0;
  const gateOwnerLabel = queueStatus?.gate_owners.length
    ? queueStatus.gate_owners
        .map((owner) => `${owner.gate}: ${owner.owner} (${owner.detail})`)
        .join(", ")
    : null;
  const missingSummaries = stats?.missing_summaries ?? 0;
  const isProcessing = pendingCount > 0;
  const isPaused = queueStatus?.paused ?? false;
  const isManualMode = queueStatus?.mode === "manual" || isPaused;
  const needsSummaries = !isProcessing && missingSummaries > 0;
  const summaryBackendReady = queueStatus?.summary_backend.ready ?? false;
  const canGenerate = needsSummaries && summaryBackendReady && backgroundConnected === true;
  const summaryDiagnostic = queueStatus?.summary_backend.diagnostic ?? null;
  const memoryBackendLabel = memoryStatus
    ? `${memoryStatus.backend_used !== memoryStatus.active_backend
      ? `${memoryStatus.backend_used} fallback`
      : memoryStatus.active_backend}${memoryStatus.available ? "" : " (unavailable)"}`
    : `${memoryState === "unavailable" ? "unavailable" : "checking"} (requested ${settings["memory_backend"] || "unknown"})`;
  const memoryTooltip =
    memoryError ||
    memoryStatus?.fallback_reason ||
    memoryStatus?.diagnostic ||
    memoryStatus?.semantic_memory_path ||
    undefined;
  const backgroundStatus = !queueStatus || backgroundConnected === null
    ? "Not checked"
    : !summaryBackendReady
    ? "Config error"
    : backgroundConnected
      ? "Ready"
      : "Disconnected";
  const summaryModelLabel = queueStatus?.summary_backend.model ?? "Not configured";

  const providerLabel = activeProviderId
    ? chatConnected === null ? "Provider not checked" : chatConnected
      ? "Provider reachable"
      : "Provider unreachable"
    : "Provider unknown";
  const memoryWarn = !memoryStatus || memoryStatus.degraded || !memoryStatus.available;

  return (
    <footer className="gloss-statusbar gloss-mono flex shrink-0 flex-wrap items-center gap-x-1 gap-y-0.5 px-2 py-0.5 text-[10.5px] text-text-muted">
      <div className="gloss-status-item" title={activeProviderId ? `Chat provider: ${activeProviderId}` : undefined}>
        {chatConnected ? (
          <Wifi className="h-3 w-3 text-success" />
        ) : chatConnected === false ? (
          <WifiOff className="h-3 w-3 text-error" />
        ) : <Loader2 className="h-3 w-3 text-text-muted" />}
        <span className={chatConnected === false ? "text-error" : undefined}>{providerLabel}</span>
      </div>
      <div className="gloss-status-item hidden xl:inline-flex">
        <span>Chat provider: {activeProviderId ?? "unknown"}</span>
      </div>
      <div
        className={`gloss-status-item min-w-0 ${selectedModelAvailable ? "" : "text-warning"}`}
        title={selectedModelIssue ?? undefined}
      >
        {!selectedModelAvailable && <AlertTriangle className="h-3 w-3 shrink-0 text-warning" />}
        <span className="truncate">
          Chat model: {activeModel}
          {selectedModelIssue ? ` (${selectedModelIssue})` : ""}
        </span>
      </div>
      <button
        type="button"
        onClick={() => setHealthOpen((open) => !open)}
        className="gloss-status-item relative"
        title={memoryTooltip}
        aria-label="Health status"
        aria-expanded={healthOpen}
      >
        {memoryState === "checking" ? (
          <Loader2 className="h-3 w-3 animate-spin" />
        ) : memoryWarn ? (
          <AlertTriangle className="h-3 w-3 text-warning" />
        ) : (
          <Database className="h-3 w-3" />
        )}
        <span>
          Memory: {memoryBackendLabel}
          {memoryStatus?.index_sync_status &&
            memoryStatus.index_sync_status !== "unknown" &&
            ` (${memoryStatus.index_sync_status})`}
        </span>
        {healthOpen && (
          <div className="gloss-modal absolute bottom-8 left-0 z-40 w-[22rem] cursor-default p-3.5 text-left font-sans text-xs" onClick={(event) => event.stopPropagation()}>
            <div className="mb-2.5 flex items-center justify-between">
              <span className="text-[13px] font-semibold text-text">Retrieval health</span>
              <span className={`gloss-chip ${memoryWarn ? "gloss-chip-warn" : "gloss-chip-ok"}`}>{memoryWarn ? "attention" : "healthy"}</span>
            </div>
            <div className="space-y-1 text-text-secondary">
              <HealthLine label="Status read" value={memoryState} />
              {memoryError && <HealthLine label="Read error" value={memoryError} />}
              <HealthLine label="Backend requested" value={memoryStatus?.active_backend ?? settings["memory_backend"] ?? "unknown"} />
              <HealthLine label="Backend used" value={memoryStatus?.backend_used ?? "unknown"} />
              <HealthLine label="Default backend" value={memoryStatus?.default_backend ?? "unknown"} />
              <HealthLine label="Availability" value={memoryStatus ? memoryStatus.available ? "available" : "unavailable" : "unknown"} />
              <HealthLine label="Fallback" value={memoryStatus ? memoryStatus.fallback_reason ?? (memoryStatus.backend_used !== memoryStatus.active_backend ? "reason not reported" : "none") : "unknown"} />
              <HealthLine label="Fallback code" value={memoryStatus ? memoryStatus.fallback_reason_code ?? "none" : "unknown"} />
              <HealthLine label="Index state" value={memoryStatus?.index_sync_status ?? "unknown"} />
              {memoryStatus?.embedding_index_metadata?.map((metadata) => (
                <HealthLine
                  key={metadata.index_id}
                  label={metadata.index_id}
                  value={`${metadata.status} ${metadata.provider}:${metadata.model}${metadata.dimensions ? ` (${metadata.dimensions}d)` : ""}`}
                />
              ))}
              <HealthLine label="Sources" value={`${stats?.source_count ?? 0}`} />
              <HealthLine label="Preview feature" value={memoryStatus ? memoryStatus.semantic_memory_feature_enabled ? "enabled" : "disabled" : "unknown"} />
              <HealthLine label="Preview availability" value={memoryStatus ? memoryStatus.semantic_memory_available ? "available" : "not active" : "unknown"} />
              <HealthLine label="Compiled semantic" value={profileStatus ? profileStatus.compiled_semantic_memory ? "yes" : "no" : "unknown"} />
              <HealthLine label="Compiled TQ" value={profileStatus ? profileStatus.compiled_turbo_quant ? "yes" : "no" : "unknown"} />
              <HealthLine
                label="Projection"
                value={
                  profileStatus?.projection_summary
                    ? `${profileStatus.projection_summary.projected_chunks}/${profileStatus.projection_summary.total_chunks} chunks`
                    : "unknown"
                }
              />
              <HealthLine
                label="TQ proof"
                value={
                  profileStatus?.turbo_quant_status?.exact_rerank
                    ? `exact ${profileStatus.turbo_quant_status.exact_rerank_count}`
                    : "not proven"
                }
              />
              {memoryStatus?.degradation_markers.length ? (
                <HealthLine label="Degraded" value={memoryStatus.degradation_markers.join(", ")} />
              ) : (
                <HealthLine label="Degraded" value={memoryStatus ? memoryStatus.degraded ? "yes" : "no" : "unknown"} />
              )}
            </div>
          </div>
        )}
      </button>
      <div
        className="gloss-status-item"
        title={summaryDiagnostic || summaryModelLabel}
      >
        {!summaryBackendReady ? (
          <AlertTriangle className="h-3 w-3 text-warning" />
        ) : backgroundConnected ? (
          <Wifi className="h-3 w-3 text-success" />
        ) : (
          <WifiOff className="h-3 w-3 text-error" />
        )}
        <span>Background: {backgroundStatus}</span>
      </div>

      {embeddingStatus && (
        <div className="gloss-status-item min-w-0 max-w-[42ch] text-warning" title={embeddingStatus.message}>
          <AlertTriangle className="h-3 w-3 shrink-0" />
          <span className="truncate">Embedding {embeddingStatus.state}: {embeddingStatus.message}</span>
        </div>
      )}

      {gateOwnerLabel && (
        <div className="gloss-status-item min-w-0 max-w-[36ch] text-text-muted" title={gateOwnerLabel}>
          <span className="truncate">Runtime: {gateOwnerLabel}</span>
        </div>
      )}

      {/* Summary queue status — always visible */}
      <div className="gloss-status-item">
        {isPaused ? (
          <Pause className="h-3 w-3 text-warning" />
        ) : isProcessing ? (
          <Loader2 className="h-3 w-3 animate-spin text-accent" />
        ) : needsSummaries ? (
          <Sparkles className="h-3 w-3 text-warning" />
        ) : null}

        <span
          className={
            isPaused
              ? "text-warning"
              : isProcessing
                ? "text-accent"
                : needsSummaries
                  ? "text-warning"
                  : "text-text-muted"
          }
        >
          {isManualMode
            ? missingSummaries > 0
              ? `Manual - ${missingSummaries} need ${missingSummaries === 1 ? "summary" : "summaries"}`
              : `Manual${pendingCount > 0 ? ` (${pendingCount} queued)` : ""}`
            : isProcessing
              ? `${pendingCount} ${pendingCount === 1 ? "summary" : "summaries"} running`
              : needsSummaries
                ? `${missingSummaries} need ${missingSummaries === 1 ? "summary" : "summaries"}`
                : "Idle"}
        </span>

        {needsSummaries && (
          <button
            onClick={handleGenerate}
            disabled={!canGenerate || generating}
            className="rounded bg-accent/20 px-1.5 py-0.5 text-accent hover:bg-accent/30 disabled:opacity-50"
            title={canGenerate ? "Generate missing summaries" : summaryDiagnostic || "Background summary backend is not ready"}
          >
            {generating ? "Queuing..." : "Generate"}
          </button>
        )}

        <button
          onClick={handleTogglePause}
          className="rounded p-0.5 text-text-muted hover:bg-bg-tertiary hover:text-text"
          title={isPaused ? "Switch to automatic summaries" : "Switch to manual summary mode"}
          aria-label={isPaused ? "Switch to automatic summaries" : "Switch to manual summary mode"}
        >
          {isPaused ? (
            <Play className="h-3 w-3" />
          ) : (
            <Pause className="h-3 w-3" />
          )}
        </button>
      </div>

      {stats && (
        <div className="gloss-status-item ml-auto">
          <Database className="h-3 w-3" />
          <span>
            {stats.source_count} sources
            {stats.chunk_count > 0 && ` · ${stats.chunk_count} chunks`}
            {stats.total_words > 0 &&
              ` · ${stats.total_words.toLocaleString()} words`}
          </span>
          {stats.error_count > 0 && (
            <span className="flex items-center gap-0.5 text-error">
              <AlertTriangle className="h-3 w-3" />
              {stats.error_count} {stats.error_count === 1 ? "error" : "errors"}
            </span>
          )}
        </div>
      )}
    </footer>
  );
}

function HealthLine({ label, value }: { label: string; value: string }) {
  return (
    <div className="grid grid-cols-[8rem_1fr] gap-2">
      <span className="text-text-muted">{label}</span>
      <span className="gloss-mono break-words text-[11px] text-text-secondary">{value}</span>
    </div>
  );
}
