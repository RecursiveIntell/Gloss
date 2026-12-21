import { useMemo, useRef, useState } from "react";
import { useNotebookStore } from "../../stores/notebookStore";
import { open, save } from "@tauri-apps/plugin-dialog";
import { BookOpen, Plus, Trash2, Settings, Pencil, Check, X, Download, Upload, Loader2, Search } from "lucide-react";
import * as api from "../../lib/tauri";
import { useToastStore } from "../../stores/toastStore";

type NotebookStoreState = ReturnType<typeof useNotebookStore.getState>;

function portableDefaultName(name: string): string {
  const safe = name.trim().replace(/[^A-Za-z0-9._-]+/g, "-").replace(/^-+|-+$/g, "");
  return `${safe || "notebook"}.glosspkg.tar.gz`;
}

const SEARCH_THRESHOLD = 6;

export function NotebookSidebar({ onOpenSettings }: { onOpenSettings?: () => void }) {
  const notebooks = useNotebookStore((s: NotebookStoreState) => s.notebooks);
  const activeNotebookId = useNotebookStore((s: NotebookStoreState) => s.activeNotebookId);
  const setActive = useNotebookStore((s: NotebookStoreState) => s.setActive);
  const createNotebook = useNotebookStore((s: NotebookStoreState) => s.createNotebook);
  const renameNotebook = useNotebookStore((s: NotebookStoreState) => s.renameNotebook);
  const deleteNotebook = useNotebookStore((s: NotebookStoreState) => s.deleteNotebook);
  const loadNotebooks = useNotebookStore((s: NotebookStoreState) => s.loadNotebooks);
  const activationStatus = useNotebookStore((s: NotebookStoreState) => s.activationStatus);
  const activationError = useNotebookStore((s: NotebookStoreState) => s.activationError);
  const addToast = useToastStore((s) => s.addToast);
  const [newName, setNewName] = useState("");
  const [showCreate, setShowCreate] = useState(false);
  const [editingNotebookId, setEditingNotebookId] = useState<string | null>(null);
  const [editingName, setEditingName] = useState("");
  const [portableBusy, setPortableBusy] = useState<"export" | "import" | null>(null);
  const mutationPending = useRef(false);
  const [mutation, setMutation] = useState<"create" | "rename" | "delete" | null>(null);
  const [operationError, setOperationError] = useState<string | null>(null);
  const [deleteConfirmationId, setDeleteConfirmationId] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const busy = mutation !== null || portableBusy !== null || activationStatus === "pending";

  const visibleNotebooks = useMemo(() => {
    const needle = filter.trim().toLowerCase();
    return needle ? notebooks.filter((nb) => nb.name.toLowerCase().includes(needle)) : notebooks;
  }, [filter, notebooks]);

  const handleCreate = async () => {
    if (!newName.trim() || mutationPending.current || portableBusy || activationStatus === "pending") return;
    mutationPending.current = true;
    setMutation("create");
    setOperationError(null);
    try {
      await createNotebook(newName.trim());
      setNewName("");
      setShowCreate(false);
    } catch (e) {
      setOperationError(`Notebook creation did not finish: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      mutationPending.current = false;
      setMutation(null);
    }
  };

  const startRename = (id: string, name: string) => {
    if (mutationPending.current || portableBusy || editingNotebookId || activationStatus === "pending") return;
    setOperationError(null);
    setDeleteConfirmationId(null);
    setEditingNotebookId(id);
    setEditingName(name);
  };

  const cancelRename = () => {
    if (mutationPending.current) return;
    setEditingNotebookId(null);
    setEditingName("");
  };

  const handleRename = async (id: string) => {
    if (!editingName.trim() || id !== editingNotebookId || mutationPending.current || portableBusy || activationStatus === "pending") return;
    mutationPending.current = true;
    setMutation("rename");
    setOperationError(null);
    try {
      await renameNotebook(id, editingName.trim());
      setEditingNotebookId(null);
      setEditingName("");
    } catch (e) {
      setOperationError(`Could not rename notebook: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      mutationPending.current = false;
      setMutation(null);
    }
  };

  const handleDelete = async (id: string) => {
    if (deleteConfirmationId !== id || mutationPending.current || portableBusy || activationStatus === "pending") return;
    const notebook = notebooks.find((candidate) => candidate.id === id);
    if (!notebook) return;
    mutationPending.current = true;
    setMutation("delete");
    setOperationError(null);
    try {
      await deleteNotebook(id);
      setDeleteConfirmationId(null);
    } catch (e) {
      setOperationError(`Could not delete “${notebook.name}”: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      mutationPending.current = false;
      setMutation(null);
    }
  };

  const handleActivate = async (id: string) => {
    if (busy) return;
    setOperationError(null);
    setDeleteConfirmationId(null);
    try {
      await setActive(id);
    } catch (error) {
      setOperationError(`Could not open notebook: ${error instanceof Error ? error.message : String(error)}`);
    }
  };

  const handleExportNotebook = async () => {
    const notebook = notebooks.find((nb) => nb.id === activeNotebookId);
    if (!notebook || portableBusy) return;
    const packageDir = await save({
      title: "Export notebook package",
      defaultPath: portableDefaultName(notebook.name),
    });
    if (!packageDir) return;
    setPortableBusy("export");
    try {
      const receipt = await api.exportNotebookArchive(notebook.id, packageDir);
      addToast({
        type: "success",
        title: "Notebook exported",
        message: `${receipt.file_count} files archived`,
        duration: 5000,
      });
    } catch (e) {
      addToast({
        type: "error",
        title: "Notebook export failed",
        message: e instanceof Error ? e.message : String(e),
        duration: 0,
      });
    } finally {
      setPortableBusy(null);
    }
  };

  const handleImportNotebook = async () => {
    if (portableBusy) return;
    const selected = await open({
      title: "Import notebook package",
      directory: false,
      multiple: false,
      filters: [{ name: "Gloss notebook package", extensions: ["gz"] }],
    });
    if (!selected || Array.isArray(selected)) return;
    setPortableBusy("import");
    try {
      await api.validateNotebookImportArchive(selected);
      const receipt = await api.importNotebookArchive(selected);
      // The import is already committed. A follow-up failure must not invite
      // the user to import a second copy of the notebook.
      try {
        await loadNotebooks();
        await setActive(receipt.imported_notebook_id);
      } catch (error) {
        const detail = error instanceof Error ? error.message : String(error);
        addToast({
          type: "warning",
          title: "Notebook imported, but could not open",
          message: `Open the saved notebook from the library instead of importing it again. ${detail}`,
          duration: 0,
        });
        return;
      }
      addToast({
        type: "success",
        title: "Notebook imported",
        message: "The imported notebook is open.",
        duration: 5000,
      });
    } catch (e) {
      addToast({
        type: "error",
        title: "Notebook import failed",
        message: e instanceof Error ? e.message : String(e),
        duration: 0,
      });
    } finally {
      setPortableBusy(null);
    }
  };

  return (
    <nav aria-label="Notebooks" className="gloss-panel flex h-full w-60 shrink-0 flex-col border-r border-border">
      <div className="gloss-panel-header flex items-center justify-between gap-2 px-3.5 py-2.5">
        <div className="min-w-0">
          <h1 className="gloss-serif text-[19px] leading-tight text-text">Notebooks</h1>
          <p className="gloss-eyebrow mt-0.5">
            {notebooks.length} local {notebooks.length === 1 ? "notebook" : "notebooks"}
          </p>
        </div>
        <button
          onClick={() => { setDeleteConfirmationId(null); setOperationError(null); setShowCreate(!showCreate); }}
          disabled={busy}
          aria-label={showCreate ? "Close notebook draft" : "Create notebook"}
          aria-expanded={showCreate}
          className={`gloss-icon-btn ${showCreate ? "bg-bg-tertiary text-text" : ""}`}
          title="Create notebook"
        >
          {showCreate ? <X className="h-4 w-4" /> : <Plus className="h-4 w-4" />}
        </button>
      </div>

      {(operationError || activationError) && (
        <p role="alert" className="gloss-callout gloss-callout-bad mx-2 mt-2 break-words">
          {operationError || `Could not activate notebook: ${activationError}`}
        </p>
      )}
      {mutation && (
        <p role="status" className="flex items-center gap-2 px-3.5 py-2 text-xs text-text-muted">
          <Loader2 className="h-3 w-3 animate-spin" />
          {mutation === "create" ? "Creating notebook…" : mutation === "rename" ? "Saving notebook name…" : "Deleting notebook…"}
        </p>
      )}

      {showCreate && (
        <div className="gloss-rise border-b border-border p-2.5">
          <input
            type="text"
            value={newName}
            disabled={busy}
            onChange={(e) => setNewName(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.nativeEvent.isComposing && e.keyCode !== 229) {
                e.preventDefault();
                void handleCreate();
              } else if (e.key === "Escape") {
                setShowCreate(false);
              }
            }}
            placeholder="Notebook name…"
            className="gloss-input w-full"
            aria-label="New notebook name"
            autoFocus
          />
          <button onClick={() => void handleCreate()} disabled={busy || !newName.trim()}
            className="gloss-btn gloss-btn-primary mt-2 w-full">
            {mutation === "create" ? "Creating…" : "Create notebook"}
          </button>
        </div>
      )}

      {notebooks.length >= SEARCH_THRESHOLD && (
        <div className="relative px-2.5 pt-2.5">
          <Search className="pointer-events-none absolute left-5 top-1/2 mt-[5px] h-3.5 w-3.5 -translate-y-1/2 text-text-muted" />
          <input
            value={filter}
            onChange={(event) => setFilter(event.target.value)}
            onKeyDown={(event) => { if (event.key === "Escape") setFilter(""); }}
            placeholder="Find notebook"
            aria-label="Find notebook"
            className="gloss-input w-full pl-8"
          />
        </div>
      )}

      <div className="relative flex-1 overflow-y-auto p-2">
        {/* "Switching notebook…" overlay during activation. activationStatus is
            'pending' from setActive() until the backend confirms; the overlay
            prevents misclicks against a notebook that is not yet active. */}
        {activationStatus === "pending" && (
          <div
            className="pointer-events-auto absolute inset-0 z-10 flex items-center justify-center bg-bg/60 backdrop-blur-sm"
            data-testid="notebook-switch-overlay"
          >
            <div className="gloss-card flex items-center gap-2 px-3 py-2 text-xs text-text">
              <Loader2 className="h-3.5 w-3.5 animate-spin text-accent" />
              <span>Switching notebook…</span>
            </div>
          </div>
        )}
        <ul className="space-y-0.5">
          {visibleNotebooks.map((nb) => {
            const active = activeNotebookId === nb.id;
            const editing = editingNotebookId === nb.id;
            return (
              <li
                key={nb.id}
                className={`group relative rounded-[var(--radius-md)] border transition-colors ${
                  active
                    ? "border-accent/35 bg-accent/12 text-text"
                    : "border-transparent text-text-secondary hover:bg-bg-tertiary hover:text-text"
                }`}
              >
                {active && <span aria-hidden="true" className="absolute inset-y-2 left-0 w-[3px] rounded-r bg-accent" />}
                <div className="flex items-center gap-2 py-1.5 pl-2.5 pr-1.5">
                  <BookOpen className={`h-4 w-4 shrink-0 ${active ? "text-accent" : "text-text-muted"}`} />
                  {editing ? (
                    <input
                      type="text"
                      value={editingName}
                      disabled={busy}
                      aria-label={`Rename notebook ${nb.name}`}
                      onClick={(e) => e.stopPropagation()}
                      onChange={(e) => setEditingName(e.target.value)}
                      onKeyDown={(e) => {
                        e.stopPropagation();
                        if (e.key === "Enter" && !e.nativeEvent.isComposing && e.keyCode !== 229) {
                          e.preventDefault();
                          void handleRename(nb.id);
                        } else if (e.key === "Escape") {
                          cancelRename();
                        }
                      }}
                      className="gloss-input h-7 min-w-0 flex-1 px-2"
                      autoFocus
                    />
                  ) : (
                    <button className="min-w-0 flex-1 truncate py-0.5 text-left text-[13px] font-medium disabled:opacity-50" disabled={busy}
                      aria-current={active ? "page" : undefined}
                      title={nb.name}
                      onClick={() => void handleActivate(nb.id)}
                      onDoubleClick={() => startRename(nb.id, nb.name)}>{nb.name}</button>
                  )}
                  {editing ? (
                    <>
                      <button
                        onClick={(e) => { e.stopPropagation(); void handleRename(nb.id); }}
                        disabled={busy || !editingName.trim()}
                        aria-label={`Save notebook name ${nb.name}`}
                        className="gloss-icon-btn h-6 w-6 hover:text-accent"
                        title="Save name"
                      >
                        <Check className="h-3.5 w-3.5" />
                      </button>
                      <button
                        onClick={(e) => { e.stopPropagation(); cancelRename(); }}
                        disabled={busy}
                        aria-label="Cancel notebook rename"
                        className="gloss-icon-btn h-6 w-6"
                        title="Cancel rename"
                      >
                        <X className="h-3.5 w-3.5" />
                      </button>
                    </>
                  ) : (
                    <>
                      <span className={`gloss-mono min-w-[1.25rem] text-right text-[10.5px] ${active ? "text-accent/80" : "text-text-muted"}`}
                        title={`${nb.source_count} sources`}>
                        {nb.source_count}
                      </span>
                      <span className={`flex items-center transition-opacity group-hover:opacity-100 group-focus-within:opacity-100 ${active ? "opacity-70" : "opacity-0"}`}>
                        <button
                          onClick={(e) => { e.stopPropagation(); startRename(nb.id, nb.name); }}
                          disabled={busy || editingNotebookId !== null}
                          aria-label={`Rename notebook ${nb.name}`}
                          className="gloss-icon-btn h-6 w-6"
                          title="Rename notebook"
                        >
                          <Pencil className="h-3 w-3" />
                        </button>
                        <button
                          onClick={() => { setOperationError(null); setDeleteConfirmationId(nb.id); }}
                          disabled={busy || editingNotebookId !== null}
                          aria-label={`Delete notebook ${nb.name}`}
                          aria-expanded={deleteConfirmationId === nb.id}
                          className="gloss-icon-btn h-6 w-6 hover:!bg-error/15 hover:!text-error"
                          title="Delete notebook"
                        >
                          <Trash2 className="h-3 w-3" />
                        </button>
                      </span>
                    </>
                  )}
                </div>
                {deleteConfirmationId === nb.id && <div className="px-2 pb-2"><NotebookDeleteConfirmation name={nb.name} sourceCount={nb.source_count}
                  pending={mutation === "delete"}
                  disabled={busy}
                  onCancel={() => { if (!mutationPending.current) setDeleteConfirmationId(null); }}
                  onConfirm={() => void handleDelete(nb.id)} /></div>}
              </li>
            );
          })}
        </ul>

        {notebooks.length === 0 && (
          <div className="mt-6 px-3 text-center">
            <p className="text-[13px] text-text-secondary">No notebooks yet</p>
            <p className="mt-1 text-xs text-text-muted">Create one with the + button above.</p>
          </div>
        )}
        {notebooks.length > 0 && visibleNotebooks.length === 0 && (
          <p className="mt-4 px-2 text-center text-xs text-text-muted">No notebook matches “{filter}”.</p>
        )}
      </div>

      {/* Library footer */}
      <div className="border-t border-border p-2">
        <div className="mb-1 grid grid-cols-2 gap-1">
          <button
            onClick={() => void handleImportNotebook()}
            disabled={busy}
            className="gloss-btn gloss-btn-ghost gloss-btn-sm"
            title="Import notebook package"
          >
            {portableBusy === "import" ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Upload className="h-3.5 w-3.5" />}
            <span>Import</span>
          </button>
          <button
            onClick={() => void handleExportNotebook()}
            disabled={!activeNotebookId || busy}
            className="gloss-btn gloss-btn-ghost gloss-btn-sm"
            title="Export active notebook"
          >
            {portableBusy === "export" ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Download className="h-3.5 w-3.5" />}
            <span>Export</span>
          </button>
        </div>
        <button
          onClick={() => onOpenSettings?.()}
          className="flex w-full items-center gap-2 rounded-[var(--radius-md)] px-2.5 py-1.5 text-[13px] text-text-secondary transition-colors hover:bg-bg-tertiary hover:text-text"
        >
          <Settings className="h-4 w-4" />
          <span>Settings</span>
        </button>
      </div>
    </nav>
  );
}

export function NotebookDeleteConfirmation({ name, sourceCount, pending, disabled = pending, onCancel, onConfirm }: {
  name: string; sourceCount: number; pending: boolean; disabled?: boolean; onCancel: () => void; onConfirm: () => void;
}) {
  return <div role="group" aria-label={`Confirm deletion of notebook ${name}`} className="gloss-rise mt-1 space-y-2 rounded-[var(--radius-md)] border border-error/40 bg-error/8 p-2.5"
    onKeyDown={(event) => { if (event.key === "Escape" && !disabled) { event.preventDefault(); onCancel(); } }}>
    <p className="break-words text-xs leading-relaxed text-text-secondary">Delete “{name}” and its {sourceCount} sources, chats and notes? It will leave this list. Data is retained in a local recovery folder; export first for a portable backup.</p>
    <div className="flex flex-wrap gap-2">
      <button type="button" onClick={onCancel} disabled={disabled} autoFocus aria-label="Cancel notebook deletion"
        className="gloss-btn gloss-btn-sm">Cancel</button>
      <button type="button" onClick={onConfirm} disabled={disabled} aria-label={`Confirm delete notebook ${name}`}
        className="gloss-btn gloss-btn-sm border-error/45 text-error hover:!bg-error/15">{pending ? "Deleting…" : "Delete notebook"}</button>
    </div>
  </div>;
}
