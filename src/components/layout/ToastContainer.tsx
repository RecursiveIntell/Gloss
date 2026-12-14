import { useEffect, useState } from "react";
import { X, AlertCircle, CheckCircle2, Info, AlertTriangle, Copy } from "lucide-react";
import { useToastStore, type Toast } from "../../stores/toastStore";

const iconMap: Record<Toast["type"], React.ReactNode> = {
  error: <AlertCircle className="mt-0.5 h-4 w-4 shrink-0 text-error" />,
  success: <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0 text-success" />,
  info: <Info className="mt-0.5 h-4 w-4 shrink-0 text-info" />,
  warning: <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-warning" />,
};

const accentMap: Record<Toast["type"], string> = {
  error: "var(--bad)",
  success: "var(--ok)",
  info: "var(--info)",
  warning: "var(--warn)",
};

function ToastItem({ toast }: { toast: Toast }) {
  const removeToast = useToastStore((s) => s.removeToast);
  const [copied, setCopied] = useState(false);
  const long = toast.message.length > 140;
  const [expanded, setExpanded] = useState(false);

  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1500);
    return () => clearTimeout(timer);
  }, [copied]);

  return (
    // Every toast is an alert region with its title as the first <p>: the live
    // desktop harness observes action outcomes (including successes) through
    // [role="alert"] and reads that title.
    <div
      className="gloss-toast pointer-events-none flex w-[360px] max-w-full items-start gap-2.5 px-3 py-2.5"
      style={{ borderLeftColor: accentMap[toast.type] }}
      role="alert"
      aria-live={toast.type === "error" ? "assertive" : "polite"}
      aria-label={`${toast.type}: ${toast.title}. ${toast.message}`}
    >
      {iconMap[toast.type]}
      <div className="min-w-0 flex-1">
        <p className="text-[13px] font-medium text-text">{toast.title}</p>
        <p className={`mt-0.5 break-words text-xs leading-relaxed text-text-secondary ${long && !expanded ? "line-clamp-3" : ""}`}>
          {toast.message}
        </p>
        {(long || toast.type === "error") && (
          <div className="mt-1.5 flex gap-3 text-[11px]">
            {long && (
              <button type="button" onClick={() => setExpanded((v) => !v)} className="pointer-events-auto text-accent hover:underline">
                {expanded ? "Show less" : "Show more"}
              </button>
            )}
            {toast.type === "error" && (
              <button
                type="button"
                onClick={() => { void navigator.clipboard?.writeText(`${toast.title}: ${toast.message}`).then(() => setCopied(true)).catch(() => undefined); }}
                className="pointer-events-auto inline-flex items-center gap-1 text-text-muted hover:text-text"
              >
                <Copy className="h-3 w-3" />{copied ? "Copied" : "Copy details"}
              </button>
            )}
          </div>
        )}
      </div>
      <button
        onClick={() => removeToast(toast.id)}
        aria-label={`Dismiss ${toast.title}`}
        className="gloss-icon-btn pointer-events-auto h-6 w-6 shrink-0"
      >
        <X className="h-3.5 w-3.5" />
      </button>
    </div>
  );
}

export function ToastContainer() {
  const toasts = useToastStore((s) => s.toasts);

  if (toasts.length === 0) return null;

  return (
    <div className="pointer-events-none fixed top-14 right-4 z-[55] flex max-w-[calc(100vw-2rem)] flex-col gap-2">
      {toasts.map((t) => (
        <ToastItem key={t.id} toast={t} />
      ))}
    </div>
  );
}
