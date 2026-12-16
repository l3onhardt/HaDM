import { afterEach, expect, it, vi } from 'vitest';
import { bindPlayer, pruneVideos, scorePlayer } from '@/content/players';
import { buildPairedManifest, extractBilibiliPlayInfo, extractSpaVideoId } from '@/shared/media-extractors';
import { choicesFor, progress, rank } from '@/shared/quality';
import { DEFAULT_SETTINGS } from '@/shared/storage';
import { errorText, messages, t, type MessageKey } from '@/shared/i18n';
import type { SafeMediaItem, TaskRow } from '@/shared/types';
import { MediaSniffer } from '@/background/sniffer';

afterEach(() => { vi.unstubAllGlobals(); });
function video(overrides = {}) {
  return {
    currentSrc: 'blob:example', duration: 3, isConnected: true, paused: true,
    ownerDocument: { location: { origin: 'https://test' } },
    closest: () => null, matches: () => false, checkVisibility: () => true,
    getBoundingClientRect: () => ({ top: 0, left: 0, width: 640, height: 360, bottom: 360, right: 640 }),
    ...overrides,
  } as unknown as HTMLVideoElement;
}

it('unobserves disconnected nodes exactly once and keeps newly mounted players', () => {
  const old = video({ isConnected: false });
  const current = video();
  const players = new Set([old, current]);
  const resize = { unobserve: vi.fn() }, intersection = { unobserve: vi.fn() };
  pruneVideos(players, resize, intersection);
  pruneVideos(players, resize, intersection);
  expect([...players]).toEqual([current]);
  for (const observer of [resize, intersection]) expect(observer.unobserve).toHaveBeenCalledExactlyOnceWith(old);
});
it('allows three-second shorts, rewards known players, playback, hover and interaction, rejects ads', () => {
  vi.stubGlobal('innerWidth', 1000);
  vi.stubGlobal('innerHeight', 800);
  const score = (props = {}, interacted = false, hovered = false) => scorePlayer(video(props), null, interacted, hovered);
  expect(score()).toBeGreaterThan(0);
  expect(score({ matches: () => true })).toBeGreaterThan(score({ paused: false }, true, true));
  expect(score({ paused: false })).toBeGreaterThan(score());
  expect(score({}, true, true)).toBeGreaterThan(score());
  expect(score({ closest: () => ({}) })).toBe(-1);
  expect(score({ checkVisibility: () => false })).toBe(-1);
  expect(score({ isConnected: false })).toBe(-1);
});
it('selects by CID, exact URL or player instance, and requests a choice for ambiguous blobs', () => {
  const a = { mediaKey: 'a', url: 'https://test/a.mp4', siteGroupKey: 'bili:BV1:p2:cid:1' } as SafeMediaItem;
  const b = { mediaKey: 'b', url: 'https://test/b.mp4', siteGroupKey: 'bili:BV1:p2:cid:2' } as SafeMediaItem;
  const v = video({ currentSrc: a.url });
  expect(bindPlayer(v, [a,b], 'bili:BV1:p2', '2', undefined, 2).item).toBe(b);
  expect(bindPlayer(v, [a,b], null, undefined, undefined, 2).item).toBe(a);
  expect(bindPlayer(video(), [a,b], null, undefined, 'b', 2).item).toBe(b);
  expect(bindPlayer(video(), [a,b], null, undefined, undefined, 2).ambiguous).toBe(true);
  expect(bindPlayer(v, [a], 'bili:BV1:p3', undefined, undefined, 1).item).toBeUndefined();
});
it('isolates identical resource URLs across frames and clears just the navigated frame', async () => {
  const sniffer = new MediaSniffer();
  for (const frame of [0,2]) await sniffer.handlePerformanceResourceUrls(4, frame, {
    pageUrl: 'https://test/', frameOrigin: 'https://test', urls: ['https://test/movie.mp4'], pageTitle: 'film',
  });
  expect(sniffer.getTabMediaItems(4)).toHaveLength(2);
  sniffer.clearFrame(4, 2);
  expect(sniffer.getTabMediaItems(4).map(x => x.frameId)).toEqual([0]);
});
const dash = {
  video: [{ id: 80, base_url: 'https://cdn/v', frame_rate: '60000/1001', backupUrl: ['https://backup/v'] }],
  dolby: { audio: [{ id: 1, backup_url: ['https://cdn/d'] }] },
  flac: { audio: { id: 2, baseUrl: 'https://cdn/f' } },
};
it.each([{ data: { dash } }, { result: { dash } }, { result: { video_info: { dash } } },
  { raw: { data: { video_info: { dash } } } }])('unwraps playinfo including Dolby and FLAC', payload => {
  const info = extractBilibiliPlayInfo({ ...payload, cid: 91, p: 2 });
  expect(info).toMatchObject({ cid: '91', part: 2 });
  expect(info.tracks.map(x => x.url)).toEqual(['https://cdn/v','https://cdn/d','https://cdn/f']);
  expect(info.tracks[0]).toMatchObject({ fps: 60, backupUrls: ['https://backup/v'] });
  expect(info.fingerprint).not.toBe(extractBilibiliPlayInfo({ ...payload, cid: 92, p: 2 }).fingerprint);
});
it('keeps ordered fragments out of independent local downloads and accepts single durl', () => {
  const fragment = { url: 'https://cdn/part1', length: 3100 };
  const info = extractBilibiliPlayInfo({ data: { durl: [fragment, { url: 'https://cdn/part2', length: 2200 }] } });
  expect(info.durationMs).toBe(5300);
  expect(info.tracks).toHaveLength(2);
  expect(buildPairedManifest(info.tracks, { fingerprint: 'x' }).manifest.variants).toEqual([]);
  expect(extractBilibiliPlayInfo({ result: { durl: [fragment] } }).tracks[0].role).toBe('muxed');
  expect(extractSpaVideoId('https://www.bilibili.com/cheese/play/ep123')).toBe('bili:ep123');
});
it('exposes unpaired tracks only with explicit single-track selection', () => {
  const { tracks } = extractBilibiliPlayInfo({ dash: { video: dash.video, flac: dash.flac } });
  const { manifest } = buildPairedManifest(tracks, { fingerprint: 'x' });
  const options = rank(choicesFor(undefined, { manifest } as SafeMediaItem), DEFAULT_SETTINGS);
  expect(options.best).toBeUndefined();
  expect(options.all.map(c => c.kind).sort()).toEqual(['audio','silent']);
});
it('renders wire task units and both complete dictionaries', () => {
  const p = progress({ fraction_ppm: 450000, speed_Bps: 5000000, eta_ms: 72000, status: 'running' } as TaskRow);
  expect(p.percent).toBe(45);
  expect(p.detail).toContain('5.00 MB/s');
  expect(p.detail).toContain('1:12');
  for (const key of Object.keys(messages) as MessageKey[]) {
    expect(t(key,'zh-CN').trim()).toBeTruthy();
    expect(t(key,'en-US')).toMatch(/^[^一-龥]+$/);
  }
  expect(errorText('RESOLVER_MISSING')).toContain('解析器');
  expect(errorText('AUTH_EXPIRED')).toContain('登录');
  expect(errorText('UNSUPPORTED_ENCRYPTION')).toContain('加密');
});
