/**
 * Real-world media extractors & video+audio pairing for YouTube, Bilibili, and Universal MSE.
 * Runs cleanly in both MV3 Service Worker and Vitest Node environments (zero DOM dependency).
 */

import type { ContainerFmt, Manifest, MediaProtocol, Track, Variant } from '@/shared/types';

export interface YouTubeItagMeta {
  role: 'video' | 'audio' | 'muxed';
  container: ContainerFmt;
  codec: string;
  width?: number;
  height?: number;
  fps?: number;
  hdr?: boolean;
  audioBitrateKbps?: number;
}

/** Authoritative YouTube itag table (2024–2026 H.264 / VP9 / AV1 / AAC / Opus). */
export const YOUTUBE_ITAGS: Readonly<Record<number, YouTubeItagMeta>> = {
  // Muxed legacy MP4
  18: { role: 'muxed', container: 'mp4', codec: 'avc1.42001E', width: 640, height: 360, fps: 30 },
  22: { role: 'muxed', container: 'mp4', codec: 'avc1.64001F', width: 1280, height: 720, fps: 30 },
  // Adaptive MP4 H.264
  160: { role: 'video', container: 'mp4', codec: 'avc1.4d400c', width: 256, height: 144, fps: 30 },
  133: { role: 'video', container: 'mp4', codec: 'avc1.4d4015', width: 426, height: 240, fps: 30 },
  134: { role: 'video', container: 'mp4', codec: 'avc1.4d401e', width: 640, height: 360, fps: 30 },
  135: { role: 'video', container: 'mp4', codec: 'avc1.4d401f', width: 854, height: 480, fps: 30 },
  136: { role: 'video', container: 'mp4', codec: 'avc1.4d401f', width: 1280, height: 720, fps: 30 },
  298: { role: 'video', container: 'mp4', codec: 'avc1.4d4020', width: 1280, height: 720, fps: 60 },
  137: { role: 'video', container: 'mp4', codec: 'avc1.640028', width: 1920, height: 1080, fps: 30 },
  299: { role: 'video', container: 'mp4', codec: 'avc1.64002a', width: 1920, height: 1080, fps: 60 },
  // Adaptive MP4 AV1
  394: { role: 'video', container: 'mp4', codec: 'av01.0.00M.08', width: 256, height: 144, fps: 30 },
  395: { role: 'video', container: 'mp4', codec: 'av01.0.00M.08', width: 426, height: 240, fps: 30 },
  396: { role: 'video', container: 'mp4', codec: 'av01.0.01M.08', width: 640, height: 360, fps: 30 },
  397: { role: 'video', container: 'mp4', codec: 'av01.0.04M.08', width: 854, height: 480, fps: 30 },
  398: { role: 'video', container: 'mp4', codec: 'av01.0.05M.08', width: 1280, height: 720, fps: 60 },
  399: { role: 'video', container: 'mp4', codec: 'av01.0.08M.08', width: 1920, height: 1080, fps: 60 },
  400: { role: 'video', container: 'mp4', codec: 'av01.0.12M.08', width: 2560, height: 1440, fps: 60 },
  401: { role: 'video', container: 'mp4', codec: 'av01.0.12M.08', width: 3840, height: 2160, fps: 60 },
  402: { role: 'video', container: 'mp4', codec: 'av01.0.16M.08', width: 7680, height: 4320, fps: 60 },
  571: { role: 'video', container: 'mp4', codec: 'av01.0.16M.08', width: 7680, height: 4320, fps: 60 },
  699: { role: 'video', container: 'mp4', codec: 'av01.0.09M.10', width: 1920, height: 1080, fps: 60, hdr: true },
  700: { role: 'video', container: 'mp4', codec: 'av01.0.12M.10', width: 2560, height: 1440, fps: 60, hdr: true },
  701: { role: 'video', container: 'mp4', codec: 'av01.0.13M.10', width: 3840, height: 2160, fps: 60, hdr: true },
  // Adaptive WebM VP9
  278: { role: 'video', container: 'webm', codec: 'vp9', width: 256, height: 144, fps: 30 },
  242: { role: 'video', container: 'webm', codec: 'vp9', width: 426, height: 240, fps: 30 },
  243: { role: 'video', container: 'webm', codec: 'vp9', width: 640, height: 360, fps: 30 },
  244: { role: 'video', container: 'webm', codec: 'vp9', width: 854, height: 480, fps: 30 },
  247: { role: 'video', container: 'webm', codec: 'vp9', width: 1280, height: 720, fps: 30 },
  302: { role: 'video', container: 'webm', codec: 'vp9', width: 1280, height: 720, fps: 60 },
  248: { role: 'video', container: 'webm', codec: 'vp9', width: 1920, height: 1080, fps: 30 },
  303: { role: 'video', container: 'webm', codec: 'vp9', width: 1920, height: 1080, fps: 60 },
  271: { role: 'video', container: 'webm', codec: 'vp9', width: 2560, height: 1440, fps: 30 },
  308: { role: 'video', container: 'webm', codec: 'vp9', width: 2560, height: 1440, fps: 60 },
  313: { role: 'video', container: 'webm', codec: 'vp9', width: 3840, height: 2160, fps: 30 },
  315: { role: 'video', container: 'webm', codec: 'vp9', width: 3840, height: 2160, fps: 60 },
  272: { role: 'video', container: 'webm', codec: 'vp9', width: 7680, height: 4320, fps: 60 },
  335: { role: 'video', container: 'webm', codec: 'vp09.02', width: 1920, height: 1080, fps: 60, hdr: true },
  336: { role: 'video', container: 'webm', codec: 'vp09.02', width: 2560, height: 1440, fps: 60, hdr: true },
  337: { role: 'video', container: 'webm', codec: 'vp09.02', width: 3840, height: 2160, fps: 60, hdr: true },
  // Audio M4A AAC
  139: { role: 'audio', container: 'm4a', codec: 'mp4a.40.5', audioBitrateKbps: 48 },
  140: { role: 'audio', container: 'm4a', codec: 'mp4a.40.2', audioBitrateKbps: 128 },
  141: { role: 'audio', container: 'm4a', codec: 'mp4a.40.2', audioBitrateKbps: 256 },
  256: { role: 'audio', container: 'm4a', codec: 'mp4a.40.2', audioBitrateKbps: 192 },
  258: { role: 'audio', container: 'm4a', codec: 'mp4a.40.2', audioBitrateKbps: 384 },
  // Audio WebM Opus
  249: { role: 'audio', container: 'webm', codec: 'opus', audioBitrateKbps: 50 },
  250: { role: 'audio', container: 'webm', codec: 'opus', audioBitrateKbps: 70 },
  251: { role: 'audio', container: 'webm', codec: 'opus', audioBitrateKbps: 160 },
};

