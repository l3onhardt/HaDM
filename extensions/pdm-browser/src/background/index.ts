import { MediaSessions, rpcCode } from './sessions';
import { TaskUpdates } from './tasks';
import { t, errorText, setLocale } from '@/shared/i18n';
import { choicesFor, rank, downloadMessage } from '@/shared/quality';
import type { ExtensionSettings, ResolvedDownload } from '@/shared/types';
import { extractEtld1, isHttpUrl, sanitizePageTitle } from '@/shared/etld1';
import { extractBilibiliPlayInfo, extractSpaVideoId } from '@/shared/media-extractors';
import {
  clearPopupSnapshot,
  loadDismissedKeys,
  loadLocalPause,
  loadPillPositions,
  loadSentTasks,
  loadSettings,
  loadSiteOverrides,

  saveLocalPause,
  savePillPosition,
  savePopupSnapshot,
  saveSettings,
  setMediaDismissed,
  setSiteOverride,
} from '@/shared/storage';
import type {
  ContentToSwMessage,
  HttpHeaders,
  MediaItem,
  Selection,
  SwToContentMessage,
} from '@/shared/types';
import {
  MENU_IDS,
  openBatchPickerWindow,
  registerContextMenus,
  submitDirectDownloads,
  submitMagnetDownload,
} from './context-menus';
import { InterceptionController } from './interception';
import { NativeClient, NativeRpcError } from './native-client';
import { cookieStore, collectCookiesForUrl, MediaSniffer } from './sniffer';
import { usableTrack } from './youtube-resolver';

const PAUSE_ALARM_NAME = 'pdm.pause_expire';

const native = new NativeClient();
const sniffer = new MediaSniffer();
const interception = new InterceptionController(native, sniffer);
const tasks = new TaskUpdates(native);
const frames = new Map<string, { generation: number; documentId?: string; url: string }>();
const frameKey = (tabId: number, frameId: number) => tabId + ':' + frameId;
async function siteCookies(url: string, tabId: number, topLevel?: string | null) {
  const allowed = (await loadSiteOverrides())[extractEtld1(url)]?.cookies ?? (await loadSettings()).allowSiteCookies;
  if (!allowed || !url.startsWith('https://')) return;
  const tab = await chrome.tabs.get(tabId).catch(() => undefined);
  if (!tab) return;
  const store = await cookieStore(tabId, tab.incognito);
  return store === null ? undefined : collectCookiesForUrl(url, topLevel, store);
}
const sessions = new MediaSessions(native, async (url, tabId) => {
  const headers: HttpHeaders = { referer: url, 'user-agent': navigator.userAgent };
  headers.cookie = await siteCookies(url, tabId);
  return headers;
}, tabId => {
  void broadcastTabMedia(tabId);
  void finishContextDownload(tabId);
});
const restored = Promise.all([sessions.restore(), tasks.restore(), interception.init(),
  loadSettings().then(settings => setLocale(settings.locale))]);

// A right-clicked link has its own resolution, separate from the playing frame.
const contextPending = new Map<number, { frameId: number; url: string; generation: number }>();
async function finishContextDownload(tabId: number) {
  const pending = contextPending.get(tabId);
  if (!pending) return;
  const view = sessions.get(tabId, pending.frameId);
  if (!view || view.url !== pending.url || view.generation !== pending.generation) {
    contextPending.delete(tabId);
    return;
  }
  if (!view.error && (!view.result || view.result.status === 'resolving')) return;
  contextPending.delete(tabId);
  try {
    const settings = await loadSettings();
    const { best } = rank(choicesFor(view), settings);
    if (!best) {
      await sendToastToTab(tabId, { text: errorText(view.error || view.result?.error?.code || 'NO_FORMAT') });
      return;
    }
    const msg = downloadMessage(best, settings);
    if (msg.type === 'resolve.download') await submitResolved(tabId, pending.frameId, msg.request);
  } catch (error) {
    await sendToastToTab(tabId, { text: errorText(rpcCode(error)) });
  }
}

async function submitResolved(tabId: number, frameId: number | undefined, request: ResolvedDownload) {
  const view = sessions.views(tabId).find(s => s.result?.resolution_id === request.resolution_id);
  if (view && sniffer.isProtected(tabId, view.frameId)) {
    throw Object.assign(new Error(), { code: 'UNSUPPORTED_ENCRYPTION' });
  }
  const result = await sessions.download(tabId, frameId, request);
  tasks.attach(tabId, result.task_id, view?.result?.plan?.metadata.title || t('video'), !!result.draft_id, true);
  flashSuccessBadge();
  return { ok: true, ...result };
}

let badgeFlashTimer: ReturnType<typeof setTimeout> | null = null;

