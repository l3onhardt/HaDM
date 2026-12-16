import type { DaemonClient } from './daemonClient';
import type { Manifest, MediaPreferences, MediaResolution, MediaVariant, StartMediaResolutionRequest } from '../types/ipc';

export const defaultPreferences: MediaPreferences = {
  quality_preset: 'best', max_height: null, prefer_fps60: true, prefer_hdr: false,
  default_container: 'original', auto_download_preferred: false,
};

export function normalizeLink(input: string) {
  const value = input.trim();
  if (/^BV[a-z0-9]{10}$/i.test(value)) return 'https://www.bilibili.com/video/' + value;
  if (/^(?:www\.|m\.)?(?:b23\.tv|bilibili\.com|youtube\.com|youtu\.be)\//i.test(value)) return 'https://' + value;
  return value.replace(/^magnet:/i, 'magnet:');
}

export function videoSite(host: string) {
  const domain = host.toLowerCase().replace(/\.$/, '');
  if (/(^|\.)(youtube\.com|youtube-nocookie\.com|youtu\.be)$/.test(domain)) return 'YouTube';
  if (/(^|\.)(bilibili\.com|b23\.tv|bili2233\.cn|bilibili\.tv)$/.test(domain)) return 'bili';
  if (/(^|\.)(vimeo\.com|tiktok\.com|douyin\.com|dailymotion\.com|twitch\.tv)$/.test(domain)) return domain.replace(/^www\./, '');
  return null;
}

export function linkKind(input: string) {
  const url = normalizeLink(input);
  if (/\s/.test(url)) return null;
  if (/^magnet:\?(?:[^&]*&)*xt=urn:bt(?:ih|mh):[a-z0-9]+(?:&|$)/i.test(url)) return 'magnet';
  if (!/^https?:\/\//i.test(url) || !URL.canParse(url)) return null;
  const { hostname, pathname } = new URL(url);
  if (videoSite(hostname)) return 'page';
  if (/\.torrent$/i.test(pathname)) return 'torrent';
  if (/\.(m3u8|mpd)$/i.test(pathname)) return 'manifest';
  return 'http';
}

export type ExtractedLink = { url: string; kind: NonNullable<ReturnType<typeof linkKind>> };

function trimLink(token: string) {
  // Drop only unmatched closing delimiters, keeping e.g. /Album_(live) and ?tag[]=x.
  const balance: Record<string, number> = { ')': 0, ']': 0, '}': 0 };
  const closers: Record<string, string> = { '(': ')', '[': ']', '{': '}' };
  for (const char of token) {
    if (closers[char]) balance[closers[char]]++;
    else if (char in balance) balance[char]--;
  }
  let end = token.length;
  while (end) {
    const char = token[end - 1];
    if (balance[char] < 0) balance[char]++;
    else if (!/[.,;:!?'"*>]/.test(char)) break;
    end--;
  }
  return token.slice(0, end);
}

export function extractLinks(raw: string): ExtractedLink[] {
  const pattern = /(?:magnet:\?|https?:\/\/|(?<![\w.@/-])(?:www\.|m\.)?(?:b23\.tv|bilibili\.com|youtube\.com|youtu\.be)\/)[^\s<>"\x60，。！？；、（）【】“”‘’]+|\bBV[a-z0-9]{10}\b/gi;
  const seen = new Set<string>();
  const result: ExtractedLink[] = [];
  for (const [token] of raw.matchAll(pattern)) {
    const url = normalizeLink(trimLink(token));
    const kind = linkKind(url);
    if (!kind || seen.has(url)) continue;
    seen.add(url);
    result.push({ url, kind });
  }
  return result;
}

export function manifestVariants(manifest: Manifest): MediaVariant[] {
  return manifest.variants.flatMap(variant => {
    const track = manifest.tracks.find(item => item.id === variant.primary_id);
    if (!track || track.encryption === 'drm' || !variant.containers.length) return [];
    return [{
      id: variant.id, quality_label: track.label ?? track.id, width: track.width, height: track.height,
      fps: track.fps_milli ? Math.round(track.fps_milli / 1000) : null, hdr: !!track.hdr,
      codec: track.codec ?? '', container: variant.containers[0], estimated_bytes: variant.estimated_bytes,
      is_exact_size: false, has_audio: track.role !== 'video', audio_only: track.role === 'audio',
      audio_ids: variant.audio_ids, delivery_plan: manifest.protocol, format_selector: '',
    }];
  });
}

export function preferredVariant(variants: MediaVariant[], prefs: MediaPreferences) {
  const target = prefs.quality_preset === 'smart' ? 1080 : prefs.quality_preset === 'save' ? 720 : Infinity;
  const height = Math.min(target, prefs.max_height ?? Infinity);
  const video = variants.filter(v => !v.audio_only);
  const eligible = video.filter(v => (v.height ?? 0) <= height);
  const rank = (v: MediaVariant) => Number(prefs.prefer_fps60 && (v.fps ?? 0) >= 59) + Number(prefs.prefer_hdr && v.hdr);
  const candidates = eligible.length ? eligible : video;
  candidates.sort((a, b) => {
    const delta = (b.height ?? 0) - (a.height ?? 0);
    return (eligible.length ? delta : -delta) || rank(b) - rank(a);
  });
  return candidates[0] ?? variants[0];
}

// One owner per window. Buffer events that beat the POST response and poll after missed WS frames.
export class ResolutionSession {
  private sequence = 0;
  private current?: MediaResolution;
  private pending = new Map<string, MediaResolution>();
  private timer?: number;
  private listener?: (value: MediaResolution) => void;

  constructor(private client: Pick<DaemonClient, 'startMediaResolution' | 'getMediaResolution' | 'cancelMediaResolution'>) {}

  cancel() {
    this.sequence++;
    window.clearTimeout(this.timer);
    this.listener = undefined;
    this.pending.clear();
    if (this.current) void this.client.cancelMediaResolution(this.current.resolution_id).catch(() => {});
    this.current = undefined;
  }

  update(value: MediaResolution) {
    if (!this.listener) return;
    if (!this.current) {
      const previous = this.pending.get(value.resolution_id);
      if (!previous || previous.revision < value.revision) this.pending.set(value.resolution_id, value);
      return;
    }
    if (value.resolution_id !== this.current.resolution_id || value.revision < this.current.revision ||
        (value.revision === this.current.revision && this.current.status !== 'resolving')) return;
    this.current = value;
    this.listener(value);
    if (value.status !== 'resolving') window.clearTimeout(this.timer);
  }

  async start(payload: StartMediaResolutionRequest, listener: (value: MediaResolution) => void, fail: (error: unknown) => void) {
    this.cancel();
    const sequence = this.sequence;
    this.listener = listener;
    try {
      const initial = await this.client.startMediaResolution(payload);
      const id = initial.resolution_id;
      if (sequence !== this.sequence) {
        void this.client.cancelMediaResolution(id).catch(() => {});
        return;
      }
      this.current = initial;
      listener(initial);
      const early = this.pending.get(id);
      this.pending.clear();
      if (early) this.update(early);
      let failures = 0;
      const poll = async () => {
        try {
          const value = await this.client.getMediaResolution(id);
          if (sequence !== this.sequence) return;
          failures = 0;
          this.update(value);
        } catch (error) {
          if (sequence !== this.sequence || this.current?.status !== 'resolving') return;
          if (++failures >= 3) { fail(error); return; }
        }
        if (this.current?.status === 'resolving') this.timer = window.setTimeout(poll, 1200);
      };
      if (this.current.status === 'resolving') this.timer = window.setTimeout(poll, 1200);
    } catch (error) {
      if (sequence === this.sequence) fail(error);
    }
  }
}
