import { extractYouTubePlayerResponse, type DirectStreamTrack } from '@/shared/media-extractors';

const INNERTUBE_PLAYER_URL = 'https://www.youtube.com/youtubei/v1/player?prettyPrint=false';
const YT_ORIGIN = 'https://www.youtube.com';
const CACHE_TTL_MS = 10 * 60_000;
const REQUEST_TIMEOUT_MS = 6_000;

export interface ResolvedYouTubeVideo {
  videoId: string;
  title: string | null;
  durationMs: number | null;
  tracks: DirectStreamTrack[];
  hlsManifestUrl: string | null;
  clientUsed: string;
  downloadUserAgent: string;
  resolvedAtMs: number;
}

export interface ResolveYouTubeOptions {
  tabId?: number;
  visitorData?: string | null;
  authUser?: string | null;
  fetchImpl?: typeof fetch;
  getSapisid?: () => Promise<string | null>;
}

interface InnerTubeClientSpec {
  name: string;
  downloadUserAgent: string;
  client: Record<string, unknown>;
  tryAuthFirst: boolean;
}

const CLIENT_WATERFALL: InnerTubeClientSpec[] = [
  {
    name: 'ANDROID_VR',
    downloadUserAgent:
      'com.google.android.apps.youtube.vr.oculus/1.61.48 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip',
    client: {
      clientName: 'ANDROID_VR',
      clientVersion: '1.61.48',
      deviceMake: 'Oculus',
      deviceModel: 'Quest 3',
      osName: 'Android',
      osVersion: '12L',
      androidSdkVersion: 32,
      hl: 'en',
      gl: 'US',
    },
    tryAuthFirst: true,
  },
  {
    name: 'IOS',
    downloadUserAgent: 'com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)',
    client: {
      clientName: 'IOS',
      clientVersion: '20.10.4',
      deviceMake: 'Apple',
      deviceModel: 'iPhone16,2',
      osName: 'iPhone',
      osVersion: '18.3.2.22D82',
      hl: 'en',
      gl: 'US',
    },
    tryAuthFirst: true,
  },
  {
    name: 'ANDROID',
    downloadUserAgent: 'com.google.android.youtube/20.10.38 (Linux; U; Android 15) gzip',
    client: {
      clientName: 'ANDROID',
      clientVersion: '20.10.38',
      androidSdkVersion: 35,
      hl: 'en',
      gl: 'US',
    },
    tryAuthFirst: false,
  },
];

/** Extracts an 11-character YouTube videoId from watch/shorts/live/embed/youtu.be URLs. */
export function extractYouTubeVideoId(urlStr: string): string | null {
  try {
    const u = new URL(urlStr);
    const host = u.hostname.toLowerCase();
    if (host === 'youtu.be') {
      const seg = u.pathname.split('/').filter(Boolean)[0];
      return seg && /^[A-Za-z0-9_-]{11}$/.test(seg) ? seg : null;
    }
    if (!/(^|\.)youtube(?:-nocookie)?\.com$/.test(host)) {
      return null;
    }
    const v = u.searchParams.get('v');
    if (v && /^[A-Za-z0-9_-]{11}$/.test(v)) return v;
    const pathMatch = /^\/(?:shorts|live|embed|v)\/([A-Za-z0-9_-]{11})\b/.exec(u.pathname);
    return pathMatch?.[1] ?? null;
  } catch {
    return null;
  }
}

/** Computes YouTube `SAPISIDHASH <ts>_<sha1>` Authorization header value via Web Crypto. */
export async function computeSapisidHash(sapisid: string, origin = YT_ORIGIN, nowSec?: number): Promise<string> {
  const ts = nowSec ?? Math.floor(Date.now() / 1000);
  const input = `${ts} ${sapisid} ${origin}`;
  const digest = await crypto.subtle.digest('SHA-1', new TextEncoder().encode(input));
  const hex = Array.from(new Uint8Array(digest))
    .map((b) => b.toString(16).padStart(2, '0'))
    .join('');
  return `SAPISIDHASH ${ts}_${hex}`;
}

async function defaultGetSapisid(): Promise<string | null> {
  if (typeof chrome === 'undefined' || !chrome.cookies?.get) return null;
  for (const name of ['__Secure-3PAPISID', 'SAPISID', '__Secure-1PAPISID']) {
    try {
      const c = await chrome.cookies.get({ url: YT_ORIGIN, name });
      if (c?.value) return c.value;
    } catch {
      // ignore cookie access failure
    }
  }
  return null;
}

