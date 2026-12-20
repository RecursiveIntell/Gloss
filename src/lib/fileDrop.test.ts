import { beforeEach, describe, expect, it, vi } from 'vitest';
import { onFileDrop } from './events';

const { listen } = vi.hoisted(() => ({ listen: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen }));

describe('native file drop subscription', () => {
  beforeEach(() => listen.mockReset());

  it('passes paths only on drop and removes all four listeners on cleanup', async () => {
    const handlers = new Map<string, (event: { payload: unknown }) => void>();
    const remove = vi.fn();
    listen.mockImplementation(async (name, handler) => {
      handlers.set(name, handler);
      return () => remove(name);
    });
    const callback = vi.fn();
    const unlisten = await onFileDrop(callback);
    const payload = { paths: ['/tmp/notes.md'], position: { x: 5, y: 8 } };
    handlers.get('tauri://drag-enter')!({ payload });
    handlers.get('tauri://drag-over')!({ payload: { position: payload.position } });
    handlers.get('tauri://drag-leave')!({ payload: null });
    handlers.get('tauri://drag-drop')!({ payload });
    expect(callback.mock.calls).toEqual([
      [{ type: 'enter' }], [{ type: 'over' }], [{ type: 'leave' }],
      [{ type: 'drop', paths: ['/tmp/notes.md'] }],
    ]);
    unlisten();
    expect(remove.mock.calls.flat()).toEqual([...handlers.keys()]);
  });

  it('removes successful subscriptions if another registration fails', async () => {
    const remove = vi.fn();
    listen.mockResolvedValue(remove).mockRejectedValueOnce(new Error('unavailable'));
    await expect(onFileDrop(vi.fn())).rejects.toThrow('unavailable');
    expect(remove).toHaveBeenCalledTimes(3);
  });
});
