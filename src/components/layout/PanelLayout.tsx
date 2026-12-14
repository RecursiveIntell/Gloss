import { useEffect, useRef, useState } from "react";
import type { KeyboardEvent, ReactNode } from "react";
import { SourcesPanel } from "../sources/SourcesPanel";
import { ChatPanel } from "../chat/ChatPanel";
import { NotesPanel } from "../notes/NotesPanel";
import { StudioPanel } from "../studio/StudioPanel";
import { EvidencePanel } from "../inspector/EvidencePanel";
import { PromptPanel } from "../inspector/PromptPanel";
import { ReceiptPanel } from "../inspector/ReceiptPanel";
import { DiagnosticsPanel } from "../inspector/DiagnosticsPanel";
import { MemoryPanel } from "../inspector/MemoryPanel";
import { useSourceStore } from "../../stores/sourceStore";
import { useChatStore } from "../../stores/chatStore";
import { useNoteStore } from "../../stores/noteStore";
import { useNotebookStore } from "../../stores/notebookStore";
import { useUiStore, type InspectorTab } from "../../stores/uiStore";
import {
  Activity,
  Database,
  FileText,
  Library,
  MessageSquare,
  PanelLeftClose,
  PanelRightClose,
  PanelRightOpen,
  ScrollText,
  ShieldCheck,
  Sparkles,
  StickyNote,
} from "lucide-react";

const PANEL_MIN_WIDTH = 320;
const PANEL_MAX_WIDTH = 700;
const LEFT_PANEL_FALLBACK_WIDTH = 340;
const RIGHT_PANEL_FALLBACK_WIDTH = 520;

export function clampPanelWidth(value: unknown, fallback: number): number {
  if (value == null || value === '') return fallback;
  const parsed = typeof value === "number" ? value : Number(value);
  if (!Number.isFinite(parsed)) return fallback;
  return Math.min(PANEL_MAX_WIDTH, Math.max(PANEL_MIN_WIDTH, parsed));
}

function readStoredPanelWidth(key: string, fallback: number): number {
  const next = clampPanelWidth(localStorage.getItem(key), fallback);
  localStorage.setItem(key, String(next));
  return next;
}

interface PanelLayoutProps {
  notebookId: string;
}

