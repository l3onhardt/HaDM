import {
  ATTACHMENT_ONLY_EXTENSIONS,
  BUILTIN_EXCLUSION_PATTERNS,
  DEFAULT_CAPTURE_EXTENSIONS,
  SNIFFER_DEFAULTS,
  VIDEO_AD_HOST_SUFFIXES,
} from '@/config/defaults';
import { extractEtld1, extractExtension, isHttpUrl } from '@/shared/etld1';
import type {
  InterceptionRules,
  LocalPauseState,
  MatchRule,
  SiteOverride,
} from '@/shared/types';

export interface CompiledInterceptionRules {
  rev: number;
  raw: InterceptionRules;
  pausedSites: Set<string>;
}

export const DEFAULT_INTERCEPTION_RULES: InterceptionRules = {
  paused: false,
  paused_sites: [],
  min_bytes: SNIFFER_DEFAULTS.MIN_PROGRESSIVE_BYTES,
  unknown_size: 'allow',
  default_action: 'skip',
  rules: [],
};

export function compileInterceptionRules(rev: number, raw: InterceptionRules): CompiledInterceptionRules {
  return {
    rev,
    raw,
    pausedSites: new Set(raw.paused_sites.map((s) => s.trim().toLowerCase())),
  };
}

/** Checks if a hostname matches a suffix (exact or subdomain). */
export function hostMatches(hostname: string, target: string): boolean {
  const h = hostname.toLowerCase().replace(/\.+$/, '');
  const t = target.toLowerCase().replace(/^\*\./, '').replace(/\.+$/, '');
  return h === t || h.endsWith(`.${t}`);
}

/** Checks RFC 1918, loopback, and link-local hosts (SSRF boundary, protocol-and-ipc.md §5.3). */
export function isPrivateOrLoopbackHost(hostname: string): boolean {
  const h = hostname.toLowerCase().replace(/^\[|\]$/g, '');
  if (h === 'localhost' || h === '::1' || h.endsWith('.local') || h.endsWith('.localhost')) return true;
  const ipv4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(h);
  if (ipv4) {
    const a = Number(ipv4[1]);
    const b = Number(ipv4[2]);
    if (a === 127 || a === 10 || a === 0) return true;
    if (a === 169 && b === 254) return true;
    if (a === 192 && b === 168) return true;
    if (a === 172 && b >= 16 && b <= 31) return true;
    if (a === 100 && b >= 64 && b <= 127) return true; // CGNAT
  }
  if (h.includes(':') && (/^fe[89ab]/.test(h) || h.startsWith('fc') || h.startsWith('fd'))) return true;
  return false;
}

export function isVideoAdHost(hostname: string): boolean {
  for (const suffix of VIDEO_AD_HOST_SUFFIXES) {
    if (hostMatches(hostname, suffix)) return true;
  }
  return false;
}

export function matchesBuiltinExclusion(urlStr: string): string | null {
  let u: URL;
  try {
    u = new URL(urlStr);
  } catch {
    return 'invalid_url';
  }
  const h = u.hostname.toLowerCase();
  if (isPrivateOrLoopbackHost(h)) return 'ssrf_private';
  for (const pat of BUILTIN_EXCLUSION_PATTERNS) {
    if (pat.hostSuffix && !hostMatches(h, pat.hostSuffix)) continue;
    if (pat.pathContains && !u.pathname.toLowerCase().includes(pat.pathContains.toLowerCase())) continue;
    return pat.reason;
  }
  return null;
}

function ruleMatches(match: MatchRule, hostname: string, mime: string, ext: string): boolean {
  if (match.site && !hostMatches(hostname, match.site)) return false;
  if (match.mime) {
    const target = match.mime.toLowerCase();
    if (target.endsWith('/*')) {
      if (!mime.startsWith(target.slice(0, -1))) return false;
    } else if (mime !== target) {
      return false;
    }
  }
  if (match.extension && ext !== match.extension.toLowerCase().replace(/^\./, '')) return false;
  return Boolean(match.site || match.mime || match.extension);
}

export interface EvalInterceptionInput {
  url: string;
  filename?: string | null;
  mime?: string | null;
  sizeBytes?: number | null;
  byExtensionId?: string | null;
  incognito?: boolean;
  allowIncognito?: boolean;
  pageOrigin?: string | null;
  secFetchDest?: string | null;
  isAttachment?: boolean;
  isManifest?: boolean;
  isPost?: boolean;
  postReplayable?: boolean;
  hasTrustedGesture?: boolean;
  altBypass?: boolean;
  shiftAltForce?: boolean;
  daemonConnected: boolean;
  explicitlyQuit: boolean;
  compiled: CompiledInterceptionRules;
  localPause: LocalPauseState | null;
  siteOverride: SiteOverride | null;
  nowMs?: number;
}