function flashSuccessBadge(): void {
  if (badgeFlashTimer) clearTimeout(badgeFlashTimer);
  void chrome.action.setBadgeBackgroundColor({ color: '#30D158' });
  void chrome.action.setBadgeText({ text: tasks.hasWaiting() ? t('waitingBadge') : '✓' });
  badgeFlashTimer = setTimeout(() => {
    badgeFlashTimer = null;
    void refreshActiveTabBadge();
  }, 1_500);
}

async function updateTabBadge(tabId: number): Promise<void> {
  if (badgeFlashTimer) return;
  const items = sniffer.getTabMediaItems(tabId);
  const downloadableCount = sessions.views(tabId).filter(x => x.result?.status === 'ready').length || items.filter((item) => {
    if (!item.manifest) return !item.drmScheme;
    return item.manifest.tracks.some((t) => t.encryption !== 'drm');
  }).length;

  if (tasks.hasWaiting()) {
    await chrome.action.setBadgeText({ text: t('waitingBadge'), tabId }).catch(() => {});
  } else if (downloadableCount > 0) {
    await chrome.action.setBadgeBackgroundColor({ color: '#0A84FF', tabId }).catch(() => {});
    await chrome.action.setBadgeText({ text: String(downloadableCount), tabId }).catch(() => {});
  } else {
    await chrome.action.setBadgeText({ text: '', tabId }).catch(() => {});
  }
}

async function refreshActiveTabBadge(): Promise<void> {
  try {
    if (!badgeFlashTimer) await chrome.action.setBadgeText({ text: tasks.hasWaiting() ? t('waitingBadge') : '' });
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (tab?.id != null) await updateTabBadge(tab.id);
  } catch {
    // ignore
  }
}

async function sendToastToTab(
  tabId: number | null,
  payload: Omit<Extract<SwToContentMessage, { type: 'sw.toast' }>, 'type'>
): Promise<void> {
  let targetTabId = tabId;
  if (targetTabId == null || targetTabId < 0) {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true }).catch(() => []);
    targetTabId = tab?.id ?? null;
  }
  if (targetTabId == null || targetTabId < 0) return;
  await chrome.tabs.sendMessage(targetTabId, { type: 'sw.toast', ...payload } satisfies SwToContentMessage, { frameId: 0 }).catch(() => {});
}

async function broadcastTabMedia(tabId: number): Promise<void> {
  const generation = sniffer.generation(tabId);
  await updateTabBadge(tabId);

  let tabUrl = '';
  try {
    const tab = await chrome.tabs.get(tabId);
    tabUrl = tab.url ?? '';
  } catch {
    return;
  }
  const etld1 = extractEtld1(tabUrl);
  const [settings, overrides, dismissedKeys, pillPositions, sentTasks] = await Promise.all([
    loadSettings(),
    loadSiteOverrides(),
    loadDismissedKeys(),
    loadPillPositions(),
    loadSentTasks(),
  ]);

  if (!sniffer.isCurrent(tabId, generation)) return;
  const safeItems = sniffer.getSafeTabMediaItems(tabId);
  void chrome.runtime.sendMessage({ type: 'popup.media_updated', tabId, items: safeItems, sentTasks, sessions: sessions.views(tabId), settings, connection: native.getState() }).catch(() => {});
  void savePopupSnapshot({
    tabId,
    url: tabUrl,
    etld1,
    items: safeItems,
    sentTasks,
    updatedMs: Date.now(),
  }).catch(() => {});

  const msg: SwToContentMessage = {
    generation: 0,
    type: 'sw.media_updated',
    items: safeItems,
    connection: native.getState(),
    settings,
    siteOverride: overrides[etld1] ?? null,
    dismissedKeys,
    savedSlot: pillPositions[etld1] ?? null,
  };
  if (!sniffer.isCurrent(tabId, generation)) return;
  const targets = new Set([0, ...safeItems.map(item => item.frameId)]);
  for (const k of frames.keys()) if (k.startsWith(tabId + ':')) targets.add(Number(k.split(':')[1]));
  for (const session of sessions.views(tabId)) if (session.frameId >= 0) targets.add(session.frameId);
  await Promise.all([...targets].map(frameId => {
    const session = sessions.views(tabId).find(s => s.frameId === frameId);
    const frame = frames.get(frameKey(tabId, frameId)) ?? session;
    const site = extractEtld1(frame?.url ?? tabUrl);
    return chrome.tabs.sendMessage(tabId, {
      ...msg, session, generation: frame?.generation ?? 0, siteOverride: overrides[site] ?? null,
      savedSlot: pillPositions[site] ?? null, items: safeItems.filter(item => item.frameId === frameId),
    }, { frameId }).catch(() => {});
  }));
}

