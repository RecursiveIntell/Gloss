import { useEffect, useRef, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { NotebookSidebar } from "./components/notebooks/NotebookSidebar";
import { PanelLayout } from "./components/layout/PanelLayout";
import { StatusBar } from "./components/layout/StatusBar";
import { ToastContainer } from "./components/layout/ToastContainer";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { CommandPalette } from "./components/CommandPalette";
import { EmptyStateOnboarding } from "./components/EmptyStateOnboarding";
import { SettingsDialog } from "./components/settings/SettingsDialog";
import { useNotebookStore, readActiveNotebookId } from "./stores/notebookStore";
import { findSelectedModel, useSettingsStore } from "./stores/settingsStore";
import { useChatStore } from "./stores/chatStore";
import { useToastStore } from "./stores/toastStore";
import { useUiStore } from "./stores/uiStore";
import { useSourceStore } from "./stores/sourceStore";
import * as api from "./lib/tauri";
import { onChatStreamEvent, onSourceStatus, onSourcesBatchCreated, onBatchIngestionComplete, onJobCompleted, onFileDrop } from "./lib/events";
import { BookOpen, Database, Moon, Search, Sparkles, Sun, Upload } from "lucide-react";

const SAMPLE_NOTEBOOK_SOURCES = [
  {
    title: "Welcome to Gloss",
    text: "Gloss is a local-first notebook for chat, sources, and notes. Start by asking questions about your files and watching references stay grounded in imported sources.",
  },
  {
    title: "Get started with sources",
    text: "Drop notes, PDFs, markdown, or URLs in Sources. Then switch source scope in chat (All / Selected) to compare context-heavy and focused answers.",
  },
  {
    title: "Try notes and studio",
    text: "Use Notes to pin useful answers and Studio to generate structured outputs. This project keeps everything tied to your current notebook by default.",
  },
] as const;

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  return ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName) || target.isContentEditable;
}

function isMacLikePlatform(): boolean {
  return /Mac|iPad|iPhone|iPod/.test(navigator.platform);
}

