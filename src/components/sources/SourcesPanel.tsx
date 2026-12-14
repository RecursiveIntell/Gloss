import { memo, useState, useMemo, useCallback, useRef } from "react";
import { useSourceStore } from "../../stores/sourceStore";
import { useSettingsStore } from "../../stores/settingsStore";
import { open } from "@tauri-apps/plugin-dialog";
import * as api from "../../lib/tauri";
import type { Source } from "../../lib/types";
import { featureById } from "../../lib/features";
import { Virtuoso } from "react-virtuoso";
import {
  FileText,
  Upload,
  FolderOpen,
  ClipboardPaste,
  Code,
  Image,
  Link,
  Music,
  Video,
  Trash2,
  CheckSquare,
  Square,
  ChevronRight,
  AlertCircle,
  Search,
  Layers,
  RotateCcw,
} from "lucide-react";

interface SourcesPanelProps {
  notebookId: string;
}

type SourceStoreState = ReturnType<typeof useSourceStore.getState>;

const SUPPORTED_EXTENSIONS = [
  "txt", "md", "markdown", "rst",
  "csv", "tsv", "pdf", "docx", "doc", "xlsx", "xls", "pptx", "ppt", "epub",
  "py", "js", "jsx", "ts", "tsx", "rs", "go", "java", "c", "cpp", "cc", "cxx",
  "h", "hpp", "cs", "rb", "php", "swift", "kt", "kts", "scala", "lua", "r",
  "sql", "sh", "bash", "zsh", "css", "scss", "sass", "html", "htm", "xml",
  "json", "yaml", "yml", "toml", "ini", "cfg", "conf", "vue", "svelte",
  "dart", "ex", "exs", "zig", "nim", "pl", "pm", "proto", "graphql", "gql",
  "tf", "hcl", "dockerfile", "makefile",
  "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "tiff", "tif",
  "mp3", "wav", "ogg", "flac", "m4a", "aac", "wma",
  "mp4", "webm", "mov", "avi", "mkv",
];

function sourceIcon(sourceType: string) {
  switch (sourceType) {
    case "code":
      return <Code className="w-4 h-4 text-text-muted shrink-0" />;
    case "image":
      return <Image className="w-4 h-4 text-text-muted shrink-0" />;
    case "audio":
      return <Music className="w-4 h-4 text-text-muted shrink-0" />;
    case "video":
      return <Video className="w-4 h-4 text-text-muted shrink-0" />;
    case "paste":
      return <ClipboardPaste className="w-4 h-4 text-text-muted shrink-0" />;
    case "url":
      return <Link className="w-4 h-4 text-text-muted shrink-0" />;
    default:
      return <FileText className="w-4 h-4 text-text-muted shrink-0" />;
  }
}

function groupSources(sources: Source[]): Map<string, Source[]> {
  const groups = new Map<string, Source[]>();
  for (const source of sources) {
    const parts = source.title.split("/");
    const group = parts.length > 1 ? parts[0] : "(ungrouped)";
    if (!groups.has(group)) groups.set(group, []);
    groups.get(group)!.push(source);
  }
  return groups;
}

type SourceListRow =
  | {
      kind: "group";
      id: string;
      group: string;
      sourceCount: number;
      isCollapsed: boolean;
      allSelected: boolean;
    }
  | {
      kind: "source";
      id: string;
      source: Source;
    };

function sourceTitle(source: Source, grouped: boolean) {
  if (grouped) {
    const parts = source.title.split("/");
    return parts.length > 1 ? parts.slice(1).join("/") : source.title;
  }
  return source.title;
}

function statusColor(status: string) {
  switch (status) {
    case "ready":
      return "text-success";
    case "error":
      return "text-error";
    case "pending":
      return "text-text-secondary";
    case "describing":
    case "described":
      return "text-accent";
    default:
      return "text-accent";
  }
}

function statusNote(source: Source) {
  if (source.source_type === "audio") {
    if (source.status === "pending") return " · Queued for metadata extraction";
    if (source.status === "describing") return " · Extracting metadata...";
  }
  if (source.source_type === "image" || source.source_type === "video") {
    if (source.status === "pending") return " · Queued for vision analysis";
    if (source.status === "describing") return " · Describing with vision model...";
    if (source.status === "described") return " · Embedding...";
  }
  return "";
}

function humanStatus(source: Source) {
  const dense = source.processing_state?.dense_index_status;
  if (source.status === "error" && dense === "blocked" && source.processing_state?.fts_index_status === "indexed") {
    return "keyword search only";
  }
  return null;
}

