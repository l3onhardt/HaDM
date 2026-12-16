import { describe, expect, it } from 'vitest';
import { buildSortedTiers } from '@/shared/format';
import { parseHlsLite } from '@/shared/lite-parser';
import {
  buildPairedManifest,
  extractBilibiliPlayInfo,
  extractSpaVideoId,
  extractYouTubePlayerResponse,
  isYouTubeVideoPlaybackUrl,
  normalizeYouTubePlaybackUrl,
  parseContentRangeTotal,
} from '@/shared/media-extractors';
import { MediaSniffer } from '@/background/sniffer';
import { completeYouTubeTracks, computeSapisidHash, extractYouTubeVideoId, YouTubeResolver } from '@/background/youtube-resolver';

describe('YouTube ytInitialPlayerResponse & itag pairing', () => {
  it('extracts adaptiveFormats + muxed formats and pairs MP4->M4A and VP9->Opus automatically', () => {
    const mockPlayerResponse = {
      videoDetails: {
        videoId: 'dQw4w9WgXcQ',
        title: 'Lynnic — Una Mattina LIVE PERFORMANCE',
        lengthSeconds: '228',
      },
      streamingData: {
        formats: [
          {
            itag: 18,
            url: 'https://rr1---sn-abc.googlevideo.com/videoplayback?itag=18&clen=15000000&sig=ok&n=abc',
            mimeType: 'video/mp4; codecs="avc1.42001E, mp4a.40.2"',
            width: 640,
            height: 360,
            fps: 30,
            contentLength: '15000000',
          },
        ],
        adaptiveFormats: [
          {
            itag: 315,
            url: 'https://rr1---sn-abc.googlevideo.com/videoplayback?itag=315&clen=180000000&n=abc&pot=xyz&range=0-65535&ump=1',
            mimeType: 'video/webm; codecs="vp9"',
            width: 3840,
            height: 2160,
            fps: 60,
            bitrate: 14000000,
            contentLength: '180000000',
          },
          {
            itag: 137,
            url: 'https://rr1---sn-abc.googlevideo.com/videoplayback?itag=137&clen=65000000&n=abc&pot=xyz',
            mimeType: 'video/mp4; codecs="avc1.640028"',
            width: 1920,
            height: 1080,
            fps: 30,
            bitrate: 4200000,
            contentLength: '65000000',
          },
          {
            itag: 140,
            url: 'https://rr1---sn-abc.googlevideo.com/videoplayback?itag=140&clen=3600000&n=abc&pot=xyz',
            mimeType: 'audio/mp4; codecs="mp4a.40.2"',
            bitrate: 128000,
            contentLength: '3600000',
          },
          {
            itag: 251,
            url: 'https://rr1---sn-abc.googlevideo.com/videoplayback?itag=251&clen=4100000&n=abc&pot=xyz',
            mimeType: 'audio/webm; codecs="opus"',
            bitrate: 160000,
            contentLength: '4100000',
          },
        ],
      },
    };

    const extracted = extractYouTubePlayerResponse(mockPlayerResponse);
    expect(extracted.videoId).toBe('dQw4w9WgXcQ');
    expect(extracted.title).toBe('Lynnic — Una Mattina LIVE PERFORMANCE');
    expect(extracted.durationMs).toBe(228_000);
    expect(extracted.tracks).toHaveLength(5);

    // Stripped range & ump while keeping n & pot
    const t4k = extracted.tracks.find((t) => t.itag === 315)!;
    expect(t4k.url).not.toContain('range=');
    expect(t4k.url).not.toContain('ump=');
    expect(t4k.url).toContain('n=abc');
    expect(t4k.url).toContain('pot=xyz');

    const { manifest } = buildPairedManifest(extracted.tracks, {
      fingerprint: 'a'.repeat(64),
      durationMs: extracted.durationMs,
    });
    const sorted = buildSortedTiers(manifest);

    // 4K VP9 pairs with Opus (itag 251) into MKV Auto-Mux
    const tier4k = sorted.primary.find((t) => t.badge === '4K')!;
    expect(tier4k.audioId).toBe('yt_251');
    expect(tier4k.muxNote).toBe('Auto-Mux');
    expect(tier4k.estimatedBytes).toBe(184_100_000);

    // 1080p H.264 pairs with M4A AAC (itag 140) into MP4 Auto-Mux
    const tier1080 = sorted.primary.find((t) => t.badge === '1080p')!;
    expect(tier1080.audioId).toBe('yt_140');
    expect(tier1080.container).toBe('mp4');
    expect(tier1080.muxNote).toBe('Auto-Mux');
    expect(tier1080.estimatedBytes).toBe(68_600_000);
  });
});

