import { t } from '@/shared/i18n';
import { SNIFFER_DEFAULTS } from '@/config/defaults';
import { extractEtld1, isHttpUrl, sanitizePageTitle, uuidv4 } from '@/shared/etld1';
import {
  compileInterceptionRules,
  DEFAULT_INTERCEPTION_RULES,
  evaluateInterception,
  type CompiledInterceptionRules,
} from '@/shared/rules';
import {
  DEFAULT_SETTINGS, loadCachedRules,
  loadLocalPause,
  loadPendingHandoffs,
  loadSettings,
  loadSiteOverrides,
  recordSentTask,
  removePendingHandoff,
  saveCachedRules,
  upsertPendingHandoff,
} from '@/shared/storage';
import type {
  CapturePayload,
  GestureEvent, HandoffStatePayload,
  HttpHeaders,
  RulesSync,
} from '@/shared/types';
import type { NativeClient } from './native-client';
import { cookieStore, collectCookiesForUrl, type MediaSniffer } from './sniffer';

interface ActiveDownloadHold {
  captureId: string;
  browserDownloadId: number;
  url: string;
  finalUrl: string;
  filename: string | null;
  mime: string | null;
  sizeBytes: number | null;
  referrer: string | null;
  incognito: boolean;
  request: ReturnType<MediaSniffer['findRequestForDownload']>;
  suggest?: (suggestion?: chrome.downloads.FilenameSuggestion) => void;
  paused?: boolean;
  promise?: Promise<void>;
}

/**
 * Crash-safe two-phase download interception controller (protocol-and-ipc.md §5.3, media-extension-ux.md §4).
 */
export class InterceptionController {
  private compiledRules: CompiledInterceptionRules = compileInterceptionRules(1, DEFAULT_INTERCEPTION_RULES);
  private settings = DEFAULT_SETTINGS;
  private overrides: Awaited<ReturnType<typeof loadSiteOverrides>> = {};
  private pause: Awaited<ReturnType<typeof loadLocalPause>> = null;
  private attached?: (tab: number, id: string, name: string, waiting: boolean) => void;
  private recovering = new Set<string>();
  private retryTimer?: ReturnType<typeof setTimeout>;
  private gestures: GestureEvent[] = [];
  private activeHolds = new Map<number, ActiveDownloadHold>();
  /** URLs explicitly bypassed via "Use Chrome" toast action (one-shot, 15 s TTL). */
  private useChromeBypass = new Map<string, number>();

  private onToast: ((tabId: number | null, msg: { text: string; filename?: string; taskId?: string | null; fallbackUrl?: string | null }) => void) | null = null;
  private onBadgeFlash: (() => void) | null = null;

  constructor(
    private readonly native: NativeClient,
    private readonly sniffer: MediaSniffer
  ) {}

  setCallbacks(opts: {
    onToast: (tabId: number | null, msg: { text: string; filename?: string; taskId?: string | null; fallbackUrl?: string | null }) => void;
    onBadgeFlash: () => void;
    attached?: InterceptionController['attached'];
  }): void {
    this.onToast = opts.onToast;
    this.onBadgeFlash = opts.onBadgeFlash;
    this.attached = opts.attached;
  }

  async init(): Promise<void> {
    let version = 0;
    chrome.storage.onChanged.addListener((changes, area) => {
      if (area === 'sync' && changes.settings) {
        const value = changes.settings.newValue as Partial<typeof DEFAULT_SETTINGS> | undefined;
        this.settings = { ...DEFAULT_SETTINGS, ...value, toast: { ...DEFAULT_SETTINGS.toast, ...value?.toast } };
        version++;
      }
      if (area === 'sync' && changes.siteOverrides) { this.overrides = (changes.siteOverrides.newValue ?? {}) as typeof this.overrides; version++; }
      if (area === 'session' && changes['pause.local']) { this.pause = (changes['pause.local'].newValue ?? null) as typeof this.pause; version++; }
    });
    let before;
    do {
      before = version;
      const values = await Promise.all([loadSettings(), loadSiteOverrides(), loadLocalPause()]);
      if (before === version) [this.settings, this.overrides, this.pause] = values;
    } while (before !== version);
    const cached = await loadCachedRules();
    this.compiledRules = compileInterceptionRules(cached.rev, cached.interception);
  }

  async applyRulesSync(sync: RulesSync): Promise<void> {
    this.compiledRules = compileInterceptionRules(sync.rev, sync.interception);
    await saveCachedRules(sync);
  }

  getCompiledRules(): CompiledInterceptionRules {
    return this.compiledRules;
  }

