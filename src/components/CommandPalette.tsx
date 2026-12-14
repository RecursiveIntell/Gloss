import { useModalFocus } from "../lib/useModalFocus";
import {
  Command,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
} from "cmdk";
import type { KeyboardEvent, MouseEvent, ReactNode } from "react";
import {
  BookOpen,
  Check,
  FilePlus2,
  Library,
  MessageSquarePlus,
  Moon,
  NotebookPen,
  Search,
  Settings,
  Sparkles,
  StickyNote,
  Sun,
} from "lucide-react";

interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  notebooks: { id: string; name: string; source_count?: number }[];
  activeNotebookId: string | null;
  theme?: "dark" | "light";
  onNewChat: () => void;
  onNewNotebook: () => void;
  onSwitchNotebook: (notebookId: string) => void;
  onOpenSettings: () => void;
  onToggleTheme: () => void;
  onImportSource: () => void;
  onViewSources: () => void;
  onViewNotes: () => void;
  onViewStudio: () => void;
}

function isMac(): boolean {
  return typeof navigator !== "undefined" && /Mac|iPad|iPhone|iPod/.test(navigator.platform);
}

/** Display text for the chords App.tsx actually binds. */
export function shortcutText(key: string, hasShift = false): string {
  if (isMac()) return hasShift ? `⌘⇧${key}` : `⌘${key}`;
  return hasShift ? `Ctrl+Shift+${key}` : `Ctrl+${key}`;
}

function Shortcut({ keys }: { keys: string }) {
  return <span className="gloss-kbd">{keys}</span>;
}

function Item({ value, icon, label, shortcut, onSelect, disabled, trailing }: {
  value: string;
  icon: ReactNode;
  label: string;
  shortcut?: string;
  onSelect: () => void;
  disabled?: boolean;
  trailing?: ReactNode;
}) {
  return (
    <CommandItem value={value} onSelect={onSelect} disabled={disabled}>
      {icon}
      <span className="gloss-command-label">{label}</span>
      {trailing}
      {shortcut && <Shortcut keys={shortcut} />}
    </CommandItem>
  );
}

export function CommandPalette({
  open,
  onClose,
  notebooks,
  activeNotebookId,
  theme = "dark",
  onNewChat,
  onNewNotebook,
  onSwitchNotebook,
  onOpenSettings,
  onToggleTheme,
  onImportSource,
  onViewSources,
  onViewNotes,
  onViewStudio,
}: CommandPaletteProps) {
  const dialogRef = useModalFocus(open, onClose);
  const run = (action: () => void) => {
    onClose();
    action();
  };
  const hasNotebook = activeNotebookId !== null;

  const handleOutsideMouseDown = (event: MouseEvent<HTMLDivElement>) => {
    if (event.target === event.currentTarget) {
      onClose();
    }
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key === "Escape") {
      event.preventDefault();
      onClose();
    }
  };

  if (!open) return null;

  const iconClass = "h-4 w-4 shrink-0";

  return (
    <div
      role="presentation"
      className="gloss-command-overlay"
      onMouseDown={handleOutsideMouseDown}
      onKeyDown={handleKeyDown}
    >
      <div ref={dialogRef} role="dialog" aria-modal="true" aria-label="Commands" tabIndex={-1} className="gloss-command-dialog" onMouseDown={(event) => event.stopPropagation()}>
        <Command className="gloss-command-root" shouldFilter loop>
          <div className="gloss-command-search-row">
            <Search className="h-4 w-4 shrink-0 text-text-muted" />
            <CommandInput
              autoFocus
              placeholder="Search commands and notebooks"
              className="gloss-command-input"
            />
            <span className="gloss-kbd">Esc</span>
          </div>

          <CommandList className="gloss-command-list">
            <CommandEmpty>No matching commands.</CommandEmpty>

            <CommandGroup heading="Actions">
              <Item value="new chat create conversation" icon={<MessageSquarePlus className={iconClass} />}
                label="New chat" shortcut={shortcutText("N")} disabled={!hasNotebook} onSelect={() => run(onNewChat)} />
              <Item value="import source add file upload" icon={<FilePlus2 className={iconClass} />}
                label="Import files…" shortcut={shortcutText("I")} disabled={!hasNotebook} onSelect={() => run(onImportSource)} />
              <Item value="new notebook create empty notebook" icon={<NotebookPen className={iconClass} />}
                label="New notebook" onSelect={() => run(onNewNotebook)} />
            </CommandGroup>

            <CommandGroup heading="Navigate">
              <Item value="view sources open sources library" icon={<Library className={iconClass} />}
                label="Sources" shortcut={shortcutText("1")} disabled={!hasNotebook} onSelect={() => run(onViewSources)} />
              <Item value="view notes open notes" icon={<StickyNote className={iconClass} />}
                label="Notes" shortcut={shortcutText("2")} disabled={!hasNotebook} onSelect={() => run(onViewNotes)} />
              <Item value="view studio open studio generate" icon={<Sparkles className={iconClass} />}
                label="Studio" shortcut={shortcutText("3")} disabled={!hasNotebook} onSelect={() => run(onViewStudio)} />
            </CommandGroup>

            <CommandGroup heading="Preferences">
              <Item value="open settings config providers models" icon={<Settings className={iconClass} />}
                label="Settings" shortcut={shortcutText(",")} onSelect={() => run(onOpenSettings)} />
              <Item value="toggle theme dark light appearance" icon={theme === "dark" ? <Sun className={iconClass} /> : <Moon className={iconClass} />}
                label={theme === "dark" ? "Switch to light theme" : "Switch to dark theme"} shortcut={shortcutText("L", true)}
                onSelect={() => run(onToggleTheme)} />
            </CommandGroup>

            <CommandGroup heading="Switch notebook">
              {notebooks.length === 0 ? (
                <CommandItem value="no notebooks" disabled onSelect={onClose}>
                  <BookOpen className={iconClass} />
                  <span className="gloss-command-label">No notebooks yet</span>
                </CommandItem>
              ) : (
                notebooks.map((notebook) => {
                  const isActive = notebook.id === activeNotebookId;
                  return (
                    <CommandItem
                      key={notebook.id}
                      value={`switch notebook ${notebook.name} ${notebook.id}`}
                      onSelect={() => {
                        onClose();
                        onSwitchNotebook(notebook.id);
                      }}
                    >
                      <BookOpen className={iconClass} />
                      <span className="gloss-command-label">{notebook.name}</span>
                      {typeof notebook.source_count === "number" && (
                        <span className="gloss-command-meta">{notebook.source_count} sources</span>
                      )}
                      {isActive ? <Check className="h-3.5 w-3.5 text-accent" aria-label="current" /> : null}
                    </CommandItem>
                  );
                })
              )}
            </CommandGroup>
          </CommandList>
          <div className="gloss-command-footer">
            <span><span className="gloss-kbd">↑</span> <span className="gloss-kbd">↓</span> navigate</span>
            <span><span className="gloss-kbd">↵</span> select</span>
            <span className="ml-auto">{shortcutText("K")} toggles this palette</span>
          </div>
        </Command>
      </div>
    </div>
  );
}