export interface EvalInterceptionResult {
  action: 'intercept' | 'skip';
  reason: string;
}

/**
 * <1 ms synchronous local interception decision matrix (media-extension-ux.md §4.2).
 */
export function evaluateInterception(input: EvalInterceptionInput): EvalInterceptionResult {
  const now = input.nowMs ?? Date.now();

  // 1. Triggered by PDM or another extension
  if (input.byExtensionId) return { action: 'skip', reason: 'by_extension' };

  // 2. Global pause, timed pause, daemon paused_sites, or local siteOverride
  const pageHost = input.pageOrigin ? extractEtld1(input.pageOrigin) : extractEtld1(input.url);
  if (input.compiled.raw.paused) return { action: 'skip', reason: 'daemon_paused' };
  if (input.localPause) {
    const active = input.localPause.until_ms === null || input.localPause.until_ms > now;
    if (active) {
      if (input.localPause.scope === 'global' || input.localPause.scope === pageHost) {
        return { action: 'skip', reason: 'local_paused' };
      }
    }
  }
  if (input.siteOverride?.intercept === false) return { action: 'skip', reason: 'site_override_off' };

  let parsedUrl: URL;
  try {
    parsedUrl = new URL(input.url);
  } catch {
    return { action: 'skip', reason: 'invalid_url' };
  }
  const urlHost = parsedUrl.hostname.toLowerCase();
  for (const ps of input.compiled.pausedSites) {
    if (hostMatches(urlHost, ps) || (pageHost && hostMatches(pageHost, ps))) {
      return { action: 'skip', reason: 'daemon_site_paused' };
    }
  }

  // 3. Correlated Alt gesture (zero-flicker bypass)
  if (input.altBypass) return { action: 'skip', reason: 'alt_bypass' };

  // 5. Scheme check (enforced even for Shift+Alt)
  if (!isHttpUrl(input.url)) return { action: 'skip', reason: 'non_http_scheme' };

  // 6. Daemon offline / explicitly quit
  if (!input.daemonConnected || input.explicitlyQuit) return { action: 'skip', reason: 'daemon_offline' };

  // 12. Incognito check
  if (input.incognito && !input.allowIncognito) return { action: 'skip', reason: 'incognito_disabled' };

  // 4. Correlated Shift+Alt force capture (overrides size/extension gates 7..11, still checks SSRF)
  if (input.isPost && !input.postReplayable) return { action: 'skip', reason: 'post_not_replayable' };
  if (input.shiftAltForce) {
    if (isPrivateOrLoopbackHost(urlHost)) return { action: 'skip', reason: 'ssrf_private' };
    return { action: 'intercept', reason: 'shift_alt_force' };
  }

  // 7. Modern built-in exclusions & daemon rules
  const builtinExcl = matchesBuiltinExclusion(input.url);
  if (builtinExcl) return { action: 'skip', reason: builtinExcl };

  const mime = (input.mime ?? '').split(';')[0].trim().toLowerCase();
  const ext = extractExtension(input.filename) || extractExtension(parsedUrl.pathname);

  for (const rule of input.compiled.raw.rules) {
    if (ruleMatches(rule.match, urlHost, mime, ext)) {
      return { action: rule.action, reason: `daemon_rule_${rule.action}` };
    }
  }

  // 8. Sec-Fetch-Dest: empty protection
  if (input.secFetchDest === 'empty' && !input.hasTrustedGesture && !input.isManifest) {
    return { action: 'skip', reason: 'sec_fetch_empty' };
  }

  // 9. Size thresholds & audio chime filter
  const sizeKnown = input.sizeBytes != null && input.sizeBytes >= 0;
  if (
    mime.startsWith('audio/') &&
    sizeKnown &&
    input.sizeBytes! < SNIFFER_DEFAULTS.MIN_AUDIO_CHIME_BYTES &&
    !input.isAttachment
  ) {
    return { action: 'skip', reason: 'audio_chime' };
  }
  if (sizeKnown && input.sizeBytes! < input.compiled.raw.min_bytes) {
    return { action: 'skip', reason: 'below_min_bytes' };
  }

  // 10. Unknown size & extension allowlist
  const isCaptureExt =
    DEFAULT_CAPTURE_EXTENSIONS.has(ext) ||
    (ATTACHMENT_ONLY_EXTENSIONS.has(ext) && Boolean(input.isAttachment));
  if (!sizeKnown && input.compiled.raw.unknown_size === 'skip' && !isCaptureExt) {
    return { action: 'skip', reason: 'unknown_size_skip' };
  }

  // 11. Non-replayable POST body


  // 13. Capture allowlist or default_action
  if (isCaptureExt) return { action: 'intercept', reason: 'capture_extension' };
  if (input.compiled.raw.default_action === 'intercept') {
    return { action: 'intercept', reason: 'default_intercept' };
  }
  return { action: 'skip', reason: 'default_skip' };
}
