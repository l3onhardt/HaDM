import type { MediaResolution, SessionView, ResolvedDownload, HttpHeaders } from '@/shared/types';
import { extractSpaVideoId } from '@/shared/media-extractors';
import { isHttpUrl, uuidv4 } from '@/shared/etld1';
import type { NativeClient } from './native-client';

interface Frame {
  tabId: number;
  frameId: number;
  url: string;
  generation: number;
  documentId?: string;
}
interface Session extends Frame {
  result?: MediaResolution;
  error?: string;
  cid?: string;
  fingerprint?: string;
  captured?: unknown;
  pending?: Promise<void>;
  refreshTimer?: ReturnType<typeof setTimeout>;
}
interface Saved extends Frame { resolution_id?: string; cid?: string }
const key = (frame: Pick<Frame, 'tabId' | 'frameId'>) => 'resolve.' + frame.tabId + '.' + frame.frameId;
export const rpcCode = (error: unknown) => (error as { code?: string })?.code ?? 'UPSTREAM_ERROR';

export class MediaSessions {
  private entries = new Map<string, Session>();
  private early = new Map<string, MediaResolution>();
  private canceled = new Set<string>();

  constructor(
    private native: Pick<NativeClient, 'resolveStart' | 'resolveCancel' | 'resolveStatus' | 'resolveDownload' | 'isConnected'>,
    private headers: (url: string, tabId: number) => Promise<HttpHeaders>,
    private changed: (tabId: number) => void,
  ) {}

  views(tabId: number): SessionView[] {
    return [...this.entries.values()].filter(s => s.tabId === tabId).map(s => ({
      tabId, frameId: s.frameId, url: s.url, generation: s.generation, cid: s.cid,
      result: s.result, error: s.error,
    }));
  }

  get(tabId: number, frameId: number) { return this.entries.get(key({ tabId, frameId })); }

  private persist(s: Session) {
    const saved: Saved = { tabId: s.tabId, frameId: s.frameId, url: s.url, generation: s.generation,
      documentId: s.documentId, resolution_id: s.result?.resolution_id, cid: s.cid };
    void chrome.storage.session.set({ [key(s)]: saved }).catch(() => {});
  }

  async restore() {
    const saved = await chrome.storage.session.get(null);
    for (const [k, value] of Object.entries(saved)) {
      if (!k.startsWith('resolve.') || this.entries.has(k)) continue;
      const { resolution_id, ...frame } = value as Saved;
      const result: MediaResolution | undefined = resolution_id ? {
        resolution_id, revision: 0, status: 'resolving', error: null, plan: null,
      } : undefined;
      this.entries.set(k, { ...frame, result });
    }
  }

  async reconnect() {
    for (const id of this.canceled) this.cancel(id);
    await Promise.all([...this.entries.values()].map(async s => {
      if (s.result) {
        try {
          this.update(await this.native.resolveStatus(s.result.resolution_id));
          return;
        } catch (error) {
          if (!/NOT_FOUND|EXPIRED|STALE/.test(rpcCode(error))) {
            this.scheduleRefresh(s);
            return;
          }
        }
      }
      if (this.get(s.tabId, s.frameId) === s) await this.start(s, true);
    }));
  }

  // Recover a missed terminal push without continuously polling a ready plan.
  private scheduleRefresh(s: Session) {
    clearTimeout(s.refreshTimer);
    if (s.result?.status !== 'resolving' || this.entries.get(key(s)) !== s) return;
    const id = s.result.resolution_id;
    s.refreshTimer = setTimeout(async () => {
      if (!this.native.isConnected() || this.entries.get(key(s)) !== s) return;
      try {
        this.update(await this.native.resolveStatus(id));
      } catch (error) {
        if (this.entries.get(key(s)) !== s || s.result?.status !== 'resolving') return;
        s.error = rpcCode(error);
        this.changed(s.tabId);
      }
    }, 5000);
  }

  private cancel(id: string) {
    this.canceled.add(id);
    void this.native.resolveCancel(id).then(() => this.canceled.delete(id)).catch(error => {
      if (/NOT_FOUND|EXPIRED/.test(rpcCode(error))) this.canceled.delete(id);
    });
  }

  clear(tabId: number, frameId?: number) {
    for (const [k, s] of this.entries) {
      if (s.tabId !== tabId || (frameId != null && frameId !== s.frameId)) continue;
      this.entries.delete(k);
      clearTimeout(s.refreshTimer);
      if (s.result) this.cancel(s.result.resolution_id);
      void chrome.storage.session.remove(k).catch(() => {});
    }
  }

