/**
 * Centralized tunable defaults for pdm-browser (never hard-coded at call sites).
 * Synced with docs/media-extension-ux.md and docs/protocol-and-ipc.md v1.
 */

export const NATIVE_HOST_NAME = 'com.pdm.native_host';
export const PROTOCOL_VERSION = 1 as const;
export const EXTENSION_VERSION = '1.2.0';

/** Asymmetric Native Messaging caps (protocol-and-ipc.md §5.1, D9). */
export const FRAME_LIMITS = {
  /** Max ext -> host serialized JSON UTF-8 bytes (1 MiB). */
  EXT_TO_HOST_MAX_BYTES: 1_048_576,
  /** Max host -> ext serialized JSON UTF-8 bytes (512 KiB). */
  HOST_TO_EXT_MAX_BYTES: 524_288,
  /** Max inline manifest_body characters (384 KiB). */
  MANIFEST_BODY_MAX_CHARS: 393_216,
  /** Max decoded POST body bytes (~256 KiB). */
  POST_BODY_MAX_DECODED_BYTES: 262_144,
  /** Max Base64 POST body chars per schema. */
  POST_BODY_MAX_B64_CHARS: 350_000,
  /** Max page_title length. */
  PAGE_TITLE_MAX_CHARS: 512,
  /** Max download.create items per RPC call. */
  DOWNLOAD_CREATE_MAX_ITEMS: 100,
} as const;

/** RPC timeouts in milliseconds (protocol-and-ipc.md §5.2). */
export const RPC_TIMEOUTS_MS = {
  hello: 3_000,
  ping: 1_000,
  'intercept.download': 1_500,
  'intercept.commit': 3_000,
  'intercept.abort': 3_000,
  'intercept.status': 3_000,
  'media.resolve.start': 12_000,
  'media.resolve.status': 5_000,
  'media.resolve.cancel': 5_000,
  'media.resolve.download': 15_000,
  'media.task.status': 5_000,
  'media.task.reveal': 5_000,
  'media.probe': 12_000,
  'media.download': 10_000,
  'draft.retried': 5_000,
  'download.create': 60_000,
  'ui.open': 10_000,
  'rules.ack': 2_000,
} as const;

/** Reconnect exponential backoff schedule (ms). */
export const RECONNECT_BACKOFF_MS = [1_000, 2_000, 5_000, 15_000, 30_000] as const;

/** Sniffing & relevance thresholds (media-extension-ux.md §1.3). */
export const SNIFFER_DEFAULTS = {
  MIN_VIDEO_WIDTH_PX: 144,
  MIN_VIDEO_HEIGHT_PX: 90,
  MIN_INTERSECTION_RATIO: 0.12,
  MIN_PROGRESSIVE_BYTES: 1_048_576, // Default download interception threshold only
  MIN_AUDIO_CHIME_BYTES: 262_144, // 256 KiB
  MIN_BEACON_BYTES: 2_048, // 2 KiB
  AD_VAST_WINDOW_MS: 3_000,
  AD_SCORE_SUPPRESS_THRESHOLD: 0.5,
  REQUEST_RING_MAX_PER_TAB: 200,
  REQUEST_RING_TTL_MS: 60_000,
  GESTURE_TTL_MS: 1_500,
  MAX_COLLAPSED_TIERS: 6,
  MAX_MEDIA_ITEMS_PER_TAB: 48,
} as const;

/** Pill UI & motion timing defaults (media-extension-ux.md §2). */
export const PILL_TIMING = {
  TOAST_DEFAULT_MS: 4_000,
  FORBIDDEN_BOTTOM_RATIO: 0.25,
  DRAG_THRESHOLD_PX: 4,
} as const;

/** Volatile signing / tracking query params stripped when computing media_key (§1.3.4). */
export const VOLATILE_QUERY_PARAMS = new Set([
  'expires', 'exp', 'e', 'sig', 'signature', 'Signature', 'token',
  'hdnts', 'hdntl', 'Policy', 'Key-Pair-Id', 'se', 'sp', 'sv', 'sr',
  'st', 'rn', 'rbuf', 'range', '_', 't', 'ts', 'cb', 'nonce',
]);

