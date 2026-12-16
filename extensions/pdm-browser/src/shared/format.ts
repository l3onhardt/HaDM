import { SNIFFER_DEFAULTS } from '@/config/defaults';
import type {
  ContainerFmt,
  ExtensionSettings,
  Manifest,
  MediaProtocol,
  Track,
  Variant,
} from '@/shared/types';

/** Normalized display tier derived from a Manifest Variant + primary Track. */
export interface DisplayTier {
  variantId: string;
  primaryId: string;
  audioId: string | null;
  container: ContainerFmt;
  badge: string; // "4K", "1080p", "Audio", "Video"
  isAudioOnly: boolean;
  shortSide: number;
  fps: number | null;
  hdr: boolean;
  codecLabel: string;
  audioCodecLabel: string | null;
  protocol: MediaProtocol;
  muxNote: 'Auto-Mux' | 'Lossless Copy' | null;
  estimatedBytes: number | null;
  isExactSize: boolean;
  isLive: boolean;
  bitrateBps: number | null;
  downloadable: boolean;
  encryption: Track['encryption'];
  drmScheme: Track['drm_scheme'];
  label: string | null;
}

/** Resolution badge keyed on short side so vertical 1080x1920 shows 1080p (§2.8.2). */
export function resolutionBadge(width: number | null, height: number | null): { badge: string; shortSide: number } {
  const w = width ?? 0;
  const h = height ?? 0;
  const shortSide = w > 0 && h > 0 ? Math.min(w, h) : Math.max(w, h);
  if (shortSide >= 4320) return { badge: '8K', shortSide };
  if (shortSide >= 2160) return { badge: '4K', shortSide };
  if (shortSide >= 1440) return { badge: '2K', shortSide };
  if (shortSide >= 1080) return { badge: '1080p', shortSide };
  if (shortSide >= 720) return { badge: '720p', shortSide };
  if (shortSide >= 480) return { badge: '480p', shortSide };
  if (shortSide >= 360) return { badge: '360p', shortSide };
  if (shortSide > 0) return { badge: `${shortSide}p`, shortSide };
  return { badge: 'Video', shortSide: 0 };
}

/** Codec normalization (§2.8.2). */
export function normalizeCodec(raw: string | null | undefined): string {
  if (!raw) return '';
  const c = raw.trim().toLowerCase();
  if (c.startsWith('avc1') || c.startsWith('avc3') || c === 'h264' || c === 'h.264') return 'H.264';
  if (c.startsWith('hvc1') || c.startsWith('hev1') || c === 'hevc' || c === 'h265' || c === 'h.265') return 'HEVC';
  if (c.startsWith('av01') || c === 'av1') return 'AV1';
  if (c.startsWith('vp09') || c.startsWith('vp9')) return 'VP9';
  if (c.startsWith('vp08') || c.startsWith('vp8')) return 'VP8';
  if (c.startsWith('mp4a.40') || c === 'aac') return 'AAC';
  if (c === 'ac-3' || c === 'ac3') return 'AC-3';
  if (c === 'ec-3' || c === 'eac3') return 'E-AC-3';
  if (c.startsWith('opus')) return 'Opus';
  if (c.startsWith('vorbis')) return 'Vorbis';
  if (c.startsWith('mp3') || c === 'mp4a.69' || c === 'mp4a.6b') return 'MP3';
  if (c.startsWith('flac')) return 'FLAC';
  return raw.split('.')[0].toUpperCase();
}

/** SI byte size formatting (3 significant digits, synced with design-system.md §3.3). */
export function formatBytes(bytes: number | null | undefined, approx = false): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return 'Size unknown';
  const prefix = approx ? '≈ ' : '';
  if (bytes < 1_000) return `${prefix}${Math.round(bytes)} B`;
  const units = ['KB', 'MB', 'GB', 'TB'];
  let val = bytes / 1_000;
  let idx = 0;
  while (val >= 1_000 && idx < units.length - 1) {
    val /= 1_000;
    idx++;
  }
  const formatted = val >= 100 ? val.toFixed(0) : val >= 10 ? val.toFixed(1) : val.toFixed(2);
  return `${prefix}${formatted} ${units[idx]}`;
}