/** Volatile YouTube chunk/UMP transport parameters that may be stripped ONLY if not listed in `sparams`. */
const YT_VOLATILE_PARAMS = new Set([
  'range',
  'rn',
  'rbuf',
  'ump',
  'srfvp',
  'alr',
  'rbu',
  'bui',
  'cpn',
  'cmo',
  'cver',
]);

export interface DirectStreamTrack {
  id: string;
  url: string;
  role: 'video' | 'audio' | 'muxed';
  container: ContainerFmt;
  mime: string | null;
  codec: string | null;
  width: number | null;
  height: number | null;
  fps: number | null;
  hdr: boolean;
  bitrateBps: number | null;
  sizeBytes: number | null;
  estimatedBytes?: number | null;
  durationMs: number | null;
  language: string | null;
  label: string | null;
  itag?: number;
  backupUrls?: string[];
  fragmentIndex?: number;
}

/** Parses `Content-Range: bytes 0-65535/12345678` -> total size `12345678` (or null for `*`). */
export function parseContentRangeTotal(header: string | null | undefined): number | null {
  if (!header) return null;
  const m = /bytes\s+(?:\d+-\d+|\*)\/(\d+)/i.exec(header.trim());
  if (!m?.[1]) return null;
  const total = Number(m[1]);
  return Number.isSafeInteger(total) && total > 0 ? total : null;
}