export function PanelLayout({ notebookId }: PanelLayoutProps) {
  const activeNotebookId = useNotebookStore((s) => s.activeNotebookId);
  const activationStatus = useNotebookStore((s) => s.activationStatus);
  const loadSources = useSourceStore((s) => s.loadSources);
  const loadStats = useSourceStore((s) => s.loadStats);
  const stats = useSourceStore((s) => s.stats);
  const selectedSourceIds = useSourceStore((s) => s.selectedSourceIds);
  const loadConversations = useChatStore((s) => s.loadConversations);
  const loadSuggestedQuestions = useChatStore((s) => s.loadSuggestedQuestions);
  const loadNotes = useNoteStore((s) => s.loadNotes);
  const notes = useNoteStore((s) => s.notes);
  const layoutIntent = useUiStore((s) => s.layoutIntent);
  const [leftWidth, setLeftWidth] = useState(() => readStoredPanelWidth("gloss:layout:leftWidth", LEFT_PANEL_FALLBACK_WIDTH));
  const [rightWidth, setRightWidth] = useState(() => readStoredPanelWidth("gloss:layout:rightWidth", RIGHT_PANEL_FALLBACK_WIDTH));
  const [leftCollapsed, setLeftCollapsed] = useState(() => localStorage.getItem("gloss:layout:leftCollapsed") !== "0");
  const [rightCollapsed, setRightCollapsed] = useState(() => localStorage.getItem("gloss:layout:rightCollapsed") !== "0");
  const [inspectorTab, setInspectorTab] = useState<InspectorTab>("notes");
  const layoutRef = useRef<HTMLDivElement>(null);
  const [layoutWidth, setLayoutWidth] = useState(0);
  const isCompactWidth = (width: number) => width > 0 && width < leftWidth + rightWidth + 480;
  const compact = isCompactWidth(layoutWidth);
  // Native input may arrive before the first ResizeObserver delivery, or
  // between a resize and its delivery. Decisions must use the live host.
  const compactNow = () => isCompactWidth(layoutRef.current?.getBoundingClientRect().width ?? layoutWidth);

  useEffect(() => {
    const host = layoutRef.current;
    if (!host) return;
    const observer = new ResizeObserver(([entry]) => setLayoutWidth(entry.contentRect.width));
    observer.observe(host);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    if (compact && !leftCollapsed && !rightCollapsed) setLeftCollapsed(true);
  }, [compact, leftCollapsed, rightCollapsed]);

  useEffect(() => {
    // A remembered notebook ID is only a preference until backend activation
    // completes. Activation clears these stores, so load after its acknowledgment.
    if (activationStatus !== "confirmed" || activeNotebookId !== notebookId) return;
    loadSources(notebookId);
    loadStats(notebookId);
    loadConversations(notebookId);
    loadSuggestedQuestions(notebookId);
    loadNotes(notebookId);
  }, [notebookId, activeNotebookId, activationStatus, loadSources, loadStats,
    loadConversations, loadSuggestedQuestions, loadNotes]);

  useEffect(() => {
    localStorage.setItem("gloss:layout:leftWidth", String(leftWidth));
  }, [leftWidth]);

  useEffect(() => {
    localStorage.setItem("gloss:layout:rightWidth", String(rightWidth));
  }, [rightWidth]);

  useEffect(() => {
    localStorage.setItem("gloss:layout:leftCollapsed", leftCollapsed ? "1" : "0");
  }, [leftCollapsed]);

  useEffect(() => {
    localStorage.setItem("gloss:layout:rightCollapsed", rightCollapsed ? "1" : "0");
  }, [rightCollapsed]);

  const openSources = () => {
    if (compactNow()) setRightCollapsed(true);
    setLeftCollapsed(false);
  };
  const openInspector = (tab?: InspectorTab) => {
    if (compactNow()) setLeftCollapsed(true);
    if (tab) setInspectorTab(tab);
    setRightCollapsed(false);
  };
  const focusChat = () => {
    if (compactNow()) { setLeftCollapsed(true); setRightCollapsed(true); }
    document.getElementById("gloss-chat-composer")?.focus();
  };

  // Command palette, shortcuts and drops request panels through the UI store;
  // each request is consumed once by its sequence number.
  const consumedIntent = useRef(layoutIntent?.seq ?? 0);
  useEffect(() => {
    if (!layoutIntent || layoutIntent.seq === consumedIntent.current) return;
    consumedIntent.current = layoutIntent.seq;
    if (layoutIntent.panel === "sources") openSources();
    else if (layoutIntent.panel === "inspector") openInspector(layoutIntent.tab);
    else focusChat();
  }, [layoutIntent]);

  const dragActiveRef = useRef(false);
  const dragMoveHandlerRef = useRef<((event: MouseEvent) => void) | null>(null);
  const dragUpHandlerRef = useRef<(() => void) | null>(null);

  const startResize = (side: "left" | "right", startX: number) => {
    const initialWidth = side === "left" ? leftWidth : rightWidth;
    const onMove = (event: MouseEvent) => {
      const delta = side === "left" ? event.clientX - startX : startX - event.clientX;
      const next = clampPanelWidth(initialWidth + delta, initialWidth);
      if (side === "left") setLeftWidth(next);
      else setRightWidth(next);
    };
    const onUp = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      document.body.style.removeProperty("cursor");
      document.body.style.removeProperty("user-select");
      dragActiveRef.current = false;
      dragMoveHandlerRef.current = null;
      dragUpHandlerRef.current = null;
    };
    dragActiveRef.current = true;
    dragMoveHandlerRef.current = onMove;
    dragUpHandlerRef.current = onUp;
    document.body.style.cursor = "col-resize";
    document.body.style.userSelect = "none";
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  };

  const resizeWithKeyboard = (side: "left" | "right", event: KeyboardEvent<HTMLDivElement>) => {
    const currentWidth = side === "left" ? leftWidth : rightWidth;
    const setWidth = side === "left" ? setLeftWidth : setRightWidth;
    const direction = side === "left" ? 1 : -1;
    let next: number | null = null;
    if (event.key === "ArrowLeft") next = currentWidth - 24 * direction;
    if (event.key === "ArrowRight") next = currentWidth + 24 * direction;
    if (event.key === "Home") next = PANEL_MIN_WIDTH;
    if (event.key === "End") next = PANEL_MAX_WIDTH;
    if (next == null) return;
    event.preventDefault();
    setWidth(clampPanelWidth(next, currentWidth));
  };

  useEffect(() => {
    return () => {
      if (dragActiveRef.current) {
        if (dragMoveHandlerRef.current) window.removeEventListener("mousemove", dragMoveHandlerRef.current);
        if (dragUpHandlerRef.current) window.removeEventListener("mouseup", dragUpHandlerRef.current);
        dragActiveRef.current = false;
      }
    };
  }, []);

  const sourceCount = stats?.source_count ?? 0;
  const chunkCount = stats?.chunk_count ?? 0;

  return (
    <div ref={layoutRef} className="relative flex min-h-0 flex-1 overflow-hidden">
      <nav aria-label="Workspace panels" className="gloss-rail flex shrink-0 flex-col items-center gap-1.5 border-r py-2.5">
        <RailAction
          label={leftCollapsed ? "Open sources" : "Close sources"}
          active={!leftCollapsed}
          count={sourceCount}
          onClick={() => {
            if (leftCollapsed) openSources();
            else setLeftCollapsed(true);
          }}
        >
          <Library className="h-[18px] w-[18px]" />
        </RailAction>
        <RailAction label="Focus chat message" active={false} onClick={focusChat}>
          <MessageSquare className="h-[18px] w-[18px]" />
        </RailAction>
        <div className="flex-1" />
        {selectedSourceIds.size > 0 && selectedSourceIds.size < sourceCount && (
          <span className="gloss-chip gloss-chip-accent px-1.5 text-[10px]" title={`${selectedSourceIds.size} sources scoped for chat`}>
            {selectedSourceIds.size}
          </span>
        )}
      </nav>
      {!leftCollapsed ? (
        <aside aria-label="Sources" className="gloss-panel relative flex shrink-0 flex-col overflow-hidden border-r border-border" style={compact
          ? { width: leftWidth, maxWidth: "calc(100% - 2 * var(--rail-w))", position: "absolute", left: "var(--rail-w)", top: 0, bottom: 0, zIndex: 30, boxShadow: "var(--shadow-lg)" }
          : { width: leftWidth }}>
          <DrawerHeader
            title="Sources"
            subtitle={`${sourceCount} ${sourceCount === 1 ? "source" : "sources"} · ${chunkCount.toLocaleString()} chunks`}
            onClose={() => setLeftCollapsed(true)}
            closeSide="left"
          />
          <SourcesPanel notebookId={notebookId} />
          <ResizeHandle
            side="left"
            label="Resize sources panel"
            value={leftWidth}
            onMouseDown={(x) => startResize("left", x)}
            onKeyDown={(event) => resizeWithKeyboard("left", event)}
          />
        </aside>
      ) : null}
      <main className="flex min-w-0 flex-1 flex-col overflow-hidden">
        <ChatPanel key={notebookId} notebookId={notebookId} />
      </main>
      <div style={{ display: rightCollapsed ? "none" : "contents" }}>
        <aside aria-label="Inspector" className="gloss-panel relative flex shrink-0 flex-col overflow-hidden border-l border-border" style={compact
          ? { width: rightWidth, maxWidth: "calc(100% - 2 * var(--rail-w))", position: "absolute", right: "var(--rail-w)", top: 0, bottom: 0, zIndex: 30, boxShadow: "var(--shadow-lg)" }
          : { width: rightWidth }}>
          <DrawerHeader
            title="Inspector"
            subtitle={`${notes.length} saved ${notes.length === 1 ? "note" : "notes"}`}
            onClose={() => setRightCollapsed(true)}
            closeSide="right"
          />
          <InspectorDock
            notebookId={notebookId}
            activeTab={inspectorTab}
            onTabChange={setInspectorTab}
          />
          <ResizeHandle
            side="right"
            label="Resize inspector dock"
            value={rightWidth}
            onMouseDown={(x) => startResize("right", x)}
            onKeyDown={(event) => resizeWithKeyboard("right", event)}
          />
        </aside>
      </div>
      <nav aria-label="Inspector panel" className="gloss-rail flex shrink-0 flex-col items-center gap-1.5 border-l py-2.5">
        <RailAction
          label={rightCollapsed ? "Open inspector" : "Close inspector"}
          active={!rightCollapsed}
          count={notes.length}
          onClick={() => {
            if (rightCollapsed) openInspector();
            else setRightCollapsed(true);
          }}
        >
          {rightCollapsed ? <PanelRightOpen className="h-[18px] w-[18px]" /> : <StickyNote className="h-[18px] w-[18px]" />}
        </RailAction>
      </nav>
    </div>
  );
}

