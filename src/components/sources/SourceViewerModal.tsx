import { useModalFocus } from "../../lib/useModalFocus";
import { useEffect, useMemo, useRef, useState } from "react";
import { X, Loader2, BookMarked, AlertCircle, Copy, Check, LocateFixed } from "lucide-react";
import type { Citation, SourceContent } from "../../lib/types";
import * as api from "../../lib/tauri";

interface SourceViewerModalProps {
  notebookId: string;
  citation: Citation | null;
  open: boolean;
  onClose: () => void;
}

/**
 * Locate the cited excerpt inside the full source text. Citation quotes are a
 * prefix of the chunk (up to 200 chars), so try progressively shorter prefixes
 * and tolerate whitespace differences. Returns [start, end) or null.
 */
export function locateExcerpt(text: string, quote: string | undefined): [number, number] | null {
  if (!text || !quote) return null;
  const normalizedQuote = quote.replace(/\s+/g, " ").trim();
  if (normalizedQuote.length < 12) return null;
  for (const length of [normalizedQuote.length, 120, 60, 32]) {
    if (length > normalizedQuote.length) continue;
    const probe = normalizedQuote.slice(0, length);
    const pattern = probe.split(" ").map((word) => word.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("\\s+");
    const match = new RegExp(pattern).exec(text);
    if (match) {
      const end = Math.min(text.length, match.index + Math.max(match[0].length, quote.length));
      return [match.index, end];
    }
  }
  return null;
}

export function SourceViewerModal({
  notebookId,
  citation,
  open,
  onClose,
}: SourceViewerModalProps) {
  const dialogRef = useModalFocus(open && citation !== null, onClose);
  const [content, setContent] = useState<SourceContent | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const markRef = useRef<HTMLElement | null>(null);

  useEffect(() => {
    if (!open || !citation) {
      setContent(null);
      setError(null);
      setLoading(false);
      return;
    }

    if (!citation.source_id) {
      setContent(null);
      setLoading(false);
      setError("This citation does not have a linked source record.");
      return;
    }

    let cancelled = false;
    setLoading(true);
    setError(null);
    setContent(null);

    api.getSourceContent(notebookId, citation.source_id)
      .then((result) => {
        if (cancelled) return;
        setContent(result);
      })
      .catch((err) => {
        if (cancelled) return;
        setContent(null);
        setError(String(err));
      })
      .finally(() => {
        if (cancelled) return;
        setLoading(false);
      });

    return () => {
      cancelled = true;
    };
  }, [open, notebookId, citation]);

  const text = content?.content_text ?? "";
  const range = useMemo(() => locateExcerpt(text, citation?.quote), [text, citation?.quote]);

  useEffect(() => {
    if (range && markRef.current) markRef.current.scrollIntoView({ block: "center" });
  }, [range]);

  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1400);
    return () => clearTimeout(timer);
  }, [copied]);

  if (!open || !citation) {
    return null;
  }

  return (
    <div className="gloss-modal-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <div ref={dialogRef} role="dialog" aria-modal="true" aria-label="Source viewer" tabIndex={-1} className="gloss-modal flex max-h-[86vh] w-full max-w-3xl flex-col overflow-hidden">
        <div className="flex items-start justify-between gap-4 border-b border-border px-4 py-3">
          <div className="min-w-0">
            <div className="flex items-center gap-2 text-xs text-text-muted">
              <BookMarked className="h-3.5 w-3.5 text-accent" />
              <span>Source Viewer</span>
            </div>
            <h3 className="gloss-serif mt-1 truncate text-[22px] leading-tight text-text" title={citation.source_title}>
              {citation.source_title}
            </h3>
          </div>
          <button
            onClick={onClose}
            aria-label="Close source viewer"
            className="gloss-icon-btn"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="min-h-0 flex-1 space-y-4 overflow-y-auto p-4">
          {citation.quote && (
            <div className="rounded-[var(--radius-md)] border border-accent/30 bg-accent/8 p-3">
              <div className="flex items-center gap-2">
                <p className="gloss-eyebrow !text-accent">Cited Excerpt</p>
                {range && (
                  <button
                    type="button"
                    className="ml-auto inline-flex items-center gap-1 text-[11px] text-text-muted hover:text-text"
                    onClick={() => markRef.current?.scrollIntoView({ block: "center", behavior: "smooth" })}
                  >
                    <LocateFixed className="h-3 w-3" /> Show in source
                  </button>
                )}
              </div>
              <p className="mt-1.5 whitespace-pre-wrap text-[13.5px] leading-relaxed text-text">{citation.quote}</p>
            </div>
          )}

          {loading && (
            <div className="flex items-center gap-2 text-sm text-text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              <span>Loading source content...</span>
            </div>
          )}

          {error && (
            <div className="gloss-callout gloss-callout-bad text-sm">
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0 text-error" />
              <span className="break-words">{error}</span>
            </div>
          )}

          {!loading && !error && (
            <div className="space-y-2">
              <div className="flex items-center gap-2 text-xs text-text-muted">
                <span>{content?.word_count ? `${content.word_count.toLocaleString()} words` : "Source text"}</span>
                {text && (
                  <button
                    type="button"
                    className="ml-auto inline-flex items-center gap-1 hover:text-text"
                    onClick={() => { void navigator.clipboard?.writeText(text).then(() => setCopied(true)).catch(() => undefined); }}
                  >
                    {copied ? <Check className="h-3 w-3 text-success" /> : <Copy className="h-3 w-3" />}
                    {copied ? "Copied" : "Copy text"}
                  </button>
                )}
              </div>
              <pre className="overflow-x-auto whitespace-pre-wrap rounded-[var(--radius-md)] border border-border bg-bg-primary p-4 font-sans text-[13px] leading-relaxed text-text-secondary">
                {text
                  ? range
                    ? <>{text.slice(0, range[0])}<mark ref={markRef} className="rounded-sm bg-accent/25 px-0.5 text-text">{text.slice(range[0], range[1])}</mark>{text.slice(range[1])}</>
                    : text
                  : "No stored source content is available for this citation."}
              </pre>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
