import { afterEach, expect, it, vi } from 'vitest';
import { InterceptionController } from '@/background/interception';
import type { NativeClient } from '@/background/native-client';
import { MediaSniffer } from '@/background/sniffer';
import { loadPendingHandoffs } from '@/shared/storage';

afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals(); });
function fixture() {
  vi.useFakeTimers();
  const storage: Record<string, unknown> = {};
  const local = {
    get: async () => structuredClone(storage),
    set: vi.fn(async (value: object) => { Object.assign(storage, structuredClone(value)); }),
  };
  const native = {
    isConnected: () => true,
    getState: () => ({ status: 'connected' }),
    interceptDownload: vi.fn().mockResolvedValue({ accepted: true, task_id: 't', state: 'prepared' }),
    interceptAbort: vi.fn().mockResolvedValue({ state: 'aborted' }),
    interceptCommit: vi.fn().mockResolvedValue({ state: 'committed', task_id: 't' }),
    interceptStatus: vi.fn().mockResolvedValue({ state: 'prepared' }),
  };
  let create!: (item: object) => void;
  const downloads = {
    onCreated: { addListener: (callback: typeof create) => { create = callback; } },
    onDeterminingFilename: { addListener: vi.fn() },
    pause: vi.fn().mockResolvedValue(undefined), cancel: vi.fn().mockResolvedValue(undefined),
    erase: vi.fn().mockResolvedValue([]), resume: vi.fn().mockResolvedValue(undefined),
    search: vi.fn().mockResolvedValue([{ state: 'interrupted', url: 'https://test.com/file.zip' }]),
  };
  const session = { get: async () => ({}), set: vi.fn().mockResolvedValue(undefined) };
  vi.stubGlobal('chrome', { storage: { local, session, sync: session }, downloads, cookies: { getAll: async () => [] } });
  const controller = new InterceptionController(native as unknown as NativeClient, new MediaSniffer());
  controller.registerDownloadListeners();
  const start = async (count = 1) => {
    for (let id = 1; id <= count; id++) create({ id, url: 'https://test.com/file.zip', filename: 'file.zip', totalBytes: 5000000 });
    await vi.advanceTimersByTimeAsync(100);
    expect(downloads.pause).toHaveBeenCalledTimes(count);
  };
  return { controller, native, downloads, local, session, start };
}
it('resumes Chrome on prepare failure without canceling', async () => {
  const { start, downloads, native } = fixture();
  native.interceptDownload.mockRejectedValue(new Error('timeout'));
  await start();
  expect(downloads.resume).toHaveBeenCalledWith(1);
  expect(downloads.cancel).not.toHaveBeenCalled();
  expect(await loadPendingHandoffs()).toEqual({});
});
it('aborts before resuming when durable cancel intent cannot be recorded', async () => {
  const { start, downloads, native, local } = fixture();
  native.interceptDownload.mockImplementationOnce(async () => {
    local.set.mockRejectedValueOnce(new Error('storage full'));
    return { accepted: true, task_id: 't', state: 'prepared' };
  });
  await start();
  expect(downloads.cancel).not.toHaveBeenCalled();
  expect(native.interceptAbort).toHaveBeenCalledBefore(downloads.resume);
});
it('retains two concurrent unknown commits across long disconnection and retries prepared only', async () => {
  const { controller, start, downloads, native } = fixture();
  native.interceptCommit.mockRejectedValueOnce(new Error('timeout')).mockResolvedValueOnce({ state: 'unknown' });
  await start(2);
  const ids = Object.keys(await loadPendingHandoffs());
  expect(ids).toHaveLength(2);
  expect(downloads.erase).not.toHaveBeenCalled();
  vi.setSystemTime(Date.now() + 3600000);
  native.interceptStatus.mockRejectedValueOnce(new Error('disconnected')).mockResolvedValueOnce({ state: 'unknown' });
  await controller.reconcilePendingHandoffs();
  expect(Object.keys(await loadPendingHandoffs())).toEqual(ids);
  native.interceptStatus.mockResolvedValueOnce({ state: 'committed' });
  await Promise.all([controller.reconcilePendingHandoffs(), controller.reconcilePendingHandoffs()]);
  expect(native.interceptCommit).toHaveBeenCalledTimes(3);
  expect(native.interceptCommit).toHaveBeenLastCalledWith(ids[1]);
  expect(await loadPendingHandoffs()).toEqual({});
  expect(downloads.resume).not.toHaveBeenCalled();
  expect(native.interceptAbort).not.toHaveBeenCalled();
});
it('uses actual Chrome state after a rejected cancel promise', async () => {
  const { controller, start, downloads, native } = fixture();
  downloads.cancel.mockRejectedValueOnce(new Error('unknown outcome'));
  await start();
  expect(Object.values(await loadPendingHandoffs())[0].phase).toBe('canceling');
  await controller.reconcilePendingHandoffs();
  expect(native.interceptCommit).toHaveBeenCalledOnce();
  expect(downloads.resume).not.toHaveBeenCalled();
});
it('ignores history, erase and toast failures after a confirmed commit', async () => {
  const { controller, start, downloads, native, session } = fixture();
  const onToast = vi.fn(() => { throw new Error('toast failed'); });
  controller.setCallbacks({ onToast, onBadgeFlash: vi.fn() });
  downloads.erase.mockRejectedValue(new Error('erase failed'));
  session.set.mockRejectedValue(new Error('history failed'));
  await start();
  expect(onToast).toHaveBeenCalledOnce();
  expect(await loadPendingHandoffs()).toEqual({});
  expect(downloads.resume).not.toHaveBeenCalled();
  expect(native.interceptAbort).not.toHaveBeenCalled();
});
it('recovers from a lost post-cancel write and a simultaneous commit timeout', async () => {
  const { controller, start, downloads, native, local } = fixture();
  downloads.cancel.mockImplementationOnce(async () => { local.set.mockRejectedValueOnce(new Error('disk')); });
  native.interceptCommit.mockRejectedValueOnce(new Error('timeout'));
  await start();
  expect(Object.values(await loadPendingHandoffs())[0].phase).toBe('canceling');
  await controller.reconcilePendingHandoffs();
  expect(native.interceptCommit).toHaveBeenCalledTimes(2);
  expect(downloads.resume).not.toHaveBeenCalled();
  expect(await loadPendingHandoffs()).toEqual({});
});

it('holds filename synchronously and aborts if Chrome completed while cancel was in flight', async () => {
  const { start, native, downloads } = fixture();
  downloads.search.mockResolvedValue([{state:'complete'}]);
  const pending = start();
  const determine = downloads.onDeterminingFilename.addListener.mock.calls[0][0];
  const suggest = vi.fn();
  expect(determine({id:1,filename:'archive.zip'},suggest)).toBe(true);
  await pending;
  expect(native.interceptCommit).not.toHaveBeenCalled();
  expect(native.interceptAbort).toHaveBeenCalledOnce();
  expect(downloads.erase).not.toHaveBeenCalled();
  expect(suggest).toHaveBeenCalledOnce();
});
it('retains abort_pending when both prepare and abort replies are lost',async () => {
  const {start,native,controller} = fixture();
  native.interceptDownload.mockRejectedValueOnce(new Error('lost'));
  native.interceptAbort.mockRejectedValueOnce(new Error('offline'));
  await start();
  expect(Object.values(await loadPendingHandoffs())[0].phase).toBe('abort_pending');
  await controller.reconcilePendingHandoffs();
  expect(await loadPendingHandoffs()).toEqual({});
});
