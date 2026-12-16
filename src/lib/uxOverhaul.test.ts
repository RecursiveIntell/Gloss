import { beforeEach, describe, expect, it, vi } from 'vitest';
import { citationRefNumber, conversationLabel } from '../components/chat/ChatPanel';
import { locateExcerpt } from '../components/sources/SourceViewerModal';
import { shortcutText } from '../components/CommandPalette';
import { useUiStore } from '../stores/uiStore';

vi.mock('../lib/tauri', () => ({
  getAllModels: vi.fn(),
  refreshModels: vi.fn(),
  getSettings: vi.fn(),
}));
vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {}, removeItem: () => {} });

describe('citation chip numbering', () => {
  const kelp = { chunk_id: 'kelp-c0', source_id: 'kelp', source_title: 'Kelp forests' };
  const tide = { chunk_id: 'tide-c0', source_id: 'tide', source_title: 'Tidepool ecology' };
  const anchors = [
    { ref_number: 1, source_id: 'tide', chunk_id: 'tide-c0', quote_digest: 'a', evidence_class: 'bm25_only' },
    { ref_number: 2, source_id: 'kelp', chunk_id: 'kelp-c0', quote_digest: 'b', evidence_class: 'bm25_only' },
  ];

  it('labels a citation with the passage number the answer cited, not its list position', () => {
    // Regression: an answer citing only [2] produced one citation; the chip
    // used to render "[1]" because it numbered by array index.
    expect(citationRefNumber(kelp, anchors, 0)).toBe(2);
    expect(citationRefNumber(tide, anchors, 1)).toBe(1);
  });

  it('falls back to list position only when no anchor was captured (legacy receipts)', () => {
    expect(citationRefNumber(kelp, [], 0)).toBe(1);
    expect(citationRefNumber(kelp, undefined, 3)).toBe(4);
  });
});

describe('conversation labels', () => {
  it('prefers the saved title and never shows a raw id', () => {
    expect(conversationLabel({ id: 'f450d1b9-390b', title: 'Keystone predators' })).toBe('Keystone predators');
    const fallback = conversationLabel({ id: 'f450d1b9-390b', created_at: '2026-12-13 00:17:33' });
    expect(fallback).toMatch(/^New chat · /);
    expect(fallback).not.toContain('f450d1b9');
    expect(conversationLabel({ id: 'abc', title: '   ' })).toBe('New chat');
  });
});

describe('source viewer excerpt location', () => {
  const text = 'Intro.\nTidepools form in rocky intertidal zones.  Ochre sea stars (Pisaster ochraceus) are a keystone predator.\nMore.';
  it('finds a whitespace-normalized quote and returns its span', () => {
    const quote = 'Ochre sea stars (Pisaster ochraceus) are a keystone predator.';
    const range = locateExcerpt(text, quote);
    expect(range).not.toBeNull();
    expect(text.slice(range![0], range![0] + 15)).toBe('Ochre sea stars');
  });
  it('matches a truncated 200-char prefix quote and rejects absent or tiny quotes', () => {
    expect(locateExcerpt(text, 'Tidepools form in rocky\nintertidal zones. Ochre sea stars (Pisaster ochraceus) are a keystone predator. EXTRA TAIL NOT IN SOURCE')).not.toBeNull();
    expect(locateExcerpt(text, 'This sentence does not appear in the source at all.')).toBeNull();
    expect(locateExcerpt(text, 'short')).toBeNull();
    expect(locateExcerpt('', 'anything at all here')).toBeNull();
  });
});

describe('layout intents and shortcuts', () => {
  beforeEach(() => useUiStore.setState({ layoutIntent: null, settingsOpen: false, commandPaletteOpen: true }));
  it('issues monotonically sequenced one-shot layout requests', () => {
    useUiStore.getState().requestLayout('inspector', 'studio');
    const first = useUiStore.getState().layoutIntent!;
    useUiStore.getState().requestLayout('inspector', 'studio');
    const second = useUiStore.getState().layoutIntent!;
    expect(first).toMatchObject({ panel: 'inspector', tab: 'studio' });
    expect(second.seq).toBeGreaterThan(first.seq);
  });
  it('opening settings closes the command palette (single modal owner)', () => {
    useUiStore.getState().setSettingsOpen(true);
    expect(useUiStore.getState()).toMatchObject({ settingsOpen: true, commandPaletteOpen: false });
  });
  it('renders the chords App binds', () => {
    expect(shortcutText('L', true)).toMatch(/(⌘⇧L|Ctrl\+Shift\+L)/);
    expect(shortcutText('N')).toMatch(/(⌘N|Ctrl\+N)/);
  });
});

describe('startup model readiness', () => {
  it('refreshes providers once when the persisted registry cannot serve the selected model', async () => {
    const api = await import('../lib/tauri');
    const { useSettingsStore } = await import('../stores/settingsStore');
    const ready = [{ id: 'qwen3.5:4b', provider_id: 'ollama', display_name: 'qwen3.5:4b', available: true, stale: false }];
    vi.mocked(api.getAllModels).mockResolvedValueOnce([]).mockResolvedValueOnce(ready as never);
    vi.mocked(api.refreshModels).mockResolvedValueOnce([] as never);
    useSettingsStore.setState({ settings: { default_provider: 'ollama', default_model: 'qwen3.5:4b' }, activeModel: 'qwen3.5:4b', models: [], modelsLoaded: false });
    await Promise.all([
      useSettingsStore.getState().ensureModelsReady(),
      useSettingsStore.getState().ensureModelsReady(),
    ]);
    expect(api.refreshModels).toHaveBeenCalledTimes(1);
    expect(api.refreshModels).toHaveBeenCalledWith('ollama');
    expect(useSettingsStore.getState().selectionError).toBeNull();
    expect(useSettingsStore.getState().models).toHaveLength(1);
  });

  it('does not contact providers when the persisted registry already serves the model', async () => {
    const api = await import('../lib/tauri');
    const { useSettingsStore } = await import('../stores/settingsStore');
    vi.mocked(api.refreshModels).mockClear();
    vi.mocked(api.getAllModels).mockResolvedValueOnce([{ id: 'm', provider_id: 'ollama', display_name: 'm', available: true, stale: false }] as never);
    useSettingsStore.setState({ settings: { default_provider: 'ollama', default_model: 'm' }, activeModel: 'm' });
    await useSettingsStore.getState().ensureModelsReady();
    expect(api.refreshModels).not.toHaveBeenCalled();
  });
});