async function buildMediaHeaders(item: MediaItem, targetUrl?: string): Promise<HttpHeaders> {
  const headers: HttpHeaders = { ...(item.headers ?? {}) };
  const effectiveUrl = targetUrl || item.url;
  delete headers.cookie;
  delete headers.authorization;
  const isGoogleVideo = (() => {
    try {
      return new URL(effectiveUrl).hostname.toLowerCase().endsWith('.googlevideo.com');
    } catch {
      return false;
    }
  })();

  if (isGoogleVideo) {
    // Signed CDN URLs already carry playback parameters.
    // omitting browser Origin/Referer/Cookie prevents CDN 403 rejections.
    delete headers.origin;
    delete headers.referer;
    delete headers.cookie;
    if (!headers['user-agent']) headers['user-agent'] = navigator.userAgent;
    return headers;
  }

  if (!headers.referer && isHttpUrl(item.pageUrl)) headers.referer = item.pageUrl;
  if (!headers['user-agent']) headers['user-agent'] = navigator.userAgent;
  if (effectiveUrl.startsWith('https://')) {
    const cookie = await siteCookies(effectiveUrl, item.tabId, item.frameOrigin || item.pageUrl);
    if (cookie) headers.cookie = cookie;
  }
  return headers;
}

function buildSafeMediaFilename(title: string | undefined, ext: string): string | null {
  const base = (title ?? '')
    .replace(/[\\/:*?"<>|]+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim()
    .slice(0, 180);
  if (!base) return null;
  const cleanExt = ext === 'original' ? 'mp4' : ext;
  if (base.toLowerCase().endsWith(`.${cleanExt}`)) return base;
  return `${base}.${cleanExt}`;
}

async function handleProbeItem(tabId: number, mediaKey: string) {
  const item = sniffer.getMediaItem(tabId, mediaKey);
  if (!item) return { ok: false, error: { code: 'TASK_NOT_FOUND', message: 'Media item not found.' } };

  // Direct adaptive/MSE tracks (YouTube/Bilibili/MSE) are already resolved locally with zero probe latency
  if (item.directTracks && item.manifest) {
    return { ok: true, info: null };
  }

  const headers = await buildMediaHeaders(item);
  try {
    const info = await native.mediaProbe({
      source: { type: 'http', url: item.url, method: 'GET', headers },
      manifest_body: item.manifestBody,
      page_title: sanitizePageTitle(item.pageTitle) || null,
      hint: item.manifest ?? undefined,
    });
    if (info.media && sniffer.getMediaItem(tabId, mediaKey) === item) {
      item.manifest = info.media;
      item.probed = true;
      item.updatedMs = Date.now();
      await broadcastTabMedia(item.tabId);
    }
    return { ok: true, info };
  } catch (err) {
    if (err instanceof NativeRpcError) {
      return { ok: false, error: { code: err.code, message: err.message, retryable: err.retryable } };
    }
    return { ok: false, error: { code: 'UPSTREAM_ERROR', message: String(err), retryable: true } };
  }
}

async function handleDownloadMediaItem(
  tabId: number,
  mediaKey: string,
  selection: Selection,
  configure = false,
  requestId?: string
) {
  const item = sniffer.getMediaItem(tabId, mediaKey);
  if (!item) return { ok: false, error: { code: 'TASK_NOT_FOUND', message: 'Media item not found.' } };

  // Resolve direct paired/progressive tracks (YouTube / Bilibili / Universal MSE)
  const session = sessions.get(tabId, item.frameId);
  if (item.drmScheme || /DRM|ENCRYPT|PROTECTED/.test(session?.result?.error?.code ?? '')) {
    return { ok: false, error: { code: 'UNSUPPORTED_ENCRYPTION' } };
  }
  const primaryDirect = item.directTracks?.[selection.primary_id] ?? null;
  const audioDirect = selection.audio_id ? item.directTracks?.[selection.audio_id] ?? null : null;
  const variant = item.manifest?.variants.find((v) => v.id === selection.variant_id);
  const matches = variant
    ? variant.primary_id === selection.primary_id && (!selection.audio_id || variant.audio_ids.includes(selection.audio_id))
    : !item.manifest?.variants.length && !selection.audio_id && selection.variant_id === selection.primary_id &&
      item.manifest?.tracks.some((t) => t.id === selection.primary_id);
  if (!matches ||
      item.manifest?.fingerprint !== selection.fingerprint ||
      (item.directTracks && (!primaryDirect || !usableTrack(primaryDirect) ||
        (selection.audio_id && (!audioDirect || !usableTrack(audioDirect)))))) {
    return { ok: false, error: { code: 'STALE_MEDIA', message: 'Refresh media choices and try again.' } };
  }
  const targetUrl = primaryDirect?.url ?? item.url;
  const generation = sniffer.generation(tabId, item.frameId);
  const headers = await buildMediaHeaders(item, targetUrl);
  if (!sniffer.isCurrent(tabId, generation, item.frameId) || sniffer.getMediaItem(tabId, mediaKey) !== item || item.manifest?.fingerprint !== selection.fingerprint) return { ok: false };
  const title = sanitizePageTitle(item.pageTitle) || undefined;
  const audioUrl = audioDirect?.url ?? null;
  const videoSize = primaryDirect ? primaryDirect.sizeBytes : item.sizeBytes;
  const audioSize = audioDirect?.sizeBytes ?? null;

  const manifestFormat: 'hls' | 'dash' | 'paired' | 'progressive' = audioUrl
    ? 'paired'
    : primaryDirect || item.protocol === 'progressive'
      ? 'progressive'
      : item.protocol;

  const containerExt = selection.container !== 'original' ? selection.container : primaryDirect?.container ?? 'mp4';
  const filename = buildSafeMediaFilename(title, containerExt);

  try {
    if (configure && manifestFormat === 'progressive' && !native.supports('download.draft')) {
      const res = await native.downloadCreate({
        items: [
          {
            source: { type: 'http', url: targetUrl, method: 'GET', headers },
            filename,
            page_title: title ?? null,
            page_origin: isHttpUrl(item.frameOrigin) ? item.frameOrigin : null,
          },
        ],
        mode: 'configure',
      });
      const taskId = res.draft_ids?.[0] ?? res.task_ids[0] ?? '';
      if (taskId) {
        tasks.attach(tabId, taskId, filename || title || 'video', !!res.draft_ids?.length);
        sniffer.markVariantSent(item.tabId, item.mediaKey, selection.variant_id);
      }
      flashSuccessBadge();
      return { ok: true, task_id: taskId };
    }

    const choices = native.supports('download.draft') && item.manifest ? {
      hint: item.manifest,
      tracks: Object.fromEntries(Object.entries(item.directTracks ?? {}).filter(([,track]) => usableTrack(track)).map(([key,track]) => [key, {
        url:track.url, backup_urls:track.backupUrls ?? [], container:track.container,
      }])),
    } : {};
    const res = await native.mediaDownload({
      ...choices,
      source: { type: 'http', url: targetUrl, method: 'GET', headers },
      selection,
      manifest_body: manifestFormat === 'hls' || manifestFormat === 'dash' ? item.manifestBody : null,
      manifest_format: manifestFormat,
      audio_url: audioUrl,
      video_size: videoSize,
      audio_size: audioSize,
      filename,
      page_title: title,
    }, requestId);
    tasks.attach(tabId, res.task_id, filename || title || t('video'), !!res.draft_id, true);
    sniffer.markVariantSent(item.tabId, item.mediaKey, selection.variant_id);
    flashSuccessBadge();

    if (configure && !res.draft_id) {
      await native.uiOpen({ view: 'tasks', task_id: res.task_id }).catch(() => {});
    }
    return { ok: true, ...res };
  } catch (err) {
    if (err instanceof NativeRpcError) {
      return { ok: false, error: { code: err.code, message: err.message, retryable: err.retryable } };
    }
    return { ok: false, error: { code: 'UPSTREAM_ERROR', message: String(err), retryable: true } };
  }
}

// ── Wiring & Lifecycle ───────────────────────────────────────────────────────

native.onRulesSync((sync) => {
  void interception.applyRulesSync(sync);
});

let settingsRev = -1;
native.onEvent(event => {
  if (event.type === 'draft.retry' && isHttpUrl(event.payload.url)) {
    const { id, url } = event.payload;
    interception.allowNextChromeDownload(url);
    void chrome.downloads.download({ url }).then(() => native.draftRetried(id,true), () => native.draftRetried(id,false)).catch(() => {});
  }
  if (event.type === 'draft.removed') {
    tasks.removeDraft(event.payload.id, event.payload.confirmed);
    void refreshActiveTabBadge();
  }
  if (event.type === 'media.resolve.updated') sessions.update(event.payload);
  if (event.type === 'media.task.updated') {
    const waiting = tasks.isWaiting(event.payload.id);
    tasks.update(event.payload);
    if (waiting) void refreshActiveTabBadge();
  }
  if (event.type === 'settings.updated' && event.payload.rev > settingsRev) {
    const { rev, locale, media_preferences: prefs } = event.payload;
    settingsRev = rev;
    const preset = prefs.quality_preset;
    const height = /4k/i.test(preset) ? 2160 : Number(/\d{3,4}/.exec(preset)?.[0]);
    void saveSettings({ locale, backendLocale: locale, mediaPreferences: prefs, qualityHeight: prefs.max_height ?? (height || (preset === 'save' ? 720 : preset === 'best' ? 0 : 1080)),
      preferFps60: prefs.prefer_fps60, preferHdr: prefs.prefer_hdr, container: prefs.default_container });
  }
});
chrome.storage.onChanged.addListener((changes, area) => {
  if (area !== 'sync' || !changes.settings?.newValue) return;
  const next = changes.settings.newValue as ExtensionSettings;
  setLocale(next.locale);
  if ((changes.settings.oldValue as ExtensionSettings | undefined)?.locale !== next.locale) registerContextMenus();
  void chrome.tabs.query({}).then(tabs => {
    for (const tab of tabs) if (tab.id != null && isHttpUrl(tab.url ?? '')) void broadcastTabMedia(tab.id);
  });
});
let connected = false;
native.onStateChange(state => {
  if (state.status === 'connected' && !connected) {
    void restored.then(() => {
      void interception.reconcilePendingHandoffs();
      void sessions.reconnect();
      void tasks.reconnect().then(() => refreshActiveTabBadge());
    });
  }
  connected = state.status === 'connected';
  if (!connected) settingsRev = -1;
  void chrome.tabs.query({}).then(tabs => {
    for (const tab of tabs) if (tab.id != null && isHttpUrl(tab.url ?? '')) void broadcastTabMedia(tab.id);
  });
});
sniffer.setOnTabMediaChanged(tabId => void broadcastTabMedia(tabId));

interception.setCallbacks({
  onToast: (tabId, msg) => void sendToastToTab(tabId, msg),
  attached: (tab, id, name, waiting) => tasks.attach(tab, id, name, waiting),
  onBadgeFlash: () => flashSuccessBadge(),
});
sniffer.registerWebRequestListeners();
interception.registerDownloadListeners();
void restored.then(() => native.connect());

chrome.runtime.onInstalled.addListener(async details => {
  await restored;
  registerContextMenus();
  if (details.reason === 'install') void chrome.tabs.create({ url: chrome.runtime.getURL('welcome.html') });
  const tabs = await chrome.tabs.query({ url: ['https://*.bilibili.com/*', 'https://*.youtube.com/*', 'https://youtu.be/*'] });
  for (const tab of tabs) {
    if (tab.id == null) continue;
    const target = { tabId: tab.id, allFrames: true };
    await chrome.scripting.executeScript({ target, world: 'MAIN', files: ['main-world.js'] }).catch(() => {});
    await chrome.scripting.executeScript({ target, files: ['content.js'] }).catch(() => {});
  }
});
chrome.runtime.onStartup.addListener(() => void restored.then(registerContextMenus));

chrome.tabs.onRemoved.addListener(tabId => {
  sniffer.clearTab(tabId);
  for (const k of frames.keys()) if (k.startsWith(tabId + ':')) frames.delete(k);
  contextPending.delete(tabId);
  void restored.then(() => { sessions.clear(tabId); tasks.clear(tabId); });
  void clearPopupSnapshot(tabId);
});

chrome.tabs.onUpdated.addListener((tabId, change, tab) => {
  if (change.url || change.title) sniffer.setTabMeta(tabId, tab.url ?? '', tab.title ?? '');
  if (!change.url) return;
  const current = sessions.get(tabId, 0);
  if (current && current.url !== change.url && extractSpaVideoId(current.url) !== extractSpaVideoId(change.url)) {
    sessions.clear(tabId, 0);
  }
});

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === PAUSE_ALARM_NAME) {
    void saveLocalPause(null);
  }
});

