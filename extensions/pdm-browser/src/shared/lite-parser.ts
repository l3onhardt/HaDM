import type {
  ContainerFmt,
  DrmScheme,
  EncryptionKind,
  Manifest,
  Track,
  Variant,
} from '@/shared/types';

const ZERO_FINGERPRINT = '0'.repeat(64);

/** Parses HLS attribute list like BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2" */
function parseHlsAttrs(line: string): Record<string, string> {
  const out: Record<string, string> = {};
  const colon = line.indexOf(':');
  if (colon < 0) return out;
  const rest = line.slice(colon + 1);
  const re = /([A-Z0-9-]+)=("([^"]*)"|[^,]*)/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(rest)) !== null) {
    out[m[1]] = m[3] !== undefined ? m[3] : m[2].trim();
  }
  return out;
}

function detectDrmFromKeyLine(attrs: Record<string, string>): { enc: EncryptionKind; drm: DrmScheme | null } {
  const method = (attrs.METHOD ?? '').toUpperCase();
  const keyFormat = (attrs.KEYFORMAT ?? '').toLowerCase();
  if (!method || method === 'NONE') return { enc: 'none', drm: null };
  if (keyFormat.includes('com.apple.streamingkeydelivery')) return { enc: 'drm', drm: 'fairplay' };
  if (keyFormat.includes('edef8ba9-79d6-4ace-a3c8-27dcd51d21ed')) return { enc: 'drm', drm: 'widevine' };
  if (keyFormat.includes('9a04f079-9840-4286-ab92-e65be0885f95')) return { enc: 'drm', drm: 'playready' };
  if (method === 'AES-128') return { enc: 'aes128', drm: null };
  if (method.startsWith('SAMPLE-AES')) return { enc: 'drm', drm: 'sample_aes' };
  return { enc: 'unknown', drm: null };
}

function isHdrCodecOrRange(codecs: string | null, videoRange?: string): boolean {
  if (videoRange && (videoRange.toUpperCase() === 'PQ' || videoRange.toUpperCase() === 'HLG')) return true;
  if (!codecs) return false;
  const c = codecs.toLowerCase();
  return c.includes('dvhe') || c.includes('dvh1') || c.includes('hvc1.2.') || c.includes('hev1.2.') || c.includes('vp09.02');
}

function splitCodecs(codecsRaw: string | undefined): { video: string | null; audio: string | null } {
  if (!codecsRaw) return { video: null, audio: null };
  const parts = codecsRaw.split(',').map((s) => s.trim()).filter(Boolean);
  let video: string | null = null;
  let audio: string | null = null;
  for (const p of parts) {
    const l = p.toLowerCase();
    if (l.startsWith('mp4a') || l.startsWith('ac-3') || l.startsWith('ec-3') || l.startsWith('opus') || l.startsWith('flac') || l.startsWith('vorbis')) {
      if (!audio) audio = p;
    } else if (!video) {
      video = p;
    }
  }
  return { video, audio };
}