function ResizeHandle({ side, label, value, onMouseDown, onKeyDown }: {
  side: "left" | "right";
  label: string;
  value: number;
  onMouseDown: (clientX: number) => void;
  onKeyDown: (event: KeyboardEvent<HTMLDivElement>) => void;
}) {
  return (
    <div
      role="separator"
      tabIndex={0}
      aria-label={label}
      aria-orientation="vertical"
      aria-valuemin={PANEL_MIN_WIDTH}
      aria-valuemax={PANEL_MAX_WIDTH}
      aria-valuenow={value}
      title="Drag to resize · Arrow keys adjust"
      className={`group absolute top-0 z-10 h-full w-2 cursor-col-resize focus:outline-none ${side === "left" ? "-right-1" : "-left-1"}`}
      onMouseDown={(event) => { event.preventDefault(); onMouseDown(event.clientX); }}
      onKeyDown={onKeyDown}
    >
      <span className="absolute inset-y-0 left-1/2 w-px -translate-x-1/2 bg-transparent transition-colors group-hover:bg-accent/60 group-focus-visible:bg-accent" />
    </div>
  );
}

const INSPECTOR_TABS = [
  { id: "notes", label: "Notes", icon: StickyNote },
  { id: "studio", label: "Studio", icon: Sparkles },
  { id: "evidence", label: "Evidence", icon: ShieldCheck },
  { id: "prompt", label: "Prompt", icon: ScrollText },
  { id: "receipt", label: "Receipt", icon: FileText },
  { id: "diagnostics", label: "Health", icon: Activity },
  { id: "memory", label: "Memory", icon: Database },
  { id: "sources", label: "Sources", icon: Library },
] as const;