describe('YouTube googlevideo.com/videoplayback webRequest sniffing & sparams safety', () => {
  it('strips range/rn/rbuf/ump/srfvp/alr while preserving sparams, n, pot, sig, clen', () => {
    const raw =
      'https://rr4---sn-a5mekn6z.googlevideo.com/videoplayback?expire=1799999999&ei=abc123&ip=1.2.3.4&id=o-ABC&itag=299&source=youtube&requiressl=yes&mime=video%2Fmp4&clen=92451200&dur=240.500&sparams=expire,ei,ip,id,itag,source,requiressl,mime,clen,dur&sig=SIGNED_TOKEN&n=N_THROTTLE&pot=PO_TOKEN&ump=1&srfvp=1&alr=yes&rn=14&rbuf=12000&range=524288-1048575';
    expect(isYouTubeVideoPlaybackUrl(raw)).toBe(true);

    const { cleanUrl, track } = normalizeYouTubePlaybackUrl(raw);
    expect(cleanUrl).not.toContain('range=');
    expect(cleanUrl).not.toContain('ump=');
    expect(cleanUrl).not.toContain('srfvp=');
    expect(cleanUrl).not.toContain('alr=');
    expect(cleanUrl).not.toContain('rn=');
    expect(cleanUrl).not.toContain('rbuf=');
    expect(cleanUrl).toContain('sig=SIGNED_TOKEN');
    expect(cleanUrl).toContain('n=N_THROTTLE');
    expect(cleanUrl).toContain('pot=PO_TOKEN');
    expect(cleanUrl).toContain('clen=92451200');

    expect(track).not.toBeNull();
    expect(track!.role).toBe('video');
    expect(track!.height).toBe(1080);
    expect(track!.fps).toBe(60);
    expect(track!.sizeBytes).toBe(92_451_200);
    expect(track!.durationMs).toBe(240_500);
  });

  it('merges separate video & audio googlevideo.com webRequests into 1 paired MediaItem and resets on SPA nav', async () => {
    const sniffer = new MediaSniffer();
    sniffer.setTabMeta(7, 'https://www.youtube.com/watch?v=VIDEO_ONE_11', 'First Video - YouTube');

    // Simulate XHR application/vnd.yt-ump video + audio requests (what YouTube 2026 sends!)
    sniffer.classifyNetworkCandidate({
      requestId: 'r1',
      tabId: 7,
      frameId: 0,
      url: 'https://rr2---sn-xyz.googlevideo.com/videoplayback?itag=137&clen=50000000&dur=180&n=n1&sig=s1&ump=1&range=0-100000',
      originalUrl: 'https://rr2---sn-xyz.googlevideo.com/videoplayback?itag=137',
      method: 'GET',
      type: 'xmlhttprequest',
      headers: { referer: 'https://www.youtube.com/' },
      secFetchDest: 'empty',
      postBodyBase64: null,
      postReplayable: true,
      mime: 'application/vnd.yt-ump',
      contentLength: 100000,
      contentRangeTotal: null,
      isAttachment: false,
      filenameHint: null,
      redirectChain: [],
      timestampMs: Date.now(),
    });

    sniffer.classifyNetworkCandidate({
      requestId: 'r2',
      tabId: 7,
      frameId: 0,
      url: 'https://rr2---sn-xyz.googlevideo.com/videoplayback?itag=140&clen=3000000&dur=180&n=n1&sig=s2&ump=1&range=0-65535',
      originalUrl: 'https://rr2---sn-xyz.googlevideo.com/videoplayback?itag=140',
      method: 'GET',
      type: 'xmlhttprequest',
      headers: { referer: 'https://www.youtube.com/' },
      secFetchDest: 'empty',
      postBodyBase64: null,
      postReplayable: true,
      mime: 'application/vnd.yt-ump',
      contentLength: 65535,
      contentRangeTotal: null,
      isAttachment: false,
      filenameHint: null,
      redirectChain: [],
      timestampMs: Date.now(),
    });

    // Wait one microtask tick for async sha256Hex inside upsertDirectTracks
    await new Promise((r) => setTimeout(r, 20));

    const items = sniffer.getTabMediaItems(7);
    expect(items).toHaveLength(1);
    expect(items[0].pageTitle).toBe('First Video - YouTube');
    expect(items[0].manifest!.tracks).toHaveLength(2);
    const vVar = items[0].manifest!.variants.find((v) => v.primary_id === 'yt_137')!;
    expect(vVar.audio_ids).toContain('yt_140');
    expect(vVar.estimated_bytes).toBe(53_000_000);

    // SPA navigation to a different YouTube video ID resets stale tracks cleanly!
    expect(extractSpaVideoId('https://www.youtube.com/watch?v=VIDEO_TWO_22')).toBe('yt:VIDEO_TWO_22');
    sniffer.handleSpaNavigate(7, 'https://www.youtube.com/watch?v=VIDEO_TWO_22', 'Second Video - YouTube');
    expect(sniffer.getTabMediaItems(7)).toHaveLength(0);
  });
});