const SourceListItem = memo(function SourceListItem({
  source,
  isSelected,
  grouped,
  onToggle,
  onRetry,
  onReindex,
  onDelete,
}: {
  source: Source;
  isSelected: boolean;
  grouped: boolean;
  onToggle: (sourceId: string) => void;
  onRetry: (sourceId: string) => void;
  onReindex: (sourceId: string) => void;
  onDelete: (sourceId: string) => void;
}) {
  const [confirmDelete, setConfirmDelete] = useState(false);
  const fallbackNote = humanStatus(source);
  return (
    <div className={`group mx-1 flex items-center gap-2 rounded-[var(--radius-md)] px-2 py-1.5 transition-colors ${isSelected ? "bg-accent/[0.06]" : ""} hover:bg-bg-tertiary`}>
      <button
        onClick={() => onToggle(source.id)}
        className="shrink-0 rounded"
        aria-label={`${isSelected ? "Deselect" : "Select"} ${source.title}`}
        aria-pressed={isSelected}
      >
        {isSelected ? (
          <CheckSquare className="h-4 w-4 text-accent" />
        ) : (
          <Square className="h-4 w-4 text-text-muted" />
        )}
      </button>
      {sourceIcon(source.source_type)}
      <div className="min-w-0 flex-1">
        <p className="truncate text-[12.5px] text-text" title={source.title}>
          {sourceTitle(source, grouped)}
        </p>
        <p className="flex min-w-0 items-center gap-1 truncate text-[10.5px] text-text-muted">
          <span className={statusColor(source.status)}>{source.status}</span>
          <span className={`gloss-status-dot ${source.status} !h-1.5 !w-1.5`} aria-hidden="true" />
          {source.word_count ? ` · ${source.word_count.toLocaleString()} words` : ""}
          {statusNote(source)}
          {source.status === "error" && source.error_message && (
            <span title={source.error_message} className="inline-flex">
              <AlertCircle className="inline h-3 w-3 text-error" />
            </span>
          )}
          {fallbackNote && <span className="text-warning"> · {fallbackNote}</span>}
          {!source.summary && source.status === "ready" && (
            <span className="text-text-muted"> · no summary</span>
          )}
          {source.processing_state && (
            <span className="hidden text-text-muted xl:inline">
              {" · dense "}
              {source.processing_state.dense_index_status}
              {" · projection "}
              {source.processing_state.semantic_projection_status}
            </span>
          )}
        </p>
        {source.status === "error" && source.error_message && (
          <div className="mt-0.5 line-clamp-2 text-[10.5px] leading-snug text-error/90">
            {source.error_message}
          </div>
        )}
      </div>
      <div className={`flex shrink-0 items-center gap-0.5 transition-opacity ${confirmDelete || source.status === "error" ? "opacity-100" : "opacity-60 group-hover:opacity-100 group-focus-within:opacity-100"}`}>
        {source.status === "error" && (
          <button
            onClick={() => onRetry(source.id)}
            className="flex shrink-0 items-center gap-1 rounded px-1.5 py-1 text-text-muted hover:bg-accent/15 hover:text-accent"
            title="Retry ingestion"
            aria-label={`Retry ingestion of ${source.title}`}
          >
            <RotateCcw className="h-3 w-3" />
            <span className="text-[10.5px]">Retry</span>
          </button>
        )}
        <button
          onClick={() => onReindex(source.id)}
          className="gloss-icon-btn h-6 w-6 hover:!text-accent"
          title="Reindex for semantic-memory preview"
          aria-label={`Reindex ${source.title} for semantic-memory preview`}
        >
          <Layers className="h-3 w-3" />
        </button>
        {confirmDelete ? (
          <span className="flex items-center gap-0.5 rounded bg-error/10 pl-1.5">
            <span className="text-[10.5px] text-error">Delete?</span>
            <button
              onClick={() => { setConfirmDelete(false); onDelete(source.id); }}
              className="rounded px-1.5 py-0.5 text-[10.5px] font-medium text-error hover:bg-error/20"
              aria-label={`Confirm delete ${source.title}`}
              autoFocus
            >
              Yes
            </button>
            <button
              onClick={() => setConfirmDelete(false)}
              className="rounded px-1.5 py-0.5 text-[10.5px] text-text-muted hover:bg-bg-tertiary"
              aria-label={`Keep ${source.title}`}
            >
              No
            </button>
          </span>
        ) : (
          <button
            onClick={() => setConfirmDelete(true)}
            className="gloss-icon-btn h-6 w-6 hover:!bg-error/15 hover:!text-error"
            title="Delete source"
            aria-label={`Delete ${source.title}`}
          >
            <Trash2 className="h-3 w-3" />
          </button>
        )}
      </div>
    </div>
  );
});

