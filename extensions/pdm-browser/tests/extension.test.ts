import { describe, expect, it } from 'vitest';
import { FRAME_LIMITS } from '@/config/defaults';
import {
  computeMediaKey,
  extractEtld1,
  extractExtension,
  isMagnetUri,
  normalizeMediaUrl,
  sanitizePageTitle,
} from '@/shared/etld1';
import {
  buildSortedTiers,
  formatBytes,
  normalizeCodec,
  resolutionBadge,
} from '@/shared/format';
import { parseDashLite, parseHlsLite, parseIsoDurationMs } from '@/shared/lite-parser';
import {
  compileInterceptionRules,
  DEFAULT_INTERCEPTION_RULES,
  evaluateInterception,
} from '@/shared/rules';
import { classifyDisconnectError, NativeClient, prepareOutgoingFrame } from '@/background/native-client';
import { parseContentDispositionFilename, sanitizeRequestHeaders } from '@/background/sniffer';

describe('eTLD+1, URL normalization & sanitization', () => {
  it('extracts multi-part public suffixes accurately', () => {
    expect(extractEtld1('https://www.youtube.com/watch?v=123')).toBe('youtube.com');
    expect(extractEtld1('https://news.bbc.co.uk/video')).toBe('bbc.co.uk');
    expect(extractEtld1('cdn.static.example.com.cn')).toBe('example.com.cn');
    expect(extractEtld1('127.0.0.1')).toBe('127.0.0.1');
  });

  it('strips volatile signing params for stable media_key deduplication', () => {
    const a = normalizeMediaUrl('https://CDN.Example.com/video/master.m3u8?id=42&expires=111&sig=abc&X-Amz-Signature=dead#frag');
    const b = normalizeMediaUrl('https://cdn.example.com/video/master.m3u8?token=zzz&id=42&hdnts=exp=999');
    expect(a).toBe(b);
    expect(computeMediaKey('hls', a, 'https://example.com')).toBe(
      computeMediaKey('hls', b, 'https://example.com')
    );
  });

  it('sanitizes page_title by removing BiDi overrides, controls, and unread counters', () => {
    expect(sanitizePageTitle('(3) ▶ Big\u202EBuck\x07 Bunny  ')).toBe('BigBuck Bunny');
    expect(sanitizePageTitle('a'.repeat(800)).length).toBe(FRAME_LIMITS.PAGE_TITLE_MAX_CHARS);
  });

  it('extracts file extensions cleanly', () => {
    expect(extractExtension('https://cdn.example.com/files/ubuntu-24.04.iso?sig=1')).toBe('iso');
    expect(extractExtension('archive.tar.gz')).toBe('gz');
    expect(extractExtension('noext')).toBe('');
  });
});

