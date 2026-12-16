// Tabular numeric & filename formatting (docs/design-system.md §3.3 & §5.5)

export type UnitSystem = 'si' | 'iec';

const SI_UNITS = ['B', 'kB', 'MB', 'GB', 'TB', 'PB'] as const;
const IEC_UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'] as const;

export function formatBytes(bytes: number | null | undefined, system: UnitSystem = 'si'): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return '—';
  if (bytes === 0) return '0\u00A0B';

  const base = system === 'si' ? 1000 : 1024;
  const units = system === 'si' ? SI_UNITS : IEC_UNITS;

  let exp = Math.floor(Math.log(bytes) / Math.log(base));
  exp = Math.max(0, Math.min(exp, units.length - 1));

  if (exp === 0) return `${Math.round(bytes)}\u00A0B`;

  const value = bytes / Math.pow(base, exp);
  let decimals = 2;
  if (value >= 100) decimals = 0;
  else if (value >= 10) decimals = 1;

  // Handle boundary rollover e.g. 999.6 kB -> 1.00 MB
  const formatted = Number(value.toFixed(decimals));
  if (formatted >= base && exp < units.length - 1) {
    return `1.00\u00A0${units[exp + 1]}`;
  }
  return `${value.toFixed(decimals)}\u00A0${units[exp]}`;
}

export function formatSpeed(bps: number | null | undefined, system: UnitSystem = 'si'): string {
  if (bps == null || !Number.isFinite(bps) || bps <= 0) return '—';
  return `${formatBytes(bps, system)}/s`;
}

export function formatEta(etaMs: number | null | undefined, locale: 'zh-CN' | 'en-US' = 'en-US'): string {
  if (etaMs == null || !Number.isFinite(etaMs) || etaMs < 0) return '—:——';
  const totalSec = Math.ceil(etaMs / 1000);
  if (totalSec >= 86400) {
    const days = Math.floor(totalSec / 86400);
    const hours = Math.floor((totalSec % 86400) / 3600);
    if (locale === 'zh-CN') return `${days}天 ${hours}小时`;
    return `${days}d ${hours}h`;
  }
  const h = Math.floor(totalSec / 3600);
  const m = Math.floor((totalSec % 3600) / 60);
  const s = totalSec % 60;
  const mm = String(m).padStart(2, '0');
  const ss = String(s).padStart(2, '0');
  if (h > 0) return `${h}:${mm}:${ss}`;
  return `${mm}:${ss}`;
}

/**
 * Floors percentage and strictly caps at 99% until status === 'completed'.
 * Never displays 100% on an unfinished file (docs/design-system.md §3.3).
 */
export function formatPercent(
  fractionPpm: number | null | undefined,
  status: string,
): string {
  if (status === 'completed') return '100%';
  if (fractionPpm == null || !Number.isFinite(fractionPpm) || fractionPpm < 0) return '—';
  const pct = Math.min(99, Math.max(0, Math.floor(fractionPpm / 10_000)));
  return `${pct}%`;
}

/**
 * Splits a filename for CSS-only middle truncation that preserves extension + 8 stem chars.
 */
export function splitMiddleTruncate(fileName: string): { head: string; tail: string } {
  if (fileName.length <= 16) return { head: fileName, tail: '' };
  const dotIdx = fileName.lastIndexOf('.');
  const extLen = dotIdx > 0 && fileName.length - dotIdx <= 10 ? fileName.length - dotIdx : 0;
  const tailLen = Math.min(fileName.length - 4, extLen + 8);
  return {
    head: fileName.slice(0, fileName.length - tailLen),
    tail: fileName.slice(fileName.length - tailLen),
  };
}

export function formatRelativeTime(epochMs: number | null | undefined, nowMs = Date.now()): string {
  if (!epochMs) return '';
  const diffSec = Math.max(0, Math.floor((nowMs - epochMs) / 1000));
  if (diffSec < 45) return 'Just now';
  if (diffSec < 3600) return `${Math.floor(diffSec / 60)} min ago`;
  if (diffSec < 86400) return `${Math.floor(diffSec / 3600)} hr ago`;
  return `${Math.floor(diffSec / 86400)} d ago`;
}

export function formatByteRange(start: number, endExcl: number | null, system: UnitSystem = 'si'): string {
  const s = formatBytes(start, system);
  const e = endExcl != null ? formatBytes(endExcl, system) : '∞';
  return `${s}–${e}`;
}