/** Default capture file extensions (§4.2). */
export const DEFAULT_CAPTURE_EXTENSIONS = new Set([
  // Archives
  'zip', '7z', 'rar', 'tar', 'gz', 'bz2', 'xz', 'zst', 'iso', 'img', 'dmg',
  // Installers
  'exe', 'msi', 'msix', 'msixbundle', 'appx',
  // Media
  'mp4', 'mkv', 'webm', 'mov', 'avi', 'm4v', 'mp3', 'm4a', 'flac', 'wav', 'opus', 'aac',
  // Disk / VM
  'vhd', 'vhdx', 'qcow2', 'ova',
]);

/** Document extensions captured ONLY when Content-Disposition: attachment. */
export const ATTACHMENT_ONLY_EXTENSIONS = new Set(['pdf', 'epub']);

/** Curated video-ad host suffixes (§1.3.3). */
export const VIDEO_AD_HOST_SUFFIXES = [
  'imasdk.googleapis.com',
  'doubleclick.net',
  'googlesyndication.com',
  'googleadservices.com',
  'adservice.google.com',
  'spotxchange.com',
  'spotx.tv',
  'fwmrm.net',
  'innovid.com',
  'teads.tv',
  'vidazoo.com',
  'springserve.com',
  'cedexis.com',
  'moatads.com',
  'adsrvr.org',
  'pubmatic.com',
  'rubiconproject.com',
  'openx.net',
  'taboola.com',
  'outbrain.com',
] as const;

/** Modern built-in download interception exclusions (replaces IDM's 2008 defexclist.txt, §4.2). */
export const BUILTIN_EXCLUSION_PATTERNS: ReadonlyArray<{
  hostSuffix?: string;
  pathContains?: string;
  reason: string;
}> = [
  { hostSuffix: 'update.googleapis.com', reason: 'browser_update' },
  { hostSuffix: 'windowsupdate.com', reason: 'os_update' },
  { hostSuffix: 'delivery.mp.microsoft.com', reason: 'os_update' },
  { hostSuffix: 'edgedl.me.gvt1.com', pathContains: '/edgedl/release2/', reason: 'browser_update' },
  { hostSuffix: 'gvt1.com', pathContains: '/widevine-cdm/', reason: 'cdm_update' },
  { hostSuffix: 'dl.google.com', pathContains: '/widevine-cdm/', reason: 'cdm_update' },
  { pathContains: '/widevine-cdm/', reason: 'cdm_update' },
  { hostSuffix: 'ciscobinary.openh264.org', reason: 'codec_update' },
  { hostSuffix: 'overleaf.com', pathContains: '/project/', reason: 'session_pdf' },
  { hostSuffix: 'localhost', reason: 'ssrf_loopback' },
  { hostSuffix: '127.0.0.1', reason: 'ssrf_loopback' },
  { hostSuffix: 'local', reason: 'ssrf_lan' },
];

export type PillSlot = 'TR' | 'TL' | 'TR-low' | 'TL-low' | 'R-mid' | 'L-mid';

/** Default slot order for collision avoidance (§2.4). */
export const SLOT_ORDER: readonly PillSlot[] = ['TR', 'TL', 'TR-low', 'TL-low', 'R-mid', 'L-mid'];

/** Curated site profiles for initial preferred slot (§2.4, Q-03). */
export const SITE_PROFILES: Readonly<Record<string, { preferredSlot: PillSlot }>> = {
  'youtube.com': { preferredSlot: 'TR' },
  'youtu.be': { preferredSlot: 'TR' },
  'vimeo.com': { preferredSlot: 'TL' },
  'bilibili.com': { preferredSlot: 'TR' },
  'twitch.tv': { preferredSlot: 'TL-low' },
  'x.com': { preferredSlot: 'TR' },
  'twitter.com': { preferredSlot: 'TR' },
  'reddit.com': { preferredSlot: 'TR' },
};

/** Hop-by-hop and conflicting headers stripped before sending to daemon (§7.3). */
export const STRIPPED_HEADERS = new Set([
  'range',
  'host',
  'content-length',
  'connection',
  'upgrade',
  'te',
  'transfer-encoding',
  'keep-alive',
  'proxy-authenticate',
  'proxy-authorization',
  'proxy-connection',
]);

/** Allowed HttpHeaders keys per protocol-and-ipc.md §6 D.Headers. */
export const ALLOWED_HTTP_HEADERS = new Set([
  'cookie',
  'authorization',
  'referer',
  'origin',
  'user-agent',
  'accept',
  'accept-language',
  'content-type',
]);