function InspectorDock({
  notebookId,
  activeTab,
  onTabChange,
}: {
  notebookId: string;
  activeTab: InspectorTab;
  onTabChange: (tab: InspectorTab) => void;
}) {
  const [visitedTabs, setVisitedTabs] = useState<Set<InspectorTab>>(() => new Set([activeTab]));
  const activateTab = (tab: InspectorTab) => {
    setVisitedTabs((previous) => new Set([...previous, tab]));
    onTabChange(tab);
  };
  // An externally requested tab (command palette) must also mount its panel.
  if (!visitedTabs.has(activeTab)) setVisitedTabs((previous) => new Set([...previous, activeTab]));
  const tabs = INSPECTOR_TABS;
  const panels: Record<InspectorTab, ReactNode> = {
    notes: <NotesPanel key={notebookId} notebookId={notebookId} />,
    studio: <StudioPanel notebookId={notebookId} />,
    evidence: <EvidencePanel />,
    prompt: <PromptPanel />,
    receipt: <ReceiptPanel />,
    diagnostics: <DiagnosticsPanel notebookId={notebookId} />,
    memory: <MemoryPanel />,
    sources: <SourcesPanel notebookId={notebookId} />,
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      <div role="tablist" aria-label="Inspector" className="flex shrink-0 gap-0.5 overflow-x-auto border-b border-border px-1.5">
        {tabs.map((tab) => {
          const Icon = tab.icon;
          const selected = activeTab === tab.id;
          return (
            <button
              key={tab.id}
              type="button"
              role="tab"
              id={`inspector-tab-${tab.id}`}
              aria-controls={`inspector-panel-${tab.id}`}
              aria-selected={selected}
              tabIndex={selected ? 0 : -1}
              title={tab.label}
              aria-label={`Inspector tab: ${tab.label}`}
              onClick={() => activateTab(tab.id)}
              onKeyDown={(event) => {
                const index = tabs.findIndex((candidate) => candidate.id === tab.id);
                const next = event.key === "ArrowRight" ? (index + 1) % tabs.length
                  : event.key === "ArrowLeft" ? (index + tabs.length - 1) % tabs.length
                  : event.key === "Home" ? 0 : event.key === "End" ? tabs.length - 1 : null;
                if (next === null) return;
                event.preventDefault();
                activateTab(tabs[next].id);
                document.getElementById(`inspector-tab-${tabs[next].id}`)?.focus();
              }}
              className={`gloss-tab flex h-10 shrink-0 items-center justify-center gap-1.5 rounded-t px-2.5 text-[12px] font-medium transition-colors ${
                selected ? "text-text" : "text-text-muted hover:text-text"
              }`}
            >
              <Icon className={`h-3.5 w-3.5 ${selected ? "text-accent" : ""}`} />
              <span>{tab.label}</span>
            </button>
          );
        })}
      </div>
      {tabs.map((tab) => (
        <div key={tab.id} role="tabpanel" id={`inspector-panel-${tab.id}`} aria-labelledby={`inspector-tab-${tab.id}`}
          hidden={activeTab !== tab.id} tabIndex={0} className="min-h-0 flex-1 overflow-hidden focus:outline-none">
          {(visitedTabs.has(tab.id) || activeTab === tab.id) ? panels[tab.id] : null}
        </div>
      ))}
    </div>
  );
}

