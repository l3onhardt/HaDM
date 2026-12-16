// @vitest-environment jsdom
import { act, createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, it, vi } from 'vitest';
import { usePdmStore } from '../src/store/usePdmStore';
import type { Row, WsEvent } from '../src/types/ipc';

const client = vi.hoisted(() => ({
  getHealth: vi.fn(async () => ({ state: 'ready', boot_id: 'test' })),
  getStats: vi.fn(async () => ({ at_ms: 100, down_Bps: 42 })),
  getSettings: vi.fn(async () => null),
  getUpdateStatus: vi.fn(async () => null),
  getBrowserStatus: vi.fn(async () => null),
  listTasks: vi.fn<() => Promise<Row[]>>(),
  subscribe: vi.fn<(handler: (ev: WsEvent) => void) => () => void>(() => () => {}),
  updateSubscription: vi.fn(),
  retryTask: vi.fn<() => Promise<Row>>(),
}));
vi.mock('../src/lib/daemonClient', () => ({ daemonClient: client }));

it('keeps one subscription through 20 identical snapshots and ignores old WS and REST rows', async () => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  const task = { id: 'one', rev: 3, status: 'failed', filename: 'one.mp4' } as Row;
  client.listTasks.mockResolvedValue([task]);
  const root = createRoot(document.createElement('div'));
  let store!: ReturnType<typeof usePdmStore>;
  function Harness() {
    store = usePdmStore();
    return null;
  }
  try {
    await act(async () => { root.render(createElement(Harness)); });
    const emit = client.subscribe.mock.calls[0][0];
    const initial = store.rowsMap;
    for (let i = 0; i < 20; i++) {
      await act(async () => emit({ type: 'snapshot', payload: { rows: [{ ...task }], boot_id: 'test', stats: null } }));
    }
    expect(client.updateSubscription).toHaveBeenCalledTimes(1);
    expect(client.getUpdateStatus).toHaveBeenCalledTimes(1);
    expect(store.rowsMap).toBe(initial);
    expect(store.globalHistory).toEqual([{ at_ms: 100, speed_Bps: 42 }]);
    const fresh = { ...task, rev: 6 };
    client.retryTask.mockResolvedValue({ ...task, rev: 4, status: 'queued' });
    await act(async () => {
      const retry = store.togglePauseRow(task);
      emit({ type: 'task.updated', payload: fresh });
      emit({ type: 'task.state_changed', payload: { from: 'failed', row: task } });
      emit({ type: 'snapshot', payload: { rows: [task], boot_id: 'test', stats: null } });
      await retry;
    });
    expect(store.rowsMap.get(task.id)).toEqual(fresh);
    expect(client.updateSubscription).toHaveBeenCalledTimes(1);
  } finally {
    await act(async () => root.unmount());
    vi.unstubAllGlobals();
  }
});