describe('Lite HLS & DASH parser', () => {
  it('parses HLS master playlist with separate audio, HDR, and AES-128', () => {
    const m3u8 = `#EXTM3U
#EXT-X-SESSION-KEY:METHOD=AES-128,URI="https://example.com/key"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="English",LANGUAGE="en",URI="audio_en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Japanese",LANGUAGE="ja",URI="audio_ja.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=12000000,RESOLUTION=3840x2160,FRAME-RATE=60,CODECS="hvc1.2.4.L153.B0,mp4a.40.2",VIDEO-RANGE=PQ,AUDIO="aud"
4k_hdr.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,FRAME-RATE=30,CODECS="avc1.640028,mp4a.40.2",AUDIO="aud"
1080p.m3u8
`;
    const manifest = parseHlsLite(m3u8);
    expect(manifest).not.toBeNull();
    expect(manifest!.protocol).toBe('hls');
    expect(manifest!.tracks.filter((t) => t.role === 'audio')).toHaveLength(2);
    const v4k = manifest!.tracks.find((t) => t.height === 2160)!;
    expect(v4k.hdr).toBe(true);
    expect(v4k.fps_milli).toBe(60000);
    expect(v4k.encryption).toBe('aes128');

    const sortedSdrFirst = buildSortedTiers(manifest!, { preferHdr: false });
    expect(sortedSdrFirst.primary[0].badge).toBe('4K');
    expect(sortedSdrFirst.primary[0].muxNote).toBe('Auto-Mux');
    expect(sortedSdrFirst.audioTracks).toHaveLength(2);
  });

  it('detects FairPlay / Sample-AES DRM in HLS', () => {
    const m3u8 = `#EXTM3U
#EXT-X-KEY:METHOD=SAMPLE-AES,KEYFORMAT="com.apple.streamingkeydelivery",URI="skd://123"
#EXTINF:6.0,
seg1.ts
#EXT-X-ENDLIST`;
    const manifest = parseHlsLite(m3u8)!;
    expect(manifest.tracks[0].encryption).toBe('drm');
    expect(manifest.tracks[0].drm_scheme).toBe('fairplay');
    expect(manifest.is_live).toBe(false);
    expect(manifest.duration_ms).toBe(6000);
  });

  it('parses MPEG-DASH MPD with Widevine ContentProtection and ISO duration', () => {
    const mpd = `<?xml version="1.0"?>
<MPD type="static" mediaPresentationDuration="PT10M34S">
  <Period>
    <AdaptationSet mimeType="video/mp4" contentType="video">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/>
      <Representation id="v1" bandwidth="8000000" width="1920" height="1080" codecs="avc1.640028"/>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" contentType="audio" lang="en">
      <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>`;
    expect(parseIsoDurationMs('PT10M34S')).toBe(634_000);
    const manifest = parseDashLite(mpd)!;
    expect(manifest.protocol).toBe('dash');
    expect(manifest.duration_ms).toBe(634_000);
    const v1 = manifest.tracks.find((t) => t.id === 'v1')!;
    expect(v1.encryption).toBe('drm');
    expect(v1.drm_scheme).toBe('widevine');
    expect(v1.estimated_bytes).toBeGreaterThan(600_000_000);
  });
});

describe('Formatting & best-first sorting', () => {
  it('keys resolution badge on short side for vertical videos', () => {
    expect(resolutionBadge(1080, 1920).badge).toBe('1080p');
    expect(resolutionBadge(3840, 2160).badge).toBe('4K');
    expect(normalizeCodec('avc1.640028')).toBe('H.264');
    expect(normalizeCodec('av01.0.08M.08')).toBe('AV1');
    expect(formatBytes(2_140_000_000, true)).toBe('≈ 2.14 GB');
  });
});

describe('<1 ms Local Interception Rule Matrix (§4.2)', () => {
  const compiled = compileInterceptionRules(1, DEFAULT_INTERCEPTION_RULES);
  const base = {
    url: 'https://releases.ubuntu.com/24.04/ubuntu-24.04.iso',
    filename: 'ubuntu-24.04.iso',
    mime: 'application/octet-stream',
    sizeBytes: 5_000_000,
    daemonConnected: true,
    explicitlyQuit: false,
    compiled,
    localPause: null,
    siteOverride: null,
  };

  it('intercepts matching capture extension when daemon is connected', () => {
    const res = evaluateInterception(base);
    expect(res.action).toBe('intercept');
  });

  it('skips with zero flicker when Alt bypass gesture is present (Q-08)', () => {
    const res = evaluateInterception({ ...base, altBypass: true });
    expect(res).toEqual({ action: 'skip', reason: 'alt_bypass' });
  });

  it('captures small or unlisted files when Shift+Alt force gesture is present (Q-09)', () => {
    const res = evaluateInterception({
      ...base,
      url: 'https://example.com/report.csv',
      filename: 'report.csv',
      sizeBytes: 1024,
      shiftAltForce: true,
    });
    expect(res).toEqual({ action: 'intercept', reason: 'shift_alt_force' });
  });

  it('blocks loopback/private SSRF targets even with Shift+Alt', () => {
    const res = evaluateInterception({
      ...base,
      url: 'http://127.0.0.1:8080/secret.zip',
      shiftAltForce: true,
    });
    expect(res).toEqual({ action: 'skip', reason: 'ssrf_private' });
  });

  it('blocks built-in exclusions (Widevine CDM, Overleaf, Windows Update) and audio chimes', () => {
    expect(
      evaluateInterception({ ...base, url: 'https://dl.google.com/widevine-cdm/4.10.zip' }).action
    ).toBe('skip');
    expect(
      evaluateInterception({ ...base, url: 'https://compiles.overleaf.com/project/abc/output/out.pdf', filename: 'out.pdf', isAttachment: true }).action
    ).toBe('skip');
    expect(
      evaluateInterception({
        ...base,
        url: 'https://cdn.example.com/notify.mp3',
        filename: 'notify.mp3',
        mime: 'audio/mpeg',
        sizeBytes: 50_000,
        isAttachment: false,
      }).reason
    ).toBe('audio_chime');
  });

  it('skips Sec-Fetch-Dest: empty without trusted gesture', () => {
    const res = evaluateInterception({
      ...base,
      secFetchDest: 'empty',
      hasTrustedGesture: false,
      isManifest: false,
    });
    expect(res).toEqual({ action: 'skip', reason: 'sec_fetch_empty' });
  });
});