/** Extracts stable SPA video identity for YouTube / Bilibili so SPA navigation cleanly resets tracks. */
export function extractSpaVideoId(urlStr: string): string | null {
  try {
    const u = new URL(urlStr);
    const host = u.hostname.toLowerCase();
    if (/(^|\.)youtube(?:-nocookie)?\.com$/.test(host) || host === 'youtu.be') {
      if (u.pathname === '/watch') {
        const v = u.searchParams.get('v');
        return v ? `yt:${v}` : null;
      }
      const shortMatch = /^\/(?:shorts|embed|live)\/([A-Za-z0-9_-]{6,})/.exec(u.pathname);
      if (shortMatch?.[1]) return `yt:${shortMatch[1]}`;
      if (host === 'youtu.be' && u.pathname.length > 1) {
        return `yt:${u.pathname.slice(1).split('/')[0]}`;
      }
    }
    if (/(^|\.)bilibili\.com$/.test(host)) {
      const bvMatch = /\/video\/(BV[0-9A-Za-z]+|av\d+)/i.exec(u.pathname);
      if (bvMatch?.[1]) {
        const p = u.searchParams.get('p') ?? '1';
        return `bili:${bvMatch[1]}:p${p}`;
      }
      const epMatch = /\/(?:bangumi|cheese)\/play\/(ep\d+|ss\d+)/i.exec(u.pathname);
      if (epMatch?.[1]) return `bili:${epMatch[1]}`;
    }
    return null;
  } catch {
    return null;
  }
}

/** Checks if a URL is a YouTube `*.googlevideo.com/videoplayback` media stream. */
export function isYouTubeVideoPlaybackUrl(urlStr: string): boolean {
  try {
    const u = new URL(urlStr);
    return u.hostname.toLowerCase().endsWith('.googlevideo.com') && u.pathname.includes('/videoplayback');
  } catch {
    return false;
  }
}

/**
 * Normalizes a `googlevideo.com/videoplayback` URL: strips volatile chunk/UMP params
 * (`range`, `rn`, `rbuf`, `ump`, `srfvp`, `alr`, `rbu`, `bui`) while strictly preserving
 * every signed parameter listed in `sparams` plus `n`, `pot`, `sig`, `s`, `sp`, `ei`, `ip`, `expire`, `itag`, `clen`.
 */
