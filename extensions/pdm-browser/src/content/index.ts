import { bindPlayer, pruneVideos, scorePlayer } from './players';
import { extractSpaVideoId } from '@/shared/media-extractors';
import { errorText, t, setLocale } from '@/shared/i18n';
import { downloadMessage } from '@/shared/quality';
import { type PillSlot } from '@/config/defaults';
import { extractEtld1, extractExtension, isHttpUrl, isMagnetUri, sanitizePageTitle } from '@/shared/etld1';
import { DEFAULT_SETTINGS } from '@/shared/storage';
import type {
  BatchLinkItem,
  ConnectionState,
  ContentToSwMessage,
  DrmScheme,
  ExtensionSettings,
  SafeMediaItem,
  SessionView,
  SiteOverride,
  SwToContentMessage,
  TaskCategory,
} from '@/shared/types';
import { FloatingPillUi } from './pill-ui';
import { FloatingToast } from './toast';

const CHANNEL_HANDSHAKE = '__pdm_mc_init_v1__';
const CHANNEL_READY = '__pdm_mc_ready_v1__';

if (!(window as unknown as Record<string, unknown>).__pdmIsolatedInit) {
  (window as unknown as Record<string, unknown>).__pdmIsolatedInit = true;

  const etld1 = extractEtld1(location.href);
  const toast = new FloatingToast();

  let tabItems: SafeMediaItem[] = [];
  let connection: ConnectionState = {
    status: 'connecting',
    daemonVersion: null,
    bootId: null,
    rulesRev: 1,
    lastErrorCode: null,
    explicitlyQuit: false,
  };
  let settings: ExtensionSettings = DEFAULT_SETTINGS;
  let siteOverride: SiteOverride | null = null;
  let dismissedKeys = new Set<string>();
  let savedSlot: PillSlot | null = null;

  const videos = new Set<HTMLVideoElement>();
  function sendToSw<T = unknown>(msg: ContentToSwMessage): Promise<T | null> {
    return chrome.runtime.sendMessage({ ...msg, generation }).catch(() => null) as Promise<T | null>;
  }

  // ── Private MessageChannel to MAIN-world passive sniffer (bidirectional handshake) ─
  let activePort1: MessagePort | null = null;
  let receivedMainEvent = false;

  function onMainPortMessage(ev: MessageEvent): void {
    receivedMainEvent = true;
    const data = ev.data as
      | { kind: 'manifest'; url: string; protocol: 'hls' | 'dash'; manifestBody: string | null; pageTitle: string }
      | { kind: 'vast' }
      | { kind: 'eme'; keySystem: string; drmScheme: DrmScheme }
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
      | { kind: 'spa_nav'; url: string; pageTitle: string }
      | null;
    if (!data || typeof data !== 'object') return;
    if (data.kind === 'vast') {
      void sendToSw({
        type: 'main.manifest',
        url: location.href,
        protocol: 'hls',
        manifestBody: null,
        pageTitle: document.title || '',
        frameOrigin: location.origin,
        isVast: true,
      });
    } else if (data.kind === 'manifest') {
      if (!isHttpUrl(data.url)) return;
      void sendToSw({
        type: 'main.manifest',
        url: data.url,
        protocol: data.protocol,
        manifestBody: data.manifestBody,
        pageTitle: sanitizePageTitle(data.pageTitle || document.title),
        frameOrigin: location.origin,
      });
    } else if (data.kind === 'eme') {
      protectedContent = true;
      schedule();
      void sendToSw({
        type: 'main.eme',
        keySystem: data.keySystem,
        drmScheme: data.drmScheme,
        frameOrigin: location.origin,
      });
    } else if (data.kind === 'yt_player') {
      void sendToSw({
        type: 'main.yt_player',
        data: data.data,
        pageUrl: data.pageUrl,
        pageTitle: sanitizePageTitle(data.pageTitle || document.title),
        frameOrigin: location.origin,
        visitorData: data.visitorData ?? null,
        authUser: data.authUser ?? null,
      });
    } else if (data.kind === 'bili_playinfo') {
      if (data.pageUrl !== location.href) return;
      const cid = String((data.data as { cid?: string })?.cid ?? '');
      if (cid && currentCid && cid !== currentCid) navigate(true);
      if (cid) currentCid = cid;
      void sendToSw({
        type: 'main.bili_playinfo',
        data: data.data,
        pageUrl: data.pageUrl,
        pageTitle: sanitizePageTitle(data.pageTitle || document.title),
        frameOrigin: location.origin,
      });
    } else if (data.kind === 'perf_urls') {
      void sendToSw({
        type: 'main.perf_urls',
        urls: data.urls,
        pageUrl: data.pageUrl,
        pageTitle: sanitizePageTitle(data.pageTitle || document.title),
        frameOrigin: location.origin,
      });
    } else if (data.kind === 'spa_nav') navigate();
  }

  function establishMainChannel(): void {
    try {
      if (activePort1) {
        try {
          activePort1.close();
        } catch {
          // ignore
        }
      }
      const ch = new MessageChannel();
      activePort1 = ch.port1;
      ch.port1.onmessage = onMainPortMessage;
      window.postMessage(CHANNEL_HANDSHAKE, '*', [ch.port2]);
    } catch {
      // Some sandboxed frames disallow postMessage transfer
    }
  }

  establishMainChannel();
  window.addEventListener(
    'message',
    (ev: MessageEvent) => {
      if (ev.source === window && ev.data === CHANNEL_READY && !receivedMainEvent) {
        establishMainChannel();
      }
    },
    true
  );

  let session: SessionView | undefined;
  let generation = 0;
  let currentCid = '';
  let protectedContent = false;
  let pageUrl = location.href;
  let bindings = new WeakMap<HTMLVideoElement, { src: string; key: string }>();
  let activeKey = '';
  let scheduled = false;
  const visibility = new WeakMap<HTMLVideoElement, number>();
  const sources = new WeakMap<HTMLVideoElement, string>();
  let interacted: HTMLVideoElement | undefined;
  let hovered: HTMLVideoElement | undefined;

  function navigate(cidChanged = false) {
    if (location.href === pageUrl && !cidChanged) return;
    generation++;
    pageUrl = location.href;
    session = undefined;
    currentCid = '';
    protectedContent = false;
    tabItems = [];
    bindings = new WeakMap();
    pill.detach();
    void sendToSw({ type: 'content.spa_navigate', url: pageUrl, generation, cidChanged, pageTitle: sanitizePageTitle(document.title) });
    scan();
  }
  const pill = new FloatingPillUi({
    select: item => {
      const video = pill.getActiveVideo();
      if (video) bindings.set(video, { src: video.currentSrc || video.src, key: item.mediaKey });
      evaluate();
      if (!item.manifest) void sendToSw({ type: 'media.probe_item', mediaKey: item.mediaKey });
    },
    tools: () => { void sendToSw({ type: 'ui.open_pdm', view: 'engines' }); },
    resolve: (retry, cookies) => {
      void sendToSw({ type: 'resolve.start', retry, cookies });
      const item = tabItems.find(i => i.mediaKey === activeKey);
      if (item && !item.probed) void sendToSw({ type: 'media.probe_item', mediaKey: activeKey });
    },
    download: async (choice, audio, remember, container) => {
      const msg = downloadMessage(choice, settings, audio, container);
      toast.show({ text: t('sending'), durationMs: 1200 });
      const res = await sendToSw<{ ok: boolean; error?: string | { code: string } }>(msg);
      if (!res?.ok) toast.show({ text: errorText(res?.error) });
      else if (remember && choice.kind === 'video' && choice.height) {
        void sendToSw({ type: 'popup.update_settings', patch: { qualityHeight: choice.height } });
      }
    },
    dismiss: scope => {
      const previousOverride = siteOverride ?? undefined;
      const mediaKey = activeKey;
      void sendToSw({ type: 'media.dismiss', scope, mediaKey, etld1 });
      dismissedKeys.add(mediaKey);
      pill.detach();
      toast.show({ text: t('hidden'), undo: { label: t('undo'), onUndo: () => {
        void sendToSw({ type: 'media.undo_dismiss', scope, mediaKey, etld1, previousOverride });
      } } });
    },
    saveSlot: slot => {
      savedSlot = slot;
      void sendToSw({ type: 'pill.save_slot', etld1, slot });
      schedule();
    },
    launch: () => {
      void sendToSw({ type: 'popup.probe_connection' });
      location.assign('pdm://launch');
    },
    notify: text => toast.show({ text }),
  });

  function schedule() {
    if (scheduled) return;
    scheduled = true;
    requestAnimationFrame(() => { scheduled = false; evaluate(); });
  }
  const resize = new ResizeObserver(schedule);
  const intersection = new IntersectionObserver(entries => {
    for (const e of entries) visibility.set(e.target as HTMLVideoElement, e.intersectionRatio);
    schedule();
  }, { threshold: [0, .12, .5, 1] });

  function evaluate() {
    pruneVideos(videos, resize, intersection);
    if (interacted && !interacted.isConnected) interacted = undefined;
    if (hovered && !hovered.isConnected) hovered = undefined;
    if (settings.pillMode === 'toolbar-only' || siteOverride?.pill === 'off' || document.pictureInPictureElement) return pill.detach();
    const pageId = extractSpaVideoId(location.href);
    let main: HTMLVideoElement | undefined;
    let top = -1;
    let count = 0;
    for (const video of videos) {
      const score = scorePlayer(video, pageId, video === interacted, video === hovered, visibility.get(video));
      if (score < 0) continue;
      count++;
      if (score > top) { top = score; main = video; }
    }
    if (!main) return pill.detach();
    const src = main.currentSrc || main.src;
    if (src && sources.get(main) !== src) {
      sources.set(main, src);
      if (isHttpUrl(src)) void sendToSw({ type: 'main.perf_urls', urls: [src], pageUrl, pageTitle: document.title, frameOrigin: location.origin });
    }
    const bound = bindings.get(main);
    const previous = bound && bound.src === src ? bound.key : undefined;
    const match = bindPlayer(main, tabItems, pageId, session?.cid, previous, count);
    if (match.item) bindings.set(main, { src, key: match.item.mediaKey });
    activeKey = match.item?.mediaKey || pageId || src || pageUrl;
    if (dismissedKeys.has(activeKey)) return pill.detach();
    const resolved = session?.result?.status === 'ready';
    const useSession = pageId || !match.item || (count === 1 && tabItems.length <= 1);
    pill.update({ video: main, ...match, ambiguous: match.ambiguous && !(resolved && (pageId || !match.candidates.length)),
      protectedContent, session: useSession ? session : undefined, connection, settings, slot: savedSlot, site: etld1 });
  }
  function register(video: HTMLVideoElement) {
    if (videos.has(video) || !video.isConnected) return;
    videos.add(video);
    resize.observe(video);
    intersection.observe(video);
    schedule();
  }
  function scan() {
    for (const video of document.querySelectorAll('video')) register(video);
    schedule();
  }
  new MutationObserver(records => {
    navigate();
    for (const record of records) {
      for (const node of record.addedNodes) {
        if (node instanceof HTMLVideoElement) register(node);
        else if (node instanceof Element) for (const v of node.querySelectorAll('video')) register(v);
      }
    }
    if (videos.size) schedule();
  }).observe(document, { childList: true, subtree: true });
  for (const type of ['play', 'playing', 'pause', 'loadedmetadata', 'emptied', 'enterpictureinpicture', 'leavepictureinpicture', 'fullscreenchange']) {
    document.addEventListener(type, e => {
      if (e.target instanceof HTMLVideoElement) register(e.target);
      schedule();
    }, true);
  }
  for (const type of ['pointerover', 'pointerdown', 'pointerout']) {
    document.addEventListener(type, e => {
      if (!(e.target instanceof HTMLVideoElement)) return;
      hovered = type === 'pointerout' ? undefined : e.target;
      if (type === 'pointerdown') interacted = e.target;
      schedule();
    }, true);
  }
  window.addEventListener('scroll', schedule, { passive: true, capture: true });
  window.addEventListener('resize', schedule);
  window.addEventListener('popstate', () => navigate());
  window.addEventListener('yt-navigate-finish', () => navigate());
  setInterval(() => { navigate(); if (videos.size) schedule(); }, 1000);

  // ── Alt-Bypass & Shift+Alt Force-Capture Gesture Tracking (§4.3) ─────────

  function isFromPdmUi(e: Event): boolean {
    const path = e.composedPath();
    for (const node of path) {
      if (node instanceof Element) {
        const tag = node.tagName.toLowerCase();
        if (tag === 'pdm-sniffer' || tag === 'pdm-toast') return true;
      }
    }
    return false;
  }

  function findAnchorInPath(path: EventTarget[]): HTMLAnchorElement | null {
    for (const node of path) {
      if (node instanceof HTMLAnchorElement && node.href) return node;
    }
    return null;
  }

  window.addEventListener(
    'pointerdown',
    (e: PointerEvent) => {
      if (!e.isTrusted || e.button > 1 || isFromPdmUi(e)) return;
      if (!e.altKey && !e.shiftKey) return;
      const anchor = findAnchorInPath(e.composedPath());
      if (anchor && isHttpUrl(anchor.href)) {
        void sendToSw({
          type: 'gesture',
          t: Date.now(),
          alt: e.altKey,
          shift: e.shiftKey,
          ctrl: e.ctrlKey,
          href: anchor.href,
          kind: 'pointer',
          frameUrl: location.href,
        });
      }
    },
    true
  );

  window.addEventListener(
    'click',
    (e: MouseEvent) => {
      if (!e.isTrusted || e.button !== 0 || isFromPdmUi(e)) return;
      const anchor = findAnchorInPath(e.composedPath());
      if (!anchor) return;

      // Magnet:? link click interception (Alt bypasses PDM cleanly)
      if (settings.interceptMagnet && !e.altKey && isMagnetUri(anchor.href)) {
        e.preventDefault();
        e.stopImmediatePropagation();
        void sendToSw({
          type: 'force.magnet',
          uri: anchor.href,
          pageTitle: sanitizePageTitle(document.title),
          pageOrigin: location.href,
        });
        return;
      }

      if (!e.altKey || !e.shiftKey || !settings.forceShiftAlt) return;
      if (isHttpUrl(anchor.href)) {
        e.preventDefault();
        e.stopImmediatePropagation();
        void sendToSw({
          type: 'force.download',
          url: anchor.href,
          filename: anchor.download || null,
          pageTitle: sanitizePageTitle(document.title),
          pageOrigin: location.href,
        });
      }
    },
    true
  );

  // ── Batch Link Collection (for Batch Picker Window) ──────────────────────

  function classifyLinkCategory(ext: string): TaskCategory {
    if (['mp4', 'mkv', 'webm', 'mov', 'avi', 'm4v', 'flv', 'm3u8', 'mpd'].includes(ext)) return 'video';
    if (['mp3', 'm4a', 'flac', 'wav', 'opus', 'aac', 'ogg'].includes(ext)) return 'audio';
    if (['zip', '7z', 'rar', 'tar', 'gz', 'bz2', 'xz', 'zst', 'iso', 'img', 'dmg'].includes(ext)) return 'archives';
    if (['pdf', 'epub', 'doc', 'docx', 'xls', 'xlsx', 'ppt', 'pptx', 'txt', 'csv'].includes(ext)) return 'documents';
    if (['exe', 'msi', 'msix', 'appx', 'deb', 'rpm', 'pkg'].includes(ext)) return 'software';
    if (['png', 'jpg', 'jpeg', 'webp', 'avif', 'gif', 'svg', 'bmp'].includes(ext)) return 'images';
    return 'other';
  }

  function collectPageLinks(selectionOnly: boolean): BatchLinkItem[] {
    const sel = selectionOnly ? window.getSelection() : null;
    const seen = new Set<string>();
    const out: BatchLinkItem[] = [];

    for (const a of Array.from(document.querySelectorAll<HTMLAnchorElement>('a[href]'))) {
      if (selectionOnly && sel && !sel.containsNode(a, true)) continue;
      if (!isHttpUrl(a.href) || seen.has(a.href)) continue;
      seen.add(a.href);
      const ext = extractExtension(a.download || a.href);
      const cat = classifyLinkCategory(ext);
      let fname = a.download?.trim() || '';
      if (!fname) {
        try {
          fname = decodeURIComponent(new URL(a.href).pathname.split('/').pop() || '');
        } catch {
          fname = '';
        }
      }
      if (!fname) fname = a.textContent?.trim().slice(0, 64) || a.href;
      out.push({
        url: a.href,
        filename: fname,
        text: (a.textContent?.trim() || a.title || '').slice(0, 120),
        category: cat,
        extension: ext,
        selected: cat !== 'other',
      });
    }
    return out;
  }

  // ── Service Worker Push Listener ─────────────────────────────────────────

  chrome.runtime.onMessage.addListener((msg: SwToContentMessage, _sender, sendResponse) => {
    switch (msg.type) {
      case 'sw.media_updated':
        if (msg.generation !== generation || (msg.session && msg.session.url !== location.href)) break;
        session = msg.session;
        tabItems = msg.items;
        connection = msg.connection;
        settings = msg.settings;
        setLocale(settings.locale);
        siteOverride = msg.siteOverride;
        dismissedKeys = new Set(msg.dismissedKeys);
        savedSlot = msg.savedSlot;
        schedule();
        break;
      case 'sw.toast':
        toast.show({ text: msg.text, taskId: msg.taskId, filename: msg.filename, durationMs: msg.durationMs });
        break;
      case 'sw.started':
        if (msg.media) pill.showTask(msg.id, undefined, msg.waiting);
        if (msg.waiting) toast.show({ text: t('waiting'), filename: msg.filename, taskId: msg.id });
        else toast.task(msg.id, msg.filename);
        break;
      case 'sw.draft_canceled':
        pill.clearTask(msg.id);
        break;
      case 'sw.task':
        if (msg.task.is_media) pill.showTask(msg.task.id, msg.task);
        toast.task(msg.task.id, msg.task.filename, msg.task);
        break;
      case 'sw.command':
        if (msg.command === 'open-media-picker') {
          if (pill.getActiveVideo()) pill.openPopover();
        } else if (msg.command === 'send-best-quality') {
          void pill.sendBestQuality();
        }
        break;

      case 'sw.collect_links':
        sendResponse({
          links: collectPageLinks(msg.selectionOnly),
          pageTitle: sanitizePageTitle(document.title),
          pageOrigin: location.href,
        });
        return true;
    }
    return false;
  });

  void sendToSw({ type: 'media.request_tab_items', generation });
  scan();
}