export function SourcesPanel({ notebookId }: SourcesPanelProps) {
  const sources = useSourceStore((s: SourceStoreState) => s.sources);
  const selectedSourceIds = useSourceStore((s: SourceStoreState) => s.selectedSourceIds);
  const sourceListStatus = useSourceStore((s: SourceStoreState) => s.sourceListStatus);
  const sourceListError = useSourceStore((s: SourceStoreState) => s.sourceListError);
  const stats = useSourceStore((s: SourceStoreState) => s.stats);
  const toggleSource = useSourceStore((s: SourceStoreState) => s.toggleSource);
  const toggleGroup = useSourceStore((s: SourceStoreState) => s.toggleGroup);
  const selectAll = useSourceStore((s: SourceStoreState) => s.selectAll);
  const selectNone = useSourceStore((s: SourceStoreState) => s.selectNone);
  const addSourceFiles = useSourceStore((s: SourceStoreState) => s.addSourceFiles);
  const addSourceFolder = useSourceStore((s: SourceStoreState) => s.addSourceFolder);
  const deleteSource = useSourceStore((s: SourceStoreState) => s.deleteSource);
  const addSourcePaste = useSourceStore((s: SourceStoreState) => s.addSourcePaste);
  const addSourceUrl = useSourceStore((s: SourceStoreState) => s.addSourceUrl);
  const addSourceYouTubeTranscript = useSourceStore((s: SourceStoreState) => s.addSourceYouTubeTranscript);
  const quarantineFailedImports = useSourceStore((s: SourceStoreState) => s.quarantineFailedImports);
  const deleteFailedImports = useSourceStore((s: SourceStoreState) => s.deleteFailedImports);
  const retrySource = useSourceStore((s: SourceStoreState) => s.retrySource);
  const retryFailedSources = useSourceStore((s: SourceStoreState) => s.retryFailedSources);
  const reindexSource = useSourceStore((s: SourceStoreState) => s.reindexSource);
  const reindexNotebook = useSourceStore((s: SourceStoreState) => s.reindexNotebook);
  const bulkDeleteSelected = useSourceStore((s: SourceStoreState) => s.bulkDeleteSelected);
  const loadSources = useSourceStore((s: SourceStoreState) => s.loadSources);
 
  const [showPaste, setShowPaste] = useState(false);
  const [showUrl, setShowUrl] = useState(false);
  const [pasteTitle, setPasteTitle] = useState("");
  const [pasteText, setPasteText] = useState("");
  const [urlInput, setUrlInput] = useState("");
  const [urlConsent, setUrlConsent] = useState(false);
  const [youtubeLanguage, setYoutubeLanguage] = useState("en");
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({});
  const [query, setQuery] = useState("");
  const [statusFilter, setStatusFilter] = useState("all");
  const [typeFilter, setTypeFilter] = useState("all");
  const [summarizing, setSummarizing] = useState(false);
  const [retryingFailed, setRetryingFailed] = useState(false);
  const [confirmBulkDelete, setConfirmBulkDelete] = useState(false);

  // Feature flags
  const featureFlags = useSettingsStore((s) => s.featureFlags);
  const visionEnabled = featureById(featureFlags, "feature_vision_jobs_enabled")?.active === true;
  const videoImportEnabled = featureById(featureFlags, "feature_video_import_enabled")?.active === true;

  // Error retry state for source operations
  const [operationErrors, setOperationErrors] = useState<
    Record<string, { message: string; retry: () => Promise<void> }>
  >({});

  const addOperationError = useCallback(
    (key: string, message: string, retry: () => Promise<void>) => {
      setOperationErrors((prev) => ({ ...prev, [key]: { message, retry } }));
    },
    []
  );

  const clearOperationError = useCallback((key: string) => {
    setOperationErrors((prev) => {
      const next = { ...prev };
      delete next[key];
      return next;
    });
  }, []);

  const handleRetryOperation = useCallback(
    async (key: string) => {
      const entry = operationErrors[key];
      if (!entry) return;
      clearOperationError(key);
      try {
        await entry.retry();
      } catch (e) {
        addOperationError(key, String(e), entry.retry);
      }
    },
    [operationErrors, clearOperationError, addOperationError]
  );

  const filteredSources = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return sources.filter((source) => {
      if (needle && !source.title.toLowerCase().includes(needle)) return false;
      if (statusFilter !== "all" && source.status !== statusFilter) return false;
      if (typeFilter !== "all" && source.source_type !== typeFilter) return false;
      return true;
    });
  }, [query, sources, statusFilter, typeFilter]);
  const groups = useMemo(() => groupSources(filteredSources), [filteredSources]);
  const hasGroups = groups.size > 1 || (groups.size === 1 && !groups.has("(ungrouped)"));
  const sourceTypes = useMemo(
    () => Array.from(new Set(sources.map((source) => source.source_type))).sort(),
    [sources]
  );
  const sourceStatuses = useMemo(
    () => Array.from(new Set(sources.map((source) => source.status))).sort(),
    [sources]
  );
  const expectedSourceCount = stats?.source_count ?? sources.length;
  const hasStatsSources = expectedSourceCount > 0;
  const noLoadedSources = sources.length === 0;
  const hasLoadedSources = sources.length > 0;
  const sourceListUnavailable = sourceListStatus === "error";
  const sourceListLoading = sourceListStatus === "loading";
  const sourceListPartial = sourceListStatus === "partial" || sources.length < expectedSourceCount;
  const failedSources = useMemo(
    () => sources.filter((source) => source.status === "error"),
    [sources]
  );

  const useGroupedHeaders = hasGroups;
  const listRows = useMemo<SourceListRow[]>(() => {
    if (!useGroupedHeaders) {
      return filteredSources.map((source) => ({
        kind: "source",
        id: source.id,
        source,
      }));
    }
    return Array.from(groups.entries()).flatMap(([group, groupSources]) => {
      const isCollapsed = collapsed[group] ?? false;
      const allSelected = groupSources.every((source) => selectedSourceIds.has(source.id));
      const headerRow: SourceListRow = {
        kind: "group",
        id: `group:${group}`,
        group,
        sourceCount: groupSources.length,
        isCollapsed,
        allSelected,
      };
      if (isCollapsed) return [headerRow];
        return [
          headerRow,
          ...groupSources.map((source) => ({
          kind: "source" as const,
          id: source.id,
          source,
        })),
      ];
    });
  }, [collapsed, filteredSources, groups, useGroupedHeaders, selectedSourceIds]);

  const handleFileUpload = async () => {
    const selected = await open({
      multiple: true,
      filters: [
        { name: "All Supported", extensions: SUPPORTED_EXTENSIONS },
      ],
    });
    if (selected) {
      const paths = Array.isArray(selected) ? selected : [selected];
      const validPaths = paths.filter(Boolean);
      clearOperationError("fileUpload");
      try {
        await addSourceFiles(notebookId, validPaths);
      } catch (e) {
        const retry = () => addSourceFiles(notebookId, validPaths);
        addOperationError("fileUpload", String(e), retry);
      }
    }
  };

  const handleFolderUpload = async () => {
    const selected = await open({ directory: true });
    if (selected) {
      clearOperationError("folderUpload");
      try {
        await addSourceFolder(notebookId, selected);
      } catch (e) {
        const retry = () => addSourceFolder(notebookId, selected);
        addOperationError("folderUpload", String(e), retry);
      }
    }
  };

  const IMAGE_EXTENSIONS = ["png", "jpg", "jpeg", "webp"];
  const VIDEO_EXTENSIONS = ["mp4", "mkv", "webm", "avi", "mov"];

  const handleImageImport = async () => {
    const selected = await open({
      multiple: true,
      filters: [{ name: "Images", extensions: IMAGE_EXTENSIONS }],
    });
    if (selected) {
      const paths = Array.isArray(selected) ? selected : [selected];
      const validPaths = paths.filter(Boolean);
      clearOperationError("imageImport");
      try {
        await addSourceFiles(notebookId, validPaths);
      } catch (e) {
        const retry = () => addSourceFiles(notebookId, validPaths);
        addOperationError("imageImport", String(e), retry);
      }
    }
  };

  const handleVideoImport = async () => {
    const selected = await open({
      multiple: true,
      filters: [{ name: "Videos", extensions: VIDEO_EXTENSIONS }],
    });
    if (selected) {
      const paths = Array.isArray(selected) ? selected : [selected];
      const validPaths = paths.filter(Boolean);
      clearOperationError("videoImport");
      try {
        await addSourceFiles(notebookId, validPaths);
      } catch (e) {
        const retry = () => addSourceFiles(notebookId, validPaths);
        addOperationError("videoImport", String(e), retry);
      }
    }
  };

  const draftInFlight = useRef(false);
  const pasteVersion = useRef(0);
  const urlVersion = useRef(0);
  const [importingDraft, setImportingDraft] = useState(false);

  const handlePaste = async () => {
    if (!pasteText.trim() || draftInFlight.current) return;
    draftInFlight.current = true;
    setImportingDraft(true);
    const version = pasteVersion.current;
    const title = pasteTitle || "Pasted Text";
    const text = pasteText;
    clearOperationError("paste");
    try {
      await addSourcePaste(notebookId, title, text);
      if (pasteVersion.current === version) {
        setPasteTitle("");
        setPasteText("");
        setShowPaste(false);
      }
    } catch (e) {
      const retry = () => addSourcePaste(notebookId, title, text);
      addOperationError("paste", String(e), retry);
    } finally {
      draftInFlight.current = false;
      setImportingDraft(false);
    }
  };

  const handleUrlImport = async () => {
    const trimmed = urlInput.trim();
    if (!trimmed || draftInFlight.current) return;
    draftInFlight.current = true;
    setImportingDraft(true);
    const version = urlVersion.current;
    const consent = urlConsent;
    clearOperationError("urlImport");
    try {
      await addSourceUrl(notebookId, trimmed, consent);
      if (urlVersion.current === version) {
        setUrlInput("");
        setUrlConsent(false);
        setShowUrl(false);
      }
    } catch (e) {
      const retry = () => addSourceUrl(notebookId, trimmed, consent);
      addOperationError("urlImport", String(e), retry);
    } finally {
      draftInFlight.current = false;
      setImportingDraft(false);
    }
  };

  const handleYouTubeTranscriptImport = async () => {
    const trimmed = urlInput.trim();
    if (!trimmed || draftInFlight.current) return;
    draftInFlight.current = true;
    setImportingDraft(true);
    const version = urlVersion.current;
    const lang = youtubeLanguage.trim() || "en";
    const consent = urlConsent;
    clearOperationError("youtubeImport");
    try {
      await addSourceYouTubeTranscript(notebookId, trimmed, lang, consent);
      if (urlVersion.current === version) {
        setUrlInput("");
        setUrlConsent(false);
        setShowUrl(false);
      }
    } catch (e) {
      const retry = () =>
        addSourceYouTubeTranscript(notebookId, trimmed, lang, consent);
      addOperationError("youtubeImport", String(e), retry);
    } finally {
      draftInFlight.current = false;
      setImportingDraft(false);
    }
  };

  const handleSummarize = async () => {
    if (summarizing) return;
    setSummarizing(true);
    clearOperationError("summarize");
    try {
      await api.regenerateMissingSummaries(notebookId);
    } catch (e) {
      const retry = async () => { await api.regenerateMissingSummaries(notebookId); };
      addOperationError("summarize", String(e), retry);
    } finally {
      setSummarizing(false);
    }
  };

  const listRow = (row: SourceListRow) => {
    if (row.kind === "group") {
      return (
        <div
          key={row.id}
          role="button"
          tabIndex={0}
          onClick={() =>
            setCollapsed((c) => ({
              ...c,
              [row.group]: !row.isCollapsed,
            }))
          }
          onKeyDown={(e) => {
            if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              setCollapsed((c) => ({
                ...c,
                [row.group]: !row.isCollapsed,
              }));
            }
          }}
          aria-expanded={!row.isCollapsed}
          className="sticky top-0 z-10 mx-1 mt-1 flex w-[calc(100%-0.5rem)] cursor-pointer items-center gap-1.5 rounded-[var(--radius-sm)] bg-bg-primary px-2 py-1.5 text-[11.5px] font-medium text-text-secondary hover:text-text"
        >
          <ChevronRight
            className={`w-3 h-3 transition-transform ${
              !row.isCollapsed ? "rotate-90" : ""
            }`}
          />
          <button
            onClick={(e) => {
              e.stopPropagation();
              toggleGroup(row.group);
            }}
            className="shrink-0"
            aria-label={`${row.allSelected ? "Deselect" : "Select"} all sources in ${row.group}`}
          >
            {row.allSelected ? (
              <CheckSquare className="w-3.5 h-3.5 text-accent" />
            ) : (
              <Square className="w-3.5 h-3.5 text-text-muted" />
            )}
          </button>
          <FolderOpen className="w-3 h-3" />
          <span className="truncate">{row.group}</span>
          <span className="text-[10px] text-text-muted ml-auto shrink-0">
            {row.sourceCount}
          </span>
        </div>
      );
    }

    const isSelected = selectedSourceIds.has(row.source.id);
    return (
      <SourceListItem
        key={row.id}
        source={row.source}
        isSelected={isSelected}
        grouped={useGroupedHeaders}
        onToggle={toggleSource}
        onRetry={retrySource.bind(null, notebookId)}
        onReindex={reindexSource.bind(null, notebookId)}
        onDelete={deleteSource.bind(null, notebookId)}
      />
    );
  };

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="border-b border-border p-2.5">
        <div className="grid grid-cols-2 gap-1.5 min-[300px]:grid-cols-4">
          <button
            onClick={handleFileUpload}
            className="gloss-btn gloss-btn-sm justify-start"
          >
            <Upload className="h-3.5 w-3.5 text-accent" />Upload
          </button>
          <button
            onClick={handleFolderUpload}
            className="gloss-btn gloss-btn-sm justify-start"
          >
            <FolderOpen className="h-3.5 w-3.5 text-accent" />Folder
          </button>
          <button
            onClick={() => { setShowUrl(false); setShowPaste(!showPaste); }}
            aria-expanded={showPaste}
            className={`gloss-btn gloss-btn-sm justify-start ${showPaste ? "!border-accent/50 !bg-accent/10" : ""}`}
          >
            <ClipboardPaste className="h-3.5 w-3.5 text-accent" />Paste
          </button>
          <button
            onClick={() => { setShowPaste(false); setShowUrl(!showUrl); }}
            aria-expanded={showUrl}
            className={`gloss-btn gloss-btn-sm justify-start ${showUrl ? "!border-accent/50 !bg-accent/10" : ""}`}
          >
            <Link className="h-3.5 w-3.5 text-accent" />URL
          </button>
          {visionEnabled && (
            <button
              onClick={handleImageImport}
              className="gloss-btn gloss-btn-sm justify-start"
            >
              <Image className="h-3.5 w-3.5 text-accent" />Image
            </button>
          )}
          {videoImportEnabled && (
            <button
              onClick={handleVideoImport}
              className="gloss-btn gloss-btn-sm justify-start"
            >
              <Video className="h-3.5 w-3.5 text-accent" />Video
            </button>
          )}
        </div>
        <details className="mt-2 rounded-[var(--radius-md)] px-1 text-[10.5px] leading-snug text-text-muted">
          <summary className="flex cursor-pointer select-none items-center gap-1.5 py-0.5 hover:text-text-secondary">
            <AlertCircle className="h-3 w-3 shrink-0" />
            <span>Strict import — what's supported</span>
            <span className="ml-auto text-text-muted/80">Drop files anywhere to import</span>
          </summary>
          <span className="mt-1 block rounded-[var(--radius-sm)] bg-bg-tertiary/60 px-2 py-1.5">
            text, markdown, code, paste, local PDF/DOCX/DOC/XLSX/XLS/PPTX/PPT/EPUB extraction, URL text fetch, YouTube transcript fetch, audio metadata, and cached Whisper audio transcription are supported; CSV, HTML, image, video, and legacy Office CLI extraction are degraded.
          </span>
        </details>

        {hasLoadedSources && (
          <div className="mt-2.5 flex flex-wrap items-center gap-x-2 gap-y-1 text-[11.5px] text-text-muted">
            <button onClick={selectAll} className="hover:text-text">
              Select all
            </button>
            <span aria-hidden="true">·</span>
            <button onClick={selectNone} className="hover:text-text">
              None
            </button>
            <span aria-hidden="true">·</span>
            <button
              onClick={() => setConfirmBulkDelete(true)}
              disabled={selectedSourceIds.size === 0}
              className="hover:text-error disabled:opacity-40 disabled:hover:text-text-muted"
              title={selectedSourceIds.size === 0 ? "Select sources to delete" : `Delete ${selectedSourceIds.size} selected sources`}
            >
              Delete selected
            </button>
            <span aria-hidden="true">·</span>
            <button onClick={() => reindexNotebook(notebookId)} className="hover:text-accent">
              Reindex all
            </button>
            <span aria-hidden="true">·</span>
            <button onClick={handleSummarize} className="hover:text-accent" disabled={summarizing}>
              {summarizing ? "Queuing..." : "Summarize missing"}
            </button>
            <span className="gloss-mono ml-auto text-[10.5px]">
              Loaded {sources.length} of {expectedSourceCount}
            </span>
          </div>
        )}
        {confirmBulkDelete && selectedSourceIds.size > 0 && (
          <div role="group" aria-label="Confirm bulk source deletion" className="gloss-rise mt-2 rounded-[var(--radius-md)] border border-error/40 bg-error/8 p-2.5"
            onKeyDown={(event) => { if (event.key === "Escape") setConfirmBulkDelete(false); }}>
            <p className="text-xs text-text-secondary">
              Delete {selectedSourceIds.size} selected {selectedSourceIds.size === 1 ? "source" : "sources"} and their indexed chunks? Notes are kept.
            </p>
            <div className="mt-2 flex gap-2">
              <button className="gloss-btn gloss-btn-sm" onClick={() => setConfirmBulkDelete(false)} autoFocus>Cancel</button>
              <button
                className="gloss-btn gloss-btn-sm border-error/45 text-error hover:!bg-error/15"
                aria-label="Confirm delete selected sources"
                onClick={() => { setConfirmBulkDelete(false); void bulkDeleteSelected(notebookId); }}
              >
                Delete {selectedSourceIds.size}
              </button>
            </div>
          </div>
        )}
        {failedSources.length > 0 && (
          <div className="mt-2 rounded-[var(--radius-md)] border border-error/40 bg-error/8 p-2.5">
            <div className="flex items-center gap-2">
              <AlertCircle className="h-3.5 w-3.5 text-error" />
              <span className="text-xs font-medium text-text">
                Failed imports
              </span>
              <span className="ml-auto text-[10px] text-text-muted">
                {failedSources.length}
              </span>
            </div>
            <div className="mt-2 flex flex-wrap gap-2 text-[10px]">
              <button
                onClick={async () => {
                  if (retryingFailed) return;
                  setRetryingFailed(true);
                  try {
                    await retryFailedSources(notebookId);
                  } catch {
                    // The store owns the retry failure toast; consume its rejection.
                  } finally {
                    setRetryingFailed(false);
                  }
                }}
                disabled={retryingFailed}
                className="rounded-[var(--radius-sm)] border border-accent/50 px-2 py-0.5 text-accent hover:bg-accent/10"
              >
                {retryingFailed ? "Retrying..." : "Retry All"}
              </button>
              <button
                onClick={() => setStatusFilter("error")}
                className="rounded border border-border px-2 py-0.5 text-text-secondary hover:bg-border hover:text-text"
              >
                Review
              </button>
              <button
                onClick={() => quarantineFailedImports(notebookId)}
                className="rounded border border-border px-2 py-0.5 text-text-secondary hover:bg-border hover:text-text"
              >
                Quarantine
              </button>
              <button
                onClick={() => deleteFailedImports(notebookId)}
                className="rounded border border-error/50 px-2 py-0.5 text-error hover:bg-error/10"
              >
                Delete Failed
              </button>
            </div>
          </div>
        )}
        {Object.keys(operationErrors).length > 0 && (
          <div className="mt-2 space-y-1">
            {Object.entries(operationErrors).map(([key, { message }]) => (
              <div
                key={key}
                className="flex items-center gap-2 rounded border border-error/40 bg-error/10 px-2 py-1.5 text-xs text-text-secondary"
              >
                <AlertCircle className="h-3 w-3 text-error shrink-0" />
                <span className="min-w-0 flex-1 truncate" title={message}>
                  {message}
                </span>
                <button
                  onClick={() => handleRetryOperation(key)}
                  className="shrink-0 flex items-center gap-1 rounded border border-accent/50 px-2 py-0.5 text-[10px] text-accent hover:bg-accent/10"
                >
                  <RotateCcw className="w-3 h-3" />
                  Retry
                </button>
                <button
                  onClick={() => clearOperationError(key)}
                  className="shrink-0 rounded border border-border px-2 py-0.5 text-[10px] text-text-muted hover:bg-border"
                >
                  Dismiss
                </button>
              </div>
            ))}
          </div>
        )}
        {(sourceListLoading || sourceListPartial || sourceListUnavailable || hasStatsSources) && (
          <div className={`mt-2 flex items-center gap-2 rounded-[var(--radius-md)] px-2 py-1 text-[11.5px] ${sourceListUnavailable || sourceListPartial ? "border border-warning/40 bg-warning/8 text-text-secondary" : "text-text-muted"}`}>
            <span className="min-w-0 flex-1 truncate">
              {sourceListUnavailable
                ? sourceListError || "Source list failed to load."
                : sourceListLoading
                  ? "Loading sources..."
                  : sourceListPartial
                    ? `Loaded ${sources.length} of ${expectedSourceCount}`
                    : `${sources.length} sources loaded`}
            </span>
            <button
              onClick={() => loadSources(notebookId)}
              className="shrink-0 rounded-[var(--radius-sm)] px-1.5 py-0.5 text-[10.5px] text-text-muted hover:bg-bg-tertiary hover:text-text"
            >
              Reload Sources
            </button>
          </div>
        )}
        <div className="mt-2 space-y-1.5">
          <div className="relative">
            <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-text-muted" />
            <input
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              onKeyDown={(event) => { if (event.key === "Escape") setQuery(""); }}
              placeholder="Filter sources"
              aria-label="Filter sources"
              className="gloss-input h-[30px] w-full pl-8"
            />
          </div>
          <div className="grid grid-cols-2 gap-1">
            <select
              value={statusFilter}
              onChange={(event) => setStatusFilter(event.target.value)}
              aria-label="Filter by status"
              className="gloss-select h-[28px] text-xs"
            >
              <option value="all">All statuses</option>
              {sourceStatuses.map((status) => (
                <option key={status} value={status}>{status}</option>
              ))}
            </select>
            <select
              value={typeFilter}
              onChange={(event) => setTypeFilter(event.target.value)}
              aria-label="Filter by type"
              className="gloss-select h-[28px] text-xs"
            >
              <option value="all">All types</option>
              {sourceTypes.map((type) => (
                <option key={type} value={type}>{type}</option>
              ))}
            </select>
          </div>
        </div>
      </div>

      {showPaste && (
        <div className="gloss-rise space-y-1.5 border-b border-border bg-bg-secondary/40 p-2.5">
          <input
            type="text"
            value={pasteTitle}
            onChange={(e) => { pasteVersion.current += 1; setPasteTitle(e.target.value); }}
            placeholder="Title (optional)"
            aria-label="Pasted source title"
            className="gloss-input w-full"
          />
          <textarea
            value={pasteText}
            onChange={(e) => { pasteVersion.current += 1; setPasteText(e.target.value); }}
            placeholder="Paste text here..."
            aria-label="Source text"
            rows={6}
            className="gloss-input h-auto w-full resize-y py-2 leading-relaxed"
          />
          <button
            onClick={handlePaste}
            disabled={importingDraft || !pasteText.trim()}
            className="gloss-btn gloss-btn-primary w-full"
          >
            Add Source
          </button>
        </div>
      )}

      {showUrl && (
        <div className="gloss-rise space-y-2 border-b border-border bg-bg-secondary/40 p-2.5">
          <input
            type="url"
            value={urlInput}
            onChange={(e) => { urlVersion.current += 1; setUrlInput(e.target.value); }}
            placeholder="https://example.com/article"
            aria-label="URL to import"
            className="gloss-input w-full"
          />
          <label className="flex items-start gap-2 text-[10px] leading-snug text-text-muted">
            <input
              type="checkbox"
              checked={urlConsent}
              onChange={(e) => { urlVersion.current += 1; setUrlConsent(e.target.checked); }}
              className="mt-0.5"
            />
            <span>Allow this one web fetch. No crawling, credentials, localhost, intranet hosts, video download, or authenticated YouTube access.</span>
          </label>
          <input
            type="text"
            value={youtubeLanguage}
            onChange={(e) => { urlVersion.current += 1; setYoutubeLanguage(e.target.value); }}
            placeholder="Transcript language, e.g. en"
            aria-label="YouTube transcript language"
            className="gloss-input w-full"
          />
          <button
            onClick={handleUrlImport}
            disabled={importingDraft || !urlInput.trim() || !urlConsent}
            className="gloss-btn gloss-btn-primary w-full"
          >
            Add URL
          </button>
          <button
            onClick={handleYouTubeTranscriptImport}
            disabled={importingDraft || !urlInput.trim() || !urlConsent}
            className="gloss-btn w-full"
          >
            Add YouTube Transcript
          </button>
        </div>
      )}

      <div className="min-h-0 flex-1 overflow-y-auto py-1">
        {listRows.length > 0 ? (
          <Virtuoso
            data={listRows}
            itemContent={(_index, row) => listRow(row)}
          />
        ) : (
          <>
            {hasLoadedSources && filteredSources.length === 0 && (
              <p className="text-xs text-text-muted text-center mt-4 px-2">
                No sources match the current filters.
              </p>
            )}
          </>
        )}

        {sourceListLoading && noLoadedSources && (
          <div className="space-y-2 px-3 pt-3" role="status" aria-label="Loading sources...">
            {[0, 1, 2, 3].map((i) => (
              <div key={i} className="flex items-center gap-2">
                <div className="gloss-skeleton h-4 w-4" />
                <div className="flex-1 space-y-1">
                  <div className="gloss-skeleton h-3" style={{ width: `${70 - i * 10}%` }} />
                  <div className="gloss-skeleton h-2 w-1/3" />
                </div>
              </div>
            ))}
          </div>
        )}
        {sourceListUnavailable && noLoadedSources && (
          <div className="mt-4 px-2 text-center text-xs text-text-muted">
            <p className="text-error">{sourceListError || "Source list failed to load."}</p>
            <button
              onClick={() => loadSources(notebookId)}
              className="mt-2 inline-flex items-center gap-1 rounded border border-accent/50 px-3 py-1 text-accent hover:bg-accent/10"
            >
              <RotateCcw className="w-3 h-3" />
              Retry Load Sources
            </button>
          </div>
        )}
        {!sourceListLoading && !sourceListUnavailable && hasStatsSources && noLoadedSources && (
          <div className="mt-4 px-2 text-center text-xs text-text-muted">
            <p>Notebook stats report {expectedSourceCount} sources, but the source list is not loaded.</p>
            <button
              onClick={() => loadSources(notebookId)}
              className="mt-2 inline-flex items-center gap-1 rounded border border-accent/50 px-3 py-1 text-accent hover:bg-accent/10"
            >
              <RotateCcw className="w-3 h-3" />
              Retry Load Sources
            </button>
          </div>
        )}
        {!sourceListLoading && !sourceListUnavailable && !hasStatsSources && noLoadedSources && (
          <div className="mx-2 mt-6 rounded-[var(--radius-lg)] border border-dashed border-border px-4 py-8 text-center">
            <Upload className="mx-auto h-6 w-6 text-accent" />
            <p className="mt-3 text-[13px] text-text-secondary">No sources yet</p>
            <p className="mt-1 text-xs leading-relaxed text-text-muted">
              Upload files, add a folder, or paste text. You can also drop files anywhere on the window.
            </p>
          </div>
        )}
      </div>
    </div>
  );
}
