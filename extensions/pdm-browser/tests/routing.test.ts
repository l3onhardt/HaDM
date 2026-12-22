import { afterEach, expect, it, vi } from 'vitest';
import { TaskUpdates } from '@/background/tasks';
import { NativeClient } from '@/background/native-client';
import { collectCookiesForUrl, cookieStore } from '@/background/sniffer';
import { compileInterceptionRules, DEFAULT_INTERCEPTION_RULES, evaluateInterception } from '@/shared/rules';
import { encodePostBody } from '@/background/sniffer';
import { isPrivateOrLoopbackHost } from '@/shared/rules';
import { downloadMessage, type Choice } from '@/shared/quality';
import { DEFAULT_SETTINGS } from '@/shared/storage';
it('distinguishes IPv6 literals from fc and fd domain prefixes', () => {
  for (const host of ['fc2.com', 'fd.example.org']) expect(isPrivateOrLoopbackHost(host)).toBe(false);
  for (const host of ['[fc00::1]', '[fd12::3]', 'fe80::1']) expect(isPrivateOrLoopbackHost(host)).toBe(true);
});
it('rejects missing and multipart POST including raw bytes', () => {
  expect(encodePostBody(undefined, undefined).replayable).toBe(false);
  const body = { raw: [{ bytes: new Uint8Array([1, 2]).buffer }] };
  expect(encodePostBody(body, 'multipart/form-data; boundary=test').replayable).toBe(false);
  expect(encodePostBody(body, 'application/octet-stream').base64).toBe('AQI=');
});
it('honors a one-off container choice', () => {
  const choice: Choice = {
    id: 'v',
    height: 720,
    hdr: false,
    fps: 30,
    codec: 'avc',
    containers: ['mp4', 'mkv'],
    bytes: null,
    kind: 'video',
    audio: [],
    message: () => ({ type: 'resolve.download', request: { resolution_id: 'id', revision: 1, variant_id: 'v' } }),
  };
  expect(downloadMessage(choice, { ...DEFAULT_SETTINGS, container: 'mp4' }, undefined, 'mkv')).toMatchObject({
    request: { container: 'mkv' },
  });
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

it('does not force a non-replayable POST even with Shift+Alt', () => {
  const result = evaluateInterception({
    url: 'https://example.org/archive.zip',
    shiftAltForce: true,
    isPost: true,
    postReplayable: false,
    daemonConnected: true,
    explicitlyQuit: false,
    siteOverride: null,
    localPause: null,
    compiled: compileInterceptionRules(1, DEFAULT_INTERCEPTION_RULES),
  });
  expect(result).toEqual({ action: 'skip', reason: 'post_not_replayable' });
});

it('uses the incognito tab store for both cookie queries and fails closed for a missing tab', async () => {
  const getAll = vi
    .fn()
    .mockRejectedValueOnce(new Error('partition unavailable'))
    .mockResolvedValue([{ name: 'private', value: '1' }]);
  vi.stubGlobal('chrome', {
    cookies: {
      getAll,
      getAllCookieStores: async () => [
        { id: 'normal', tabIds: [1] },
        { id: 'private', tabIds: [2] },
      ],
    },
  });
  expect(await cookieStore(3, true)).toBeNull();
  const store = await cookieStore(2, true);
  expect(store).toBe('private');
  expect(await collectCookiesForUrl('https://example.org', 'https://example.org', store!)).toBe('private=1');
  expect(getAll.mock.calls.map(([query]) => query.storeId)).toEqual(['private', 'private']);
});

it('restores pending tasks after their tabs close and reconciles offline cancellation', async () => {
  const session = {
    get: async () => ({
      'task.owner.first': 4,
      'task.owner.second': 4,
      'sent.tasks': [
        { task_id: 'first', waiting: true },
        { task_id: 'second', waiting: true },
      ],
    }),
    remove: vi.fn().mockResolvedValue(undefined),
    set: vi.fn().mockResolvedValue(undefined),
  };
  const sendMessage = vi.fn().mockResolvedValue(undefined);
  vi.stubGlobal('chrome', { storage: { session }, runtime: { sendMessage } });
  const taskStatus = vi
    .fn()
    .mockRejectedValueOnce({ code: 'AWAITING_CONFIRMATION' })
    .mockRejectedValueOnce({ code: 'NOT_FOUND' });
  const tasks = new TaskUpdates({ taskStatus, supports: () => true } as unknown as NativeClient);
  await tasks.restore();
  tasks.clear(4);
  await tasks.reconnect();
  expect(tasks.isWaiting('first')).toBe(true);
  expect(tasks.isWaiting('second')).toBe(false);
  tasks.update({ id: 'first', rev: 3, filename: 'file.zip', status: 'running' } as Parameters<
    TaskUpdates['update']
  >[0]);
  expect(tasks.hasWaiting()).toBe(false);
  expect(sendMessage).toHaveBeenCalledWith(expect.objectContaining({ tabId: -1, type: 'sw.task' }));
});

it('renegotiates download.draft after DAEMON_DRAINING', async () => {
  vi.useFakeTimers();
  let receive!: (message: object) => void;
  const postMessage = vi.fn(({ id, type }) => {
    if (type === 'hello')
      receive({ id, version: 1, type: 'hello.result', payload: { running: true, capabilities: ['download.draft'] } });
    else
      receive({
        id,
        version: 1,
        type: 'error',
        payload: { code: 'DAEMON_DRAINING', message: 'Restarting', retryable: true },
      });
  });
  vi.stubGlobal('chrome', {
    storage: { local: { get: async () => ({ profile_id: crypto.randomUUID() }) } },
    runtime: {
      connectNative: () => ({
        onMessage: {
          addListener: (handler: typeof receive) => {
            receive = handler;
          },
        },
        onDisconnect: { addListener: vi.fn() },
        postMessage,
      }),
    },
  });
  const native = new NativeClient();
  await native.connect();
  expect(native.supports('download.draft')).toBe(true);
  await expect(native.taskStatus('task')).rejects.toMatchObject({ code: 'DAEMON_DRAINING' });
  expect(native.getState().explicitlyQuit).toBe(false);
  await vi.advanceTimersByTimeAsync(1050);
  expect(native.isConnected()).toBe(true);
  expect(postMessage.mock.calls.filter(([msg]) => msg.type === 'hello')).toHaveLength(2);
});