export function App() {
  const { notebooks, activeNotebookId, loadNotebooks, setActive, createNotebook } = useNotebookStore();
  const { activeModel, models, settings, loadProviders, ensureModelsReady, loadFeatureFlags } = useSettingsStore();
  const stats = useSourceStore((s) => s.stats);
  const addToast = useToastStore((s) => s.addToast);
  const { commandPaletteOpen, setCommandPaletteOpen, toggleCommandPaletteOpen, toggleTheme, settingsOpen, setSettingsOpen, requestLayout } = useUiStore();
  const [dropActive, setDropActive] = useState(false);
  const activeNotebook = notebooks.find((notebook) => notebook.id === activeNotebookId) ?? null;
  const activeProvider =
    settings["default_provider"] ||
    models.find((model) => model.id === activeModel)?.provider_id ||
    null;

  const activeTheme = useUiStore((state) => state.theme);

  const pendingStatusRef = useRef<Map<string, { status: string; errorMessage?: string }>>(new Map());
  const statusFlushTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const statsDebounceRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const batchReadyCountRef = useRef(0);
  const batchToastTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const batchCreatedDebounceRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const jobCompletedDebounceRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    if (typeof document !== "undefined") {
      document.documentElement.setAttribute("data-gloss-theme", activeTheme);
    }
  }, [activeTheme]);

  useEffect(() => {
    loadNotebooks().then(() => {
      // A persisted selection is only a hint. Confirm it with the backend before
      // mounting notebook-owned stores so PanelLayout observes a real ID change.
      const nbId = readActiveNotebookId();
      if (nbId) {
        const exists = useNotebookStore.getState().notebooks.some((n) => n.id === nbId);
        if (exists) {
          void useNotebookStore.getState().setActive(nbId).catch((error) => {
            useToastStore.getState().addToast({
              type: "error",
              title: "Notebook recovery failed",
              message: String(error),
              duration: 8000,
            });
          });
        } else {
          // Stale ID — notebook was deleted
          void useNotebookStore.getState().setActive(null).catch((error) => {
            useToastStore.getState().addToast({
              type: "error",
              title: "Notebook recovery failed",
              message: String(error),
              duration: 8000,
            });
          });
        }
      }
    });
    loadProviders();
    void ensureModelsReady();
    loadFeatureFlags();
  }, []);

  useEffect(() => {
    const isMac = isMacLikePlatform();
    const handleGlobalKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented) return;
      const mod = (isMac && event.metaKey) || (!isMac && event.ctrlKey);
      if (!mod || event.altKey) return;
      const key = event.key.toLowerCase();
      const modalOpen = Boolean(document.querySelector('[aria-modal="true"]'));
      // Cmd/Ctrl+K — command palette. Works from inside text fields too, the
      // way every command palette does; it is the only way back to commands
      // while typing a chat message.
      if (key === "k" && !event.shiftKey) {
        if (modalOpen && !useUiStore.getState().commandPaletteOpen) return;
        event.preventDefault();
        toggleCommandPaletteOpen();
        return;
      }
      // Cmd/Ctrl+, — settings
      if (key === ",") {
        event.preventDefault();
        useUiStore.getState().toggleSettingsOpen();
        return;
      }
      if (modalOpen) return;
      // Cmd/Ctrl+Shift+L — toggle theme (Ctrl+Shift+T is the WebKit reopen-tab chord)
      if (key === "l" && event.shiftKey) {
        event.preventDefault();
        useUiStore.getState().toggleTheme();
        return;
      }
      // Cmd/Ctrl+N — new chat. Plain Ctrl+N from a text field still starts a
      // chat; it has no meaning in a textarea.
      if (key === "n" && !event.shiftKey) {
        event.preventDefault();
        void handleNewChat();
        return;
      }
      if (isEditableTarget(event.target)) return;
      // Cmd/Ctrl+I — import files; Cmd/Ctrl+1/2/3 — panels.
      if (key === "i" && !event.shiftKey) {
        event.preventDefault();
        void handleImportSource();
        return;
      }
      if (key === "1") { event.preventDefault(); handleViewSources(); return; }
      if (key === "2") { event.preventDefault(); handleViewNotes(); return; }
      if (key === "3") { event.preventDefault(); handleViewStudio(); return; }
    };

    window.addEventListener("keydown", handleGlobalKeyDown);
    return () => window.removeEventListener("keydown", handleGlobalKeyDown);
  }, [toggleCommandPaletteOpen, activeNotebookId]);

  // Native OS file drops. Tauri delivers paths on window events, never through
  // HTML5 DataTransfer, so this is the single owner of drag-and-drop import.
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onFileDrop((event) => {
      if (disposed) return;
      if (event.type === "enter" || event.type === "over") setDropActive(true);
      else if (event.type === "leave") setDropActive(false);
      else {
        setDropActive(false);
        if (event.paths.length > 0) void importPaths(event.paths);
      }
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    }).catch((error) => console.warn("File drop listener unavailable:", error));
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  // Listen for all Tauri events — consolidated cleanup
  useEffect(() => {
    const unlisteners: Promise<VoidFunction>[] = [];
    const replayTimers = new Map<string, ReturnType<typeof setTimeout>>();
    unlisteners.push(onChatStreamEvent((payload) => {
      const key = `${payload.notebook_id}:${payload.conversation_id}`;
      if (replayTimers.has(key)) return;
      replayTimers.set(key, setTimeout(() => {
        replayTimers.delete(key);
        void useChatStore.getState().replayChatEvents(payload.notebook_id, payload.conversation_id)
          .catch((error) => {
            console.warn("Failed to recover chat events:", error);
            useToastStore.getState().addToast({ type: 'error', title: 'Chat event recovery failed',
              message: 'Return to this conversation to retry loading its saved response.', duration: 6000 });
          });
      }, 20));
    }));

    unlisteners.push(onSourceStatus((payload) => {
      const currentNotebookId = useNotebookStore.getState().activeNotebookId;
      if (payload.notebook_id !== currentNotebookId) return;

      // Accumulate into pending map (latest status wins per source)
      pendingStatusRef.current.set(payload.source_id, {
        status: payload.status,
        errorMessage: payload.error_message,
      });

      // Flush accumulated updates every 75ms
      if (statusFlushTimerRef.current == null) {
        statusFlushTimerRef.current = setTimeout(() => {
          statusFlushTimerRef.current = null;
          const updates = Array.from(pendingStatusRef.current.entries()).map(
            ([sourceId, v]) => ({ sourceId, status: v.status, errorMessage: v.errorMessage })
          );
          pendingStatusRef.current.clear();
          if (updates.length > 0) {
            useSourceStore.getState().updateSourceStatusBulk(updates);
          }
        }, 75);
      }

      // Debounced stats reload (1s after last ready/error)
      if (payload.status === "ready" || payload.status === "error") {
        if (statsDebounceRef.current) clearTimeout(statsDebounceRef.current);
        statsDebounceRef.current = setTimeout(() => {
          statsDebounceRef.current = null;
          const nbId = useNotebookStore.getState().activeNotebookId;
          if (nbId) {
            // Final source status is emitted after dense indexing and optional
            // semantic projection. Re-read the canonical source projection so
            // the card does not remain stuck on "dense missing"/"projection
            // disabled" after the backend has completed successfully.
            useSourceStore.getState().loadSources(nbId);
            useSourceStore.getState().loadStats(nbId);
          }
        }, 1000);
      }

      // Aggregate "ready" toasts — single toast after 2s of quiet
      if (payload.status === "ready") {
        batchReadyCountRef.current++;
        if (batchToastTimerRef.current) clearTimeout(batchToastTimerRef.current);
        batchToastTimerRef.current = setTimeout(() => {
          batchToastTimerRef.current = null;
          const count = batchReadyCountRef.current;
          batchReadyCountRef.current = 0;
          useToastStore.getState().addToast({
            type: 'success',
            title: count === 1 ? 'Source ready' : 'Sources ready',
            message: count === 1 ? 'Source ingestion complete' : `${count} sources ingested`,
            duration: 3000,
          });
        }, 2000);
      }

      // Individual error toasts are still important (capped by the toast store).
      if (payload.status === "error" && payload.error_message) {
        useToastStore.getState().addToast({
          type: 'error',
          title: 'Source import failed',
          message: payload.error_message,
          duration: 8000,
        });
      }
    }));

    unlisteners.push(onSourcesBatchCreated((payload) => {
      const nbId = useNotebookStore.getState().activeNotebookId;
      if (payload.notebook_id === nbId) {
        if (batchCreatedDebounceRef.current) clearTimeout(batchCreatedDebounceRef.current);
        useSourceStore.getState().markSourceListPartial(payload.count);
        batchCreatedDebounceRef.current = setTimeout(() => {
          batchCreatedDebounceRef.current = null;
          void useNotebookStore.getState().loadNotebooks();
          useSourceStore.getState().loadSources(nbId);
          useSourceStore.getState().loadStats(nbId);
        }, 500);
      }
    }));

    unlisteners.push(onJobCompleted((payload) => {
      if (!payload.output) return;
      try {
        const data = JSON.parse(payload.output) as { notebook_id?: string };
        const nbId = useNotebookStore.getState().activeNotebookId;
        if (data.notebook_id && data.notebook_id === nbId) {
          if (jobCompletedDebounceRef.current) clearTimeout(jobCompletedDebounceRef.current);
          jobCompletedDebounceRef.current = setTimeout(() => {
            jobCompletedDebounceRef.current = null;
            useSourceStore.getState().loadSources(nbId);
            useSourceStore.getState().loadStats(nbId);
            useChatStore.getState().clearSuggestedQuestions();
          }, 3000);
        }
      } catch {
        // Ignore unparseable output
      }
    }));

    unlisteners.push(onBatchIngestionComplete((payload) => {
      const nbId = useNotebookStore.getState().activeNotebookId;
      if (payload.notebook_id === nbId) {
        void useNotebookStore.getState().loadNotebooks();
        useSourceStore.getState().loadSources(nbId);
        useSourceStore.getState().loadStats(nbId);
        useChatStore.getState().clearSuggestedQuestions();
        const ready = payload.ingested_ready ?? payload.count;
        const failed = payload.failed ?? 0;
        const cancelled = payload.cancelled_superseded ?? 0;
        const skipped = (payload.skipped_duplicate ?? 0) + (payload.skipped_unsupported ?? 0);
        const status = payload.status ?? 'completed';
        const toastType = status === 'completed' && failed === 0 && cancelled === 0 ? 'success' : 'warning';
        const perf = payload.performance;
        const elapsed = perf ? `${Math.max(0.1, perf.elapsed_ms / 1000).toFixed(1)}s` : null;
        const suffix = [
          failed ? `${failed} failed` : null,
          skipped ? `${skipped} skipped` : null,
          cancelled ? `${cancelled} cancelled` : null,
          elapsed ? `${elapsed}` : null,
        ].filter(Boolean).join(', ');
        useToastStore.getState().addToast({
          type: toastType,
          title: status === 'cancelled_superseded' ? 'Folder import cancelled' : 'Folder import complete',
          message: suffix ? `${ready} sources ready; ${suffix}` : `${ready} sources ready`,
          duration: 5000,
        });
      }
    }));

    return () => {
      for (const timer of replayTimers.values()) clearTimeout(timer);
      replayTimers.clear();
      unlisteners.forEach(p => { void p.then(fn => fn()).catch(console.warn); });
      // Flush any pending status updates before clearing timers
      if (statusFlushTimerRef.current) {
        clearTimeout(statusFlushTimerRef.current);
        statusFlushTimerRef.current = null;
        const updates = Array.from(pendingStatusRef.current.entries()).map(
          ([sourceId, v]) => ({ sourceId, status: v.status, errorMessage: v.errorMessage })
        );
        pendingStatusRef.current.clear();
        if (updates.length > 0) {
          useSourceStore.getState().updateSourceStatusBulk(updates);
        }
      }
      if (statsDebounceRef.current) clearTimeout(statsDebounceRef.current);
      if (batchToastTimerRef.current) clearTimeout(batchToastTimerRef.current);
      if (batchCreatedDebounceRef.current) clearTimeout(batchCreatedDebounceRef.current);
      if (jobCompletedDebounceRef.current) clearTimeout(jobCompletedDebounceRef.current);
    };
  }, []);

  useEffect(() => {
    const rehydrateActiveConversation = () => {
      const notebookId = useNotebookStore.getState().activeNotebookId;
      const conversationId = useChatStore.getState().activeConversationId;
      if (!notebookId || !conversationId) return;
      void useChatStore.getState()
        .replayChatEvents(notebookId, conversationId)
        .catch((error) => {
          console.warn("Failed to replay chat events on focus:", error);
        })
        .finally(() => {
          void useChatStore.getState().rehydrateConversation(notebookId, conversationId);
        });
    };
    const handleVisibilityChange = () => {
      if (document.visibilityState === "visible") {
        rehydrateActiveConversation();
      }
    };
    window.addEventListener("focus", rehydrateActiveConversation);
    document.addEventListener("visibilitychange", handleVisibilityChange);
    return () => {
      window.removeEventListener("focus", rehydrateActiveConversation);
      document.removeEventListener("visibilitychange", handleVisibilityChange);
    };
  }, []);

  const handleCreateEmptyNotebook = async () => {
    try {
      await createNotebook("New Notebook");
    } catch (error) {
      addToast({
        type: "error",
        title: "Failed to create notebook",
        message: error instanceof Error ? error.message : String(error),
        duration: 6000,
      });
    }
  };

  const handleCreateSampleNotebook = async () => {
    try {
      const notebookId = await createNotebook("Sample Notebook");
      await Promise.all(
        SAMPLE_NOTEBOOK_SOURCES.map((snippet) =>
          api.addSourcePaste(notebookId, snippet.title, snippet.text)
        )
      );
      await useSourceStore.getState().loadSources(notebookId);
      await useSourceStore.getState().loadStats(notebookId);
      addToast({
        type: "success",
        title: "Sample notebook ready",
        message: "Created Sample Notebook with starter sources.",
        duration: 5000,
      });
    } catch (error) {
      addToast({
        type: "error",
        title: "Sample notebook creation failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 6000,
      });
    }
  };

  async function importPaths(paths: string[]) {
    const notebookId = useNotebookStore.getState().activeNotebookId;
    if (!notebookId) {
      addToast({
        type: "warning",
        title: "Select a notebook first",
        message: "Create or open a notebook before importing files.",
        duration: 5000,
      });
      return;
    }
    try {
      await useSourceStore.getState().addSourceFiles(notebookId, paths);
      if (useNotebookStore.getState().activeNotebookId === notebookId) requestLayout("sources");
    } catch (error) {
      addToast({
        type: "error",
        title: "Import failed",
        message: error instanceof Error ? error.message : String(error),
        duration: 6000,
      });
    }
  }

  async function handleImportSource() {
    if (!useNotebookStore.getState().activeNotebookId) {
      addToast({
        type: "warning",
        title: "Select a notebook first",
        message: "Create or open a notebook before importing files.",
        duration: 5000,
      });
      return;
    }

    const selected = await open({
      title: "Import source files",
      multiple: true,
      directory: false,
    });

    if (!selected) return;

    const files = Array.isArray(selected) ? selected : [selected];
    await importPaths(files);
  }

  const handleOpenSettings = () => {
    setCommandPaletteOpen(false);
    setSettingsOpen(true);
  };

  async function handleNewChat() {
    const notebookId = useNotebookStore.getState().activeNotebookId;
    if (!notebookId) {
      addToast({
        type: "warning",
        title: "Select a notebook first",
        message: "Create or open a notebook to start chatting.",
        duration: 5000,
      });
      return;
    }

    try {
      await useChatStore.getState().createConversation(notebookId);
      requestLayout("chat");
    } catch (error) {
      addToast({
        type: "error",
        title: "Failed to start chat",
        message: error instanceof Error ? error.message : String(error),
        duration: 6000,
      });
    }
  }

  const requireNotebook = (what: string): boolean => {
    if (useNotebookStore.getState().activeNotebookId) return true;
    addToast({
      type: "info",
      title: `${what} unavailable`,
      message: `Open a notebook to access ${what}.`,
      duration: 4000,
    });
    return false;
  };

  function handleViewSources() {
    if (requireNotebook("Sources")) requestLayout("sources");
  }

  function handleViewNotes() {
    if (requireNotebook("Notes")) requestLayout("inspector", "notes");
  }

  function handleViewStudio() {
    if (requireNotebook("Studio")) requestLayout("inspector", "studio");
  }

  const selectedModelRecord = findSelectedModel(models, activeProvider, activeModel);
  const modelReady = Boolean(selectedModelRecord && selectedModelRecord.available && !selectedModelRecord.stale);

  return (
    <ErrorBoundary>
    <div className="gloss-root relative flex h-screen flex-col bg-bg">
      <GlossTopBar
        activeNotebookName={activeNotebook?.name ?? null}
        activeModel={activeModel}
        activeProvider={activeProvider}
        modelReady={modelReady}
        sourceCount={stats?.source_count ?? activeNotebook?.source_count ?? 0}
        chunkCount={stats?.chunk_count ?? 0}
        theme={activeTheme}
        onToggleTheme={toggleTheme}
        onOpenCommandPalette={() => setCommandPaletteOpen(true)}
        onOpenSettings={handleOpenSettings}
      />
      <div className="flex min-h-0 flex-1 overflow-hidden">
        <NotebookSidebar onOpenSettings={handleOpenSettings} />
        {activeNotebookId ? (
          <PanelLayout key={activeNotebookId} notebookId={activeNotebookId} />
        ) : (
          <EmptyStateOnboarding
            onCreateEmptyNotebook={handleCreateEmptyNotebook}
            onTrySampleNotebook={handleCreateSampleNotebook}
            onImportFiles={handleImportSource}
          />
        )}
      </div>
      <StatusBar />
      <ToastContainer />
      {dropActive && (
        <div className="gloss-drop-overlay" role="status" aria-live="polite">
          <div className="flex flex-col items-center gap-2 text-center">
            <span className="gloss-mark h-12 w-12"><Upload className="h-6 w-6" /></span>
            <p className="gloss-serif text-2xl text-text">Drop to import</p>
            <p className="text-xs text-text-muted">
              {activeNotebook ? `Files will be added to “${activeNotebook.name}”` : "Open a notebook first"}
            </p>
          </div>
        </div>
      )}
      <CommandPalette
        open={commandPaletteOpen}
        onClose={() => setCommandPaletteOpen(false)}
        notebooks={notebooks}
        activeNotebookId={activeNotebookId}
        theme={activeTheme}
        onNewChat={() => void handleNewChat()}
        onNewNotebook={handleCreateEmptyNotebook}
        onSwitchNotebook={setActive}
        onOpenSettings={handleOpenSettings}
        onToggleTheme={toggleTheme}
        onImportSource={() => void handleImportSource()}
        onViewSources={handleViewSources}
        onViewNotes={handleViewNotes}
        onViewStudio={handleViewStudio}
      />
      <SettingsDialog open={settingsOpen} onClose={() => setSettingsOpen(false)} />
    </div>
    </ErrorBoundary>
  );
}

