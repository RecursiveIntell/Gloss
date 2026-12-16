import { create } from 'zustand';

export type ThemeMode = 'dark' | 'light';
export type InspectorTab = 'notes' | 'studio' | 'prompt' | 'evidence' | 'receipt' | 'diagnostics' | 'memory' | 'sources';

/**
 * A one-shot layout request (command palette, shortcuts, onboarding). The
 * notebook layout owns its panel state and consumes each request by `seq`;
 * nothing outside the layout clicks layout buttons through the DOM.
 */
export interface LayoutIntent {
  seq: number;
  panel: 'sources' | 'inspector' | 'chat';
  tab?: InspectorTab;
}

interface UiStore {
  commandPaletteOpen: boolean;
  settingsOpen: boolean;
  theme: ThemeMode;
  layoutIntent: LayoutIntent | null;
  setCommandPaletteOpen: (open: boolean) => void;
  toggleCommandPaletteOpen: () => void;
  setSettingsOpen: (open: boolean) => void;
  toggleSettingsOpen: () => void;
  setTheme: (theme: ThemeMode) => void;
  toggleTheme: () => void;
  requestLayout: (panel: LayoutIntent['panel'], tab?: InspectorTab) => void;
}

const THEME_KEY = 'gloss:theme';

function readTheme(): ThemeMode {
  try {
    const saved = localStorage.getItem(THEME_KEY);
    return saved === 'light' ? 'light' : 'dark';
  } catch {
    return 'dark';
  }
}

let layoutSeq = 0;

export const useUiStore = create<UiStore>((set, get) => ({
  commandPaletteOpen: false,
  settingsOpen: false,
  theme: readTheme(),
  layoutIntent: null,

  setCommandPaletteOpen: (open) => set({ commandPaletteOpen: open }),

  toggleCommandPaletteOpen: () => set({ commandPaletteOpen: !get().commandPaletteOpen }),

  setSettingsOpen: (open) => set({ settingsOpen: open, commandPaletteOpen: open ? false : get().commandPaletteOpen }),

  toggleSettingsOpen: () => get().setSettingsOpen(!get().settingsOpen),

  setTheme: (theme) => {
    try {
      localStorage.setItem(THEME_KEY, theme);
    } catch {
      // localStorage can fail in restricted environments; UI still works with memory state.
    }
    set({ theme });
  },

  toggleTheme: () => {
    const next = get().theme === 'dark' ? 'light' : 'dark';
    get().setTheme(next);
  },

  requestLayout: (panel, tab) => set({ layoutIntent: { seq: ++layoutSeq, panel, tab } }),
}));