export function formatBitrate(bps: number | null | undefined): string {
  if (bps == null || !Number.isFinite(bps) || bps <= 0) return '';
  if (bps >= 1_000_000) {
    const mbps = bps / 1_000_000;
    return `${mbps >= 10 ? mbps.toFixed(0) : mbps.toFixed(1)} Mbps`;
  }
  return `${Math.round(bps / 1_000)} kbps`;
}

export function formatDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms <= 0) return '';
  const totalSec = Math.floor(ms / 1_000);
  const h = Math.floor(totalSec / 3_600);
  const m = Math.floor((totalSec % 3_600) / 60);
  const s = totalSec % 60;
  if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`;
  return `${m}:${String(s).padStart(2, '0')}`;
}

export function formatContainerLabel(fmt: ContainerFmt): string {
  switch (fmt) {
    case 'mp4': return 'MP4';
    case 'mkv': return 'MKV';
    case 'webm': return 'WebM';
    case 'm4a': return 'M4A';
    case 'original': return 'Direct';
  }
}

export function formatDrmScheme(scheme: Track['drm_scheme']): string {
  switch (scheme) {
    case 'widevine': return 'Widevine';
    case 'fairplay': return 'FairPlay';
    case 'playready': return 'PlayReady';
    case 'sample_aes': return 'Sample-AES';
    default: return 'DRM';
  }
}

function codecRank(codec: string, pref: ExtensionSettings['codecPreference']): number {
  const order =
    pref === 'efficiency'
      ? ['AV1', 'HEVC', 'VP9', 'H.264', 'VP8']
      : ['H.264', 'HEVC', 'VP9', 'AV1', 'VP8'];
  const idx = order.indexOf(codec);
  return idx === -1 ? order.length : idx;
}

function protocolRank(p: MediaProtocol): number {
  if (p === 'progressive') return 0;
  if (p === 'hls') return 1;
  return 2;
}

/** Builds and sorts DisplayTiers from a Manifest according to §2.8.3. */
export function buildSortedTiers(
  manifest: Manifest,
  opts: {
    selectedAudioId?: string | null;
    codecPreference?: ExtensionSettings['codecPreference'];
    preferHdr?: boolean;
    exactProgressiveBytes?: number | null;
  } = {}
): { primary: DisplayTier[]; alternates: DisplayTier[]; audioTracks: Track[] } {
  const codecPref = opts.codecPreference ?? 'compatibility';
  const preferHdr = opts.preferHdr ?? false;
  const trackMap = new Map<string, Track>();
  const audioTracks: Track[] = [];
  for (const t of manifest.tracks) {
    trackMap.set(t.id, t);
    if (t.role === 'audio') audioTracks.push(t);
  }

  const tiers: DisplayTier[] = [];
  const variants: Variant[] = manifest.variants.length
    ? manifest.variants
    : manifest.tracks.map((t) => ({
        id: t.id,
        primary_id: t.id,
        audio_ids: [],
        containers: [t.role === 'audio' ? 'm4a' : 'mp4'],
        estimated_bytes: t.estimated_bytes,
      }));

  for (const v of variants) {
    const primary = trackMap.get(v.primary_id);
    if (!primary) continue;
    const isAudioOnly = primary.role === 'audio';
    const chosenAudioId = isAudioOnly
      ? null
      : opts.selectedAudioId && v.audio_ids.includes(opts.selectedAudioId)
        ? opts.selectedAudioId
        : v.audio_ids[0] ?? null;
    const audioTrack = chosenAudioId ? trackMap.get(chosenAudioId) ?? null : null;
    if (primary.role === 'video' && !audioTrack) continue;

    const { badge, shortSide } = isAudioOnly
      ? { badge: 'Audio', shortSide: 0 }
      : resolutionBadge(primary.width, primary.height);
    const fps = primary.fps_milli ? Math.round(primary.fps_milli / 1000) : null;
    const hdr = Boolean(primary.hdr);
    const codecLabel = normalizeCodec(primary.codec);
    const audioCodecLabel = audioTrack ? normalizeCodec(audioTrack.codec) : null;
    const downloadable = primary.encryption !== 'drm' && (audioTrack ? audioTrack.encryption !== 'drm' : true);

    const container: ContainerFmt = v.containers[0] ?? (isAudioOnly ? 'm4a' : 'mp4');
    const muxNote: DisplayTier['muxNote'] =
      manifest.protocol === 'progressive'
        ? null
        : chosenAudioId
          ? 'Auto-Mux'
          : manifest.protocol === 'hls' && !isAudioOnly
            ? 'Lossless Copy'
            : null;

    const isExactSize = manifest.protocol === 'progressive' && opts.exactProgressiveBytes != null;
    const estBytes =
      isExactSize
        ? opts.exactProgressiveBytes!
        : v.estimated_bytes ??
          (primary.estimated_bytes != null
            ? primary.estimated_bytes + (audioTrack?.estimated_bytes ?? 0)
            : primary.bitrate_bps && manifest.duration_ms
              ? Math.round(((primary.bitrate_bps + (audioTrack?.bitrate_bps ?? 0)) * manifest.duration_ms) / 8_000)
              : null);

    tiers.push({
      variantId: v.id,
      primaryId: primary.id,
      audioId: chosenAudioId,
      container,
      badge,
      isAudioOnly,
      shortSide,
      fps,
      hdr,
      codecLabel,
      audioCodecLabel,
      protocol: manifest.protocol,
      muxNote,
      estimatedBytes: estBytes,
      isExactSize,
      isLive: manifest.is_live,
      bitrateBps: primary.bitrate_bps,
      downloadable,
      encryption: primary.encryption,
      drmScheme: primary.drm_scheme ?? audioTrack?.drm_scheme ?? null,
      label: primary.label ?? null,
    });
  }

  // Sort best-first per §2.8.3
  tiers.sort((a, b) => {
    if (a.downloadable !== b.downloadable) return a.downloadable ? -1 : 1;
    if (a.isAudioOnly !== b.isAudioOnly) return a.isAudioOnly ? 1 : -1;
    if (a.shortSide !== b.shortSide) return b.shortSide - a.shortSide;
    const aHighFps = (a.fps ?? 0) >= 50 ? 1 : 0;
    const bHighFps = (b.fps ?? 0) >= 50 ? 1 : 0;
    if (aHighFps !== bHighFps) return bHighFps - aHighFps;
    if (a.hdr !== b.hdr) return preferHdr ? (a.hdr ? -1 : 1) : (a.hdr ? 1 : -1);
    const cr = codecRank(a.codecLabel, codecPref) - codecRank(b.codecLabel, codecPref);
    if (cr !== 0) return cr;
    const br = (b.bitrateBps ?? 0) - (a.bitrateBps ?? 0);
    if (br !== 0) return br;
    return protocolRank(a.protocol) - protocolRank(b.protocol);
  });

  // Collapse tiers: best winner per (shortSideClass, fpsBucket, hdr, downloadable) + best audio-only, max 6 primary
  const seenKeys = new Set<string>();
  const primary: DisplayTier[] = [];
  const alternates: DisplayTier[] = [];

  for (const t of tiers) {
    const fpsBucket = (t.fps ?? 0) >= 50 ? 'hi' : 'std';
    const key = t.isAudioOnly
      ? `audio|${t.downloadable}`
      : `${t.badge}|${fpsBucket}|${t.hdr}|${t.downloadable}`;
    if (!seenKeys.has(key) && primary.length < SNIFFER_DEFAULTS.MAX_COLLAPSED_TIERS) {
      seenKeys.add(key);
      primary.push(t);
    } else {
      alternates.push(t);
    }
  }

  return { primary, alternates, audioTracks };
}

/** Middle-truncates a filename preserving extension (design-system.md / media-extension-ux.md §2.8.7). */
export function middleEllipsis(name: string, maxChars = 28): string {
  if (name.length <= maxChars) return name;
  const dot = name.lastIndexOf('.');
  const ext = dot > 0 && name.length - dot <= 8 ? name.slice(dot) : '';
  const budget = maxChars - ext.length - 1;
  if (budget <= 4) return `${name.slice(0, maxChars - 1)}…`;
  const head = Math.ceil(budget * 0.65);
  const tail = budget - head;
  return `${name.slice(0, head)}…${tail > 0 ? name.slice(name.length - ext.length - tail, name.length - ext.length) : ''}${ext}`;
}