/** Client-side lite HLS parser (master + media playlists) for frame-0 pill/popover rendering. */
export function parseHlsLite(text: string, fingerprint = ZERO_FINGERPRINT): Manifest | null {
  const trimmed = text.replace(/^\uFEFF/, '').trimStart();
  if (!trimmed.startsWith('#EXTM3U')) return null;

  const lines = trimmed.split(/\r?\n/);
  const tracks: Track[] = [];
  const variants: Variant[] = [];
  const audioGroups = new Map<string, string[]>();

  let globalEnc: EncryptionKind = 'none';
  let globalDrm: DrmScheme | null = null;
  let isMaster = false;
  let isVod = false;
  let hasEndlist = false;
  let totalDurationSec = 0;
  let segmentCount = 0;

  let videoCount = 0;
  let audioIdx = 0;
  const usedVideoIds = new Set<string>();
  const variantAudioGroup = new Map<string, string>();

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].trim();
    if (!line) continue;

    if (line.startsWith('#EXT-X-KEY:') || line.startsWith('#EXT-X-SESSION-KEY:')) {
      const { enc, drm } = detectDrmFromKeyLine(parseHlsAttrs(line));
      if (enc === 'drm' || (enc === 'aes128' && globalEnc === 'none')) {
        globalEnc = enc;
        globalDrm = drm;
      }
    } else if (line.startsWith('#EXT-X-PLAYLIST-TYPE:')) {
      if (line.toUpperCase().includes('VOD')) isVod = true;
    } else if (line === '#EXT-X-ENDLIST') {
      hasEndlist = true;
    } else if (line.startsWith('#EXTINF:')) {
      const val = parseFloat(line.slice(8).split(',')[0] ?? '0');
      if (Number.isFinite(val) && val > 0) totalDurationSec += val;
      segmentCount++;
    } else if (line.startsWith('#EXT-X-MEDIA:')) {
      isMaster = true;
      const attrs = parseHlsAttrs(line);
      // Match pdm-media/src/hls.rs: only create separate audio tracks when URI is present & non-empty
      if ((attrs.TYPE ?? '').toUpperCase() === 'AUDIO' && attrs.URI && attrs.URI.trim().length > 0) {
        const id = `a${++audioIdx}`;
        const groupId = attrs['GROUP-ID'] ?? 'default';
        tracks.push({
          id,
          role: 'audio',
          label: attrs.NAME ?? attrs.LANGUAGE ?? 'Audio',
          codec: 'mp4a.40.2',
          language: attrs.LANGUAGE ?? null,
          width: null,
          height: null,
          fps_milli: null,
          hdr: false,
          bitrate_bps: null,
          estimated_bytes: null,
          encryption: globalEnc,
          drm_scheme: globalDrm,
          segment_count: null,
        });
        const list = audioGroups.get(groupId) ?? [];
        list.push(id);
        audioGroups.set(groupId, list);
      }
    } else if (line.startsWith('#EXT-X-STREAM-INF:')) {
      isMaster = true;
      const attrs = parseHlsAttrs(line);
      const bw = parseInt(attrs['AVERAGE-BANDWIDTH'] ?? attrs.BANDWIDTH ?? '', 10);
      const res = (attrs.RESOLUTION ?? '').split('x');
      const width = res.length === 2 ? parseInt(res[0], 10) || null : null;
      const height = res.length === 2 ? parseInt(res[1], 10) || null : null;
      const fpsVal = parseFloat(attrs['FRAME-RATE'] ?? '');
      const fpsMilli = Number.isFinite(fpsVal) && fpsVal > 0 ? Math.round(fpsVal * 1000) : null;
      const { video, audio } = splitCodecs(attrs.CODECS);
      const audioGroup = attrs.AUDIO;
      const audioIds = audioGroup ? audioGroups.get(audioGroup) ?? [] : [];
      const isAudioOnly = width == null && height == null && !video && Boolean(audio);

      // Match pdm-media/src/hls.rs track IDs 1-to-1: v{height}p (or v{height}p_{n} on dup), else v{n}; audio -> a{n}
      let id: string;
      if (isAudioOnly) {
        id = `a${++audioIdx}`;
      } else {
        videoCount++;
        if (height != null) {
          const candidate = `v${height}p`;
          id = usedVideoIds.has(candidate) ? `v${height}p_${videoCount}` : candidate;
        } else {
          id = `v${videoCount}`;
        }
        usedVideoIds.add(id);
      }

      tracks.push({
        id,
        role: isAudioOnly ? 'audio' : audioIds.length > 0 ? 'video' : 'muxed',
        label: height ? `${Math.min(width ?? height, height)}p` : isAudioOnly ? 'Audio' : null,
        codec: isAudioOnly ? audio : video ?? attrs.CODECS ?? null,
        language: null,
        width,
        height,
        fps_milli: fpsMilli,
        hdr: isHdrCodecOrRange(attrs.CODECS ?? null, attrs['VIDEO-RANGE']),
        bitrate_bps: Number.isFinite(bw) && bw > 0 ? bw : null,
        estimated_bytes: null,
        encryption: globalEnc,
        drm_scheme: globalDrm,
        segment_count: null,
      });

      const containers: ContainerFmt[] = isAudioOnly ? ['m4a', 'original'] : ['mp4', 'mkv'];
      const varId = `var_${id}`;
      if (!isAudioOnly && audioGroup) {
        variantAudioGroup.set(varId, audioGroup);
      }
      variants.push({
        id: varId,
        primary_id: id,
        audio_ids: isAudioOnly ? [] : audioIds,
        containers,
        estimated_bytes: null,
      });
    }
  }

  // Re-attach audio groups declared AFTER #EXT-X-STREAM-INF (valid in RFC 8216), strictly matching AUDIO group-id
  if (isMaster && audioGroups.size > 0) {
    const firstAudioIds = Array.from(audioGroups.values())[0] ?? [];
    for (const v of variants) {
      const tr = tracks.find((t) => t.id === v.primary_id);
      const grp = variantAudioGroup.get(v.id);
      const grpAudio = grp ? audioGroups.get(grp) ?? [] : [];
      if (tr && tr.role !== 'audio' && v.audio_ids.length === 0 && grpAudio.length > 0) {
        v.audio_ids = grpAudio;
        tr.role = 'video';
      }
    }
    // Also expose an audio-only variant for the first audio track if none exists
    if (!variants.some((v) => tracks.find((t) => t.id === v.primary_id)?.role === 'audio') && firstAudioIds[0]) {
      variants.push({
        id: `var_${firstAudioIds[0]}`,
        primary_id: firstAudioIds[0],
        audio_ids: [],
        containers: ['m4a'],
        estimated_bytes: null,
      });
    }
  }

  // Apply global DRM discovered later in the playlist
  if (globalEnc !== 'none') {
    for (const t of tracks) {
      if (t.encryption === 'none') {
        t.encryption = globalEnc;
        t.drm_scheme = globalDrm;
      }
    }
  }

  if (!isMaster) {
    const durationMs = totalDurationSec > 0 ? Math.round(totalDurationSec * 1000) : null;
    const isLive = !isVod && !hasEndlist && segmentCount > 0;
    const id = 'v1';
    tracks.push({
      id,
      role: 'muxed',
      label: null,
      codec: null,
      language: null,
      width: null,
      height: null,
      fps_milli: null,
      hdr: false,
      bitrate_bps: null,
      estimated_bytes: null,
      encryption: globalEnc,
      drm_scheme: globalDrm,
      segment_count: segmentCount > 0 ? segmentCount : null,
    });
    variants.push({
      id: 'var_v1',
      primary_id: id,
      audio_ids: [],
      containers: ['mp4', 'mkv'],
      estimated_bytes: null,
    });
    return {
      protocol: 'hls',
      is_live: isLive,
      duration_ms: durationMs,
      fingerprint,
      tracks,
      variants,
    };
  }

  return {
    protocol: 'hls',
    is_live: false,
    duration_ms: null,
    fingerprint,
    tracks,
    variants,
  };
}