export function normalizeYouTubePlaybackUrl(rawUrl: string): {
  cleanUrl: string;
  track: DirectStreamTrack | null;
} {
  try {
    const u = new URL(rawUrl);
    const sparamsRaw = u.searchParams.get('sparams') ?? '';
    const signedSet = new Set(
      sparamsRaw
        .split(',')
        .map((s) => s.trim().toLowerCase())
        .filter(Boolean)
    );

    const toDelete: string[] = [];
    for (const key of u.searchParams.keys()) {
      const lower = key.toLowerCase();
      if (YT_VOLATILE_PARAMS.has(lower) && !signedSet.has(lower)) {
        toDelete.push(key);
      }
    }
    for (const k of toDelete) u.searchParams.delete(k);

    const itagNum = parseInt(u.searchParams.get('itag') ?? '', 10);
    const clenNum = parseInt(u.searchParams.get('clen') ?? '', 10);
    const durSec = parseFloat(u.searchParams.get('dur') ?? '');
    const mimeParam = u.searchParams.get('mime');

    const sizeBytes = Number.isSafeInteger(clenNum) && clenNum > 0 ? clenNum : null;
    const durationMs = Number.isFinite(durSec) && durSec > 0 ? Math.round(durSec * 1000) : null;
    const cleanUrl = u.toString();

    if (!Number.isFinite(itagNum) || itagNum <= 0) {
      if (!mimeParam) return { cleanUrl, track: null };
      const isAudio = mimeParam.toLowerCase().startsWith('audio/');
      return {
        cleanUrl,
        track: {
          id: isAudio ? 'yt_a_unk' : 'yt_v_unk',
          url: cleanUrl,
          role: isAudio ? 'audio' : 'video',
          container: mimeParam.includes('webm') ? 'webm' : isAudio ? 'm4a' : 'mp4',
          mime: mimeParam,
          codec: null,
          width: null,
          height: null,
          fps: null,
          hdr: false,
          bitrateBps: sizeBytes && durationMs ? Math.round((sizeBytes * 8000) / durationMs) : null,
          sizeBytes,
          durationMs,
          language: null,
          label: null,
        },
      };
    }

    const meta = YOUTUBE_ITAGS[itagNum];
    const mimeLower = (mimeParam ?? '').toLowerCase();
    const role: DirectStreamTrack['role'] =
      meta?.role ?? (mimeLower.startsWith('audio/') ? 'audio' : 'video');
    const container: ContainerFmt =
      meta?.container ??
      (mimeLower.includes('webm') ? 'webm' : role === 'audio' ? 'm4a' : 'mp4');
    const bitrateBps =
      meta?.audioBitrateKbps != null
        ? meta.audioBitrateKbps * 1000
        : sizeBytes && durationMs
          ? Math.round((sizeBytes * 8000) / durationMs)
          : null;

    return {
      cleanUrl,
      track: {
        id: `yt_${itagNum}`,
        url: cleanUrl,
        role,
        container,
        mime: mimeParam ?? (role === 'audio' ? `audio/${container === 'webm' ? 'webm' : 'mp4'}` : `video/${container}`),
        codec: meta?.codec ?? null,
        width: meta?.width ?? null,
        height: meta?.height ?? null,
        fps: meta?.fps ?? null,
        hdr: Boolean(meta?.hdr),
        bitrateBps,
        sizeBytes,
        durationMs,
        language: null,
        label:
          role === 'audio'
            ? `Audio (${container.toUpperCase()}${meta?.audioBitrateKbps ? ` ${meta.audioBitrateKbps}k` : ''})`
            : meta?.height
              ? `${meta.height}p${meta.fps && meta.fps >= 50 ? meta.fps : ''}`
              : null,
        itag: itagNum,
      },
    };
  } catch {
    return { cleanUrl: rawUrl, track: null };
  }
}

function parseMimeAndCodecs(mimeType: string | undefined): { mime: string | null; codec: string | null } {
  if (!mimeType) return { mime: null, codec: null };
  const [rawMime, ...rest] = mimeType.split(';');
  const joined = rest.join(';');
  const codecMatch = /codecs\s*=\s*"?([^";]+)"?/i.exec(joined);
  return {
    mime: rawMime.trim().toLowerCase() || null,
    codec: codecMatch?.[1]?.trim() ?? null,
  };
}

