import {
  ALLOWED_HTTP_HEADERS,
  FRAME_LIMITS,
  SNIFFER_DEFAULTS,
  STRIPPED_HEADERS,
} from '@/config/defaults';
import {
  computeMediaKey,
  extractExtension,
  isHttpUrl,
  sanitizePageTitle,
  sha256Hex,
} from '@/shared/etld1';
import { buildProgressiveManifest, parseManifestLite } from '@/shared/lite-parser';
import {
  buildPairedManifest,
  extractBilibiliPlayInfo,
  extractSpaVideoId,
  extractYouTubePlayerResponse,
  isYouTubeVideoPlaybackUrl,
  normalizeYouTubePlaybackUrl,
  parseContentRangeTotal,
  type DirectStreamTrack,
} from '@/shared/media-extractors';
import { isVideoAdHost } from '@/shared/rules';
import type {
  ContainerFmt,
  DrmScheme,
  HttpHeaders,
  MediaItem,
  MediaProtocol,
  SafeMediaItem,
} from '@/shared/types';

export interface TrackedRequest {
  requestId: string;
  incognito?: boolean;
  tabId: number;
  frameId: number;
  url: string;
  originalUrl: string;
  method: 'GET' | 'POST';
  type: string;
  headers: HttpHeaders;
  secFetchDest: string | null;
  postBodyBase64: string | null;
  postReplayable: boolean;
  pendingBody?: chrome.webRequest.OnBeforeRequestDetails['requestBody'];
  mime: string | null;
  contentLength: number | null;
  contentRangeTotal: number | null;
  isAttachment: boolean;
  filenameHint: string | null;
  redirectChain: string[];
  timestampMs: number;
}

const HLS_MIMES = new Set([
  'application/vnd.apple.mpegurl',
  'application/x-mpegurl',
  'audio/mpegurl',
  'audio/x-mpegurl',
  'video/mpegurl',
  'video/x-mpegurl',
  'application/octet-stream-m3u8',
]);

const DASH_MIMES = new Set([
  'application/dash+xml',
  'video/vnd.mpeg.dash.mpd',
]);

const DIRECT_VIDEO_EXTENSIONS = new Set(['mp4', 'webm', 'mkv', 'mov', 'flv', 'm4v']);
const DIRECT_AUDIO_EXTENSIONS = new Set(['m4a', 'mp3', 'opus', 'aac', 'flac', 'ogg', 'wav']);
const PURE_SEGMENT_EXTENSIONS = new Set(['ts', 'cmfv', 'cmfa', 'cmft', 'f4f', 'vtt', 'ttml']);

