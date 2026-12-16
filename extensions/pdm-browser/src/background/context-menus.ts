import { t } from '@/shared/i18n';
import { FRAME_LIMITS } from '@/config/defaults';
import { isHttpUrl, isMagnetUri, sanitizePageTitle } from '@/shared/etld1';
import { recordSentTask, loadSettings } from '@/shared/storage';
import type { DownloadCreateItem, HttpHeaders } from '@/shared/types';
import type { NativeClient } from './native-client';
import { collectCookiesForUrl } from './sniffer';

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

  for (let i = 0; i < valid.length; i += FRAME_LIMITS.DOWNLOAD_CREATE_MAX_ITEMS) {
    const slice = valid.slice(i, i + FRAME_LIMITS.DOWNLOAD_CREATE_MAX_ITEMS);
    const payloadItems: DownloadCreateItem[] = [];

    for (const entry of slice) {
      const headers: HttpHeaders = {
        'user-agent': navigator.userAgent,
      };
      if (isHttpUrl(opts.pageUrl)) headers.referer = opts.pageUrl;
      const cookie = allowSiteCookies && await collectCookiesForUrl(entry.url);
      if (cookie) headers.cookie = cookie;

      payloadItems.push({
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

    for (let j = 0; j < res.task_ids.length; j++) {
      const tid = res.task_ids[j];
      const src = slice[j];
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
      await recordSentTask({ task_id: tid, filename: fname, sent_at_ms: Date.now(), url: src?.url });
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