function RailAction({
  label,
  active,
  count,
  children,
  onClick,
}: {
  label: string;
  active: boolean;
  count?: number;
  children: ReactNode;
  onClick?: () => void;
}) {
  return (
    <button
      type="button"
      title={label}
      aria-label={label}
      aria-pressed={active}
      onClick={onClick}
      className={`gloss-rail-button ${active ? "gloss-rail-button-active" : ""}`}
    >
      {children}
      {count !== undefined && count > 0 && <span className="gloss-badge">{count > 99 ? "99+" : count}</span>}
    </button>
  );
}

function DrawerHeader({
  title,
  subtitle,
  closeSide,
  onClose,
}: {
  title: string;
  subtitle: string;
  closeSide: "left" | "right";
  onClose: () => void;
}) {
  return (
    <div className="gloss-panel-header flex shrink-0 items-center gap-2 px-3.5 py-2.5">
      <div className="min-w-0 flex-1">
        <h2 className="gloss-serif truncate text-[19px] leading-tight text-text">{title}</h2>
        <div className="gloss-eyebrow mt-0.5 truncate">{subtitle}</div>
      </div>
      <button
        type="button"
        onClick={onClose}
        className="gloss-icon-btn"
        title={`Close ${title.toLowerCase()}`}
        aria-label={`Close ${title.toLowerCase()}`}
      >
        {closeSide === "left" ? (
          <PanelLeftClose className="h-4 w-4" />
        ) : (
          <PanelRightClose className="h-4 w-4" />
        )}
      </button>
    </div>
  );
}