describe('Native Messaging Asymmetric Caps & Header Sanitization (D9, Q-06)', () => {
  it('drops manifest_body to null when exceeding 384 KiB cap', () => {
    const oversized = 'A'.repeat(FRAME_LIMITS.MANIFEST_BODY_MAX_CHARS + 10);
    const frame = prepareOutgoingFrame({
      id: '12345678-1234-4234-8234-123456789abc',
      type: 'media.probe',
      version: 1,
      payload: {
        source: { type: 'http', url: 'https://example.com/master.m3u8' },
        manifest_body: oversized,
      },
    });
    expect(frame.payload.manifest_body).toBeNull();
  });

  it('preserves manifest_body at or under 384 KiB', () => {
    const valid = '#EXTM3U\n#EXTINF:6,\nseg.ts\n';
    const frame = prepareOutgoingFrame({
      id: '12345678-1234-4234-8234-123456789abc',
      type: 'media.probe',
      version: 1,
      payload: {
        source: { type: 'http', url: 'https://example.com/master.m3u8' },
        manifest_body: valid,
      },
    });
    expect(frame.payload.manifest_body).toBe(valid);
  });

  it('maps Chrome disconnect errors to structured status codes', () => {
    expect(classifyDisconnectError('Specified native messaging host not found.')).toEqual({
      status: 'host_not_found',
      code: 'HOST_NOT_FOUND',
    });
    expect(classifyDisconnectError('Access to the specified native messaging host is forbidden.')).toEqual({
      status: 'host_forbidden',
      code: 'HOST_FORBIDDEN',
    });
  });

  it('sanitizes request headers preserving content-type and dropping hop-by-hop', () => {
    const { headers, secFetchDest } = sanitizeRequestHeaders([
      { name: 'Content-Type', value: 'application/x-www-form-urlencoded' },
      { name: 'Referer', value: 'https://example.com/page' },
      { name: 'Range', value: 'bytes=0-100' },
      { name: 'Host', value: 'cdn.example.com' },
      { name: 'Sec-Fetch-Dest', value: 'video' },
    ]);
    expect(headers['content-type']).toBe('application/x-www-form-urlencoded');
    expect(headers.referer).toBe('https://example.com/page');
    expect((headers as Record<string, string>).range).toBeUndefined();
    expect((headers as Record<string, string>).host).toBeUndefined();
    expect(secFetchDest).toBe('video');
  });

  it('decodes RFC 5987 filename*= UTF-8 Content-Disposition', () => {
    const parsed = parseContentDispositionFilename(`attachment; filename="fallback.pdf"; filename*=UTF-8''%E6%B5%8B%E8%AF%95.pdf`);
    expect(parsed.isAttachment).toBe(true);
    expect(parsed.filename).toBe('测试.pdf');
  });
});