/**
 * Executes a same-origin POST to `/youtubei/v1/player` inside the YouTube tab.
 * CRITICAL: YouTube returns HTTP 403 to `Origin: chrome-extension://...` from Service Worker fetch(),
 * whereas executing inside the YouTube tab sends `Origin: https://www.youtube.com` -> HTTP 200 JSON!
 * Also grabs live `ytcfg` (`VISITOR_DATA` / `SESSION_INDEX`) and `movie_player.getPlayerResponse()` in the same hop!
 */
async function postInnerTubeInTab(
  tabId: number,
  url: string,
  headers: Record<string, string>,
  bodyJson: string,
  includeCredentials: boolean
): Promise<Record<string, unknown> | null> {
  if (typeof chrome === 'undefined' || !chrome.scripting?.executeScript) return null;
  try {
    const results = await chrome.scripting.executeScript({
      target: { tabId },
      world: 'ISOLATED',
      func: async (
        reqUrl: string,
        reqHeaders: Record<string, string>,
        reqBody: string,
        withCreds: boolean,
        timeoutMs: number
      ): Promise<Record<string, unknown> | null> => {
        const ctrl = new AbortController();
        const timer = setTimeout(() => ctrl.abort(), timeoutMs);
        try {
          const targetUrl = location.hostname.toLowerCase().endsWith('youtube.com')
            ? `${location.origin}/youtubei/v1/player?prettyPrint=false`
            : reqUrl;
          const resp = await fetch(targetUrl, {
            method: 'POST',
            headers: reqHeaders,
            body: reqBody,
            credentials: withCreds ? 'include' : 'omit',
            signal: ctrl.signal,
          });
          if (!resp.ok) return null;
          const ct = resp.headers.get('content-type') || '';
          if (!ct.includes('json')) return null;
          return (await resp.json()) as Record<string, unknown>;
        } catch {
          return null;
        } finally {
          clearTimeout(timer);
        }
      },
      args: [url, headers, bodyJson, includeCredentials, REQUEST_TIMEOUT_MS],
    });
    const val = results?.[0]?.result;
    return val && typeof val === 'object' ? (val as Record<string, unknown>) : null;
  } catch {
    return null;
  }
}

/**
 * Resolves direct, playable YouTube video+audio stream URLs via InnerTube API.
 * Looks for direct tracks or HLS when the web response only exposes SABR.
 */
export function usableTrack(track: DirectStreamTrack): boolean {
  try {
    const url = new URL(track.url);
    const expiry = url.searchParams.get('expire');
    return ['http:', 'https:'].includes(url.protocol) && (!expiry || Number(expiry) * 1000 > Date.now() + 30_000);
  } catch { return false; }
}

export function completeYouTubeTracks(tracks: DirectStreamTrack[]): boolean {
  const live = tracks.filter(usableTrack);
  return live.some((t) => t.role === 'muxed' && (t.height ?? 0) >= 720) ||
    (live.some((t) => t.role === 'video') && live.some((t) => t.role === 'audio'));
}

/** Legacy reference only. The MV3 worker uses media.resolve.start and passive page data. */
export class YouTubeResolver {
  private readonly cache = new Map<string, ResolvedYouTubeVideo>();
  private readonly inflight = new Map<string, Promise<ResolvedYouTubeVideo | null>>();

  getCached(videoId: string): ResolvedYouTubeVideo | null {
    const hit = this.cache.get(videoId);
    if (!hit) return null;
    if (Date.now() - hit.resolvedAtMs > CACHE_TTL_MS || hit.tracks.some((t) => !usableTrack(t))) {
      this.cache.delete(videoId);
      return null;
    }
    return hit;
  }

  invalidate(videoId: string): void {
    this.cache.delete(videoId);
  }

  async resolve(videoId: string, opts: ResolveYouTubeOptions = {}): Promise<ResolvedYouTubeVideo | null> {
    if (!/^[A-Za-z0-9_-]{11}$/.test(videoId)) return null;

    const cached = this.getCached(videoId);
    if (cached) return cached;

    const existing = this.inflight.get(videoId);
    if (existing) return existing;

    const task = this.doResolve(videoId, opts).finally(() => {
      this.inflight.delete(videoId);
    });
    this.inflight.set(videoId, task);
    return task;
  }