/** Extracts direct tracks from YouTube `ytInitialPlayerResponse` or `/youtubei/v1/player` JSON. */
export function extractYouTubePlayerResponse(data: unknown): {
  videoId: string | null;
  title: string | null;
  durationMs: number | null;
  tracks: DirectStreamTrack[];
} {
  if (!data || typeof data !== 'object') {
    return { videoId: null, title: null, durationMs: null, tracks: [] };
  }
  const obj = data as Record<string, unknown>;
  const details = (obj.videoDetails ?? {}) as Record<string, unknown>;
  const streaming = (obj.streamingData ?? {}) as Record<string, unknown>;

  const videoId = typeof details.videoId === 'string' ? details.videoId : null;
  const title = typeof details.title === 'string' ? details.title : null;
  const lenSec = Number(details.lengthSeconds ?? 0);
  const durationMs = Number.isFinite(lenSec) && lenSec > 0 ? Math.round(lenSec * 1000) : null;

  const rawFormats: Array<{ item: Record<string, unknown>; isMuxed: boolean }> = [];
  if (Array.isArray(streaming.adaptiveFormats)) {
    for (const f of streaming.adaptiveFormats) {
      if (f && typeof f === 'object') rawFormats.push({ item: f as Record<string, unknown>, isMuxed: false });
    }
  }
  if (Array.isArray(streaming.formats)) {
    for (const f of streaming.formats) {
      if (f && typeof f === 'object') rawFormats.push({ item: f as Record<string, unknown>, isMuxed: true });
    }
  }

  const tracks: DirectStreamTrack[] = [];
  const seenIds = new Set<string>();

  for (const { item, isMuxed } of rawFormats) {
    const rawUrl = typeof item.url === 'string' ? item.url : null;
    if (!rawUrl || !rawUrl.startsWith('http')) continue;

    const { cleanUrl } = normalizeYouTubePlaybackUrl(rawUrl);
    const itag = typeof item.itag === 'number' ? item.itag : undefined;
    const itagMeta = itag ? YOUTUBE_ITAGS[itag] : undefined;
    const { mime, codec } = parseMimeAndCodecs(typeof item.mimeType === 'string' ? item.mimeType : undefined);
    const isAudio = !isMuxed && Boolean(mime?.startsWith('audio/') || itagMeta?.role === 'audio');
    const role: DirectStreamTrack['role'] = isMuxed ? 'muxed' : isAudio ? 'audio' : 'video';

    const width = typeof item.width === 'number' ? item.width : itagMeta?.width ?? null;
    const height = typeof item.height === 'number' ? item.height : itagMeta?.height ?? null;
    const fps = typeof item.fps === 'number' ? item.fps : itagMeta?.fps ?? null;
    const contentLength = Number(item.contentLength ?? 0);
    const sizeBytes = Number.isSafeInteger(contentLength) && contentLength > 0 ? contentLength : null;
    const approxDurMs = Number(item.approxDurationMs ?? 0);
    const trackDurMs = Number.isFinite(approxDurMs) && approxDurMs > 0 ? approxDurMs : durationMs;
    const bitrateBps =
      typeof item.averageBitrate === 'number'
        ? item.averageBitrate
        : typeof item.bitrate === 'number'
          ? item.bitrate
          : null;

    const colorInfo = item.colorInfo as Record<string, unknown> | undefined;
    const xfer = typeof colorInfo?.transferCharacteristics === 'string' ? colorInfo.transferCharacteristics : '';
    const hdr =
      Boolean(itagMeta?.hdr) ||
      xfer.includes('SMPTEST2084') ||
      xfer.includes('ARIB_STD_B67') ||
      Boolean(typeof item.qualityLabel === 'string' && item.qualityLabel.toUpperCase().includes('HDR'));

    const audioTrack = item.audioTrack as Record<string, unknown> | undefined;
    const lang = typeof audioTrack?.id === 'string' ? audioTrack.id.split('.')[0] : null;
    const displayName = typeof audioTrack?.displayName === 'string' ? audioTrack.displayName : null;

    const container: ContainerFmt =
      itagMeta?.container ??
      (mime?.includes('webm') ? 'webm' : role === 'audio' ? 'm4a' : 'mp4');

    const id = itag ? `yt_${itag}${lang ? `_${lang}` : ''}` : `yt_${tracks.length + 1}`;
    if (seenIds.has(id)) continue;
    seenIds.add(id);

    tracks.push({
      id,
      url: cleanUrl,
      role,
      container,
      mime,
      codec: codec ?? itagMeta?.codec ?? null,
      width: isAudio ? null : width,
      height: isAudio ? null : height,
      fps: isAudio ? null : fps,
      hdr,
      bitrateBps,
      sizeBytes,
      durationMs: trackDurMs,
      language: lang,
      label:
        displayName ??
        (typeof item.qualityLabel === 'string'
          ? item.qualityLabel
          : isAudio
            ? `Audio (${container.toUpperCase()})`
            : height
              ? `${height}p`
              : null),
      itag,
    });
  }

  return { videoId, title, durationMs, tracks };
}

type JsonObject = Record<string, unknown>;
function object(value: unknown): JsonObject {
  return value && typeof value === 'object' ? value as JsonObject : {};
}
function records(value: unknown): JsonObject[] {
  return (Array.isArray(value) ? value : value ? [value] : []).map(object);
}
function positive(value: unknown) {
  const n = Number(value);
  return Number.isFinite(n) && n > 0 ? n : null;
}

