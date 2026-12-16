import { FRAME_LIMITS, VOLATILE_QUERY_PARAMS } from '@/config/defaults';

/** Common multi-label public suffixes for compact eTLD+1 extraction (no multi-MB PSL bloat). */
const MULTI_PART_SUFFIXES = new Set([
  'co.uk', 'org.uk', 'ac.uk', 'gov.uk', 'me.uk', 'net.uk',
  'com.au', 'net.au', 'org.au', 'edu.au', 'gov.au',
  'co.jp', 'ne.jp', 'or.jp', 'ac.jp', 'go.jp',
  'com.cn', 'net.cn', 'org.cn', 'gov.cn', 'edu.cn',
  'com.tw', 'org.tw', 'edu.tw', 'gov.tw',
  'com.hk', 'org.hk', 'edu.hk', 'gov.hk',
  'com.sg', 'org.sg', 'edu.sg', 'gov.sg',
  'co.kr', 'or.kr', 'go.kr', 'ac.kr',
  'co.in', 'org.in', 'net.in', 'gov.in', 'ac.in',
  'com.br', 'org.br', 'net.br', 'gov.br',
  'com.mx', 'org.mx', 'gob.mx',
  'co.nz', 'org.nz', 'govt.nz',
  'co.za', 'org.za', 'gov.za',
  'com.tr', 'org.tr', 'gov.tr',
  'com.ar', 'org.ar', 'gob.ar',
  'com.ua', 'org.ua', 'net.ua',
  'com.pl', 'org.pl', 'net.pl',
  'co.id', 'or.id', 'go.id',
  'com.my', 'org.my', 'gov.my',
  'com.vn', 'org.vn', 'gov.vn',
  'co.th', 'or.th', 'go.th',
  'github.io', 'githubusercontent.com', 'pages.dev', 'workers.dev',
  'cloudfront.net', 'amazonaws.com', 'azureedge.net', 'vercel.app', 'netlify.app',
]);

/** Extracts eTLD+1 from a hostname or full URL. */
export function extractEtld1(input: string): string {
  let host = input.trim().toLowerCase();
  if (host.includes('://')) {
    try {
      host = new URL(host).hostname.toLowerCase();
    } catch {
      return host;
    }
  }
  host = host.replace(/\.+$/, '');
  if (!host || host === 'localhost' || /^\d+\.\d+\.\d+\.\d+$/.test(host) || host.startsWith('[')) {
    return host;
  }
  const parts = host.split('.');
  if (parts.length <= 2) return host;
  const lastTwo = `${parts[parts.length - 2]}.${parts[parts.length - 1]}`;
  if (MULTI_PART_SUFFIXES.has(lastTwo) && parts.length >= 3) {
    return `${parts[parts.length - 3]}.${lastTwo}`;
  }
  return lastTwo;
}

/** Normalizes a URL for media deduplication (media-extension-ux.md §1.3.4). */
export function normalizeMediaUrl(rawUrl: string): string {
  try {
    const u = new URL(rawUrl);
    u.hash = '';
    u.hostname = u.hostname.toLowerCase();
    const kept: Array<[string, string]> = [];
    for (const [k, v] of u.searchParams.entries()) {
      const lower = k.toLowerCase();
      if (VOLATILE_QUERY_PARAMS.has(k) || VOLATILE_QUERY_PARAMS.has(lower) || lower.startsWith('x-amz-')) {
        continue;
      }
      kept.push([k, v]);
    }
    kept.sort((a, b) => (a[0] === b[0] ? a[1].localeCompare(b[1]) : a[0].localeCompare(b[0])));
    u.search = '';
    for (const [k, v] of kept) {
      u.searchParams.append(k, v);
    }
    return u.toString();
  } catch {
    return rawUrl;
  }
}

/** Deterministic fast 64-bit hex fingerprint for synchronous media_key generation. */
export function computeMediaKey(kind: string, url: string, frameOrigin: string): string {
  const input = `${kind}|${normalizeMediaUrl(url)}|${frameOrigin.toLowerCase()}`;
  let h1 = 0xdeadbeef ^ input.length;
  let h2 = 0x41c6ce57 ^ input.length;
  for (let i = 0; i < input.length; i++) {
    const ch = input.charCodeAt(i);
    h1 = Math.imul(h1 ^ ch, 2654435761);
    h2 = Math.imul(h2 ^ ch, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507) ^ Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507) ^ Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return `${(h2 >>> 0).toString(16).padStart(8, '0')}${(h1 >>> 0).toString(16).padStart(8, '0')}`;
}

/** Computes a 64-hex SHA-256 string using Web Crypto (async) or deterministic fallback. */
export async function sha256Hex(text: string): Promise<string> {
  const bytes = new TextEncoder().encode(text);
  const digest = await crypto.subtle.digest('SHA-256', bytes);
  const arr = new Uint8Array(digest);
  let out = '';
  for (let i = 0; i < arr.length; i++) {
    out += arr[i].toString(16).padStart(2, '0');
  }
  return out;
}

/** Sanitizes page_title: NFC normalize, strip control chars & BiDi overrides, collapse whitespace, <= 512 chars. */
export function sanitizePageTitle(raw: string | null | undefined): string {
  if (!raw) return '';
  const cleaned = raw
    .normalize('NFC')
    // Strip ASCII/C1 control chars and Unicode BiDi override/isolate controls
    .replace(/[\u0000-\u001F\u007F-\u009F\u202A-\u202E\u2066-\u2069\u200E\u200F\uFEFF]/g, '')
    // Strip leading notification counters "(3) " and play glyphs
    .replace(/^\(\d+\)\s+/, '')
    .replace(/[\u25B6\u25BA]+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
  return cleaned.slice(0, FRAME_LIMITS.PAGE_TITLE_MAX_CHARS);
}

/** Validates strictly http:// or https:// URLs. */
export function isHttpUrl(raw: string | null | undefined): boolean {
  if (!raw) return false;
  try {
    const u = new URL(raw);
    return u.protocol === 'http:' || u.protocol === 'https:';
  } catch {
    return false;
  }
}

/** Validates magnet:? URIs (Phase 4 BitTorrent/Magnet support). */
export function isMagnetUri(raw: string | null | undefined): boolean {
  if (!raw) return false;
  return /^magnet:\?[^\s]{4,16384}$/i.test(raw.trim());
}

/** Extracts lowercase file extension without leading dot from a filename or URL path. */
export function extractExtension(filenameOrUrl: string | null | undefined): string {
  if (!filenameOrUrl) return '';
  let target = filenameOrUrl;
  if (target.includes('://')) {
    try {
      target = new URL(target).pathname;
    } catch {
      // fall through
    }
  }
  const base = target.split(/[\\/]/).pop() ?? '';
  const clean = base.split(/[?#]/)[0] ?? '';
  const dot = clean.lastIndexOf('.');
  if (dot <= 0 || dot === clean.length - 1) return '';
  const ext = clean.slice(dot + 1).toLowerCase();
  return ext.length <= 16 && /^[a-z0-9]+$/.test(ext) ? ext : '';
}

/** Generates a lowercase UUIDv4. */
export function uuidv4(): string {
  return crypto.randomUUID().toLowerCase();
}