/** Parses ISO-8601 duration strings like PT1H10M34.5S -> milliseconds. */
export function parseIsoDurationMs(raw: string | null | undefined): number | null {
  if (!raw) return null;
  const m = /^P(?:(\d+)D)?(?:T(?:(\d+)H)?(?:(\d+)M)?(?:(\d+(?:\.\d+)?)S)?)?$/i.exec(raw.trim());
  if (!m) return null;
  const days = parseInt(m[1] ?? '0', 10);
  const hours = parseInt(m[2] ?? '0', 10);
  const mins = parseInt(m[3] ?? '0', 10);
  const secs = parseFloat(m[4] ?? '0');
  const totalMs = Math.round((((days * 24 + hours) * 60 + mins) * 60 + secs) * 1000);
  return totalMs > 0 ? totalMs : null;
}

function xmlAttr(tag: string, name: string): string | null {
  const re = new RegExp(`\\b${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)')`, 'i');
  const m = re.exec(tag);
  return m ? (m[1] ?? m[2] ?? null) : null;
}

function parseFrameRateMilli(raw: string | null): number | null {
  if (!raw) return null;
  if (raw.includes('/')) {
    const [num, den] = raw.split('/').map(Number);
    if (Number.isFinite(num) && Number.isFinite(den) && den > 0) {
      return Math.round((num / den) * 1000);
    }
    return null;
  }
  const v = parseFloat(raw);
  return Number.isFinite(v) && v > 0 ? Math.round(v * 1000) : null;
}