describe('WCAG AA Contrast Audit (Q-11)', () => {
  function relLum(r: number, g: number, b: number): number {
    const lin = [r, g, b].map((c) => {
      const s = c / 255;
      return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * lin[0] + 0.7152 * lin[1] + 0.0722 * lin[2];
  }
  function contrast(c1: [number, number, number], c2: [number, number, number]): number {
    const l1 = relLum(...c1);
    const l2 = relLum(...c2);
    return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
  }
  function blend(fg: [number, number, number], alpha: number, bg: [number, number, number]): [number, number, number] {
    return [
      fg[0] * alpha + bg[0] * (1 - alpha),
      fg[1] * alpha + bg[1] * (1 - alpha),
      fg[2] * alpha + bg[2] * (1 - alpha),
    ];
  }

  it('meets >= 4.5:1 contrast for popover text over pure white video frame', () => {
    const white: [number, number, number] = [255, 255, 255];
    const glassOverWhite = blend([36, 36, 38], 0.78, white);
    const labelOverGlass = blend([255, 255, 255], 0.92, glassOverWhite);
    expect(contrast(labelOverGlass, glassOverWhite)).toBeGreaterThanOrEqual(4.5);
  });

  it('meets >= 4.5:1 contrast for white text on accent fill tokens', () => {
    expect(contrast([255, 255, 255], [0x0a, 0x74, 0xda])).toBeGreaterThanOrEqual(4.5);
    expect(contrast([255, 255, 255], [0x00, 0x71, 0xe3])).toBeGreaterThanOrEqual(4.5);
  });
});

describe('Magnet URI Validation', () => {
  it('validates magnet:? URIs cleanly', () => {
    expect(isMagnetUri('magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu')).toBe(true);
    expect(isMagnetUri('https://example.com/file.torrent')).toBe(false);
    expect(isMagnetUri('magnet:')).toBe(false);
    expect(isMagnetUri('javascript:alert(1)')).toBe(false);
  });
});

describe('NativeClient offline -> connected upgrade regression', () => {
  it('transitions from daemon_offline to connected on reused Native Messaging port', async () => {
    let msgListener: ((msg: unknown) => void) | null = null;
    let callCount = 0;

    const fakePort = {
      onMessage: { addListener: (fn: (m: unknown) => void) => { msgListener = fn; } },
      onDisconnect: { addListener: () => {} },
      postMessage: (frame: { id: string; type: string }) => {
        callCount++;
        const running = callCount >= 2;
        queueMicrotask(() => {
          msgListener?.({
            id: frame.id,
            type: `${frame.type}.result`,
            version: 1,
            payload: {
              running,
              daemon_version: running ? '0.1.0' : null,
              boot_id: running ? '12345678-1234-4234-8234-123456789abc' : null,
              rules: null,
            },
          });
        });
      },
      disconnect: () => {},
    };

    const g = globalThis as unknown as { chrome?: unknown };
    const prevChrome = g.chrome;
    g.chrome = {
      runtime: {
        connectNative: () => fakePort,
      },
      storage: {
        local: {
          get: async () => ({ profile_id: '12345678-1234-4234-8234-123456789abc' }),
          set: async () => {},
        },
      },
    };

    try {
      const client = new NativeClient();
      // First hello while pdm-daemon.exe is not running yet -> daemon_offline
      const w1 = await client.connect(false);
      expect(w1?.running).toBe(false);
      expect(client.getState().status).toBe('daemon_offline');

      // Second connect on popup open (reusing the SAME open Native Messaging port!) -> connected
      const w2 = await client.connect(true);
      expect(w2?.running).toBe(true);
      expect(client.getState().status).toBe('connected');
      expect(client.getState().daemonVersion).toBe('0.1.0');
    } finally {
      g.chrome = prevChrome;
    }
  });
});