  recordGesture(g: GestureEvent): void {
    const now = Date.now();
    this.gestures = this.gestures.filter((x) => now - x.t <= SNIFFER_DEFAULTS.GESTURE_TTL_MS);
    this.gestures.push(g);
    if (this.gestures.length > 16) this.gestures.shift();
  }

  allowNextChromeDownload(url: string): void {
    this.useChromeBypass.set(url, Date.now() + 15_000);
  }

  /** Correlates DownloadItem with Alt / Shift+Alt gesture using D4 priority (exact -> redirect -> referrer). */
  consumeMatchingGesture(url: string, finalUrl: string | undefined, referrer: string | undefined): GestureEvent | null {
    const now = Date.now();
    this.gestures = this.gestures.filter((x) => now - x.t <= SNIFFER_DEFAULTS.GESTURE_TTL_MS);

    // 1. Exact URL match
    let idx = this.gestures.findIndex((g) => g.href === url || (finalUrl && g.href === finalUrl));
    // 2. Redirect chain match
    if (idx === -1) {
      idx = this.gestures.findIndex(
        (g) =>
          this.sniffer.matchesRedirectChain(g.href, url) ||
          (finalUrl ? this.sniffer.matchesRedirectChain(g.href, finalUrl) : false)
      );
    }
    // 3. Single pending gesture matching referrer
    if (idx === -1 && referrer && this.gestures.length === 1 && this.gestures[0].frameUrl === referrer) {
      idx = 0;
    }

    if (idx === -1) return null;
    const [matched] = this.gestures.splice(idx, 1);
    return matched;
  }

  /** Crash-recovery reconciliation on Service Worker wake (protocol-and-ipc.md §5.3, Q-12). */
  async reconcilePendingHandoffs(): Promise<void> {
    if (!this.native.isConnected()) return;
    const pending = await loadPendingHandoffs();
    for (const [captureId, entry] of Object.entries(pending)) {
      const id = entry.browser_download_id;
      if (this.activeHolds.has(id) || this.recovering.has(captureId)) continue;
      this.recovering.add(captureId);
      try {
        const status = await this.native.interceptStatus(captureId);
        if (status.state === 'committed') {
          if (entry.phase !== 'canceled') {
            const [existing] = await chrome.downloads.search({ id });
            if (existing?.state === 'in_progress') await chrome.downloads.cancel(id);
          }
          await this.finishCommitted(id, captureId, status);
          continue;
        }
        // A crash between cancel() and the second journal write leaves 'canceling'.
        const [item] = await chrome.downloads.search({ id });
        const canceled = (item?.state !== 'complete' && entry.phase === 'canceled') ||
          (entry.phase === 'canceling' && (!item || item.state === 'interrupted'));
        if (canceled) {
          if (status.state === 'prepared') {
            const result = await this.native.interceptCommit(captureId);
            if (result.state === 'committed') await this.finishCommitted(id, captureId, result);
          } else if (status.state === 'aborted' && item && entry.method === 'GET' && isHttpUrl(item.url)) {
            // Only a definitive abort permits a new GET. Never replay a POST or an unknown outcome.
            this.allowNextChromeDownload(item.url);
            await chrome.downloads.download({ url: item.url });
            await removePendingHandoff(captureId);
          }
          continue;
        }
        if (status.state === 'prepared' || (status.state === 'unknown' && ['prepare_sent','abort_pending'].includes(entry.phase))) {
          const result = await this.native.interceptAbort(captureId);
          if (result.state === 'committed') continue;
        }
        if (item?.state === 'in_progress' && item.paused) await chrome.downloads.resume(id);
        await removePendingHandoff(captureId);
      } catch {
        // No TTL: a disconnected daemon may have committed even after the RPC timed out.
      } finally {
        this.recovering.delete(captureId);
      }
    }
    if (Object.keys(await loadPendingHandoffs()).length) this.retryLater(30000);
  }