function GlossTopBar({
  activeNotebookName,
  activeModel,
  activeProvider,
  modelReady,
  sourceCount,
  chunkCount,
  theme,
  onToggleTheme,
  onOpenCommandPalette,
  onOpenSettings,
}: {
  activeNotebookName: string | null;
  activeModel: string;
  activeProvider: string | null;
  modelReady: boolean;
  sourceCount: number;
  chunkCount: number;
  theme: "dark" | "light";
  onToggleTheme: () => void;
  onOpenCommandPalette: () => void;
  onOpenSettings: () => void;
}) {
  const shortcut = isMacLikePlatform() ? "⌘K" : "Ctrl K";
  return (
    <header className="gloss-topbar flex shrink-0 items-center gap-3 px-3 text-xs text-text-muted">
      <div className="flex items-center gap-2 pr-1">
        <span className="gloss-mark" aria-hidden="true">
          <Sparkles className="h-3.5 w-3.5" />
        </span>
        <span className="gloss-serif text-[20px] leading-none text-text">Gloss</span>
      </div>

      <div className="gloss-pill max-w-[280px]" title={activeNotebookName ?? undefined}>
        <BookOpen className="h-3.5 w-3.5 shrink-0 text-accent" />
        <span className="truncate font-sans text-[12px] text-text-secondary">
          {activeNotebookName ?? "No notebook selected"}
        </span>
        {activeNotebookName && (
          <span className="text-text-muted">{sourceCount} {sourceCount === 1 ? "source" : "sources"}</span>
        )}
      </div>

      <button
        type="button"
        onClick={onOpenCommandPalette}
        className="gloss-search-trigger mx-auto hidden w-full max-w-[460px] md:flex"
        title="Open command palette"
        aria-label="Open command palette"
        aria-keyshortcuts={isMacLikePlatform() ? "Meta+K" : "Control+K"}
      >
        <Search className="h-3.5 w-3.5 shrink-0" />
        <span className="truncate">Search commands and notebooks…</span>
        <span className="gloss-kbd ml-auto">{shortcut}</span>
      </button>
      <span className="flex-1 md:hidden" />

      <button
        type="button"
        onClick={onOpenSettings}
        className={`gloss-pill max-w-[300px] ${modelReady ? "gloss-pill-accent" : activeModel ? "gloss-pill-warn" : ""}`}
        title={modelReady ? `Chat model: ${activeModel}${activeProvider ? ` via ${activeProvider}` : ""}` : "Selected chat model is unavailable — open Settings to choose a model"}
      >
        <span className={`gloss-status-dot ${modelReady ? "ok" : "warn"}`} />
        <span className="truncate text-text-secondary">{activeModel || "No model selected"}</span>
        {activeProvider && <span className="text-text-muted">{activeProvider}</span>}
      </button>

      <div className="gloss-pill hidden lg:inline-flex" title="Indexed chunks in this notebook">
        <Database className="h-3.5 w-3.5" />
        <span>{chunkCount.toLocaleString()} chunks</span>
      </div>

      <button
        type="button"
        onClick={onToggleTheme}
        className="gloss-icon-btn"
        aria-label={theme === "dark" ? "Switch to light theme" : "Switch to dark theme"}
        title={theme === "dark" ? "Switch to light theme" : "Switch to dark theme"}
      >
        {theme === "dark" ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
      </button>
    </header>
  );
}
