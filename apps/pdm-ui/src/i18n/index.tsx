import { createContext, useContext } from 'react';
import type { Locale, TaskStatus } from '../types/ipc';
import { formatBytes, formatEta, formatSpeed } from '../lib/format';
import { zhCN } from './zh-CN';
import { enUS } from './en-US';

export type MessageKey = keyof typeof zhCN;
type Slots<S extends string> = S extends `${string}{${infer Key}}${infer Rest}` ? Key | Slots<Rest> : never;
type Args<K extends MessageKey> = [Slots<typeof zhCN[K]>] extends [never] ? [] : [Record<Slots<typeof zhCN[K]>, string | number>];

const errors: Record<string, MessageKey> = {
  ORIGIN_REJECTED: 'originBlocked', UPSTREAM_ERROR: 'sourceUnavailable', UNSUPPORTED_SOURCE: 'unsupportedSource',
  UPDATE_CHECK_FAILED: 'updateCheckFailed', UPDATE_DOWNLOAD_FAILED: 'updateDownloadFailed',
  UPDATE_DIGEST_MISSING: 'updateDigestMissing', UPDATE_DIGEST_MISMATCH: 'updateDigestMismatch',
  UPDATE_NOT_AVAILABLE: 'updateUnavailable', UPDATE_APPLY_FAILED: 'updateApplyFailed',
  HASH_MISMATCH: 'mismatch', VERIFICATION_INCONCLUSIVE: 'inconclusive',
  SOURCE_IDENTITY_UNVERIFIED: 'identityUnverified', SOURCE_CHANGED: 'sourceChanged',
  RESUME_UNSAFE: 'resumeUnsafe', TRACKER_FAILED: 'trackerFailed', NO_PEERS: 'noPeers',
  AUTH_EXPIRED: 'expiredUrl', MEDIA_URL_EXPIRED: 'expiredUrl', HTTP_FORBIDDEN: 'login', LOGIN_REQUIRED: 'login', AUTH_REQUIRED: 'login',
  UNSUPPORTED_ENCRYPTION: 'drm', UNSUPPORTED_LIVE: 'live', INVALID_TRACK_SELECTION: 'invalidTrack',
  RESOLUTION_EXPIRED: 'invalidTrack', MANIFEST_CHANGED: 'invalidTrack', RANGE_UNSUPPORTED: 'range',
  RATE_LIMITED: 'rateLimited', NETWORK_TIMEOUT: 'timeout', RESOLVE_TIMEOUT: 'timeout', DNS_FAILED: 'network', TLS_FAILED: 'network',
  DISK_FULL: 'diskFull', FILE_LOCKED: 'fileLocked', CHECKSUM_MISMATCH: 'mismatch',
  FILE_IDENTITY_CHANGED: 'recovery', CHECKPOINT_INVALID: 'recovery', RECOVERY_REQUIRED: 'recovery',
  MUX_FAILED: 'mergeFailed', EXTERNAL_DOWNLOAD_FAILED: 'externalFailed', STORAGE_ERROR: 'storageError',
  MEDIA_SEGMENT_MISSING: 'segmentMissing', MUXER_UNAVAILABLE: 'missingTool',
  RESOLVER_MISSING: 'missingTool', RESOLVER_RUNTIME_MISSING: 'missingTool',
  TOOL_MISSING: 'missingTool', TOOL_UNAVAILABLE: 'missingTool', YTDLP_MISSING: 'missingTool',
  VALIDATION_ERROR: 'invalid', REV_CONFLICT: 'conflict', SECRET_EXPIRED: 'expired',
};

export function knownErrorCode(error: unknown) {
  const obj = error as { code?: string; message?: string } | null;
  const code = obj?.code ?? String(obj?.message ?? error).match(/\b[A-Z]+(?:_[A-Z0-9]+)+\b/)?.[0];
  return typeof code === 'string' && Object.hasOwn(errors, code) ? code : 'UNKNOWN';
}

export function createI18n(locale: Locale = 'zh-CN') {
  const messages = locale === 'en-US' ? enUS : zhCN;
  function t<K extends MessageKey>(key: K, ...args: Args<K>): string {
    const values: Record<string, string | number> = args[0] ?? {};
    return messages[key].replace(/\{(\w+)\}/g, (_, name) => String(values[name]));
  }
  function formatErrorCode(code: string, fallback: string) {
    return Object.hasOwn(errors, code) ? messages[errors[code]] : fallback;
  }
  function errorText(error: unknown, fallback = t('error')): string {
    const obj = error as { code?: string; message?: string } | null;
    const text = obj?.message ?? String(error ?? '');
    const code = obj?.code ?? text.match(/\b[A-Z]+(?:_[A-Z0-9]+)+\b/)?.[0] ?? '';
    if (Object.hasOwn(errors, code)) return messages[errors[code]];
    if (/login|sign in|auth_required|需要登录/i.test(text + code)) return t('login');
    if (/missing.*tool|yt[-_]?dlp|tool.*missing|ffmpeg|缺少.*组件/i.test(text + code)) return t('missingTool');
    if (locale === 'zh-CN' && /[一-鿿]/.test(text)) return text;
    return code ? t('failedCode', { code }) : fallback;
  }
  function relativeTime(ms: number, now = Date.now()) {
    const seconds = Math.max(0, Math.floor((now - ms) / 1000));
    if (seconds < 60) return t('justNow');
    const unit = seconds >= 86400 ? 'day' : seconds >= 3600 ? 'hour' : 'minute';
    const scale = { day: 86400, hour: 3600, minute: 60 }[unit];
    return new Intl.RelativeTimeFormat(locale, { style: 'short' }).format(-Math.floor(seconds / scale), unit);
  }
  return {
    locale, t, errorText, formatErrorCode, relativeTime, formatBytes, formatSpeed,
    status: (value: TaskStatus) => t(value),
    eta: (ms: number | null) => formatEta(ms, locale),
  };
}

const translations = { 'zh-CN': createI18n('zh-CN'), 'en-US': createI18n('en-US') };
export const { formatErrorCode } = translations['zh-CN'];
export const getI18n = (locale?: Locale) => translations[locale ?? 'zh-CN'] ?? translations['zh-CN'];
export const LocaleContext = createContext<Locale>('zh-CN');
export const useI18n = () => getI18n(useContext(LocaleContext));