export function extractBilibiliPlayInfo(data: unknown) {
  const root = object(data);
  const raw = object(root.raw);
  const layers = [root, raw, object(root.data), object(root.result), object(raw.data), object(raw.result)];
  const nodes = layers.flatMap(x => [object(x.video_info), x]);
  const info = nodes.find(x => x.dash || x.durl) ?? {};
  const dash = object(info.dash);
  const pick = (key: string) => nodes.find(x => x[key] != null)?.[key];
  const cid = String(pick('cid') ?? dash.cid ?? '') || null;
  const part = positive(pick('p') ?? pick('page') ?? pick('part'));
  const mediaId = String(pick('bvid') ?? pick('ep_id') ?? pick('aid') ?? '') || null;
  const fragments = records(info.durl);
  const durationMs = positive(pick('timelength')) ?? positive(Number(dash.duration) * 1000) ??
    positive(fragments.reduce((sum, f) => sum + Number(f.length || 0), 0));
  const tracks: DirectStreamTrack[] = [];
  const seen = new Set<string>();
  function collect(value: unknown, role: DirectStreamTrack['role'], family = '') {
    records(value).forEach((item, index) => {
      const backup = item.backupUrl ?? item.backup_url ?? [];
      const urls = [item.baseUrl, item.base_url, item.url, ...(Array.isArray(backup) ? backup : [backup])]
        .filter((u): u is string => typeof u === 'string' && /^(https?:)?\/\//i.test(u))
        .map(u => u.startsWith('//') ? 'https:' + u : u);
      const [url, ...backupUrls] = [...new Set(urls)];
      if (!url) return;
      const audio = role === 'audio';
      const qn = Number(item.id ?? info.quality ?? index);
      const codec = String(item.codecs ?? (family === 'flac' ? 'flac' : family === 'dolby' ? 'ec-3' : audio ? 'mp4a.40.2' : '')) || null;
      let id = 'bili_v_' + qn + '_' + (codec ?? index);
      if (audio) id = 'bili_a_' + (family ? family + '_' : '') + (item.id ?? index);
      if (role === 'muxed') id = 'bili_durl_' + index;
      if (seen.has(id)) return;
      seen.add(id);
      const [num, den = '1'] = String(item.frameRate ?? item.frame_rate ?? '').split('/');
      const bitrateBps = positive(item.bandwidth);
      const heights: Record<number, number> = { 16: 360, 32: 480, 64: 720, 74: 720, 80: 1080, 112: 1080, 116: 1080, 120: 2160, 127: 4320 };
      const height = audio ? null : positive(item.height) ?? heights[qn] ?? null;
      tracks.push({
        id, url, backupUrls, role, codec, height, bitrateBps,
        container: audio ? (family === 'flac' ? 'original' : 'm4a') : 'mp4',
        mime: String(item.mimeType ?? item.mime_type ?? (audio ? 'audio/mp4' : 'video/mp4')),
        width: positive(item.width), fps: positive(Math.round(Number(num) / Number(den))),
        hdr: !audio && (qn === 125 || qn === 126 || /hvc1\.2|dvh1/.test(codec ?? '')),
        sizeBytes: positive(item.size),
        estimatedBytes: bitrateBps && durationMs ? Math.round(bitrateBps * durationMs / 8000) : null,
        durationMs, language: typeof item.language === 'string' ? item.language : null,
        label: height ? String(height) + 'p' : null,
        fragmentIndex: role === 'muxed' && fragments.length > 1 ? index : undefined,
      });
    });
  }
  collect(dash.video, 'video');
  collect(dash.audio, 'audio');
  collect(object(dash.dolby).audio, 'audio', 'dolby');
  collect(object(dash.flac).audio, 'audio', 'flac');
  collect(fragments, 'muxed');
  const fingerprint = JSON.stringify([mediaId, cid, part, tracks.map(t => [t.id, t.url, t.backupUrls, t.bitrateBps, t.height, t.codec])]);
  return { cid, part, mediaId, durationMs, tracks, fingerprint };
}

/**
 * Builds a unified Manifest + track URL lookup from a set of DirectStreamTracks,
 * automatically pairing every video-only track with the best codec-compatible audio track!
 * - H.264/HEVC/AV1 MP4 video -> prefers M4A/AAC audio (`mp4` Auto-Mux), falls back to Opus (`mkv`).
 * - VP9/WebM video -> prefers Opus audio (`mkv`/`webm` Auto-Mux), falls back to M4A (`mkv`).
 */
export function buildPairedManifest(
  directTracks: DirectStreamTrack[],
  opts: {
    protocol?: MediaProtocol;
    fingerprint: string;
    durationMs?: number | null;
  }
): {
  manifest: Manifest;
  trackUrls: Record<string, string>;
  trackSizes: Record<string, number | null>;
} {
  const trackUrls: Record<string, string> = {};
  const trackSizes: Record<string, number | null> = {};
  const wireTracks: Track[] = [];

  const audioTracks = directTracks
    .filter((t) => t.role === 'audio')
    .sort((a, b) => (b.bitrateBps ?? 0) - (a.bitrateBps ?? 0));

  const m4aAudios = audioTracks.filter(a => /^mp4a|^aac|^ec-3|^ac-3/i.test(a.codec ?? '') || (!a.codec && a.container === 'm4a'));
  const opusAudios = audioTracks.filter((a) => a.container === 'webm' || (a.codec ?? '').toLowerCase().includes('opus'));

  let durationMs = opts.durationMs ?? null;
  for (const t of directTracks) {
    if (durationMs == null && t.durationMs != null) durationMs = t.durationMs;
    trackUrls[t.id] = t.url;
    trackSizes[t.id] = t.sizeBytes;
    wireTracks.push({
      id: t.id,
      role: t.role,
      label: t.label,
      codec: t.codec,
      language: t.language,
      width: t.width,
      height: t.height,
      fps_milli: t.fps ? t.fps * 1000 : null,
      hdr: t.hdr,
      bitrate_bps: t.bitrateBps,
      estimated_bytes: t.sizeBytes ?? t.estimatedBytes ?? null,
      encryption: 'none',
      drm_scheme: null,
      segment_count: 1,
    });
  }

  const variants: Variant[] = [];
  for (const t of directTracks) {
    if (t.role === 'video') {
      const isWebm = t.container === 'webm' || (t.codec ?? '').toLowerCase().startsWith('vp');
      const orderedAudios = isWebm
        ? [...opusAudios, ...m4aAudios]
        : [...m4aAudios, ...opusAudios];
      const bestAudio = orderedAudios[0] ?? null;
      const bestAudioIsOpus = Boolean(bestAudio && (bestAudio.container === 'webm' || (bestAudio.codec ?? '').toLowerCase().includes('opus')));
      const containers: ContainerFmt[] =
        isWebm || bestAudioIsOpus ? ['mkv', 'webm'] : ['mp4', 'mkv'];

      const combinedSize =
        (t.sizeBytes ?? t.estimatedBytes) != null
          ? (t.sizeBytes ?? t.estimatedBytes ?? 0) + (bestAudio?.sizeBytes ?? bestAudio?.estimatedBytes ?? 0)
          : null;

      variants.push({
        id: `var_${t.id}`,
        primary_id: t.id,
        audio_ids: orderedAudios.map((a) => a.id),
        containers,
        estimated_bytes: combinedSize,
      });
    } else if (t.role === 'muxed' && t.fragmentIndex == null) {
      variants.push({
        id: `var_${t.id}`,
        primary_id: t.id,
        audio_ids: [],
        containers: [t.container],
        estimated_bytes: t.sizeBytes ?? t.estimatedBytes ?? null,
      });
    } else if (t.role === 'audio') {
      variants.push({
        id: `var_${t.id}`,
        primary_id: t.id,
        audio_ids: [],
        containers: [t.container],
        estimated_bytes: t.sizeBytes ?? t.estimatedBytes ?? null,
      });
    }
  }

  const hasPairedVideo = variants.some((v) => v.audio_ids.length > 0);
  const protocol: MediaProtocol = opts.protocol ?? (hasPairedVideo ? 'dash' : 'progressive');

  return {
    manifest: {
      protocol,
      is_live: false,
      duration_ms: durationMs,
      fingerprint: opts.fingerprint,
      tracks: wireTracks,
      variants,
    },
    trackUrls,
    trackSizes,
  };
}