function detectDashDrm(block: string): { enc: EncryptionKind; drm: DrmScheme | null } {
  const cpTags = block.match(/<ContentProtection\b[^>]*>/gi);
  if (!cpTags || cpTags.length === 0) return { enc: 'none', drm: null };
  let drm: DrmScheme = 'unknown';
  for (const tag of cpTags) {
    const uri = (xmlAttr(tag, 'schemeIdUri') ?? '').toLowerCase();
    if (uri.includes('edef8ba9-79d6-4ace-a3c8-27dcd51d21ed')) return { enc: 'drm', drm: 'widevine' };
    if (uri.includes('9a04f079-9840-4286-ab92-e65be0885f95')) drm = 'playready';
    else if (uri.includes('com.apple.fps')) drm = 'fairplay';
  }
  return { enc: 'drm', drm };
}

/** Client-side lite MPEG-DASH parser (regex-based so it works inside MV3 Service Worker without DOMParser). */
export function parseDashLite(text: string, fingerprint = ZERO_FINGERPRINT): Manifest | null {
  const mpdOpen = /<MPD\b[^>]*>/i.exec(text);
  if (!mpdOpen) return null;

  const isLive = (xmlAttr(mpdOpen[0], 'type') ?? '').toLowerCase() === 'dynamic';
  const durationMs = parseIsoDurationMs(xmlAttr(mpdOpen[0], 'mediaPresentationDuration'));

  const tracks: Track[] = [];
  const videoTrackIds: string[] = [];
  const audioTrackIds: string[] = [];

  const adaptRe = /<AdaptationSet\b([^>]*)>([\s\S]*?)<\/AdaptationSet>/gi;
  let adaptMatch: RegExpExecArray | null;
  let idx = 0;

  while ((adaptMatch = adaptRe.exec(text)) !== null) {
    const adaptTag = adaptMatch[1] ?? '';
    const adaptBody = adaptMatch[2] ?? '';
    const adaptMime = (xmlAttr(adaptTag, 'mimeType') ?? '').toLowerCase();
    const adaptContentType = (xmlAttr(adaptTag, 'contentType') ?? '').toLowerCase();
    const adaptLang = xmlAttr(adaptTag, 'lang');
    const adaptFps = parseFrameRateMilli(xmlAttr(adaptTag, 'frameRate'));
    const adaptDrm = detectDashDrm(adaptBody.split(/<Representation\b/i)[0] ?? '');

    if (adaptContentType === 'text' || adaptMime.startsWith('text/') || adaptMime.includes('ttml') || adaptMime.includes('vtt')) {
      continue;
    }

    const repRe = /<Representation\b([^>]*)(?:\/>|>([\s\S]*?)<\/Representation>)/gi;
    let repMatch: RegExpExecArray | null;
    while ((repMatch = repRe.exec(adaptBody)) !== null) {
      const repTag = repMatch[1] ?? '';
      const repBody = repMatch[2] ?? '';
      const mime = (xmlAttr(repTag, 'mimeType') ?? adaptMime).toLowerCase();
      const codecs = xmlAttr(repTag, 'codecs') ?? xmlAttr(adaptTag, 'codecs');
      const bw = parseInt(xmlAttr(repTag, 'bandwidth') ?? '', 10) || null;
      const width = parseInt(xmlAttr(repTag, 'width') ?? xmlAttr(adaptTag, 'width') ?? '', 10) || null;
      const height = parseInt(xmlAttr(repTag, 'height') ?? xmlAttr(adaptTag, 'height') ?? '', 10) || null;
      const fpsMilli = parseFrameRateMilli(xmlAttr(repTag, 'frameRate')) ?? adaptFps;
      const repDrm = detectDashDrm(repBody);
      const enc = repDrm.enc !== 'none' ? repDrm.enc : adaptDrm.enc;
      const drm = repDrm.drm ?? adaptDrm.drm;

      const isAudio =
        adaptContentType === 'audio' ||
        mime.startsWith('audio/') ||
        (!mime.startsWith('video/') && width == null && height == null);
      const id = xmlAttr(repTag, 'id') ?? `${isAudio ? 'a' : 'v'}${++idx}`;
      const estBytes = bw && durationMs ? Math.round((bw * durationMs) / 8_000) : null;

      tracks.push({
        id,
        role: isAudio ? 'audio' : 'video',
        label: isAudio ? adaptLang ?? 'Audio' : height ? `${Math.min(width ?? height, height)}p` : null,
        codec: codecs,
        language: adaptLang,
        width: isAudio ? null : width,
        height: isAudio ? null : height,
        fps_milli: isAudio ? null : fpsMilli,
        hdr: isHdrCodecOrRange(codecs),
        bitrate_bps: bw,
        estimated_bytes: estBytes,
        encryption: enc,
        drm_scheme: drm,
        segment_count: null,
      });

      if (isAudio) audioTrackIds.push(id);
      else videoTrackIds.push(id);
    }
  }

  const variants: Variant[] = [];
  for (const vid of videoTrackIds) {
    const vt = tracks.find((t) => t.id === vid)!;
    const isWebm = (vt.codec ?? '').toLowerCase().startsWith('vp') || (vt.codec ?? '').toLowerCase().startsWith('av01');
    const containers: ContainerFmt[] = isWebm ? ['mkv', 'mp4'] : ['mp4', 'mkv'];
    variants.push({
      id: `var_${vid}`,
      primary_id: vid,
      audio_ids: audioTrackIds,
      containers,
      estimated_bytes: vt.estimated_bytes,
    });
  }
  for (const aid of audioTrackIds) {
    const at = tracks.find((t) => t.id === aid)!;
    const isOpus = (at.codec ?? '').toLowerCase().includes('opus');
    variants.push({
      id: `var_${aid}`,
      primary_id: aid,
      audio_ids: [],
      containers: isOpus ? ['webm', 'm4a'] : ['m4a'],
      estimated_bytes: at.estimated_bytes,
    });
  }

  return {
    protocol: 'dash',
    is_live: isLive,
    duration_ms: durationMs,
    fingerprint,
    tracks,
    variants,
  };
}