describe('Bilibili __playinfo__ & Universal 206 Content-Range MSE Sniffing', () => {
  it('extracts and pairs Bilibili DASH video + audio .m4s streams', async () => {
    const playInfo = {
      data: {
        timelength: 120000,
        dash: {
          duration: 120,
          video: [
            {
              id: 80,
              baseUrl: 'https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/video_1080p.m4s?e=123',
              bandwidth: 3500000,
              mimeType: 'video/mp4',
              codecs: 'avc1.640028',
              width: 1920,
              height: 1080,
              frameRate: '60',
            },
          ],
          audio: [
            {
              id: 30280,
              baseUrl: 'https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/audio_192k.m4s?e=123',
              bandwidth: 192000,
              mimeType: 'audio/mp4',
              codecs: 'mp4a.40.2',
            },
          ],
        },
      },
    };

    const extracted = extractBilibiliPlayInfo(playInfo);
    expect(extracted.durationMs).toBe(120_000);
    expect(extracted.tracks).toHaveLength(2);

    const sniffer = new MediaSniffer();
    await sniffer.handleBilibiliPlayInfo(9, 0, {
      data: playInfo,
      pageUrl: 'https://www.bilibili.com/video/BV1xx411c7mD',
      pageTitle: 'B站 1080P60 测试视频',
      frameOrigin: 'https://www.bilibili.com',
    });

    const items = sniffer.getTabMediaItems(9);
    expect(items).toHaveLength(1);
    expect(items[0].headers?.referer).toBe('https://www.bilibili.com/video/BV1xx411c7mD');
    const vVar = items[0].manifest!.variants.find((v) => v.primary_id.startsWith('bili_v_80'))!;
    expect(vVar.audio_ids[0]).toBe('bili_a_30280');
    expect(vVar.containers[0]).toBe('mp4');
  });

  it('parses 206 Content-Range total size & pairs generic MSE video+audio XHR streams while filtering tiny chimes', async () => {
    expect(parseContentRangeTotal('bytes 0-65535/42500000')).toBe(42_500_000);
    expect(parseContentRangeTotal('bytes 0-100/*')).toBeNull();

    const sniffer = new MediaSniffer();
    sniffer.setTabMeta(11, 'https://video.example.com/watch/99', 'Generic MSE Clip');

    // Tiny UI chime (50 KiB total) -> MUST be suppressed
    sniffer.classifyNetworkCandidate({
      requestId: 'chime1',
      tabId: 11,
      frameId: 0,
      url: 'https://video.example.com/sfx/click.mp3',
      originalUrl: 'https://video.example.com/sfx/click.mp3',
      method: 'GET',
      type: 'xmlhttprequest',
      headers: {},
      secFetchDest: 'empty',
      postBodyBase64: null,
      postReplayable: true,
      mime: 'audio/mpeg',
      contentLength: 50_000,
      contentRangeTotal: null,
      isAttachment: false,
      filenameHint: null,
      redirectChain: [],
      timestampMs: Date.now(),
    });

    // Small 64 KiB 206 chunk of a 42.5 MB MSE MP4 video -> MUST be captured with full 42.5 MB size!
    sniffer.classifyNetworkCandidate({
      requestId: 'mse_v',
      tabId: 11,
      frameId: 0,
      url: 'https://cdn.example.com/stream/video_track.mp4',
      originalUrl: 'https://cdn.example.com/stream/video_track.mp4',
      method: 'GET',
      type: 'xmlhttprequest',
      headers: { referer: 'https://video.example.com/watch/99' },
      secFetchDest: 'empty',
      postBodyBase64: null,
      postReplayable: true,
      mime: 'video/mp4',
      contentLength: 65_536,
      contentRangeTotal: 42_500_000,
      isAttachment: false,
      filenameHint: null,
      redirectChain: [],
      timestampMs: Date.now(),
    });

    // Paired 3.2 MB MSE M4A audio chunk
    sniffer.classifyNetworkCandidate({
      requestId: 'mse_a',
      tabId: 11,
      frameId: 0,
      url: 'https://cdn.example.com/stream/audio_track.m4a',
      originalUrl: 'https://cdn.example.com/stream/audio_track.m4a',
      method: 'GET',
      type: 'xmlhttprequest',
      headers: { referer: 'https://video.example.com/watch/99' },
      secFetchDest: 'empty',
      postBodyBase64: null,
      postReplayable: true,
      mime: 'audio/mp4',
      contentLength: 32_768,
      contentRangeTotal: 3_200_000,
      isAttachment: false,
      filenameHint: null,
      redirectChain: [],
      timestampMs: Date.now(),
    });

    await new Promise((r) => setTimeout(r, 20));

    const items = sniffer.getTabMediaItems(11);
    expect(items).toHaveLength(1);
    expect(items[0].manifest!.tracks).toHaveLength(2);
    const vVar = items[0].manifest!.variants.find((v) => v.primary_id.startsWith('mse_v_'))!;
    expect(vVar.audio_ids).toHaveLength(1);
    expect(vVar.estimated_bytes).toBe(45_700_000);
  });
});