  private async doResolve(
    videoId: string,
    opts: ResolveYouTubeOptions
  ): Promise<ResolvedYouTubeVideo | null> {
    const fetchFn = opts.fetchImpl;
    const tabId = opts.tabId;
    const sapisid = await (opts.getSapisid ?? defaultGetSapisid)();
    const authHeader = sapisid ? await computeSapisidHash(sapisid, YT_ORIGIN) : null;
    const visitorData = opts.visitorData || undefined;
    const authUser = opts.authUser || '0';

    let fallback: ResolvedYouTubeVideo | null = null;
    for (const spec of CLIENT_WATERFALL) {
      const attempts: Array<{ withAuth: boolean }> = authHeader
        ? spec.tryAuthFirst
          ? [{ withAuth: true }, { withAuth: false }]
          : [{ withAuth: false }, { withAuth: true }]
        : [{ withAuth: false }];

      for (const attempt of attempts) {
        const res = await this.callInnerTube(
          tabId,
          fetchFn,
          videoId,
          spec,
          attempt.withAuth ? authHeader : null,
          visitorData,
          authUser
        );
        if (!res || res.videoId !== videoId) continue;
        res.tracks = res.tracks.filter(usableTrack);
        if (completeYouTubeTracks(res.tracks) || res.hlsManifestUrl) {
          this.cache.set(videoId, res);
          return res;
        }
        if (res.tracks.some((t) => t.role === 'muxed')) fallback = res;
      }
    }

    return fallback;
  }

  private async callInnerTube(
    tabId: number | undefined,
    fetchImpl: typeof fetch | undefined,
    videoId: string,
    spec: InnerTubeClientSpec,
    authHeader: string | null,
    visitorData: string | undefined,
    authUser: string
  ): Promise<ResolvedYouTubeVideo | null> {
    const headers: Record<string, string> = {
      'Content-Type': 'application/json',
    };
    if (visitorData) {
      headers['X-Goog-Visitor-Id'] = visitorData;
    }
    if (authHeader) {
      headers.Authorization = authHeader;
      headers['X-Origin'] = YT_ORIGIN;
      headers['X-Goog-AuthUser'] = authUser;
      headers['X-Youtube-Bootstrap-Logged-In'] = 'true';
    }

    const bodyJson = JSON.stringify({
      videoId,
      context: {
        client: {
          ...spec.client,
          ...(visitorData ? { visitorData } : {}),
        },
      },
      contentCheckOk: true,
      racyCheckOk: true,
    });

    let json: Record<string, unknown> | null = null;

    // Prefer same-origin in-tab execution (sends Origin: https://www.youtube.com, never chrome-extension://!)
    if (!fetchImpl && tabId != null && tabId >= 0) {
      json = await postInnerTubeInTab(tabId, INNERTUBE_PLAYER_URL, headers, bodyJson, Boolean(authHeader));
    }

    // Fallback to direct fetch (unit tests or non-tab contexts)
    if (!json && (fetchImpl || tabId == null || tabId < 0)) {
      const fn = fetchImpl ?? fetch;
      const ctrl = new AbortController();
      const timer = setTimeout(() => ctrl.abort(), REQUEST_TIMEOUT_MS);
      try {
        const resp = await fn(INNERTUBE_PLAYER_URL, {
          method: 'POST',
          headers,
          body: bodyJson,
          credentials: authHeader ? 'include' : 'omit',
          signal: ctrl.signal,
        });
        if (resp.ok) {
          const ct = resp.headers?.get?.('content-type') || 'application/json';
          if (ct.includes('json')) {
            json = (await resp.json()) as Record<string, unknown>;
          }
        }
      } catch {
        json = null;
      } finally {
        clearTimeout(timer);
      }
    }

    if (!json) return null;

    const extracted = extractYouTubePlayerResponse(json);
    const sd = (json.streamingData ?? {}) as Record<string, unknown>;
    const hlsManifestUrl =
      typeof sd.hlsManifestUrl === 'string' && sd.hlsManifestUrl.startsWith('http')
        ? sd.hlsManifestUrl
        : null;

    if (extracted.tracks.length === 0 && !hlsManifestUrl) {
      return null;
    }

    return {
      videoId: extracted.videoId || videoId,
      title: extracted.title,
      durationMs: extracted.durationMs,
      tracks: extracted.tracks,
      hlsManifestUrl,
      clientUsed: `${spec.name}${authHeader ? ':auth' : ''}`,
      downloadUserAgent: spec.downloadUserAgent,
      resolvedAtMs: Date.now(),
    };
  }
}
