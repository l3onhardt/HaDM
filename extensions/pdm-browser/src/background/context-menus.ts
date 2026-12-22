import { t } from '@/shared/i18n';
import { FRAME_LIMITS } from '@/config/defaults';
import { extractEtld1, isHttpUrl, isMagnetUri, sanitizePageTitle } from '@/shared/etld1';
import { recordSentTask, loadSettings, loadSiteOverrides } from '@/shared/storage';
import type { DownloadCreateItem, HttpHeaders } from '@/shared/types';
import type { NativeClient } from './native-client';
import { collectCookiesForUrl, cookieStore } from './sniffer';

export const MENU_IDS = {
  DOWNLOAD_LINK: 'pdm.download_link',
  DOWNLOAD_MAGNET: 'pdm.download_magnet',
  DOWNLOAD_MEDIA: 'pdm.download_media',
  DOWNLOAD_ALL_LINKS: 'pdm.download_all_links',
} as const;

export function registerContextMenus(): void {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: MENU_IDS.DOWNLOAD_LINK,
      title: t('linkMenu'),
      contexts: ['link'],
      documentUrlPatterns: ['http://*/*', 'https://*/*'],
    });
    chrome.contextMenus.create({
      id: MENU_IDS.DOWNLOAD_MAGNET,
      title: t('magnetMenu'),
      contexts: ['link'],
      targetUrlPatterns: ['magnet:*'],
      documentUrlPatterns: ['http://*/*', 'https://*/*'],
    });
    chrome.contextMenus.create({
      id: MENU_IDS.DOWNLOAD_MEDIA,
      title: t('mediaMenu'),
      contexts: ['video', 'audio', 'link'],
      documentUrlPatterns: ['http://*/*', 'https://*/*'],
    });
    chrome.contextMenus.create({
      id: MENU_IDS.DOWNLOAD_ALL_LINKS,
      title: t('batchMenu'),
      contexts: ['page', 'selection'],
      documentUrlPatterns: ['http://*/*', 'https://*/*'],
    });
  });
}

/** Sends a magnet:? URI to PDM via download.create (Phase 4 BitTorrent/Magnet). */
export async function submitMagnetDownload(
  native: NativeClient,
  uri: string,
  opts: { pageUrl: string; pageTitle: string; mode?: 'start' | 'configure' }
): Promise<string | null> {
  const cleanUri = uri.trim();
  if (!isMagnetUri(cleanUri)) return null;
  const pageOrigin = isHttpUrl(opts.pageUrl) ? new URL(opts.pageUrl).origin : null;
  const sanitizedTitle = sanitizePageTitle(opts.pageTitle) || null;

  let displayName = t('magnetMenu');
  try {
    const dn = new URL(cleanUri).searchParams.get('dn');
    if (dn) displayName = sanitizePageTitle(dn) || displayName;
  } catch {
    // keep fallback
  }

  const res = await native.downloadCreate({
    items: [
      {
        source: { type: 'magnet', uri: cleanUri },
        filename: displayName,
        page_title: sanitizedTitle,
        page_origin: pageOrigin,
      },
    ],
    mode: opts.mode ?? 'start',
  });
  const tid = res.task_ids[0] ?? null;
  if (tid) {
    await recordSentTask({ task_id: tid, filename: displayName, sent_at_ms: Date.now() });
  }
  return tid;
}