  start(frame: Frame, retry = false, capture?: { data: unknown; fingerprint: string; cid?: string }): Promise<void> {
    if (!isHttpUrl(frame.url)) return Promise.resolve();
    const old = this.entries.get(key(frame));
    if (old && old.documentId === frame.documentId && old.generation > frame.generation) return Promise.resolve();
    const same = old && old.documentId === frame.documentId && old.generation === frame.generation &&
      (extractSpaVideoId(old.url) ?? old.url) === (extractSpaVideoId(frame.url) ?? frame.url);
    const richer = capture && old?.fingerprint !== capture.fingerprint;
    if (same && !richer && (!retry || old.pending)) return old.pending ?? Promise.resolve();
    clearTimeout(old?.refreshTimer);
    if (old?.result) this.cancel(old.result.resolution_id);
    const s: Session = {
      tabId: frame.tabId, frameId: frame.frameId, url: frame.url, documentId: frame.documentId,
      generation: frame.generation, cid: capture?.cid ?? (same ? old.cid : undefined),
      fingerprint: capture?.fingerprint ?? (same ? old.fingerprint : undefined),
      captured: capture?.data ?? (same ? old.captured : undefined),
    };
    this.entries.set(key(s), s);
    this.persist(s);
    this.changed(s.tabId);
    s.pending = this.begin(s, retry).finally(() => { s.pending = undefined; });
    return s.pending;
  }

  private async begin(s: Session, retry: boolean) {
    const current = () => this.entries.get(key(s)) === s;
    try {
      // The initial MAIN-world scan often supplies playinfo in the same frame.
      // Coalesce that capture with the page request before opening a native session.
      if (!s.captured && extractSpaVideoId(s.url)?.startsWith('bili:')) {
        await new Promise(resolve => setTimeout(resolve, 120));
        if (!current()) return;
      }
      const headers = await this.headers(s.url, s.tabId);
      const title = extractSpaVideoId(s.url)?.startsWith('bili:') ? await chrome.tabs?.get?.(s.tabId).then(tab => tab.title).catch(() => undefined) : undefined;
      if (!current()) return;
      if (!this.native.isConnected()) { s.error = 'DAEMON_UNREACHABLE'; return; }
      const result = await this.native.resolveStart({ url: s.url, headers, captured: retry ? undefined : s.captured, ...(title ? { page_title: title } : {}), ...(retry ? { force_refresh: true } : {}) });
      if (!current()) { this.cancel(result.resolution_id); return; }
      s.result = result;
      this.scheduleRefresh(s);
      this.persist(s);
      const early = this.early.get(result.resolution_id);
      this.early.delete(result.resolution_id);
      if (early && early.revision >= result.revision) this.update(early);
    } catch (error) {
      s.error = rpcCode(error);
    } finally {
      if (current()) this.changed(s.tabId);
    }
  }

  update(result: MediaResolution) {
    const s = [...this.entries.values()].find(x => x.result?.resolution_id === result.resolution_id);
    if (!s?.result) {
      if ([...this.entries.values()].some(x => x.pending)) {
        if (this.early.size >= 16) this.early.delete(this.early.keys().next().value!);
        const prev = this.early.get(result.resolution_id);
        if (!prev || prev.revision <= result.revision) this.early.set(result.resolution_id, result);
      }
      return;
    }
    if (result.revision < s.result.revision || (result.revision === s.result.revision &&
        s.result.status !== 'resolving' && result.status === 'resolving')) return;
    s.result = result;
    s.error = undefined;
    this.scheduleRefresh(s);
    this.changed(s.tabId);
  }

  async download(tabId: number, frameId: number | undefined, request: ResolvedDownload) {
    const view = this.views(tabId).find(s => (frameId == null || s.frameId === frameId) &&
      s.result?.resolution_id === request.resolution_id);
    const result = view?.result;
    const variant = result?.plan?.variants.find(v => v.id === request.variant_id);
    if (!variant || result?.status !== 'ready' || result.revision !== request.revision ||
        (request.audio_id && !variant.audio_ids.includes(request.audio_id))) {
      throw Object.assign(new Error(), { code: 'STALE_MEDIA' });
    }
    const submit = (choice: ResolvedDownload) => this.native.resolveDownload({ ...choice, start: true, request_id: choice.request_id ?? uuidv4() });
    if (!result.expires_ms || result.expires_ms > Date.now() + 2000) {
      try { return await submit(request); }
      catch (error) { if (!/NOT_FOUND|EXPIRED/.test(rpcCode(error))) throw error; }
    }
    const frame = this.get(tabId, view!.frameId)!;
    await this.start(frame, true);
    const fresh = this.get(tabId, frame.frameId);
    if (!fresh?.result || fresh.url !== frame.url) throw { code: fresh?.error ?? 'STALE_MEDIA' };
    const deadline = Date.now() + 50_000;
    while (fresh.result.status === 'resolving' && Date.now() < deadline) {
      await new Promise(resolve => setTimeout(resolve, 500));
      if (this.get(tabId, frame.frameId) !== fresh) throw { code: 'STALE_MEDIA' };
      this.update(await this.native.resolveStatus(fresh.result.resolution_id));
    }
    if (!fresh.result.plan?.variants.some(v => v.id === request.variant_id)) throw fresh.result.error ?? { code: 'STALE_MEDIA' };
    return submit({ ...request, resolution_id: fresh.result.resolution_id, revision: fresh.result.revision });
  }
}