chrome.contextMenus.onClicked.addListener((info, tab) => {
  const tabId = tab?.id ?? -1;
  const pageUrl = info.pageUrl || tab?.url || '';
  const pageTitle = tab?.title || '';

  const frameUrl = info.frameUrl || pageUrl;
  const directUrl = info.srcUrl && isHttpUrl(info.srcUrl) ? info.srcUrl : frameUrl;
  const mediaUrl = info.linkUrl || (extractSpaVideoId(frameUrl) ? frameUrl : directUrl);
  if ((info.menuItemId === MENU_IDS.DOWNLOAD_MEDIA ||
      (info.menuItemId === MENU_IDS.DOWNLOAD_LINK && info.linkUrl && (extractSpaVideoId(info.linkUrl) || /\.(mp4|webm|mpd|m3u8)(?:[?#]|$)/i.test(info.linkUrl)))) &&
      isHttpUrl(mediaUrl) && tabId >= 0) {
    void restored.then(() => {
      const active = sessions.views(tabId).find(s => s.url === mediaUrl);
      const frameId = active?.frameId ?? -1;
      const generation = active?.generation ?? 0;
      contextPending.set(tabId, { frameId, url: mediaUrl, generation });
      void sendToastToTab(tabId, { text: t('resolving') });
      if (active && !active.error && active.result?.status !== 'failed' && active.result?.status !== 'canceled') {
        void finishContextDownload(tabId);
      } else {
        const documentId = sessions.get(tabId, frameId)?.documentId;
        void sessions.start({ tabId, frameId, url: mediaUrl, generation, documentId }, true);
      }
    });
  } else if (info.menuItemId === MENU_IDS.DOWNLOAD_MAGNET && info.linkUrl) {
    void submitMagnetDownload(native, info.linkUrl, { pageUrl, pageTitle })
      .then((tid) => {
        if (tid) {
          tasks.attach(tabId, tid, t('magnetMenu'));
          flashSuccessBadge();
          void sendToastToTab(tabId, { text: t('downloading'), taskId: tid });
        }
      })
      .catch(() => {
        void sendToastToTab(tabId, { text: t('offlineHelp') });
      });
  } else if (info.menuItemId === MENU_IDS.DOWNLOAD_LINK && info.linkUrl) {
    void submitDirectDownloads(native, [{ url: info.linkUrl }], { pageUrl, pageTitle, tabId, attach: tasks.attach.bind(tasks, tabId) })
      .then((ids) => {
        if (ids.length > 0) {
          flashSuccessBadge();
          void sendToastToTab(tabId, { text: t(tasks.isWaiting(ids[0]) ? 'waiting' : 'downloading'), taskId: ids[0] });
        }
      })
      .catch(() => {
        void sendToastToTab(tabId, { text: t('offlineHelp') });
      });
  } else if (info.menuItemId === MENU_IDS.DOWNLOAD_ALL_LINKS && tabId >= 0) {
    void openBatchPickerWindow(tabId, Boolean(info.selectionText));
  }
});

chrome.commands.onCommand.addListener(async (command) => {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (!tab?.id) return;

  if (command === 'toggle-site-interception') {
    const etld1 = extractEtld1(tab.url ?? '');
    if (!etld1) return;
    const overrides = await loadSiteOverrides();
    const currentlyEnabled = overrides[etld1]?.intercept !== false;
    await setSiteOverride(etld1, { intercept: !currentlyEnabled });
    await sendToastToTab(tab.id, {
      text: (currentlyEnabled ? t('paused') : t('resume')) + ' · ' + etld1,
      durationMs: 4_000,
    });
    await broadcastTabMedia(tab.id);
  } else if (command === 'open-media-picker' || command === 'send-best-quality') {
    const target = sessions.views(tab.id).find(s => s.frameId >= 0 && s.result?.status === 'ready')?.frameId
      ?? sniffer.getTabMediaItems(tab.id)[0]?.frameId ?? 0;
    await chrome.tabs
      .sendMessage(tab.id, {
        type: 'sw.command',
        command,
      } satisfies SwToContentMessage, { frameId: target })
      .catch(() => {
        if (command === 'open-media-picker') {
          void chrome.action.openPopup?.().catch(() => {});
        }
      });
  }
});

// ── Runtime Message Router ───────────────────────────────────────────────────

chrome.runtime.onMessage.addListener((rawMsg: ContentToSwMessage, sender, sendResponse) => {
  const tabId = sender.tab?.id ?? -1;
  const frameId = sender.frameId ?? 0;
  const mediaTab = sender.tab?.id ?? (sender.url?.startsWith(chrome.runtime.getURL('')) && 'tabId' in rawMsg ? rawMsg.tabId ?? -1 : -1);

  const run = async (): Promise<unknown> => {
    await restored;
    const key = frameKey(tabId, frameId);
    const previous = frames.get(key) ?? sessions.get(tabId, frameId);
    const frame = {
      tabId, frameId, documentId: sender.documentId,
      generation: 'generation' in rawMsg ? rawMsg.generation : previous?.generation ?? 0,
      url: sender.url ?? sender.tab?.url ?? '',
    };
    if (!previous && tabId >= 0 && isHttpUrl(frame.url)) frames.set(key, frame);
    if (rawMsg.type.startsWith('main.') && previous && (previous.documentId !== sender.documentId ||
        previous.url !== frame.url || previous.generation !== frame.generation)) return { ok: false };
    switch (rawMsg.type) {
      case 'main.manifest':
        await sniffer.handleMainWorldManifest(tabId, frameId, rawMsg);
        return { ok: true };

      case 'main.eme':
        sniffer.handleEmeDetected(tabId, frameId, rawMsg.drmScheme);
        return { ok: true };

      case 'main.yt_player':
        if (rawMsg.pageUrl === frame.url) await sniffer.handleYouTubePlayerData(tabId, frameId, rawMsg);
        return { ok: true };
      case 'main.bili_playinfo': {
        if (rawMsg.pageUrl !== frame.url || !/(^|\.)bilibili\.com$/.test(new URL(frame.url).hostname)) return { ok: false };
        const info = extractBilibiliPlayInfo(rawMsg.data);
        if (!info.tracks.length) return { ok: false };
        const previous = sessions.get(tabId, frameId);
        if (info.cid && previous?.cid && info.cid !== previous.cid) sniffer.clearFrame(tabId, frameId);
        void sessions.start(frame, false, { data: rawMsg.data, cid: info.cid ?? undefined, fingerprint: info.fingerprint });
        await sniffer.handleBilibiliPlayInfo(tabId, frameId, rawMsg);
        return { ok: true };
      }
      case 'main.perf_urls':
        if (rawMsg.pageUrl === frame.url) await sniffer.handlePerformanceResourceUrls(tabId, frameId, rawMsg);
        return { ok: true };
      case 'media.request_tab_items':
      case 'content.spa_navigate': {
        if (tabId < 0 || !isHttpUrl(frame.url)) return { ok: false };
        if (previous?.documentId === sender.documentId && previous && previous.generation > rawMsg.generation) return { ok: false };
        if (frameId === 0 && previous && previous.documentId !== frame.documentId) {
          sessions.clear(tabId);
          sniffer.clearTab(tabId);
          for (const k of frames.keys()) if (k.startsWith(tabId + ':')) frames.delete(k);
        } else if (previous && (previous.generation !== rawMsg.generation || previous.documentId !== frame.documentId)) {
          sessions.clear(tabId, frameId);
          sniffer.clearFrame(tabId, frameId);
        }
        frames.set(key, frame);
        if (frameId === 0) sniffer.setTabMeta(tabId, frame.url, sender.tab?.title ?? '');
        if (extractSpaVideoId(frame.url) && !('cidChanged' in rawMsg && rawMsg.cidChanged)) void sessions.start(frame);
        await broadcastTabMedia(tabId);
        return { ok: true };
      }
      case 'resolve.start': {
        const target = tabId < 0 ? rawMsg.frameId ?? 0 : frameId;
        const known = frames.get(frameKey(mediaTab, target)) ?? sessions.get(mediaTab, target);
        const url = known?.url ?? (await chrome.tabs.get(mediaTab)).url ?? '';
        if (!isHttpUrl(url)) return { ok: false, error: 'UNSUPPORTED' };
        if (rawMsg.cookies) await setSiteOverride(extractEtld1(url), { cookies: true });
        void sessions.start({ tabId: mediaTab, frameId: target, url, documentId: known?.documentId, generation: known?.generation ?? 0 }, rawMsg.retry);
        return { ok: true };
      }
      case 'resolve.download':
        return submitResolved(mediaTab, tabId < 0 ? undefined : frameId, rawMsg.request);
      case 'task.reveal': {
        const result = await native.taskReveal(rawMsg.task_id);
        return { ok: result.launched, ...result };
      }

      case 'content.video_hint':
        if (tabId >= 0 && rawMsg.pageTitle) {
          sniffer.setTabMeta(tabId, sender.tab?.url ?? rawMsg.frameOrigin, rawMsg.pageTitle);
        }
        return { ok: true };

      case 'gesture':
        interception.recordGesture(rawMsg);
        return { ok: true };

      case 'force.download': {
        const ids = await submitDirectDownloads(
          native,
          [{ url: rawMsg.url, filename: rawMsg.filename ?? null }],
          { pageUrl: rawMsg.pageOrigin, pageTitle: rawMsg.pageTitle, mode: 'start', tabId, attach: tasks.attach.bind(tasks, tabId) }
        );
        if (ids.length > 0) {
          flashSuccessBadge();
          const settings = await loadSettings();
          if (settings.toast.otherSends) {
            await sendToastToTab(tabId, {
              text: t(tasks.isWaiting(ids[0]) ? 'waiting' : 'downloading'),
              filename: rawMsg.filename ?? undefined,
              taskId: ids[0],
            });
          }
        }
        return { ok: true, task_ids: ids };
      }

      case 'force.magnet': {
        const tid = await submitMagnetDownload(native, rawMsg.uri, {
          pageUrl: rawMsg.pageOrigin,
          pageTitle: rawMsg.pageTitle,
          mode: 'start',
        });
        if (tid) {
          tasks.attach(tabId, tid, t('magnetMenu'));
          flashSuccessBadge();
          const settings = await loadSettings();
          if (settings.toast.otherSends) {
            await sendToastToTab(tabId, {
              text: t('downloading'),
              taskId: tid,
            });
          }
        }
        return { ok: Boolean(tid), task_id: tid };
      }

      case 'media.probe_item':
      case 'media.download_item':
        if (tabId >= 0 && sniffer.getMediaItem(tabId, rawMsg.mediaKey)?.frameId !== frameId) return { ok: false };
        if (rawMsg.type === 'media.download_item') return handleDownloadMediaItem(mediaTab, rawMsg.mediaKey, rawMsg.selection, rawMsg.configure, rawMsg.requestId);
        return handleProbeItem(mediaTab, rawMsg.mediaKey);


      case 'media.dismiss': {
        if (rawMsg.scope === 'video') {
          await setMediaDismissed(rawMsg.mediaKey, true);
        } else if (rawMsg.scope === 'site') {
          await setSiteOverride(rawMsg.etld1, { pill: 'off' });
        } else if (rawMsg.scope === 'global') {
          await saveSettings({ pillMode: 'toolbar-only' });
        }
        if (tabId >= 0) await broadcastTabMedia(tabId);
        return { ok: true };
      }

      case 'media.undo_dismiss': {
        if (rawMsg.scope === 'video') {
          await setMediaDismissed(rawMsg.mediaKey, false);
        } else if (rawMsg.scope === 'site') {
          await setSiteOverride(rawMsg.etld1, { pill: rawMsg.previousOverride?.pill ?? 'on' });
        } else if (rawMsg.scope === 'global') {
          await saveSettings({ pillMode: 'smart' });
        }
        if (tabId >= 0) await broadcastTabMedia(tabId);
        return { ok: true };
      }

      case 'ui.open_pdm': {
        try {
          const res = await native.uiOpen({ view: rawMsg.task_id && tasks.isWaiting(rawMsg.task_id) ? 'confirm' : rawMsg.view ?? 'tasks', task_id: rawMsg.task_id ?? null });
          return { ok: true, launched: res.launched };
        } catch (err) {
          return {
            ok: false,
            error: err instanceof NativeRpcError ? err.code : 'DAEMON_UNREACHABLE',
          };
        }
      }

      case 'intercept.use_chrome': {
        if (isHttpUrl(rawMsg.url)) {
          interception.allowNextChromeDownload(rawMsg.url);
          await chrome.downloads.download({ url: rawMsg.url });
        }
        return { ok: true };
      }

      case 'pill.save_slot':
        await savePillPosition(rawMsg.etld1, rawMsg.slot);
        return { ok: true };

      case 'popup.get_state': {
        const targetTabId = rawMsg.tabId;
        let url = '';
        try {
          const tab = await chrome.tabs.get(targetTabId);
          url = tab.url ?? '';
        } catch {
          // ignore
        }
        if (targetTabId >= 0 && extractSpaVideoId(url) && !sessions.get(targetTabId, 0)) {
          const known = frames.get(frameKey(targetTabId, 0));
          void sessions.start({ tabId: targetTabId, frameId: 0, url, generation: known?.generation ?? 0, documentId: known?.documentId });
        }
        const etld1 = extractEtld1(url);
        const [settings, overrides, localPause, sentTasks] = await Promise.all([
          loadSettings(),
          loadSiteOverrides(),
          loadLocalPause(),
          loadSentTasks(),
        ]);
        return {
          ok: true,
          tabId: targetTabId,
          url,
          etld1,
          connection: native.getState(),
          rules: interception.getCompiledRules().raw,
          settings,
          siteOverride: overrides[etld1] ?? null,
          localPause,
          items: sniffer.getSafeTabMediaItems(targetTabId),
          sessions: sessions.views(targetTabId),
          tasks: tasks.list(),
          sentTasks,
        };
      }

      case 'popup.set_pause': {
        await chrome.alarms.clear(PAUSE_ALARM_NAME);
        if (rawMsg.durationMs === 0) {
          await saveLocalPause(null);
        } else {
          const until = rawMsg.durationMs == null ? null : Date.now() + rawMsg.durationMs;
          await saveLocalPause({ until_ms: until, scope: rawMsg.scope });
          if (until !== null) {
            await chrome.alarms.create(PAUSE_ALARM_NAME, { when: until });
          }
        }
        return { ok: true };
      }

      case 'popup.toggle_site': {
        if (rawMsg.field === 'pill') {
          await setSiteOverride(rawMsg.etld1, { pill: rawMsg.value ? 'on' : 'off' });
        } else {
          await setSiteOverride(rawMsg.etld1, { intercept: rawMsg.value });
        }
        const tabs = await chrome.tabs.query({});
        for (const t of tabs) {
          if (t.id != null && extractEtld1(t.url ?? '') === rawMsg.etld1) {
            await broadcastTabMedia(t.id);
          }
        }
        return { ok: true };
      }

      case 'popup.update_settings': {
        const next = await saveSettings(rawMsg.patch);
        const [active] = await chrome.tabs.query({ active: true, currentWindow: true });
        if (active?.id != null) await broadcastTabMedia(active.id);
        return { ok: true, settings: next };
      }

      case 'popup.probe_connection': {
        await native.connect(true);
        return { ok: true, connection: native.getState() };
      }

      case 'batch.submit': {
        const failures: Array<{url:string;error?:string}> = [];
        const sourceTab = Number(new URL(sender.url!).searchParams.get('tabId') ?? -1);
        const ids = await submitDirectDownloads(native, rawMsg.items, {
          tabId: sourceTab, attach: tasks.attach.bind(tasks, sourceTab), failed:(url,error) => failures.push({url,error}),
          pageUrl: rawMsg.pageOrigin,
          pageTitle: rawMsg.pageTitle,
          mode: 'start',
        });
        if (ids.length > 0) {
          flashSuccessBadge();
          void sendToastToTab(sourceTab, { text: t(ids.some(id => tasks.isWaiting(id)) ? 'waiting' : 'downloading') });
        }
        return { ok: !failures.length, task_ids: ids, failures, error:failures[0]?.error };
      }
      default:
        return { ok: false };
    }
  };

  run()
    .then((res) => sendResponse(res))
    .catch((err) => sendResponse({ ok: false, error: rpcCode(err) }));
  return true;
});
