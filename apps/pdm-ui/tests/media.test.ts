// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { extractLinks, defaultPreferences, linkKind, preferredVariant, ResolutionSession } from '../src/lib/media';
import type { MediaResolution, MediaVariant } from '../src/types/ipc';
import { daemonClient } from '../src/lib/daemonClient';
import { loadThumbnail } from '../src/components/MediaPreview';

const resolving = (id: string): MediaResolution => ({ resolution_id: id, revision: 1, status: 'resolving', plan: null, error: null });
const ready = (id: string): MediaResolution => ({ ...resolving(id), revision: 2, status: 'ready' });
const client = () => ({
  startMediaResolution: vi.fn<typeof daemonClient.startMediaResolution>(),
  getMediaResolution: vi.fn<typeof daemonClient.getMediaResolution>(),
  cancelMediaResolution: vi.fn(async (id: string): Promise<MediaResolution> => ({ ...resolving(id), status: 'canceled' })),
});

afterEach(() => { vi.useRealTimers(); vi.restoreAllMocks(); });

describe('Omni-Paste extraction', () => {
  it('scans mixed chat, Markdown and bare video links in source order', () => {
    expect(extractLinks([
      'Files: [zip](https://files.test/a.zip), <http://test.org/b.torrent?token=123>.',
      'MAGNET:?xt=urn:btih:abc&dn=Film! magnet:?dn=Test&xt=urn:btmh:1220deadbeef',
      '视频：BV1xx411c7mD，m.youtube.com/watch?v=abc&list=1；b23.tv/xyz。',
      'www.bilibili.com/video/BV1xx411c7mD youtu.be/short',
      'https://files.test/a.zip https://cdn.test/live.M3U8?t=1 https://cdn.test/d.mpd',
    ].join('\n'))).toEqual([
      { url: 'https://files.test/a.zip', kind: 'http' },
      { url: 'http://test.org/b.torrent?token=123', kind: 'torrent' },
      { url: 'magnet:?xt=urn:btih:abc&dn=Film', kind: 'magnet' },
      { url: 'magnet:?dn=Test&xt=urn:btmh:1220deadbeef', kind: 'magnet' },
      { url: 'https://www.bilibili.com/video/BV1xx411c7mD', kind: 'page' },
      { url: 'https://m.youtube.com/watch?v=abc&list=1', kind: 'page' },
      { url: 'https://b23.tv/xyz', kind: 'page' },
      { url: 'https://youtu.be/short', kind: 'page' },
      { url: 'https://cdn.test/live.M3U8?t=1', kind: 'manifest' },
      { url: 'https://cdn.test/d.mpd', kind: 'manifest' },
    ]);
  });
  it('preserves balanced parentheses, query strings, escapes and signed parameters', () => {
    const urls = ['https://files.test/a_(b_(c))', 'https://test.org/?tag[]=abc&sig=Z%2B+%2F==',
      'https://test.org/a?x=a,b;c:d&path=(data)', 'https://[::1]'];
    for (const url of urls) {
      expect(extractLinks('See "' + url + '"')).toEqual([{ url, kind: 'http' }]);
      expect(extractLinks('See [download](' + url + ')]}.,;:!?' + "'")).toEqual([{ url, kind: 'http' }]);
    }
  });
  it('ignores malformed links and standalone lookalikes', () => {
    for (const raw of ['', 'no links', 'ftp://test.org/1', 'https://', 'magnet:?dn=abc',
      'magnet:?xt=urn:btih:', 'magnet:?xt=urn:sha1:abc', 'BV12345678901', 'evil.youtube.com/xyz']) {
      expect(extractLinks(raw)).toEqual([]);
    }
  });
});

describe('Resolution session', () => {
  it('cancels a late POST and ignores older revisions and other IDs', async () => {
    const api = client();
    let finish!: (value: MediaResolution) => void;
    api.startMediaResolution.mockReturnValueOnce(new Promise(resolve => { finish = resolve; })).mockResolvedValueOnce(resolving('new'));
    const session = new ResolutionSession(api);
    const receive = vi.fn();
    const fail = vi.fn();
    const old = session.start({ url: 'old' }, receive, fail);
    const next = session.start({ url: 'new' }, receive, fail);
    session.update(ready('new'));
    await next;
    finish(resolving('old'));
    await old;
    session.update(ready('old'));
    session.update(resolving('new'));
    expect(receive.mock.calls.map(([r]) => r)).toEqual([resolving('new'), ready('new')]);
    expect(fail).not.toHaveBeenCalled();
    expect(api.cancelMediaResolution).toHaveBeenCalledWith('old');
    session.cancel();
    expect(api.cancelMediaResolution).toHaveBeenCalledWith('new');
  });
  it('recovers missing WS events and stops polling after closing', async () => {
    vi.useFakeTimers();
    const api = client();
    api.startMediaResolution.mockResolvedValue(resolving('a'));
    api.getMediaResolution.mockResolvedValue(ready('a'));
    const session = new ResolutionSession(api);
    const receive = vi.fn();
    await session.start({ url: 'a' }, receive, vi.fn());
    await vi.advanceTimersByTimeAsync(1500);
    expect(receive).toHaveBeenLastCalledWith(ready('a'));
    await session.start({ url: 'b' }, receive, vi.fn());
    session.cancel();
    await vi.advanceTimersByTimeAsync(5000);
    expect(api.getMediaResolution).toHaveBeenCalledTimes(1);
  });
});

it('separates video pages from files, playlists, magnets and lookalike domains', () => {
  for (const url of ['https://www.youtube.com/watch?v=abc', 'youtu.be/abc', 'https://m.youtube.com/shorts/x',
    'https://www.bilibili.com/bangumi/play/ep1', 'https://b23.tv/xyz', 'BV1xx411c7mD']) expect(linkKind(url)).toBe('page');
  expect(linkKind('https://youtube.com.example.org/video.mp4')).toBe('http');
  expect(linkKind('https://cdn.test/file?next=youtube.com')).toBe('http');
  expect(linkKind('https://cdn.test/a.M3U8?t=1')).toBe('manifest');
  expect(linkKind('https://cdn.test/a.mpd')).toBe('manifest');
  expect(linkKind('https://cdn.test/a.torrent')).toBe('torrent');
  expect(linkKind('magnet:?xt=urn:btih:abc')).toBe('magnet');
  expect(linkKind('javascript:alert(1)')).toBeNull();
});

it('ranks the selected preset with a height cap and FPS preference', () => {
  const choices = [{height: 2160}, {height: 1080, fps: 30}, {height: 1080, fps: 60}, {height: 720}] as MediaVariant[];
  expect(preferredVariant(choices, { ...defaultPreferences, quality_preset: 'smart' })).toBe(choices[2]);
  expect(preferredVariant(choices, { ...defaultPreferences, max_height: 720 })).toBe(choices[3]);
});

it('shares thumbnail requests and evicts the least recently used entry', async () => {
  const fn = vi.spyOn(daemonClient, 'getThumbnailDataUrl').mockResolvedValue('data:image/png;base64,QQ==');
  await Promise.all([loadThumbnail('0'), loadThumbnail('0')]);
  for (let i = 1; i < 64; i++) await loadThumbnail(String(i));
  await loadThumbnail('0');
  await loadThumbnail('64');
  await loadThumbnail('0');
  expect(fn).toHaveBeenCalledTimes(65);
  await loadThumbnail('1');
  expect(fn).toHaveBeenCalledTimes(66);
});
