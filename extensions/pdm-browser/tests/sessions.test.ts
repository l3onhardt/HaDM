import { afterEach, expect, it, vi } from 'vitest';
import { choicesFor, rank, downloadMessage } from '@/shared/quality';
import { DEFAULT_SETTINGS, loadSentTasks, recordSentTask } from '@/shared/storage';
import type { MediaResolution } from '@/shared/types';
import { MediaSessions } from '@/background/sessions';
import { CAPABILITIES, NativeClient } from '@/background/native-client';

afterEach(() => { vi.unstubAllGlobals(); });
const result = (id: string, revision = 1): MediaResolution => ({
  resolution_id: id, revision, status: 'resolving', plan: null, error: null,
});
function ready(): MediaResolution {
  return { ...result('r', 5), status: 'ready', plan: {
    identity: { provider: 'youtube', id: 'abcdefghijk', part: null },
    metadata: { title: 'Test', site_name: 'YouTube', duration_ms: 3000, thumbnail_id: null, uploader: null },
    subtitles: [],
    variants: [2160,1080,1080,720,4320].map((height,i) => ({ id: 'v'+i, height, fps: i === 2 ? 60 : 30,
      quality_label: height + 'P', hdr: false, width: null, codec: 'avc', estimated_bytes: null, is_exact_size: false,
      delivery_plan: 'paired', format_selector: '', has_audio: false, audio_only: false,
      audio_ids: i === 4 ? [] : ['a'], container: 'mp4' })),
    audio_tracks: [{ id: 'a', codec: 'aac', language: null, bitrate_bps: 128000, estimated_bytes: null, container: 'm4a' }],
  } };
}
const frame = { tabId: 7, frameId: 0, generation: 1, url: 'https://www.youtube.com/shorts/abcdefghijk' };
function sessionFixture() {
  const data: Record<string, unknown> = {};
  vi.stubGlobal('chrome', { storage: { session: {
    set: async (v: object) => Object.assign(data,v), get: async () => data, remove: async (k: string) => delete data[k],
  } } });
  const native = {
    isConnected: () => true, resolveStart: vi.fn(async () => result('r')),
    resolveCancel: vi.fn(async (id: string) => result(id)), resolveStatus: vi.fn(async () => ready()),
    resolveDownload: vi.fn(async () => ({ task_id: 't' })),
  };
  const changed = vi.fn();
  const create = () => new MediaSessions(native, async url => ({ referer: url }), changed);
  return { sessions: create(), create, native, data, changed };
}
it('coalesces starts, handles push before the reply, prevents revision rollback, restores by ID', async () => {
  const { sessions, native, create, changed, data } = sessionFixture();
  const pending = sessions.start(frame, false, { data: { dummy: 'playinfo' }, fingerprint: 'fp' });
  const duplicate = sessions.start(frame);
  sessions.update(ready());
  await Promise.all([pending,duplicate]);
  expect(native.resolveStart).toHaveBeenCalledTimes(1);
  sessions.update(result('r', 3));
  expect(sessions.get(7,0)?.result?.status).toBe('ready');
  expect(changed).toHaveBeenCalledWith(7);
  expect(JSON.stringify(data)).not.toContain('playinfo');
  const restored = create();
  await restored.restore();
  await restored.reconnect();
  expect(native.resolveStatus).toHaveBeenCalledWith('r');
  expect(restored.get(7,0)?.result?.status).toBe('ready');
});
it('cancels the late start from an old SPA generation and ignores its push', async () => {
  const { sessions, native } = sessionFixture();
  let release!: (v: MediaResolution) => void;
  native.resolveStart.mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
  const old = sessions.start(frame);
  await Promise.resolve();
  await sessions.start({ ...frame, generation: 2, url: frame.url + '2' });
  release(result('old'));
  await old;
  sessions.update(result('old', 9));
  expect(native.resolveCancel).toHaveBeenCalledWith('old');
  expect(sessions.get(7,0)?.result?.resolution_id).toBe('r');
  sessions.clear(7,0);
  expect(native.resolveCancel).toHaveBeenCalledWith('r');
});
it('coalesces a page start with immediately available Bilibili playinfo', async () => {
  const { sessions, native } = sessionFixture();
  const bili = { ...frame, url: 'https://www.bilibili.com/video/BV1/' };
  await Promise.all([sessions.start(bili), sessions.start(bili, false, { data: { cid: 11 }, cid: '11', fingerprint: '11' })]);
  expect(native.resolveStart).toHaveBeenCalledOnce();
  expect(native.resolveStart).toHaveBeenCalledWith(expect.objectContaining({ captured: { cid: 11 } }));
  sessions.clear(7);
});
it('replaces a Bilibili session when the CID changes at the same URL', async () => {
  const { sessions, native } = sessionFixture();
  const bili = { ...frame, url: 'https://www.bilibili.com/video/BV1/' };
  native.resolveStart.mockResolvedValueOnce(result('one')).mockResolvedValueOnce(result('two'));
  await sessions.start(bili, false, { data: { cid: 11 }, cid: '11', fingerprint: '11' });
  await sessions.start({ ...bili, generation: 2 }, false, { data: { cid: 12 }, cid: '12', fingerprint: '12' });
  sessions.update(result('one', 42));
  expect(sessions.get(7,0)?.result?.resolution_id).toBe('two');
  expect(native.resolveCancel).toHaveBeenCalledWith('one');
  expect(native.resolveStart).toHaveBeenLastCalledWith({ url: bili.url, headers: { referer: bili.url }, captured: { cid: 12 } });
  sessions.clear(7);
});
it('preserves simultaneous task history updates', async () => {
  sessionFixture();
  await Promise.all(['a','b','c'].map(task_id => recordSentTask({ task_id, filename: task_id, sent_at_ms: 10 })));
  expect((await loadSentTasks()).map(x => x.task_id)).toEqual(['c','b','a']);
});
it('selects 1080p60, falls back to 720p, remembers 4K, never defaults to silent 8K', async () => {
  const { sessions, native } = sessionFixture();
  await sessions.start(frame);
  sessions.update(ready());
  const options = choicesFor(sessions.get(7,0));
  const { tiers, best } = rank(options, DEFAULT_SETTINGS);
  expect(tiers).toHaveLength(3);
  if (!best) throw Error('missing audible tier');
  expect(best.id).toBe('v2');
  expect(rank(options.filter(x => x.height <= 720), DEFAULT_SETTINGS).best?.height).toBe(720);
  expect(rank(options, { ...DEFAULT_SETTINGS, qualityHeight: 2160 }).best?.height).toBe(2160);
  const message = downloadMessage(best, DEFAULT_SETTINGS);
  if (message.type !== 'resolve.download') throw Error('wrong RPC');
  await sessions.download(7,0,message.request);
  expect(native.resolveDownload).toHaveBeenCalledWith(expect.objectContaining({ resolution_id: 'r', revision: 5, variant_id: 'v2', audio_id: 'a', start: true }));
  await expect(sessions.download(7,1,message.request)).rejects.toMatchObject({ code: 'STALE_MEDIA' });
});
it('negotiates all capabilities and dispatches id-null events without consuming RPCs', async () => {
  let listener!: (e: unknown) => void;
  const posted = vi.fn((msg: { id: string; type: string }) => queueMicrotask(() => listener({
    id: msg.id, type: msg.type + '.result', payload: { running: true }, version: 1,
  })));
  vi.stubGlobal('chrome', { runtime: { connectNative: () => ({ postMessage: posted,
    onMessage: { addListener: (fn: typeof listener) => { listener = fn; } }, onDisconnect: { addListener: vi.fn() } }) },
    storage: { local: { get: async () => ({ profile_id: 'a'.repeat(36) }) } } });
  const client = new NativeClient();
  const events = vi.fn();
  client.onEvent(events);
  await client.connect();
  expect(posted).toHaveBeenCalledWith(expect.objectContaining({ payload: expect.objectContaining({ capabilities: CAPABILITIES }) }));
  for (const type of ['media.resolve.updated','media.task.updated','settings.updated']) listener({ id: null, version: 1, type, payload: {} });
  expect(events).toHaveBeenCalledTimes(3);
});

it('transparently refreshes an expired resolution before download', async () => {
  const {sessions,native}=sessionFixture();
  await sessions.start(frame);
  sessions.update({...ready(),expires_ms:Date.now()-1});
  native.resolveStart.mockResolvedValueOnce({...ready(),resolution_id:'fresh',revision:2});
  await sessions.download(7,0,{resolution_id:'r',revision:5,variant_id:'v1',audio_id:'a'});
  expect(native.resolveStart).toHaveBeenLastCalledWith(expect.objectContaining({force_refresh:true}));
  expect(native.resolveDownload).toHaveBeenCalledWith(expect.objectContaining({resolution_id:'fresh',revision:2,variant_id:'v1'}));
  sessions.clear(7);
});