/** Sends 1..N links via download.create, chunking into <= 100 items per RPC (§4.4). */
export async function submitDirectDownloads(
  native: NativeClient,
  items: Array<{ url: string; filename?: string | null }>,
  opts: {
    tabId?: number;
    attach?: (id: string, name: string, waiting: boolean) => void;
    failed?: (url: string, error?: string) => void;
    pageUrl: string;
    pageTitle: string;
    mode?: 'start' | 'configure';
  }
): Promise<string[]> {
  const valid = items.filter((i) => isHttpUrl(i.url));
  if (valid.length === 0) return [];

  const pageOrigin = isHttpUrl(opts.pageUrl) ? new URL(opts.pageUrl).origin : null;
  const sanitizedTitle = sanitizePageTitle(opts.pageTitle) || null;
  const allTaskIds: string[] = [];
  const { allowSiteCookies } = await loadSettings();
  const overrides = await loadSiteOverrides();
  const tab = opts.tabId != null && opts.tabId >= 0 ? await chrome.tabs.get(opts.tabId).catch(() => undefined) : undefined;
  const store = tab ? await cookieStore(tab.id, tab.incognito) : null;

  // A page resolution can take 45 seconds. Keep it within its own native RPC deadline.
  const groups: (typeof valid)[] = [];
  let direct: typeof valid = [];
  for (const entry of valid) {
    const url = new URL(entry.url);
    const page = /(^|[.])(youtu[.]be|youtube[.]com|b23[.]tv|bilibili[.]com|vimeo[.]com|x[.]com|twitter[.]com|tiktok[.]com|twitch[.]tv|instagram[.]com|dailymotion[.]com)$/i.test(url.hostname);
    if (page || direct.length >= FRAME_LIMITS.DOWNLOAD_CREATE_MAX_ITEMS) {
      if (direct.length) groups.push(direct);
      direct = [];
    }
    if (page) groups.push([entry]);
    else direct.push(entry);
  }
  if (direct.length) groups.push(direct);
  for (const slice of groups) {
    const payloadItems: DownloadCreateItem[] = [];

    for (const entry of slice) {
      const headers: HttpHeaders = {
        'user-agent': navigator.userAgent,
      };
      if (isHttpUrl(opts.pageUrl)) headers.referer = opts.pageUrl;
      const cookie = store !== null && (overrides[extractEtld1(entry.url)]?.cookies ?? allowSiteCookies) && await collectCookiesForUrl(entry.url, undefined, store);
      if (cookie) headers.cookie = cookie;

      payloadItems.push({
        ...(tab?.incognito && native.supports('download.draft') ? { incognito: true } : {}),
        source: {
          type: 'http',
          url: entry.url,
          method: 'GET',
          headers,
        },
        filename: entry.filename ?? null,
        page_title: sanitizedTitle,
        page_origin: pageOrigin,
      });
    }

    const res = await native.downloadCreate({
      items: payloadItems,
      mode: opts.mode ?? 'start',
    });

    const results = res.results ?? [...res.task_ids,...(res.draft_ids ?? [])].map((task_id, index) => ({ index, task_id, draft_id: res.draft_ids?.includes(task_id) ? task_id : undefined, filename: undefined, error: undefined }));
    for (const result of results) {
      const tid = result.draft_id ?? result.task_id;
      if (!tid) {
        opts.failed?.(slice[result.index].url,result.error?.code);
        if (!opts.failed && !allTaskIds.length && results.every(r => !r.task_id && !r.draft_id)) throw result.error;
        continue;
      }
      const src = slice[result.index];
      allTaskIds.push(tid);
      const fname =
        src?.filename ||
        (() => {
          try {
            return new URL(src.url).pathname.split('/').pop() || 'download';
          } catch {
            return 'download';
          }
        })();
      if (opts.attach) opts.attach(tid, result.filename || fname, !!result.draft_id);
      else await recordSentTask({ task_id: tid, filename: fname, sent_at_ms: Date.now(), waiting: !!result.draft_id });
    }
  }

  return allTaskIds;
}

export async function openBatchPickerWindow(tabId: number, selectionOnly: boolean): Promise<void> {
  const url = chrome.runtime.getURL(`batch.html?tabId=${tabId}&selection=${selectionOnly ? '1' : '0'}`);
  await chrome.windows.create({
    url,
    type: 'popup',
    width: 760,
    height: 600,
    focused: true,
  });
}
