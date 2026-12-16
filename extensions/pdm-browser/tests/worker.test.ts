import { afterEach, expect, it, vi } from 'vitest';
import type { ContentToSwMessage, NativeRequest } from '@/shared/types';

afterEach(() => { vi.unstubAllGlobals(); vi.useRealTimers(); });

function storage() {
  const data: Record<string, unknown> = {};
  return {
    get: async () => structuredClone(data),
    set: async (value: object) => { Object.assign(data, structuredClone(value)); },
    remove: async (key: string) => { delete data[key]; },
  };
}

it('routes a resolution and task through the worker, isolates the frame and leaves the desktop in the background', async () => {
  vi.useFakeTimers();
  const url = 'https://www.youtube.com/watch?v=abcdefghijk';
  const tab = { id: 21, url, title: 'Film' };
  const sender = { url, tab, frameId: 0, documentId: 'film' };
  const event = { addListener: vi.fn() };
  const onMessage = { addListener: vi.fn() };
  const portMessage = { addListener: vi.fn() };
  const toTab = vi.fn().mockResolvedValue(undefined);
  const toPopup = vi.fn().mockResolvedValue(undefined);
  const getCookies = vi.fn().mockResolvedValue([]);
  const local = storage(), session = storage(), sync = storage();
  const push = (type: string, payload: object, id: string | null = null) => portMessage.addListener.mock.calls[0][0]({ id, type, payload, version: 1 });
  const resolution = { resolution_id: 'r', revision: 1, status: 'resolving', plan: null, error: null };
  const response: Record<string, object> = {
    hello: { running: true, daemon_version: '1.0.0', boot_id: 'boot', rules: null },
    'media.resolve.start': resolution,
    'media.resolve.download': { task_id: 'file' },
    'media.task.status': { id: 'file', rev: 1, status: 'running', filename: 'film.mp4' },
    'media.task.reveal': { id: 'file', launched: true },
    'media.resolve.cancel': { ...resolution, status: 'canceled' },
  };
  const postMessage = vi.fn((msg: NativeRequest) => {
    queueMicrotask(() => push(msg.type + '.result', response[msg.type], msg.id));
  });
  vi.stubGlobal('chrome', {
    runtime: { onInstalled: event, onStartup: event, onMessage, sendMessage: toPopup,
      connectNative: () => ({ onMessage: portMessage, onDisconnect: event, postMessage }) },
    tabs: { onRemoved: event, onUpdated: event, get: async () => tab, query: async () => [tab], sendMessage: toTab },
    action: { setBadgeText: async () => {}, setBadgeBackgroundColor: async () => {} },
    storage: { local, session, sync, onChanged: event }, cookies: { getAll: getCookies },
    webRequest: { onBeforeRequest: event, onBeforeRedirect: event, onSendHeaders: event, onHeadersReceived: event },
    downloads: { onCreated: event, onDeterminingFilename: event },
    alarms: { onAlarm: event }, contextMenus: { onClicked: event }, commands: { onCommand: event },
  });
  await import('@/background/index');
  const send = (msg: ContentToSwMessage) => new Promise(resolve => onMessage.addListener.mock.calls[0][0](msg, sender, resolve));
  await vi.advanceTimersByTimeAsync(1);
  await send({ type: 'media.request_tab_items', generation: 0 });
  await vi.advanceTimersByTimeAsync(1);
  expect(getCookies).not.toHaveBeenCalled();
  expect(postMessage).toHaveBeenCalledWith(expect.objectContaining({ type: 'media.resolve.start', payload: expect.objectContaining({ url }) }));
  const ready = { ...resolution, revision: 2, status: 'ready', plan: {
    metadata: { title: 'Film' }, variants: [{ id: 'hd', has_audio: true, audio_ids: [] }],
  } };
  push('media.resolve.updated', ready);
  await vi.advanceTimersByTimeAsync(1);
  expect(toTab).toHaveBeenCalledWith(21, expect.objectContaining({ session: expect.objectContaining({ result: ready }) }), { frameId: 0 });
  expect(toPopup).toHaveBeenCalledWith(expect.objectContaining({ type: 'popup.media_updated', tabId: 21 }));
  const request = { resolution_id: 'r', revision: 2, variant_id: 'hd' };
  sender.frameId = 2;
  expect(await send({ type: 'resolve.download', request })).toMatchObject({ ok: false });
  sender.frameId = 0;
  expect(await send({ type: 'resolve.download', request })).toMatchObject({ ok: true, task_id: 'file' });
  await vi.advanceTimersByTimeAsync(1);
  const completed = { id: 'file', filename: 'film.mp4', rev: 2, status: 'completed', fraction_ppm: 1000000 };
  push('media.task.updated', completed);
  expect(toTab).toHaveBeenCalledWith(21, { type: 'sw.task', task: completed }, { frameId: 0 });
  expect(await send({ type: 'task.reveal', task_id: 'file' })).toMatchObject({ ok: true, launched: true });
  expect(postMessage.mock.calls.map(([m]) => m.type)).not.toContain('ui.open');
  push('settings.updated', { rev: 3, locale: 'en-US', media_preferences: { quality_preset: '4k', max_height: 2160,
    prefer_fps60: true, prefer_hdr: false, default_container: 'original', auto_download_preferred: false } });
  await vi.advanceTimersByTimeAsync(1);
  expect(await sync.get()).toMatchObject({ settings: { locale: 'en-US', qualityHeight: 2160 } });
  sender.url = 'https://www.youtube.com/';
  await send({ type: 'content.spa_navigate', url: sender.url, generation: 1, pageTitle: 'Home' });
  expect(postMessage).toHaveBeenCalledWith(expect.objectContaining({ type: 'media.resolve.cancel', payload: { resolution_id: 'r' } }));
});