/** Extracts filename from RFC 5987 Content-Disposition header. */
export function parseContentDispositionFilename(header: string | null | undefined): {
  isAttachment: boolean;
  filename: string | null;
} {
  if (!header) return { isAttachment: false, filename: null };
  const lower = header.toLowerCase();
  const isAttachment = lower.trimStart().startsWith('attachment');

  const star = /filename\*\s*=\s*(?:utf-?8)?'[^']*'([^;\r\n]+)/i.exec(header);
  if (star?.[1]) {
    try {
      return { isAttachment, filename: decodeURIComponent(star[1].trim().replace(/^["']|["']$/g, '')) };
    } catch {
      return { isAttachment, filename: star[1].trim() };
    }
  }
  const plain = /filename\s*=\s*(?:"([^"]+)"|'([^']+)'|([^;\r\n]+))/i.exec(header);
  const raw = plain?.[1] ?? plain?.[2] ?? plain?.[3] ?? null;
  return { isAttachment, filename: raw ? raw.trim() : null };
}

/** Sanitizes browser request headers into protocol-and-ipc.md D.Headers (dropping hop-by-hop). */
export function sanitizeRequestHeaders(rawHeaders: chrome.webRequest.HttpHeader[] | undefined): {
  headers: HttpHeaders;
  secFetchDest: string | null;
} {
  const headers: HttpHeaders = {};
  let secFetchDest: string | null = null;
  if (!rawHeaders) return { headers, secFetchDest };

  for (const h of rawHeaders) {
    const k = h.name.toLowerCase();
    const val = h.value ?? '';
    if (k === 'sec-fetch-dest') {
      secFetchDest = val.toLowerCase();
      continue;
    }
    if (STRIPPED_HEADERS.has(k) || !ALLOWED_HTTP_HEADERS.has(k) || !val) continue;
    (headers as Record<string, string>)[k] = val;
  }
  return { headers, secFetchDest };
}

/** Collects cookies for a URL including CHIPS partitionKey when available (§7.3). */
export async function collectCookiesForUrl(url: string, topLevelSite?: string | null, storeId?: string): Promise<string | undefined> {
  if (!isHttpUrl(url)) return undefined;
  try {
    const details: chrome.cookies.GetAllDetails = { url, storeId };
    if (topLevelSite && isHttpUrl(topLevelSite)) {
      const origin = new URL(topLevelSite).origin;
      (details as chrome.cookies.GetAllDetails & { partitionKey?: { topLevelSite: string } }).partitionKey = {
        topLevelSite: origin,
      };
    }
    const list = await chrome.cookies.getAll(details);
    if (!list.length) return undefined;
    const joined = list.map((c) => `${c.name}=${c.value}`).join('; ');
    return joined.slice(0, 16_384);
  } catch {
    try {
      const list = await chrome.cookies.getAll({ url, storeId });
      if (!list.length) return undefined;
      return list.map((c) => `${c.name}=${c.value}`).join('; ').slice(0, 16_384);
    } catch {
      return undefined;
    }
  }
}

export async function cookieStore(tabId: number | undefined, incognito: boolean) {
  if (!incognito) return undefined;
  if (tabId == null || tabId < 0) return null;
  const stores = await chrome.cookies.getAllCookieStores().catch(() => []);
  return stores.find(s => s.tabIds.includes(tabId))?.id ?? null;
}

export function encodePostBody(
  body: chrome.webRequest.OnBeforeRequestDetails['requestBody'],
  contentType: string | undefined
): { base64: string | null; replayable: boolean } {
  if (!body || contentType?.toLowerCase().includes('multipart/')) return { base64: null, replayable: false };
  if (body.error || (body.formData && !contentType?.toLowerCase().startsWith('application/x-www-form-urlencoded'))) return { base64: null, replayable: false };

  let bytes: Uint8Array | null = null;
  if (body.raw && body.raw.length > 0) {
    let total = 0;
    for (const part of body.raw) {
      if (!part.bytes) return { base64: null, replayable: false };
      total += part.bytes.byteLength;
      if (total > FRAME_LIMITS.POST_BODY_MAX_DECODED_BYTES) {
        return { base64: null, replayable: false };
      }
    }
    bytes = new Uint8Array(total);
    let offset = 0;
    for (const part of body.raw) {
      bytes.set(new Uint8Array(part.bytes!), offset);
      offset += part.bytes!.byteLength;
    }
  } else if (body.formData) {
    const ct = (contentType ?? '').toLowerCase();
    if (ct.includes('multipart/form-data')) {
      return { base64: null, replayable: false };
    }
    const params = new URLSearchParams();
    for (const [k, vals] of Object.entries(body.formData)) {
      for (const v of vals as string[]) params.append(k, String(v));
    }
    bytes = new TextEncoder().encode(params.toString());
    if (bytes.byteLength > FRAME_LIMITS.POST_BODY_MAX_DECODED_BYTES) {
      return { base64: null, replayable: false };
    }
  }

  if (!bytes || bytes.byteLength === 0) return { base64: null, replayable: false };

  let bin = '';
  for (let i = 0; i < bytes.byteLength; i++) {
    bin += String.fromCharCode(bytes[i]);
  }
  const b64 = btoa(bin);
  if (b64.length > FRAME_LIMITS.POST_BODY_MAX_B64_CHARS) {
    return { base64: null, replayable: false };
  }
  return { base64: b64, replayable: true };
}

export function toSafeMediaItem(item: MediaItem): SafeMediaItem {
  const { headers: _h, manifestBody, directTracks: _dt, ...rest } = item;
  return {
    ...rest,
    hasInlineManifest: manifestBody !== null,
  };
}

function isBilibiliMediaHost(urlStr: string): boolean {
  try {
    const h = new URL(urlStr).hostname.toLowerCase();
    return h.includes('bilivideo.com') || h.includes('bilivideo.cn') || h.includes('akamaized.net') && urlStr.includes('.m4s');
  } catch {
    return false;
  }
}

export class MediaSniffer {
  /** requestId -> TrackedRequest */
  private requests = new Map<string, TrackedRequest>();
  /** tabId -> ordered requestIds (ring capped at 200) */
  private tabRequestIds = new Map<number, string[]>();
  /** tabId -> Map<mediaKey, MediaItem> */
  private tabMedia = new Map<number, Map<string, MediaItem>>();
  /** `${tabId}:${frameId}` -> ad window expiry epoch ms */
  private adWindows = new Map<string, number>();
  /** `${tabId}:${frameId}` -> DRM scheme observed via EME */
  private frameDrm = new Map<string, DrmScheme>();
  private generations = new Map<string, symbol>();

  generation(tabId: number, frameId = 0): symbol {
    const key = tabId + ':' + frameId;
    let current = this.generations.get(key);
    if (!current) {
      current = Symbol();
      this.generations.set(key, current);
    }
    return current;
  }

  isCurrent(tabId: number, generation: symbol, frameId = 0): boolean {
    return this.generations.get(tabId + ':' + frameId) === generation;
  }

  private tabMeta = new Map<number, { url: string; title: string; spaVideoId: string | null }>();

  private onTabMediaChanged: ((tabId: number) => void) | null = null;
  private onYouTubeSabrDetected: ((tabId: number) => void) | null = null;

  setOnTabMediaChanged(cb: (tabId: number) => void): void {
    this.onTabMediaChanged = cb;
  }

  setOnYouTubeSabrDetected(cb: (tabId: number) => void): void {
    this.onYouTubeSabrDetected = cb;
  }

  setTabMeta(tabId: number, url: string, title: string): void {
    const prev = this.tabMeta.get(tabId);
    const nextSpaId = extractSpaVideoId(url);
    const cleanTitle = sanitizePageTitle(title) || prev?.title || '';

    // Clean SPA navigation reset when YouTube ?v= or Bilibili BV ID changes
    if (prev && prev.spaVideoId !== nextSpaId) {
      this.clearTab(tabId);
      this.onTabMediaChanged?.(tabId);
    }

    this.tabMeta.set(tabId, {
      url: url || prev?.url || '',
      title: cleanTitle,
      spaVideoId: nextSpaId,
    });
  }

  handleSpaNavigate(tabId: number, url: string, title: string): void {
    const prev = this.tabMeta.get(tabId);
    const nextSpaId = extractSpaVideoId(url);
    if (prev && prev.spaVideoId !== nextSpaId) {
      this.clearTab(tabId);
      this.onTabMediaChanged?.(tabId);
    }
    this.tabMeta.set(tabId, {
      url,
      title: sanitizePageTitle(title) || prev?.title || '',
      spaVideoId: nextSpaId,
    });
  }

  clearFrame(tabId: number, frameId: number) {
    const items = this.tabMedia.get(tabId);
    if (items) {
      for (const [k, item] of items) if (item.frameId === frameId) items.delete(k);
    }
    for (const id of this.tabRequestIds.get(tabId) ?? []) {
      if (this.requests.get(id)?.frameId === frameId) this.requests.delete(id);
    }
    this.frameDrm.delete(tabId + ':' + frameId);
    this.adWindows.delete(tabId + ':' + frameId);
    this.generations.delete(tabId + ':' + frameId);
  }

  clearTab(tabId: number): void {
    for (const key of this.generations.keys()) if (key.startsWith(tabId + ':')) this.generations.delete(key);
    const reqIds = this.tabRequestIds.get(tabId);
    if (reqIds) {
      for (const id of reqIds) this.requests.delete(id);
      this.tabRequestIds.delete(tabId);
    }
    this.tabMedia.delete(tabId);
    this.tabMeta.delete(tabId);
    const prefix = `${tabId}:`;
    for (const k of this.adWindows.keys()) {
      if (k.startsWith(prefix)) this.adWindows.delete(k);
    }
    for (const k of this.frameDrm.keys()) {
      if (k.startsWith(prefix)) this.frameDrm.delete(k);
    }
  }

  getTabMediaItems(tabId: number): MediaItem[] {
    const m = this.tabMedia.get(tabId);
    if (!m) return [];
    return Array.from(m.values()).filter((item) => item.adScore < SNIFFER_DEFAULTS.AD_SCORE_SUPPRESS_THRESHOLD);
  }

  getSafeTabMediaItems(tabId: number): SafeMediaItem[] {
    return this.getTabMediaItems(tabId).map(toSafeMediaItem);
  }

  getMediaItem(tabId: number, mediaKey: string): MediaItem | null {
    return this.tabMedia.get(tabId)?.get(mediaKey) ?? null;
  }

  findMediaItemAnyTab(mediaKey: string): MediaItem | null {
    for (const m of this.tabMedia.values()) {
      const hit = m.get(mediaKey);
      if (hit) return hit;
    }
    return null;
  }

  markVariantSent(tabId: number, mediaKey: string, variantId: string): void {
    const item = this.getMediaItem(tabId, mediaKey);
    if (!item) return;
    if (!item.sentVariants.includes(variantId)) {
      item.sentVariants.push(variantId);
      this.onTabMediaChanged?.(tabId);
    }
  }

  /** Finds best matching tracked request for a DownloadItem by URL or redirect chain (D4). */
  findRequestForDownload(url: string, finalUrl?: string, incognito?: boolean): TrackedRequest | null {
    const now = Date.now();
    let best: TrackedRequest | null = null;
    for (const req of this.requests.values()) {
      if (now - req.timestampMs > SNIFFER_DEFAULTS.REQUEST_RING_TTL_MS) continue;
      if (incognito != null && !!req.incognito !== incognito) continue;
      if (
        req.url === url ||
        (finalUrl && req.url === finalUrl) ||
        req.originalUrl === url ||
        req.redirectChain.includes(url) ||
        (finalUrl && req.redirectChain.includes(finalUrl))
      ) {
        if (!best || req.timestampMs > best.timestampMs) {
          best = req;
        }
      }
    }
    return best;
  }

  /** Checks if finalUrl/url is reachable from gestureHref via recorded redirect chains. */
  matchesRedirectChain(gestureHref: string, candidateUrl: string): boolean {
    const now = Date.now();
    for (const req of this.requests.values()) {
      if (now - req.timestampMs > SNIFFER_DEFAULTS.REQUEST_RING_TTL_MS) continue;
      if (req.originalUrl === gestureHref || req.redirectChain.includes(gestureHref)) {
        if (req.url === candidateUrl || req.redirectChain.includes(candidateUrl)) {
          return true;
        }
      }
    }
    return false;
  }

  private privateTabs = new Map<number, boolean>();
  registerWebRequestListeners(): void {
    const remember = (tab: chrome.tabs.Tab) => {
      if (tab.id != null) this.privateTabs.set(tab.id, tab.incognito);
    };
    chrome.tabs.onCreated?.addListener(remember);
    chrome.tabs.onRemoved.addListener(id => this.privateTabs.delete(id));
    void chrome.tabs.query({}).then(tabs => tabs.forEach(remember));
    const filter: chrome.webRequest.RequestFilter = { urls: ['http://*/*', 'https://*/*'] };

    chrome.webRequest.onBeforeRequest.addListener(
      (details) => {
        if (details.tabId < 0) return undefined;
        const method = details.method === 'POST' ? 'POST' : 'GET';
        const tracked: TrackedRequest = {
          requestId: details.requestId, incognito: this.privateTabs.get(details.tabId),
          tabId: details.tabId,
          frameId: details.frameId,
          url: details.url,
          originalUrl: details.url,
          method,
          type: details.type,
          headers: {},
          secFetchDest: null,
          postBodyBase64: null,
          postReplayable: true,
          mime: null,
          contentLength: null,
          contentRangeTotal: null,
          isAttachment: false,
          filenameHint: null,
          redirectChain: [details.url],
          timestampMs: Date.now(),
        };
        if (method === 'POST') {
          tracked.pendingBody = details.requestBody;
          tracked.postReplayable = false;
        }
        this.recordRequest(tracked);
        return undefined;
      },
      filter,
      ['requestBody']
    );

    chrome.webRequest.onBeforeRedirect.addListener((details) => {
      const req = this.requests.get(details.requestId);
      if (!req) return;
      req.url = details.redirectUrl;
      req.redirectChain.push(details.redirectUrl);
      req.timestampMs = Date.now();
    }, filter);

    chrome.webRequest.onSendHeaders.addListener(
      (details) => {
        const req = this.requests.get(details.requestId);
        if (!req) return;
        const { headers, secFetchDest } = sanitizeRequestHeaders(details.requestHeaders);
        if (req.method === 'POST') {
          const ct = details.requestHeaders?.find(h => h.name.toLowerCase() === 'content-type')?.value;
          const enc = encodePostBody(req.pendingBody, ct);
          delete req.pendingBody;
          req.postReplayable = enc.replayable;
          req.postBodyBase64 = enc.base64;
          if (ct) headers['content-type'] = ct;
        }
        req.headers = headers;
        req.secFetchDest = secFetchDest;
        req.timestampMs = Date.now();
      },
      filter,
      ['requestHeaders', 'extraHeaders']
    );

    chrome.webRequest.onHeadersReceived.addListener(
      (details) => {
        const req = this.requests.get(details.requestId);
        if (!req) return undefined;
        if (details.statusCode !== 200 && details.statusCode !== 206) return undefined;

        let mime: string | null = null;
        let contentLength: number | null = null;
        let contentRangeTotal: number | null = null;
        let disp: string | null = null;
        for (const h of details.responseHeaders ?? []) {
          const k = h.name.toLowerCase();
          if (k === 'content-type' && h.value) mime = h.value.split(';')[0].trim().toLowerCase();
          else if (k === 'content-length' && h.value) {
            const parsed = parseInt(h.value, 10);
            if (Number.isFinite(parsed) && parsed >= 0) contentLength = parsed;
          } else if (k === 'content-range' && h.value) {
            contentRangeTotal = parseContentRangeTotal(h.value);
          } else if (k === 'content-disposition' && h.value) {
            disp = h.value;
          }
        }
        const parsedDisp = parseContentDispositionFilename(disp);
        req.mime = mime;
        req.contentLength = contentLength;
        req.contentRangeTotal = contentRangeTotal;
        req.isAttachment = parsedDisp.isAttachment;
        req.filenameHint = parsedDisp.filename;
        req.timestampMs = Date.now();

        this.classifyNetworkCandidate(req);
        return undefined;
      },
      filter,
      ['responseHeaders', 'extraHeaders']
    );
  }

  private recordRequest(req: TrackedRequest): void {
    this.requests.set(req.requestId, req);
    let ring = this.tabRequestIds.get(req.tabId);
    if (!ring) {
      ring = [];
      this.tabRequestIds.set(req.tabId, ring);
    }
    ring.push(req.requestId);
    while (ring.length > SNIFFER_DEFAULTS.REQUEST_RING_MAX_PER_TAB) {
      const oldest = ring.shift();
      if (oldest) this.requests.delete(oldest);
    }
  }

  private computeAdScore(url: string, tabId: number, frameId: number): number {
    let score = 0;
    try {
      const u = new URL(url);
      if (isVideoAdHost(u.hostname)) score += 0.8;
      if (/\/(vast|vmap|adbreak|preroll|midroll)\b/i.test(u.pathname + u.search)) score += 0.5;
    } catch {
      // ignore
    }
    const winUntil = this.adWindows.get(`${tabId}:${frameId}`) ?? 0;
    if (Date.now() < winUntil) score += 0.6;
    return score;
  }

  /** Classifies a passive webRequest response (HLS, DASH, YouTube videoplayback, Bilibili .m4s, universal MSE/progressive). */
  classifyNetworkCandidate(req: TrackedRequest): void {
    if (req.tabId < 0 || !isHttpUrl(req.url)) return;
    if (req.type === 'ping' || req.type === 'csp_report' || req.type === 'image') return;

    const effectiveSize = req.contentRangeTotal ?? req.contentLength;
    const frameOrigin =
      req.headers.origin ?? (req.headers.referer ? safeOrigin(req.headers.referer) : safeOrigin(req.url));
    const meta = req.frameId === 0 ? this.tabMeta.get(req.tabId) : undefined;
    const adScore = this.computeAdScore(req.url, req.tabId, req.frameId);
    const frameDrm = this.frameDrm.get(`${req.tabId}:${req.frameId}`) ?? null;

    // 1. YouTube *.googlevideo.com/videoplayback (works for direct GET, application/vnd.yt-ump, AND SABR POST!)
    if (isYouTubeVideoPlaybackUrl(req.url)) {
      const { track } = normalizeYouTubePlaybackUrl(req.url);
      if (track) {
        if (track.sizeBytes == null && effectiveSize != null) track.sizeBytes = effectiveSize;
        const groupKey = meta?.spaVideoId ?? `yt:tab:${req.tabId}`;
        this.upsertDirectTracks({
          tabId: req.tabId,
          frameId: req.frameId,
          frameOrigin: 'https://www.youtube.com',
          pageUrl: meta?.url || 'https://www.youtube.com/',
          pageTitle: meta?.title || '',
          siteGroupKey: groupKey,
          tracks: [track],
          headers: {
            ...req.headers,
            referer: req.headers.referer ?? 'https://www.youtube.com/',
            origin: req.headers.origin ?? 'https://www.youtube.com',
          },
          durationMs: track.durationMs,
          adScore,
        });
      } else {
        // YouTube 2026 SABR (`POST /videoplayback?sabr=1&ump=1` without `itag=`/`mime=`): notify SW resolver!
        this.onYouTubeSabrDetected?.(req.tabId);
      }
      return;
    }

    const mime = req.mime ?? '';
    const ext = extractExtension(req.url);

    // 2. Bilibili *.bilivideo.com / .m4s adaptive streams
    if (isBilibiliMediaHost(req.url) && (ext === 'm4s' || mime.startsWith('video/') || mime.startsWith('audio/'))) {
      if (effectiveSize != null && effectiveSize < SNIFFER_DEFAULTS.MIN_AUDIO_CHIME_BYTES) return;
      const isAudio = mime.startsWith('audio/') || /302(?:16|32|80|50|51)/.test(req.url);
      const track: DirectStreamTrack = {
        id: isAudio ? `bili_a_net_${computeMediaKey('a', req.url, '')}` : `bili_v_net_${computeMediaKey('v', req.url, '')}`,
        url: req.url,
        role: isAudio ? 'audio' : 'video',
        container: isAudio ? 'm4a' : 'mp4',
        mime: mime || (isAudio ? 'audio/mp4' : 'video/mp4'),
        codec: isAudio ? 'mp4a.40.2' : 'avc1.640028',
        width: null,
        height: null,
        fps: null,
        hdr: false,
        bitrateBps: null,
        sizeBytes: effectiveSize,
        durationMs: null,
        language: null,
        label: isAudio ? 'Audio (M4A)' : 'Video (MP4)',
      };
      const groupKey = meta?.spaVideoId ?? `bili:tab:${req.tabId}`;
      void this.upsertDirectTracks({
        tabId: req.tabId,
        frameId: req.frameId,
        frameOrigin: 'https://www.bilibili.com',
        pageUrl: meta?.url || 'https://www.bilibili.com/',
        pageTitle: meta?.title || '',
        siteGroupKey: groupKey,
        tracks: [track],
        headers: {
          ...req.headers,
          referer: req.headers.referer ?? 'https://www.bilibili.com/',
        },
        durationMs: null,
        adScore,
      });
      return;
    }



    // Never create standalone candidates for HLS/DASH raw segment files
    if (PURE_SEGMENT_EXTENSIONS.has(ext) && !HLS_MIMES.has(mime) && !DASH_MIMES.has(mime)) {
      return;
    }


    // 3. HLS / DASH Manifests
    let protocol: MediaProtocol | null = null;
    if (HLS_MIMES.has(mime) || ext === 'm3u8') {
      protocol = 'hls';
    } else if (DASH_MIMES.has(mime) || ext === 'mpd') {
      protocol = 'dash';
    }
    if (protocol) {
      void this.upsertMediaItem({
        tabId: req.tabId,
        frameId: req.frameId,
        frameOrigin,
        pageUrl: meta?.url ?? req.headers.referer ?? req.url,
        pageTitle: meta?.title ?? '',
        url: req.url,
        protocol,
        mime: req.mime,
        sizeBytes: effectiveSize,
        manifestBody: null,
        headers: { ...req.headers },
        drmScheme: frameDrm,
        adScore,
      });
      return;
    }

    if ((effectiveSize !== null && effectiveSize < SNIFFER_DEFAULTS.MIN_BEACON_BYTES) || ext === 'm4s') return;

    // 4. Universal MSE & Progressive video/* / audio/* (works for BOTH <video> AND XHR/fetch 206 Content-Range!)
    const isVideoCandidate = mime.startsWith('video/') || DIRECT_VIDEO_EXTENSIONS.has(ext);
    const isAudioCandidate = !isVideoCandidate && (mime.startsWith('audio/') || DIRECT_AUDIO_EXTENSIONS.has(ext));

    if (!isVideoCandidate && !isAudioCandidate) return;

    // Filter tiny UI chimes & preview loops using FULL Content-Range total (NOT chunk length!)
    if (isAudioCandidate && effectiveSize !== null && effectiveSize < SNIFFER_DEFAULTS.MIN_AUDIO_CHIME_BYTES && !req.isAttachment) {
      return;
    }

    const isMseFetch = req.type === 'xmlhttprequest' || req.secFetchDest === 'empty';
    if (isMseFetch) {
      // Only pair complementary track names in the same resource namespace.
      const resource = new URL(req.url);
      const stem = resource.pathname.replace(/\.[^/.]+$/, '');
      const group = stem.replace(/(^|[\/_.-])(video|audio)(?=[_.-]|$)/i, '$1{track}');
      const session = resource.searchParams.get('id') ?? resource.searchParams.get('video_id') ?? '';
      const identity = group === stem ? resource.href : resource.origin + group + '?' + session;
      const container: ContainerFmt =
        mime.includes('webm') || ext === 'webm'
          ? 'webm'
          : isAudioCandidate
            ? 'm4a'
            : ext === 'mkv'
              ? 'mkv'
              : 'mp4';
      const trackKey = computeMediaKey(isAudioCandidate ? 'mse_a' : 'mse_v', req.url, frameOrigin);
      const track: DirectStreamTrack = {
        id: `${isAudioCandidate ? 'mse_a' : 'mse_v'}_${trackKey.slice(0, 8)}`,
        url: req.url,
        role: isAudioCandidate ? 'audio' : 'video',
        container,
        mime: mime || (isAudioCandidate ? 'audio/mp4' : 'video/mp4'),
        codec: null,
        width: null,
        height: null,
        fps: null,
        hdr: false,
        bitrateBps: null,
        sizeBytes: effectiveSize,
        durationMs: null,
        language: null,
        label: isAudioCandidate ? `Audio (${container.toUpperCase()})` : `Video (${container.toUpperCase()})`,
      };
      void this.upsertDirectTracks({
        tabId: req.tabId,
        frameId: req.frameId,
        frameOrigin,
        pageUrl: meta?.url ?? req.headers.referer ?? req.url,
        pageTitle: meta?.title ?? '',
        siteGroupKey: ['mse', req.tabId, req.frameId, identity].join(':'),
        tracks: [track],
        headers: { ...req.headers },
        durationMs: null,
        adScore,
      });
      return;
    }

    void this.upsertMediaItem({
      tabId: req.tabId,
      frameId: req.frameId,
      frameOrigin,
      pageUrl: meta?.url ?? req.headers.referer ?? req.url,
      pageTitle: meta?.title ?? '',
      url: req.url,
      protocol: 'progressive',
      mime: req.mime,
      sizeBytes: effectiveSize,
      manifestBody: null,
      headers: { ...req.headers },
      drmScheme: frameDrm,
      adScore,
    });
  }

  /** Called when MAIN-world extracts YouTube movie_player / ytInitialPlayerResponse or /youtubei/v1/player JSON. */
  async handleYouTubePlayerData(
    tabId: number,
    frameId: number,
    msg: { data: unknown; pageUrl: string; pageTitle: string; frameOrigin: string }
  ): Promise<{ videoId: string | null; title: string; resolvedTracks: number }> {
    if (tabId < 0) return { videoId: null, title: '', resolvedTracks: 0 };
    const extracted = extractYouTubePlayerResponse(msg.data);
    const page = extractSpaVideoId(msg.pageUrl);
    const active = frameId === 0 && this.tabMeta.get(tabId)?.spaVideoId;
    if ((active && active !== page) || (page && extracted.videoId && page !== 'yt:' + extracted.videoId)) {
      return { videoId: null, title: '', resolvedTracks: 0 };
    }
    const title = sanitizePageTitle(extracted.title || msg.pageTitle);
    if (extracted.tracks.length === 0) {
      return { videoId: extracted.videoId, title, resolvedTracks: 0 };
    }

    const groupKey = extracted.videoId ? `yt:${extracted.videoId}` : extractSpaVideoId(msg.pageUrl) ?? `yt:tab:${tabId}`;

    this.upsertDirectTracks({
      tabId,
      frameId,
      frameOrigin: msg.frameOrigin || 'https://www.youtube.com',
      pageUrl: msg.pageUrl || 'https://www.youtube.com/',
      pageTitle: title,
      siteGroupKey: groupKey,
      tracks: extracted.tracks,
      headers: {
        referer: msg.pageUrl || 'https://www.youtube.com/',
        origin: 'https://www.youtube.com',
      },
      durationMs: extracted.durationMs,
      adScore: 0,
    });
    return { videoId: extracted.videoId, title, resolvedTracks: extracted.tracks.length };
  }

  /** Called when MAIN-world extracts Bilibili window.__playinfo__ or /x/player/(wbi/)?playurl JSON. */
  async handleBilibiliPlayInfo(
    tabId: number,
    frameId: number,
    msg: { data: unknown; pageUrl: string; pageTitle: string; frameOrigin: string }
  ): Promise<void> {
    if (tabId < 0) return;
    const extracted = extractBilibiliPlayInfo(msg.data);
    if (extracted.tracks.length === 0) return;

    const page = extractSpaVideoId(msg.pageUrl);
    const current = frameId === 0 && this.tabMeta.get(tabId)?.spaVideoId;
    if (current && current !== page) return;
    const groupKey = (page ?? 'bili:tab:' + tabId) + (extracted.cid ? ':cid:' + extracted.cid : '');
    await this.upsertDirectTracks({
      tabId,
      frameId,
      frameOrigin: msg.frameOrigin || 'https://www.bilibili.com',
      pageUrl: msg.pageUrl || 'https://www.bilibili.com/',
      pageTitle: sanitizePageTitle(msg.pageTitle),
      siteGroupKey: groupKey,
      tracks: extracted.tracks,
      headers: {
        referer: msg.pageUrl || 'https://www.bilibili.com/',
        origin: 'https://www.bilibili.com',
      },
      durationMs: extracted.durationMs,
      adScore: 0,
    });
  }

  /** Handles already-loaded resource URLs from performance.getEntriesByType('resource') and DOM <video>/<audio> tags. */
  async handlePerformanceResourceUrls(
    tabId: number,
    frameId: number,
    msg: { urls: string[]; pageUrl: string; pageTitle: string; frameOrigin: string }
  ): Promise<void> {
    if (tabId < 0 || !Array.isArray(msg.urls)) return;
    const generation = this.generation(tabId, frameId);
    const expected = frameId === 0 && this.tabMeta.get(tabId)?.spaVideoId;
    if (expected && expected !== extractSpaVideoId(msg.pageUrl)) return;
    const ytTracks: DirectStreamTrack[] = [];
    const meta = this.tabMeta.get(tabId);

    for (const rawUrl of msg.urls) {
      if (!this.isCurrent(tabId, generation, frameId)) return;
      if (!isHttpUrl(rawUrl)) continue;
      if (isYouTubeVideoPlaybackUrl(rawUrl)) {
        const { track } = normalizeYouTubePlaybackUrl(rawUrl);
        if (track) ytTracks.push(track);
      } else {
        const ext = extractExtension(rawUrl);
        if (ext === 'm3u8' || ext === 'mpd') {
          await this.upsertMediaItem({
            tabId,
            frameId,
            frameOrigin: msg.frameOrigin || safeOrigin(rawUrl),
            pageUrl: msg.pageUrl || meta?.url || rawUrl,
            pageTitle: sanitizePageTitle(msg.pageTitle) || meta?.title || '',
            url: rawUrl,
            protocol: ext === 'm3u8' ? 'hls' : 'dash',
            mime: ext === 'm3u8' ? 'application/vnd.apple.mpegurl' : 'application/dash+xml',
            sizeBytes: null,
            manifestBody: null,
            headers: isHttpUrl(msg.pageUrl) ? { referer: msg.pageUrl } : undefined,
            drmScheme: this.frameDrm.get(`${tabId}:${frameId}`) ?? null,
            adScore: this.computeAdScore(rawUrl, tabId, frameId),
          });
        } else if (DIRECT_VIDEO_EXTENSIONS.has(ext) || DIRECT_AUDIO_EXTENSIONS.has(ext)) {
          await this.upsertMediaItem({
            tabId,
            frameId,
            frameOrigin: msg.frameOrigin || safeOrigin(rawUrl),
            pageUrl: msg.pageUrl || meta?.url || rawUrl,
            pageTitle: sanitizePageTitle(msg.pageTitle) || meta?.title || '',
            url: rawUrl,
            protocol: 'progressive',
            mime: DIRECT_AUDIO_EXTENSIONS.has(ext) ? `audio/${ext === 'm4a' ? 'mp4' : ext}` : `video/${ext}`,
            sizeBytes: null,
            manifestBody: null,
            headers: isHttpUrl(msg.pageUrl) ? { referer: msg.pageUrl } : undefined,
            drmScheme: this.frameDrm.get(`${tabId}:${frameId}`) ?? null,
            adScore: this.computeAdScore(rawUrl, tabId, frameId),
          });
        }
      }
    }

    if (ytTracks.length > 0 && this.isCurrent(tabId, generation, frameId)) {
      const groupKey = extractSpaVideoId(msg.pageUrl) ?? meta?.spaVideoId ?? `yt:tab:${tabId}`;
      await this.upsertDirectTracks({
        tabId,
        frameId,
        frameOrigin: 'https://www.youtube.com',
        pageUrl: msg.pageUrl || meta?.url || 'https://www.youtube.com/',
        pageTitle: sanitizePageTitle(msg.pageTitle) || meta?.title || '',
        siteGroupKey: groupKey,
        tracks: ytTracks,
        headers: {
          referer: msg.pageUrl || 'https://www.youtube.com/',
          origin: 'https://www.youtube.com',
        },
        durationMs: ytTracks.find((t) => t.durationMs != null)?.durationMs ?? null,
        adScore: 0,
      });
    }
  }

  /** Merges DirectStreamTracks (YouTube / Bilibili / MSE) into a single paired MediaItem per video synchronously. */
  upsertDirectTracks(input: {
    tabId: number;
    frameId: number;
    frameOrigin: string;
    pageUrl: string;
    pageTitle: string;
    siteGroupKey: string;
    tracks: DirectStreamTrack[];
    headers?: HttpHeaders;
    durationMs: number | null;
    adScore: number;
  }): void {
    if (input.tracks.length === 0) return;
    let tabMap = this.tabMedia.get(input.tabId);
    if (!tabMap) {
      tabMap = new Map();
      this.tabMedia.set(input.tabId, tabMap);
    }

    const mediaKey = input.frameId + ':' + computeMediaKey('paired', input.siteGroupKey, input.frameOrigin);
    const existing = tabMap.get(mediaKey);
    const mergedMap: Record<string, DirectStreamTrack> = { ...(existing?.directTracks ?? {}) };

    for (const t of input.tracks) {
      const prev = mergedMap[t.id];
      mergedMap[t.id] = {
        ...prev,
        ...t,
        sizeBytes: t.sizeBytes ?? prev?.sizeBytes ?? null,
        durationMs: t.durationMs ?? prev?.durationMs ?? null,
        width: t.width ?? prev?.width ?? null,
        height: t.height ?? prev?.height ?? null,
        fps: t.fps ?? prev?.fps ?? null,
        codec: t.codec ?? prev?.codec ?? null,
      };
    }

    const allTracks = Object.values(mergedMap);
    const fpSeed = `${input.siteGroupKey}|${allTracks.map((t) => t.id + ':' + t.url).sort().join(',')}`;
    const fp = syncFingerprint64Hex(fpSeed);
    const { manifest } = buildPairedManifest(allTracks, {
      fingerprint: fp,
      durationMs: input.durationMs ?? existing?.manifest?.duration_ms ?? null,
    });

    const now = Date.now();
    const primaryUrl = allTracks.find((t) => t.role !== 'audio')?.url ?? allTracks[0].url;

    if (existing) {
      existing.url = primaryUrl;
      existing.manifest = manifest;
      existing.directTracks = mergedMap;
      existing.probed = true; // Direct tracks already have authoritative resolution/codec/size
      if (input.pageTitle) existing.pageTitle = input.pageTitle;
      if (input.headers) existing.headers = { ...existing.headers, ...input.headers };
      existing.updatedMs = now;
    } else {
      if (tabMap.size >= SNIFFER_DEFAULTS.MAX_MEDIA_ITEMS_PER_TAB) {
        const oldestKey = tabMap.keys().next().value;
        if (oldestKey) tabMap.delete(oldestKey);
      }
      tabMap.set(mediaKey, {
        mediaKey,
        tabId: input.tabId,
        frameId: input.frameId,
        frameOrigin: input.frameOrigin,
        pageUrl: input.pageUrl,
        pageTitle: input.pageTitle,
        url: primaryUrl,
        protocol: manifest.protocol,
        mime: allTracks[0].mime,
        sizeBytes: allTracks.length === 1 ? allTracks[0].sizeBytes : null,
        manifestBody: null,
        manifest,
        probed: true,
        headers: input.headers,
        drmScheme: this.frameDrm.get(`${input.tabId}:${input.frameId}`) ?? null,
        adScore: input.adScore,
        firstSeenMs: now,
        updatedMs: now,
        activeVariantUrl: null,
        directTracks: mergedMap,
        siteGroupKey: input.siteGroupKey,
        sentVariants: [],
      });
    }

    this.onTabMediaChanged?.(input.tabId);
  }

  /** Called when MAIN-world passive sniffer peeks an HLS/DASH manifest or VAST response. */
  async handleMainWorldManifest(
    tabId: number,
    frameId: number,
    msg: {
      url: string;
      protocol: 'hls' | 'dash';
      manifestBody: string | null;
      pageTitle: string;
      frameOrigin: string;
      isVast?: boolean;
    }
  ): Promise<void> {
    if (tabId < 0) return;
    if (msg.isVast) {
      this.adWindows.set(`${tabId}:${frameId}`, Date.now() + SNIFFER_DEFAULTS.AD_VAST_WINDOW_MS);
      return;
    }
    if (!isHttpUrl(msg.url)) return;

    const cappedBody =
      msg.manifestBody && msg.manifestBody.length <= FRAME_LIMITS.MANIFEST_BODY_MAX_CHARS
        ? msg.manifestBody
        : null;

    const request = this.findRequestForDownload(msg.url);
    const matchedReq = request?.tabId === tabId && request.frameId === frameId ? request : null;
    const meta = this.tabMeta.get(tabId);
    const adScore = this.computeAdScore(msg.url, tabId, frameId);
    const frameDrm = this.frameDrm.get(`${tabId}:${frameId}`) ?? null;

    await this.upsertMediaItem({
      tabId,
      frameId,
      frameOrigin: msg.frameOrigin || safeOrigin(msg.url),
      pageUrl: meta?.url ?? msg.frameOrigin,
      pageTitle: sanitizePageTitle(msg.pageTitle) || meta?.title || '',
      url: msg.url,
      protocol: msg.protocol,
      mime: msg.protocol === 'hls' ? 'application/vnd.apple.mpegurl' : 'application/dash+xml',
      sizeBytes: null,
      manifestBody: cappedBody,
      headers: matchedReq ? { ...matchedReq.headers } : undefined,
      drmScheme: frameDrm,
      adScore,
    });
  }

  isProtected(tabId: number, frameId: number) {
    return this.frameDrm.has(tabId + ':' + frameId);
  }

  handleEmeDetected(tabId: number, frameId: number, drmScheme: DrmScheme): void {
    this.frameDrm.set(`${tabId}:${frameId}`, drmScheme);
    const tabMap = this.tabMedia.get(tabId);
    if (!tabMap) return;
    let changed = false;
    for (const item of tabMap.values()) {
      if (item.frameId === frameId && !item.drmScheme) {
        item.drmScheme = drmScheme;
        if (item.manifest) {
          for (const t of item.manifest.tracks) {
            t.encryption = 'drm';
            t.drm_scheme = drmScheme;
          }
        }
        changed = true;
      }
    }
    if (changed) this.onTabMediaChanged?.(tabId);
  }

  private async upsertMediaItem(input: {
    tabId: number;
    frameId: number;
    frameOrigin: string;
    pageUrl: string;
    pageTitle: string;
    url: string;
    protocol: MediaProtocol;
    mime: string | null;
    sizeBytes: number | null;
    manifestBody: string | null;
    headers?: HttpHeaders;
    drmScheme: DrmScheme | null;
    adScore: number;
  }): Promise<void> {
    let tabMap = this.tabMedia.get(input.tabId);
    if (!tabMap) {
      tabMap = new Map();
      this.tabMedia.set(input.tabId, tabMap);
    }

    const generation = this.generation(input.tabId, input.frameId);
    if (input.protocol === 'hls' && !input.manifestBody?.includes('#EXT-X-STREAM-INF')) {
      for (const existing of tabMap.values()) {
        if (
          existing.frameId === input.frameId &&
          existing.protocol === 'hls' &&
          existing.manifestBody?.includes('#EXT-X-STREAM-INF') &&
          existing.manifestBody.split(/\r?\n/).some((raw) => {
            const line = raw.trim();
            const uri = line.startsWith('#') ? /(?:^|[:,])URI="([^"]+)"/.exec(line)?.[1] : line;
            if (!uri) return false;
            try { return new URL(uri, existing.url).href === new URL(input.url).href; } catch { return false; }
          })
        ) {
          existing.activeVariantUrl = input.url;
          existing.updatedMs = Date.now();
          return;
        }
      }
    }

    const mediaKey = input.frameId + ':' + computeMediaKey(input.protocol, input.url, input.frameOrigin);
    const existing = tabMap.get(mediaKey);
    const now = Date.now();

    let manifest = existing?.manifest ?? null;
    if (input.manifestBody && (input.protocol === 'hls' || input.protocol === 'dash')) {
      const fp = await sha256Hex(input.manifestBody);
      const parsed = parseManifestLite(input.manifestBody, input.protocol, fp);
      if (parsed) {
        if (input.drmScheme) {
          for (const t of parsed.tracks) {
            if (t.encryption === 'none') {
              t.encryption = 'drm';
              t.drm_scheme = input.drmScheme;
            }
          }
        }
        manifest = parsed;
      }
    } else if (!manifest && input.protocol === 'progressive') {
      const fp = await sha256Hex(input.url);
      manifest = buildProgressiveManifest({
        url: input.url,
        mime: input.mime,
        sizeBytes: input.sizeBytes,
        drmScheme: input.drmScheme,
        fingerprint: fp,
      });
    }

    if (!this.isCurrent(input.tabId, generation, input.frameId) || this.tabMedia.get(input.tabId) !== tabMap) return;
    const latest = tabMap.get(mediaKey);
    if (latest) {
      latest.url = input.url;
      if (input.manifestBody) latest.manifestBody = input.manifestBody;
      if (manifest && !latest.probed) latest.manifest = manifest;
      if (input.headers && Object.keys(input.headers).length > 0) {
        latest.headers = { ...latest.headers, ...input.headers };
      }
      if (input.pageTitle) latest.pageTitle = input.pageTitle;
      if (input.sizeBytes != null) latest.sizeBytes = input.sizeBytes;
      if (input.drmScheme && !latest.drmScheme) latest.drmScheme = input.drmScheme;
      latest.updatedMs = now;
    } else {
      if (tabMap.size >= SNIFFER_DEFAULTS.MAX_MEDIA_ITEMS_PER_TAB) {
        const oldestKey = tabMap.keys().next().value;
        if (oldestKey) tabMap.delete(oldestKey);
      }
      tabMap.set(mediaKey, {
        mediaKey,
        tabId: input.tabId,
        frameId: input.frameId,
        frameOrigin: input.frameOrigin,
        pageUrl: input.pageUrl,
        pageTitle: input.pageTitle,
        url: input.url,
        protocol: input.protocol,
        mime: input.mime,
        sizeBytes: input.sizeBytes,
        manifestBody: input.manifestBody,
        manifest,
        probed: false,
        headers: input.headers,
        drmScheme: input.drmScheme,
        adScore: input.adScore,
        firstSeenMs: now,
        updatedMs: now,
        activeVariantUrl: null,
        sentVariants: [],
      });
    }

    this.onTabMediaChanged?.(input.tabId);
  }
}

function safeOrigin(url: string): string {
  try {
    return new URL(url).origin;
  } catch {
    return '';
  }
}

function syncFingerprint64Hex(seed: string): string {
  return (
    computeMediaKey('fp0', seed, '0') +
    computeMediaKey('fp1', seed, '1') +
    computeMediaKey('fp2', seed, '2') +
    computeMediaKey('fp3', seed, '3')
  );
}