describe('YouTube 2026 SABR Detection & InnerTube Resolver', () => {
  it('extracts YouTube videoId from watch, shorts, live, embed, and youtu.be URLs', () => {
    expect(extractYouTubeVideoId('https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s')).toBe('dQw4w9WgXcQ');
    expect(extractYouTubeVideoId('https://www.youtube.com/shorts/dQw4w9WgXcQ')).toBe('dQw4w9WgXcQ');
    expect(extractYouTubeVideoId('https://m.youtube.com/live/dQw4w9WgXcQ?feature=share')).toBe('dQw4w9WgXcQ');
    expect(extractYouTubeVideoId('https://youtu.be/dQw4w9WgXcQ?si=abc')).toBe('dQw4w9WgXcQ');
    expect(extractYouTubeVideoId('https://www.youtube.com/feed/subscriptions')).toBeNull();
  });

  it('computes valid SAPISIDHASH authorization header', async () => {
    const auth = await computeSapisidHash('TEST_SAPISID_VALUE', 'https://www.youtube.com', 1700000000);
    expect(auth).toMatch(/^SAPISIDHASH 1700000000_[0-9a-f]{40}$/);
  });

  it('triggers SABR callback on POST /videoplayback?sabr=1&ump=1 without itag and resolves via YouTubeResolver waterfall', async () => {
    const sniffer = new MediaSniffer();
    let sabrTabId = -1;
    sniffer.setOnYouTubeSabrDetected((tid) => {
      sabrTabId = tid;
    });

    // Simulate YouTube 2026 SABR POST request (no itag or mime in URL!)
    sniffer.classifyNetworkCandidate({
      requestId: 'sabr_post_1',
      tabId: 42,
      frameId: 0,
      url: 'https://rr2---sn-abc.googlevideo.com/videoplayback?expire=1799999999&sabr=1&ump=1&rn=5',
      originalUrl: 'https://rr2---sn-abc.googlevideo.com/videoplayback?expire=1799999999&sabr=1&ump=1&rn=5',
      method: 'POST',
      type: 'xmlhttprequest',
      headers: { origin: 'https://www.youtube.com' },
      secFetchDest: 'empty',
      postBodyBase64: null,
      postReplayable: false,
      mime: 'application/vnd.yt-ump',
      contentLength: 120_000,
      contentRangeTotal: null,
      isAttachment: false,
      filenameHint: null,
      redirectChain: [],
      timestampMs: Date.now(),
    });
    expect(sabrTabId).toBe(42);

    // Simulate SABR-only ytInitialPlayerResponse (adaptiveFormats have NO .url!)
    const sabrInfo = await sniffer.handleYouTubePlayerData(42, 0, {
      data: {
        videoDetails: { videoId: 'dQw4w9WgXcQ', title: 'Cozy Undertale Piano Music', lengthSeconds: '3600' },
        streamingData: {
          serverAbrStreamingUrl: 'https://rr2---sn-abc.googlevideo.com/videoplayback?sabr=1',
          adaptiveFormats: [{ itag: 137, mimeType: 'video/mp4; codecs="avc1.640028"', width: 1920, height: 1080 }],
        },
      },
      pageUrl: 'https://www.youtube.com/watch?v=dQw4w9WgXcQ',
      pageTitle: 'Cozy Undertale Piano Music - YouTube',
      frameOrigin: 'https://www.youtube.com',
    });
    expect(sabrInfo.videoId).toBe('dQw4w9WgXcQ');
    expect(sabrInfo.resolvedTracks).toBe(0);

    // YouTubeResolver falls back from LOGIN_REQUIRED auth attempt to unauthenticated ANDROID_VR OK response
    let callCount = 0;
    const fakeFetch = (async (_url: RequestInfo | URL, init?: RequestInit) => {
      callCount++;
      const headers = (init?.headers ?? {}) as Record<string, string>;
      if (headers.Authorization) {
        return new Response(JSON.stringify({ playabilityStatus: { status: 'LOGIN_REQUIRED' } }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(
        JSON.stringify({
          playabilityStatus: { status: 'OK' },
          videoDetails: { videoId: 'dQw4w9WgXcQ', title: 'Cozy Undertale Piano Music', lengthSeconds: '3600' },
          streamingData: {
            adaptiveFormats: [
              {
                itag: 137,
                url: 'https://rr2---sn-abc.googlevideo.com/videoplayback?itag=137&clen=80911999&sig=ok',
                mimeType: 'video/mp4; codecs="avc1.640028"',
                width: 1920,
                height: 1080,
                fps: 30,
                contentLength: '80911999',
              },
              {
                itag: 140,
                url: 'https://rr2---sn-abc.googlevideo.com/videoplayback?itag=140&clen=3449447&sig=ok',
                mimeType: 'audio/mp4; codecs="mp4a.40.2"',
                contentLength: '3449447',
              },
            ],
          },
        }),
        { status: 200, headers: { 'content-type': 'application/json' } }
      );
    }) as typeof fetch;

    const resolver = new YouTubeResolver();
    const resolved = await resolver.resolve('dQw4w9WgXcQ', {
      fetchImpl: fakeFetch,
      getSapisid: async () => 'FAKE_SAPISID',
      visitorData: 'CgtTEST',
    });
    expect(callCount).toBe(2);
    expect(resolved).not.toBeNull();
    expect(resolved!.tracks).toHaveLength(2);
    expect(resolved!.title).toBe('Cozy Undertale Piano Music');
    expect(resolved!.clientUsed).toBe('ANDROID_VR');

    // Second call hits in-memory cache (zero extra network calls)
    const cached = await resolver.resolve('dQw4w9WgXcQ', { fetchImpl: fakeFetch });
    expect(cached).toBe(resolved);
    expect(callCount).toBe(2);
    expect(resolved!.downloadUserAgent).toContain('youtube.vr.oculus');
  });

  it('aligns X/Twitter HLS track IDs 1-to-1 with pdm-media (v{height}p and URI-only audio groups)', () => {
    const xMasterM3u8 = [
      '#EXTM3U',
      '#EXT-X-VERSION:6',
      '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-32000",NAME="Audio",DEFAULT=YES,URI="https://video.twimg.com/aud/32k.m3u8"',
      '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="muxed-only",NAME="Muxed"',
      '#EXT-X-STREAM-INF:BANDWIDTH=632000,RESOLUTION=480x270,CODECS="avc1.4d0015,mp4a.40.2",AUDIO="audio-32000"',
      'https://video.twimg.com/vid/270p.m3u8',
      '#EXT-X-STREAM-INF:BANDWIDTH=2176000,RESOLUTION=1280x720,CODECS="avc1.64001f,mp4a.40.2",AUDIO="audio-32000"',
      'https://video.twimg.com/vid/720p.m3u8',
      '#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2",AUDIO="muxed-only"',
      'https://video.twimg.com/vid/1080p.m3u8',
    ].join('\n');

    const manifest = parseHlsLite(xMasterM3u8)!;
    expect(manifest).not.toBeNull();
    // Only the URI-backed audio track creates a1; muxed-only without URI must NOT create a2!
    const audioTracks = manifest.tracks.filter((t) => t.role === 'audio');
    expect(audioTracks.map((t) => t.id)).toEqual(['a1']);

    // Video track IDs match pdm-media/src/hls.rs: v270p, v720p, v1080p
    const vTracks = manifest.tracks.filter((t) => t.role !== 'audio');
    expect(vTracks.map((t) => t.id)).toEqual(['v270p', 'v720p', 'v1080p']);

    // 720p uses audio-32000 -> audio_ids=['a1']; 1080p uses muxed-only (no URI) -> audio_ids=[]
    const v720 = manifest.variants.find((v) => v.primary_id === 'v720p')!;
    const v1080 = manifest.variants.find((v) => v.primary_id === 'v1080p')!;
    expect(v720.audio_ids).toEqual(['a1']);
    expect(v1080.audio_ids).toEqual([]);
  });
});


describe('media isolation regressions', () => {
  it('invalidates old generations and rejects stale performance results', async () => {
    const sniffer = new MediaSniffer();
    const old = 'https://www.youtube.com/watch?v=12345678901';
    sniffer.setTabMeta(4, old, 'old');
    const first = sniffer.generation(4);
    sniffer.handleSpaNavigate(4, 'https://www.youtube.com/watch?v=abcdefghijk', 'new');
    await sniffer.handlePerformanceResourceUrls(4, 0, {
      pageUrl: old, frameOrigin: 'https://www.youtube.com', pageTitle: 'old',
      urls: ['https://cdn.example.com/stale.m3u8'],
    });
    expect(sniffer.getTabMediaItems(4)).toEqual([]);
    sniffer.handleSpaNavigate(4, old, 'old');
    expect(sniffer.isCurrent(4, first)).toBe(false);
  });

  it('isolates unrelated MSE files, detects small playlists and only merges listed children', async () => {
    const sniffer = new MediaSniffer();
    const send = (file: string, mime: string, size: number) => {
      const url = 'https://cdn.example.com/' + file;
      sniffer.classifyNetworkCandidate({
        requestId: file, tabId: 1, frameId: 0, url, originalUrl: url, method: 'GET', type: 'xmlhttprequest',
        headers: {}, secFetchDest: 'empty', postBodyBase64: null, postReplayable: true,
        mime, contentLength: size, contentRangeTotal: null, isAttachment: false, filenameHint: null,
        redirectChain: [], timestampMs: Date.now(),
      });
    };
    send('one.mp4', 'video/mp4', 4_000_000);
    send('unrelated.m4a', 'audio/mp4', 2_000_000);
    send('tiny.m3u8', 'application/vnd.apple.mpegurl', 1126);
    await new Promise((resolve) => setTimeout(resolve, 20));
    const items = sniffer.getTabMediaItems(1);
    expect(items).toHaveLength(3);
    expect(items.find((i) => i.url.endsWith('one.mp4'))?.manifest?.variants[0].audio_ids).toEqual([]);
    const add = (url: string, manifestBody: string) => sniffer.handleMainWorldManifest(2, 0, {
      frameOrigin: 'https://example.com', pageTitle: 'clip', url, protocol: 'hls', manifestBody,
    });
    await add('https://cdn.example.com/master.m3u8', '#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nsub.m3u8');
    await add('https://other.example.com/sub.m3u8', '#EXTM3U\n#EXTINF:4,\n1.ts');
    await add('https://cdn.example.com/sub.m3u8', '#EXTM3U\n#EXTINF:4,\n1.ts');
    expect(sniffer.getTabMediaItems(2)).toHaveLength(2);
    expect(sniffer.getTabMediaItems(2)[0].activeVariantUrl).toBe('https://cdn.example.com/sub.m3u8');
  });

  it('requires usable audio and video and separates Bilibili estimates from byte lengths', () => {
    const { tracks } = extractBilibiliPlayInfo({ data: { timelength: 10000, dash: {
      duration: 10, video: [{ baseUrl: 'https://cdn.example.com/v', bandwidth: 800000 }],
      audio: [{ baseUrl: 'https://cdn.example.com/a', bandwidth: 128000 }],
    } } });
    expect(tracks.map((t) => t.sizeBytes)).toEqual([null, null]);
    expect(tracks[0].estimatedBytes).toBe(1_000_000);
    expect(completeYouTubeTracks([tracks[1]])).toBe(false);
    expect(completeYouTubeTracks([tracks[0]])).toBe(false);
    expect(completeYouTubeTracks(tracks)).toBe(true);
    expect(completeYouTubeTracks([tracks[0], { ...tracks[1], url: 'https://example.com/expired?expire=1' }])).toBe(false);
  });
});
