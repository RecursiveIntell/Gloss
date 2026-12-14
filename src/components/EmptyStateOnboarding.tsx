import { FileUp, MessageSquareQuote, Plus, ShieldCheck, Sparkles, Waypoints } from "lucide-react";

interface EmptyStateOnboardingProps {
  onCreateEmptyNotebook: () => void;
  onTrySampleNotebook: () => void;
  onImportFiles: () => void;
}

const PILLARS = [
  { icon: MessageSquareQuote, title: "Grounded answers", body: "Every reply cites the passages it used — open any citation to read the source." },
  { icon: ShieldCheck, title: "Local-first", body: "Notebooks, sources and chats stay on this machine. Providers are opt-in." },
  { icon: Waypoints, title: "Inspectable", body: "Evidence, prompts and receipts show exactly what the model saw." },
] as const;

export function EmptyStateOnboarding({
  onCreateEmptyNotebook,
  onTrySampleNotebook,
  onImportFiles,
}: EmptyStateOnboardingProps) {
  return (
    <main className="relative min-h-full flex-1 overflow-auto">
      <div className="mx-auto flex min-h-full w-full max-w-3xl flex-col justify-center gap-10 px-8 py-12">
        <div className="gloss-rise">
          <span className="gloss-mark mb-5 h-11 w-11">
            <Sparkles className="h-5 w-5" />
          </span>
          <h2 className="gloss-serif text-5xl leading-[1.05] text-text">Welcome to Gloss</h2>
          <p className="mt-3 max-w-xl text-[15px] leading-relaxed text-text-secondary">
            Your local-first notebook for chat, sources, and notes. Bring documents in, ask questions,
            and keep every answer tied to the text it came from.
          </p>
        </div>

        <div className="grid w-full gap-3 sm:grid-cols-3">
          <button
            type="button"
            onClick={onCreateEmptyNotebook}
            className="gloss-card group flex flex-col items-start gap-3 border-accent/40 bg-accent/10 p-4 text-left transition hover:-translate-y-0.5 hover:border-accent/70 hover:bg-accent/15"
          >
            <span className="flex h-9 w-9 items-center justify-center rounded-[var(--radius-md)] bg-accent text-white shadow-[0_6px_18px_-8px_var(--wisteria)]">
              <Plus className="h-5 w-5" />
            </span>
            <span>
              <span className="block text-sm font-semibold text-text">Create empty notebook</span>
              <span className="mt-0.5 block text-xs text-text-muted">Start fresh and add sources.</span>
            </span>
          </button>
          <button
            type="button"
            onClick={onTrySampleNotebook}
            className="gloss-card group flex flex-col items-start gap-3 p-4 text-left transition hover:-translate-y-0.5 hover:border-accent/45"
          >
            <span className="flex h-9 w-9 items-center justify-center rounded-[var(--radius-md)] bg-bg-tertiary text-accent">
              <Sparkles className="h-5 w-5" />
            </span>
            <span>
              <span className="block text-sm font-semibold text-text">Try a sample notebook</span>
              <span className="mt-0.5 block text-xs text-text-muted">Three short sources to explore.</span>
            </span>
          </button>
          <button
            type="button"
            onClick={onImportFiles}
            className="gloss-card group flex flex-col items-start gap-3 p-4 text-left transition hover:-translate-y-0.5 hover:border-accent/45"
            title="Import files into the open notebook"
          >
            <span className="flex h-9 w-9 items-center justify-center rounded-[var(--radius-md)] bg-bg-tertiary text-accent">
              <FileUp className="h-5 w-5" />
            </span>
            <span>
              <span className="block text-sm font-semibold text-text">Import files</span>
              <span className="mt-0.5 block text-xs text-text-muted">PDF, Office, Markdown, code…</span>
            </span>
          </button>
        </div>

        <div className="grid gap-5 border-t border-border pt-8 sm:grid-cols-3">
          {PILLARS.map(({ icon: Icon, title, body }) => (
            <div key={title} className="flex gap-3">
              <Icon className="mt-0.5 h-4 w-4 shrink-0 text-accent" />
              <div>
                <p className="text-[13px] font-medium text-text">{title}</p>
                <p className="mt-1 text-xs leading-relaxed text-text-muted">{body}</p>
              </div>
            </div>
          ))}
        </div>

        <p className="gloss-eyebrow">Tip: drop files anywhere once a notebook is open · Ctrl/⌘ K opens commands</p>
      </div>
    </main>
  );
}