  private retryLater(delay: number) {
    if (this.retryTimer) return;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = undefined;
      void this.reconcilePendingHandoffs();
    }, delay);
  }

  private async finishCommitted(id: number, captureId: string, restored?: HandoffStatePayload): Promise<void> {
    if (restored?.task_id) this.attached?.(-1, restored.task_id, restored.filename || 'HaDM', !!restored.draft_id);
    await removePendingHandoff(captureId).catch(() => {});
    await chrome.downloads.erase({ id }).catch(() => {});
  }

  registerDownloadListeners(): void {
    chrome.downloads.onCreated.addListener((item) => {
      void this.onDownloadCreated(item);
    });

    chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
      const hold = this.activeHolds.get(item.id);
      if (!hold) {
        return false; // Zero-flicker native Chrome flow
      }
      hold.filename = item.filename || hold.filename;
      hold.suggest = suggest;
      // Trigger two-phase handoff if not already started
      if (hold.paused && !hold.promise) {
        hold.promise = this.executeTwoPhaseHandoff(hold);
      }
      return true; // Hold Save-As dialog asynchronously until handoff resolves
    });
  }

  private async onDownloadCreated(item: chrome.downloads.DownloadItem): Promise<void> {
    const url = item.finalUrl || item.url;

    // Check one-shot "Use Chrome" bypass
    const bypassExp = this.useChromeBypass.get(url) ?? this.useChromeBypass.get(item.url);
    if (bypassExp && bypassExp > Date.now()) {
      this.useChromeBypass.delete(url);
      this.useChromeBypass.delete(item.url);
      return;
    }

    const gesture = this.consumeMatchingGesture(item.url, item.finalUrl, item.referrer);
    const altBypass = Boolean(gesture && gesture.alt && !gesture.shift);
    const shiftAltForce = Boolean(gesture && gesture.alt && gesture.shift);

    // Zero-flicker Alt bypass: return immediately without pausing!
    if (altBypass) return;

    const req = this.sniffer.findRequestForDownload(item.url, item.finalUrl, item.incognito);
    const { settings, overrides: siteOverrides, pause: localPause } = this;

    const pageOrigin = item.referrer && isHttpUrl(item.referrer) ? new URL(item.referrer).origin : req?.headers.origin ?? null;
    const etld1 = extractEtld1(pageOrigin || url);
    const conn = this.native.getState();

    const evalResult = evaluateInterception({
      url,
      filename: item.filename || req?.filenameHint || null,
      mime: item.mime || req?.mime || null,
      sizeBytes: item.totalBytes >= 0 ? item.totalBytes : req?.contentLength ?? null,
      byExtensionId: item.byExtensionId ?? null,
      incognito: item.incognito,
      allowIncognito: settings.interceptIncognito,
      pageOrigin,
      secFetchDest: req?.secFetchDest ?? null,
      isAttachment: req?.isAttachment ?? true,
      isManifest: false,
      isPost: req?.method === 'POST',
      postReplayable: req?.postReplayable ?? true,
      hasTrustedGesture: Boolean(gesture),
      altBypass,
      shiftAltForce: shiftAltForce && settings.forceShiftAlt,
      daemonConnected: conn.status === 'connected',
      explicitlyQuit: conn.explicitlyQuit,
      compiled: this.compiledRules,
      localPause,
      siteOverride: siteOverrides[etld1] ?? null,
    });

    if (evalResult.action !== 'intercept') {
      return;
    }

    const hold: ActiveDownloadHold = {
      captureId: uuidv4(),
      browserDownloadId: item.id,
      url: item.url,
      finalUrl: url,
      filename: item.filename || req?.filenameHint || null,
      mime: item.mime || req?.mime || null,
      sizeBytes: item.totalBytes >= 0 ? item.totalBytes : req?.contentLength ?? null,
      referrer: item.referrer || req?.headers.referer || null,
      incognito: item.incognito, request: req,
    };
    this.activeHolds.set(item.id, hold);

    // Immediately pause Chrome download to stop duplicate I/O
    try {
      await upsertPendingHandoff(hold.captureId, {
        browser_download_id: item.id, created_ms: Date.now(), phase: 'prepare_sent', method: req?.method ?? 'GET',
      });
      await chrome.downloads.pause(item.id);
      hold.paused = true;
    } catch {
      // Download may already have completed or been canceled
      this.activeHolds.delete(item.id);
      hold.suggest?.();
      await removePendingHandoff(hold.captureId).catch(() => {});
      return;
    }

    if (hold.suggest && !hold.promise) hold.promise = this.executeTwoPhaseHandoff(hold);
    // If onDeterminingFilename hasn't fired within 80ms, proceed anyway
    setTimeout(() => {
      if (this.activeHolds.has(item.id) && !hold.promise) {
        hold.promise = this.executeTwoPhaseHandoff(hold);
      }
    }, 80);
  }

  private async buildCapture(hold: ActiveDownloadHold): Promise<CapturePayload> {
    const req = hold.request;
    const pageOrigin = hold.referrer && isHttpUrl(hold.referrer) ? new URL(hold.referrer).origin : null;

    let pageTitle: string | null = null;
    if (req && req.tabId >= 0) {
      try {
        const tab = await chrome.tabs.get(req.tabId);
        pageTitle = sanitizePageTitle(tab.title) || null;
      } catch {
        // ignore
      }
    }

    const headers: HttpHeaders = { ...(req?.headers ?? {}) };
    if (req && new URL(req.url).origin !== new URL(hold.finalUrl).origin) { delete headers.cookie; delete headers.authorization; }
    if (hold.referrer && !headers.referer && isHttpUrl(hold.referrer)) {
      headers.referer = hold.referrer;
    }
    if (!headers['user-agent']) {
      headers['user-agent'] = navigator.userAgent;
    }
    if (req && hold.incognito && !(await chrome.tabs.get(req.tabId)).incognito) throw new Error('Cookie store mismatch');
    const store = await cookieStore(req?.tabId, hold.incognito);
    if (hold.incognito) { delete headers.cookie; delete headers.authorization; }
    if (store !== null && !headers.cookie) {
      const cookie = await collectCookiesForUrl(hold.finalUrl, pageOrigin, store);
      if (cookie) headers.cookie = cookie;
    }

    const capture: CapturePayload = {
      ...(hold.incognito && this.native.supports('download.draft') ? { incognito: true } : {}),
      capture_id: hold.captureId,
      browser_download_id: hold.browserDownloadId,
      source: {
        type: 'http',
        url: hold.finalUrl,
        method: req?.method ?? 'GET',
        headers,
        post_body_base64: req?.postBodyBase64 ?? null,
      },
      filename: hold.filename ? hold.filename.split(/[\\/]/).pop() ?? hold.filename : null,
      size_bytes: hold.sizeBytes,
      mime: hold.mime,
      tab_id: req && req.tabId >= 0 ? req.tabId : null,
      page_origin: pageOrigin,
      page_title: pageTitle,
      rules_rev: this.compiledRules.rev,
    };

    return capture;
  }

  private async executeTwoPhaseHandoff(hold: ActiveDownloadHold): Promise<void> {
    const { captureId, browserDownloadId: id } = hold;
    let complete = false;
    let prepareSent = false;
    let cancelIssued = false;
    let committed = false;
    let finished = false;
    try {
      const capture = await this.buildCapture(hold);
      prepareSent = true;
      const decision = await this.native.interceptDownload(capture);
      if (!decision.accepted) return;
      committed = decision.state === 'committed';
      prepareSent = !committed;
      const journal = {
        browser_download_id: id, created_ms: Date.now(), method: capture.source.method,
      };
      // Write intent before the irreversible operation. Keep Chrome history until confirmed.
      await upsertPendingHandoff(captureId, { ...journal, phase: 'canceling' });
      cancelIssued = true;
      await chrome.downloads.cancel(id);
      const [after] = await chrome.downloads.search({ id });
      if (after?.state === 'complete' || after?.state === 'in_progress') {
        complete = after.state === 'complete';
        cancelIssued = false;
        return;
      }
      await upsertPendingHandoff(captureId, { ...journal, phase: 'canceled' }).catch(() => {});
      const result = committed ? decision : await this.native.interceptCommit(captureId);
      committed = result.state === 'committed';
      if (!committed) return;
      await this.finishCommitted(id, captureId);
      finished = true;
      const taskId = result.task_id ?? decision.task_id;
      const filename = ('filename' in result && result.filename) || capture.filename || new URL(hold.finalUrl).pathname.split('/').pop() || 'PDM';
      if (!this.attached) await recordSentTask({ task_id: taskId, filename, sent_at_ms: Date.now() }).catch(() => {});
      const waiting = 'draft_id' in result && Boolean(result.draft_id);
      this.attached?.(capture.tab_id ?? -1, taskId, filename, waiting);
      this.onBadgeFlash?.();
      const settings = this.settings;
      if (settings.toast.otherSends) {
        this.onToast?.(capture.tab_id, { text: t(waiting ? 'waiting' : 'downloading'), filename, taskId });
      }
    } catch {
      // The durable phase, never the exception type, determines recovery.
    } finally {
      try { hold.suggest?.(); } catch { /* Chrome may have already closed the prompt. */ }
      if (!cancelIssued && !committed) {
        let aborted = !prepareSent;
        if (prepareSent) {
          await upsertPendingHandoff(captureId, { browser_download_id: id, created_ms: Date.now(), phase: 'abort_pending' }).catch(() => {});
          aborted = await this.native.interceptAbort(captureId).then(r => r.state === 'aborted').catch(() => false);
          if (!aborted) this.retryLater(2000);
        }
        try {
          if (!complete) await chrome.downloads.resume(id);
          if (aborted) await removePendingHandoff(captureId);
        } catch { /* Keep the pre-cancel journal until reconciliation. */ }
      }
      this.activeHolds.delete(id);
      if ((cancelIssued || committed) && !finished) this.retryLater(2000);
    }
  }
}