/** Auto-detects HLS or DASH manifest body and runs the lite parser. */
export function parseManifestLite(text: string, protocolHint?: 'hls' | 'dash', fingerprint = ZERO_FINGERPRINT): Manifest | null {
  if (!text) return null;
  if (protocolHint === 'hls') return parseHlsLite(text, fingerprint);
  if (protocolHint === 'dash') return parseDashLite(text, fingerprint);
  const head = text.slice(0, 1024).trimStart();
  if (head.startsWith('#EXTM3U')) return parseHlsLite(text, fingerprint);
  if (/<MPD\b/i.test(head)) return parseDashLite(text, fingerprint);
  return null;
}

/** Synthesizes a single-track Manifest for progressive direct video/audio streams. */
export function buildProgressiveManifest(opts: {
  url: string;
  mime: string | null;
  sizeBytes: number | null;
  durationMs?: number | null;
  drmScheme?: DrmScheme | null;
  fingerprint?: string;
}): Manifest {
  const lowerMime = (opts.mime ?? '').toLowerCase();
  const isAudio = lowerMime.startsWith('audio/');
  let container: ContainerFmt = 'original';
  if (lowerMime.includes('mp4')) container = isAudio ? 'm4a' : 'mp4';
  else if (lowerMime.includes('webm')) container = 'webm';
  else if (lowerMime.includes('matroska')) container = 'mkv';

  const track: Track = {
    id: 'p1',
    role: isAudio ? 'audio' : 'muxed',
    label: null,
    codec: null,
    language: null,
    width: null,
    height: null,
    fps_milli: null,
    hdr: false,
    bitrate_bps: null,
    estimated_bytes: opts.sizeBytes,
    encryption: opts.drmScheme ? 'drm' : 'none',
    drm_scheme: opts.drmScheme ?? null,
    segment_count: 1,
  };

  return {
    protocol: 'progressive',
    is_live: false,
    duration_ms: opts.durationMs ?? null,
    fingerprint: opts.fingerprint ?? ZERO_FINGERPRINT,
    tracks: [track],
    variants: [
      {
        id: 'var_p1',
        primary_id: 'p1',
        audio_ids: [],
        containers: [container],
        estimated_bytes: opts.sizeBytes,
      },
    ],
  };
}
