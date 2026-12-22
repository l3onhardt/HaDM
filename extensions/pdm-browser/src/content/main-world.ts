import { extractBilibiliPlayInfo, extractSpaVideoId } from '@/shared/media-extractors';
/**
 * Passive MAIN-world sniffer (manifest.json "world": "MAIN", "run_at": "document_start").
 * - Zero header/URL/request mutation.
 * - Peeks #EXTM3U / <MPD up to 384 KiB (null fallback if larger) and VAST/VMAP ad windows.
 * - Extracts YouTube ytInitialPlayerResponse / /youtubei/v1/player and Bilibili __playinfo__ / playurl.
 * - Scans performance.getEntriesByType('resource') for already-playing videos on startup & SPA nav.
 * - Passively observes EME (Widevine / PlayReady / FairPlay) without altering calls.
 */
(() => {
  const w = window as unknown as Record<string, unknown>;
  if (w.__pdmMainInit) return;
  w.__pdmMainInit = true;

  const MAX_MANIFEST_BYTES = 393_216; // 384 KiB (D9)
  const MAX_JSON_PEEK_BYTES = 1_500_000; // YouTube player JSON can be ~200-600 KiB
  const CHANNEL_HANDSHAKE = '__pdm_mc_init_v1__';
  const CHANNEL_READY = '__pdm_mc_ready_v1__';

  type MainEvent =
    | { kind: 'manifest'; url: string; protocol: 'hls' | 'dash'; manifestBody: string | null; pageTitle: string }
    | { kind: 'vast' }
    | { kind: 'eme'; keySystem: string; drmScheme: 'widevine' | 'playready' | 'fairplay' | 'unknown' }
    | {
        kind: 'yt_player';
        data: unknown;
        pageUrl: string;
        pageTitle: string;
        visitorData?: string | null;
        authUser?: string | null;
      }
    | { kind: 'bili_playinfo'; data: unknown; pageUrl: string; pageTitle: string }
    | { kind: 'perf_urls'; urls: string[]; pageUrl: string; pageTitle: string }
    | { kind: 'spa_nav'; url: string; pageTitle: string };

  let port: MessagePort | null = null;
  const earlyQueue: MainEvent[] = [];
  let lastEmittedYtKey = '';
  let lastEmittedBiliKey = '';
  let navigationStart = 0;
  let lastNavUrl = location.href;

  function emit(ev: MainEvent): void {
    if (port) {
      try {
        port.postMessage(ev);
      } catch {
        // ignore closed port
      }
    } else if (earlyQueue.length < 48) {
      earlyQueue.push(ev);
    }
  }

  function readYtCfgContext(): { visitorData: string | null; authUser: string | null } {
    try {
      const cfg = w.ytcfg as { get?: (k: string) => unknown } | undefined;
      if (cfg && typeof cfg.get === 'function') {
        const vd = cfg.get('VISITOR_DATA');
        const au = cfg.get('SESSION_INDEX');
        return {
          visitorData: typeof vd === 'string' && vd ? vd : null,
          authUser: au != null ? String(au) : null,
        };
      }
    } catch {
      // ignore
    }
    return { visitorData: null, authUser: null };
  }

  function trimYouTubePlayerData(raw: unknown): {
    videoDetails?: unknown;
    streamingData?: unknown;
    visitorData?: string | null;
  } | null {
    if (!raw || typeof raw !== 'object') return null;
    const obj = raw as Record<string, unknown>;
    const hasStreaming = Boolean(obj.streamingData && typeof obj.streamingData === 'object');
    const vd = obj.videoDetails as Record<string, unknown> | undefined;
    const hasVideoId = Boolean(vd && typeof vd.videoId === 'string');
    if (!hasStreaming && !hasVideoId) return null;
    const rc = obj.responseContext as Record<string, unknown> | undefined;
    return {
      videoDetails: obj.videoDetails,
      streamingData: obj.streamingData,
      visitorData: typeof rc?.visitorData === 'string' ? rc.visitorData : null,
    };
  }

  function scanSiteGlobals(): void {
    const host = location.hostname.toLowerCase();

    // 1. YouTube globals (movie_player.getPlayerResponse() first for fresh SPA state, then ytInitialPlayerResponse / ytplayer)
    if (host.endsWith('youtube.com') || host === 'youtu.be') {
      try {
        let candidate: unknown = null;
        const playerEl = document.getElementById('movie_player') as
          | { getPlayerResponse?: () => unknown }
          | null;
        if (playerEl && typeof playerEl.getPlayerResponse === 'function') {
          candidate = playerEl.getPlayerResponse();
        }
        if (!candidate) {
          candidate = w.ytInitialPlayerResponse;
        }
        if (!candidate && w.ytplayer && typeof w.ytplayer === 'object') {
          const args = ((w.ytplayer as Record<string, unknown>).config as Record<string, unknown> | undefined)?.args as
            | Record<string, unknown>
            | undefined;
          if (args?.raw_player_response) {
            candidate =
              typeof args.raw_player_response === 'string'
                ? JSON.parse(args.raw_player_response)
                : args.raw_player_response;
          }
        }
        const trimmed = trimYouTubePlayerData(candidate);
        if (trimmed) {
          const vd = (trimmed.videoDetails ?? {}) as Record<string, unknown>;
          const key = `${String(vd.videoId ?? '')}|${location.href}`;
          if (key !== lastEmittedYtKey) {
            lastEmittedYtKey = key;
            const cfgCtx = readYtCfgContext();
            emit({
              kind: 'yt_player',
              data: { videoDetails: trimmed.videoDetails, streamingData: trimmed.streamingData },
              pageUrl: location.href,
              pageTitle: document.title || '',
              visitorData: cfgCtx.visitorData ?? trimmed.visitorData ?? null,
              authUser: cfgCtx.authUser,
            });
          }
        }
      } catch {
        // never throw into page
      }
    }

    // 2. Bilibili window.__playinfo__
    if (host.endsWith('bilibili.com')) {
      try {
        emitBili(w.__playinfo__);
      } catch {
        // ignore
      }
    }
  }

  let lastGlobalFingerprint = '';
  function emitBili(value: unknown, apiUrl?: string) {
    if (!value || typeof value !== 'object') return;
    const query = new URL(apiUrl || location.href).searchParams;
    const info = extractBilibiliPlayInfo(value);
    if (!info.tracks.length) return;
    const page = extractSpaVideoId(location.href);
    const part = Number(new URL(location.href).searchParams.get('p') || 1);
    const state = w.__INITIAL_STATE__ as { videoData?: { bvid?: string; title?: string; pic?: string; owner?: { name?: string }; pages?: { cid?: number; part?: string }[] } } | undefined;
    const video = state?.videoData;
    const expectedCid = video?.bvid && page?.startsWith('bili:' + video.bvid + ':') ? video.pages?.[part - 1]?.cid : undefined;
    const cid = String(info.cid ?? query.get('cid') ?? expectedCid ?? w.cid ?? '');
    if (expectedCid && String(expectedCid) !== cid) return;
    const bvid = query.get('bvid') || (info.mediaId?.startsWith('BV') ? info.mediaId : null);
    if (bvid && page?.startsWith('bili:BV') && !page.startsWith('bili:' + bvid + ':')) return;
    const episode = query.get('ep_id');
    if (episode && page?.startsWith('bili:ep') && page !== 'bili:ep' + episode) return;
    if (info.part && info.part !== part) return;
    if (!apiUrl) {
      if (lastGlobalFingerprint === info.fingerprint) return;
      lastGlobalFingerprint = info.fingerprint;
    }
    const key = JSON.stringify([page, cid, part, info.fingerprint]);
    if (key === lastEmittedBiliKey) return;
    lastEmittedBiliKey = key;
    emit({ kind: 'bili_playinfo', data: { ...value, cid, p: part, metadata: expectedCid ? {
      title: video?.title, part: (video?.pages?.length ?? 0) > 1 ? video?.pages?.[part - 1]?.part : undefined,
      uploader: video?.owner?.name, cover: video?.pic,
    } : undefined }, pageUrl: location.href, pageTitle: document.title });
  }

  function scanPerformanceResources(): void {
    try {
      const entries = performance.getEntriesByType?.('resource') ?? [];
      const urls: string[] = [];
      for (let i = Math.max(0, entries.length - 120); i < entries.length; i++) {
        if (entries[i].startTime < navigationStart) continue;
        const name = entries[i]?.name;
        if (!name || !name.startsWith('http')) continue;
        const lower = name.toLowerCase();
        if (
          lower.includes('googlevideo.com/videoplayback') ||
          lower.includes('bilivideo.') ||
          lower.includes('.m3u8') ||
          lower.includes('.mpd') ||
          lower.includes('.mp4') ||
          lower.includes('.webm') ||
          lower.includes('.m4s')
        ) {
          urls.push(name);
        }
      }
      if (urls.length > 0) {
        emit({ kind: 'perf_urls', urls, pageUrl: location.href, pageTitle: document.title || '' });
      }
    } catch {
      // ignore
    }
  }

  function notifySpaNavIfChanged(): void {
    if (location.href !== lastNavUrl) {
      navigationStart = performance.now();
      lastNavUrl = location.href;
      lastEmittedYtKey = '';
      lastEmittedBiliKey = '';
      emit({ kind: 'spa_nav', url: location.href, pageTitle: document.title || '' });
      setTimeout(() => {
        scanSiteGlobals();
        scanPerformanceResources();
      }, 600);
    }
  }

  // Receive private MessagePort from isolated content script (bidirectional handshake so script order never drops port)
  window.addEventListener(
    'message',
    (ev: MessageEvent) => {
      if (ev.source !== window || ev.data !== CHANNEL_HANDSHAKE || !ev.ports[0]) return;
      if (port) {
        try {
          port.close();
        } catch {
          // ignore
        }
        // A replacement isolated script needs a fresh snapshot. The first one
        // already receives any captured globals through the early event queue.
        lastGlobalFingerprint = lastEmittedBiliKey = lastEmittedYtKey = '';
      }
      port = ev.ports[0];
      while (earlyQueue.length > 0) {
        const item = earlyQueue.shift();
        if (item) emit(item);
      }
      // Immediate scan for already-loaded / already-playing pages (no refresh needed)
      scanSiteGlobals();
      scanPerformanceResources();
    },
    true
  );

  // Announce MAIN-world readiness until isolated content script responds with MessagePort
  let readyTries = 0;
  function announceReady(): void {
    if (port || readyTries >= 10) return;
    readyTries++;
    try {
      window.postMessage(CHANNEL_READY, '*');
    } catch {
      // ignore
    }
    if (!port && readyTries < 10) {
      setTimeout(announceReady, 200);
    }
  }
  announceReady();

  // Hook SPA navigation events (YouTube yt-navigate-finish + History API) without altering page behavior
  window.addEventListener('yt-navigate-finish', () => {
    notifySpaNavIfChanged();
    scanSiteGlobals();
  });
  window.addEventListener('popstate', notifySpaNavIfChanged);
  window.addEventListener('hashchange', notifySpaNavIfChanged);

  const origPushState = history.pushState;
  const origReplaceState = history.replaceState;
  history.pushState = function pdmPushState(this: History, ...args: Parameters<History['pushState']>): void {
    const res = origPushState.apply(this, args);
    notifySpaNavIfChanged();
    return res;
  };
  history.replaceState = function pdmReplaceState(this: History, ...args: Parameters<History['replaceState']>): void {
    const res = origReplaceState.apply(this, args);
    notifySpaNavIfChanged();
    return res;
  };

  if (document.readyState === 'loading') {
    document.addEventListener(
      'DOMContentLoaded',
      () => {
        scanSiteGlobals();
        scanPerformanceResources();
      },
      { once: true }
    );
  } else {
    setTimeout(() => {
      scanSiteGlobals();
      scanPerformanceResources();
    }, 0);
  }

  if (/(^|\.)bilibili\.com$/.test(location.hostname)) {
    setInterval(() => { if (!document.hidden) scanSiteGlobals(); }, 1200);
  }

  function classifyHead(head: string): 'hls' | 'dash' | 'vast' | null {
    const clean = head.replace(/^\uFEFF/, '').trimStart();
    if (clean.startsWith('#EXTM3U')) return 'hls';
    if (/<MPD[\s>]/i.test(clean)) return 'dash';
    if (/<VAST[\s>]/i.test(clean) || /<vmap:VMAP[\s>]/i.test(clean)) return 'vast';
    return null;
  }

  function classifySiteApiUrl(url: string): 'yt_player' | 'bili_playinfo' | null {
    const lower = url.toLowerCase();
    if (lower.includes('/youtubei/v1/player')) return 'yt_player';
    if (lower.includes('/pgc/player/web/v2/playurl') || lower.includes('/pugv/player/web/playurl') || lower.includes('/x/player/wbi/playurl') || lower.includes('/x/player/playurl') || lower.includes('/pgc/player/web/playurl')) {
      return 'bili_playinfo';
    }
    return null;
  }

  function isPlausibleResponse(url: string, contentType: string): boolean {
    if (classifySiteApiUrl(url)) return true;
    const ct = contentType.toLowerCase();
    if (
      ct.includes('mpegurl') ||
      ct.includes('dash+xml') ||
      ct.includes('xml') ||
      ct.includes('text/plain') ||
      ct.includes('octet-stream') ||
      ct === ''
    ) {
      return true;
    }
    const lowerUrl = url.toLowerCase();
    return lowerUrl.includes('.m3u8') || lowerUrl.includes('.mpd') || lowerUrl.includes('manifest');
  }

  function safeHttpUrl(raw: string): string | null {
    try {
      const u = new URL(raw, location.href);
      return u.protocol === 'http:' || u.protocol === 'https:' ? u.href : null;
    } catch {
      return null;
    }
  }

  function handleSiteApiJson(kind: 'yt_player' | 'bili_playinfo', text: string, url: string): void {
    try {
      const parsed = JSON.parse(text);
      if (kind === 'yt_player') {
        const trimmed = trimYouTubePlayerData(parsed);
        if (trimmed) {
          const cfgCtx = readYtCfgContext();
          emit({
            kind: 'yt_player',
            data: { videoDetails: trimmed.videoDetails, streamingData: trimmed.streamingData },
            pageUrl: location.href,
            pageTitle: document.title || '',
            visitorData: cfgCtx.visitorData ?? trimmed.visitorData ?? null,
            authUser: cfgCtx.authUser,
          });
        }
      } else {
        emitBili(parsed, url);
      }
    } catch {
      // ignore invalid JSON
    }
  }

  // ── Passive window.fetch wrapper ─────────────────────────────────────────
  const origFetch = window.fetch;
  if (typeof origFetch === 'function') {
    window.fetch = function pdmFetch(this: unknown, input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
      const started = navigationStart;
      const promise = origFetch.call(this, input, init);
      promise
        .then((resp) => {
          if (started !== navigationStart || !resp || !resp.ok || resp.type === 'opaque' || !resp.body) return;
          const url = safeHttpUrl(
            resp.url || (typeof input === 'string' ? input : input instanceof URL ? input.href : input.url)
          );
          if (!url) return;

          const siteApi = classifySiteApiUrl(url);
          if (siteApi) {
            try {
              resp
                .clone()
                .text()
                .then((txt) => {
                  if (started === navigationStart && txt.length <= MAX_JSON_PEEK_BYTES) handleSiteApiJson(siteApi, txt, url);
                })
                .catch(() => {});
            } catch {
              // ignore
            }
            return;
          }

          const ct = resp.headers.get('content-type') ?? '';
          if (!isPlausibleResponse(url, ct)) return;

          let cloned: Response;
          try {
            cloned = resp.clone();
          } catch {
            return;
          }
          const reader = cloned.body?.getReader();
          if (!reader) return;

          const decoder = new TextDecoder('utf-8', { fatal: false });
          let totalBytes = 0;
          let detected: 'hls' | 'dash' | 'vast' | null = null;
          let text = '';
          let overflowed = false;

          const pump = (): void => {
            reader
              .read()
              .then(({ done, value }) => {
                if (started !== navigationStart) { void reader.cancel().catch(() => {}); return; }
                if (done) {
                  if (detected === 'vast') {
                    emit({ kind: 'vast' });
                  } else if (detected === 'hls' || detected === 'dash') {
                    text += decoder.decode();
                    emit({
                      kind: 'manifest',
                      url,
                      protocol: detected,
                      manifestBody: overflowed || text.length > MAX_MANIFEST_BYTES ? null : text,
                      pageTitle: document.title || '',
                    });
                  }
                  return;
                }
                if (value) {
                  totalBytes += value.byteLength;
                  const chunkText = decoder.decode(value, { stream: true });
                  if (!detected) {
                    text += chunkText;
                    if (text.length >= 16) {
                      detected = classifyHead(text.slice(0, 1024));
                      if (!detected && totalBytes >= 1024) {
                        void reader.cancel().catch(() => {});
                        return;
                      }
                    }
                  } else if (!overflowed) {
                    if (totalBytes > MAX_MANIFEST_BYTES) {
                      overflowed = true;
                      text = '';
                      void reader.cancel().catch(() => {});
                      if (detected === 'hls' || detected === 'dash') {
                        emit({
                          kind: 'manifest',
                          url,
                          protocol: detected,
                          manifestBody: null,
                          pageTitle: document.title || '',
                        });
                      } else if (detected === 'vast') {
                        emit({ kind: 'vast' });
                      }
                      return;
                    }
                    text += chunkText;
                  }
                }
                pump();
              })
              .catch(() => {});
          };
          pump();
        })
        .catch(() => {});
      return promise;
    };
  }

  // ── Passive XMLHttpRequest wrapper ───────────────────────────────────────
  const xhrProto = XMLHttpRequest.prototype;
  const origOpen = xhrProto.open;
  const origSend = xhrProto.send;
  const xhrMeta = new WeakMap<XMLHttpRequest, { url: string }>();

  xhrProto.open = function pdmXhrOpen(
    this: XMLHttpRequest,
    method: string,
    url: string | URL,
    async?: boolean,
    username?: string | null,
    password?: string | null
  ): void {
    xhrMeta.set(this, { url: typeof url === 'string' ? url : url.href });
    return origOpen.call(this, method, url, async ?? true, username ?? null, password ?? null);
  };

  xhrProto.send = function pdmXhrSend(this: XMLHttpRequest, body?: Document | XMLHttpRequestBodyInit | null): void {
    const started = navigationStart;
    this.addEventListener(
      'loadend',
      () => {
        try {
          if (started !== navigationStart || this.status < 200 || this.status >= 300) return;
          const rt = this.responseType;
          if (rt !== '' && rt !== 'text' && rt !== 'arraybuffer' && rt !== 'json') return;
          const meta = xhrMeta.get(this);
          const url = safeHttpUrl(this.responseURL || meta?.url || '');
          if (!url) return;

          const siteApi = classifySiteApiUrl(url);
          if (siteApi) {
            if (rt === 'json' && this.response) {
              if (siteApi === 'yt_player') {
                const trimmed = trimYouTubePlayerData(this.response);
                if (trimmed) {
                  emit({ kind: 'yt_player', data: trimmed, pageUrl: location.href, pageTitle: document.title || '' });
                }
              } else {
                emitBili(this.response, url);
              }
            } else if ((rt === '' || rt === 'text') && this.responseText && this.responseText.length <= MAX_JSON_PEEK_BYTES) {
              handleSiteApiJson(siteApi, this.responseText, url);
            }
            return;
          }

          const ct = this.getResponseHeader('content-type') ?? '';
          if (!isPlausibleResponse(url, ct)) return;

          let txt: string | null = null;
          let oversized = false;
          if (rt === '' || rt === 'text') {
            const raw = this.responseText;
            if (!raw) return;
            if (raw.length > MAX_MANIFEST_BYTES) {
              oversized = true;
              txt = raw.slice(0, 1024);
            } else {
              txt = raw;
            }
          } else if (rt === 'arraybuffer' && this.response instanceof ArrayBuffer) {
            const buf = this.response;
            if (buf.byteLength > MAX_MANIFEST_BYTES) {
              oversized = true;
              txt = new TextDecoder('utf-8').decode(new Uint8Array(buf, 0, Math.min(1024, buf.byteLength)));
            } else {
              txt = new TextDecoder('utf-8').decode(new Uint8Array(buf));
            }
          }
          if (!txt) return;
          const detected = classifyHead(txt.slice(0, 1024));
          if (detected === 'vast') {
            emit({ kind: 'vast' });
          } else if (detected === 'hls' || detected === 'dash') {
            emit({
              kind: 'manifest',
              url,
              protocol: detected,
              manifestBody: oversized ? null : txt,
              pageTitle: document.title || '',
            });
          }
        } catch {
          // Never throw into host page
        }
      },
      { passive: true }
    );
    return origSend.call(this, body);
  };

  // ── Passive EME (DRM) observer ───────────────────────────────────────────
  function mapKeySystem(ks: string): 'widevine' | 'playready' | 'fairplay' | 'unknown' {
    const l = ks.toLowerCase();
    if (l.includes('widevine')) return 'widevine';
    if (l.includes('playready')) return 'playready';
    if (l.includes('fps') || l.includes('fairplay') || l.includes('apple')) return 'fairplay';
    return 'unknown';
  }

  let lastKeySystem: 'widevine' | 'playready' | 'fairplay' | 'unknown' = 'unknown';

  if (navigator.requestMediaKeySystemAccess) {
    const origReq = navigator.requestMediaKeySystemAccess.bind(navigator);
    navigator.requestMediaKeySystemAccess = function pdmEmeAccess(
      keySystem: string,
      supportedConfigurations: Iterable<MediaKeySystemConfiguration>
    ): Promise<MediaKeySystemAccess> {
      // Sites can query platform support even for unencrypted playback.
      lastKeySystem = mapKeySystem(keySystem);
      return origReq(keySystem, supportedConfigurations);
    };
  }

  document.addEventListener('encrypted', event => {
    if (event.isTrusted && event.target instanceof HTMLMediaElement) {
      emit({ kind: 'eme', keySystem: lastKeySystem, drmScheme: lastKeySystem });
    }
  }, true);
  const origSetMediaKeys = HTMLMediaElement.prototype.setMediaKeys;
  if (typeof origSetMediaKeys === 'function') {
    HTMLMediaElement.prototype.setMediaKeys = function pdmSetMediaKeys(
      this: HTMLMediaElement,
      mediaKeys: MediaKeys | null
    ): Promise<void> {
      if (mediaKeys) {
        emit({ kind: 'eme', keySystem: lastKeySystem, drmScheme: lastKeySystem });
      }
      return origSetMediaKeys.call(this, mediaKeys);
    };
  }
})();
