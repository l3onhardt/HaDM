import { describe, expect, it } from 'vitest';
import {
  formatBytes,
  formatEta,
  formatPercent,
  formatSpeed,
  splitMiddleTruncate,
} from '../src/lib/format';

describe('Tabular numeric & filename formatters', () => {
  it('formats bytes in SI with 3 significant digits and NBSP', () => {
    expect(formatBytes(0)).toBe('0\u00A0B');
    expect(formatBytes(812_000)).toBe('812\u00A0kB');
    expect(formatBytes(1_420_000_000)).toBe('1.42\u00A0GB');
    expect(formatBytes(42_000_000)).toBe('42.0\u00A0MB');
    expect(formatBytes(null)).toBe('—');
  });

  it('formats speed and suppresses zero as em-dash', () => {
    expect(formatSpeed(0)).toBe('—');
    expect(formatSpeed(84_600_000)).toBe('84.6\u00A0MB/s');
  });

  it('never displays 100% on unfinished files', () => {
    expect(formatPercent(999_999, 'running')).toBe('99%');
    expect(formatPercent(1_000_000, 'verifying')).toBe('99%');
    expect(formatPercent(1_000_000, 'completed')).toBe('100%');
    expect(formatPercent(334_000, 'running')).toBe('33%');
  });

  it('formats ETA cleanly across seconds, hours, and days', () => {
    expect(formatEta(32_000)).toBe('00:32');
    expect(formatEta(3_764_000)).toBe('1:02:44');
    expect(formatEta(100_800_000)).toBe('1d 4h');
    expect(formatEta(null)).toBe('—:——');
  });

  it('middle-truncates long filenames while preserving extension', () => {
    const { head, tail } = splitMiddleTruncate('ubuntu-24.04.2-desktop-amd64-workstation.iso');
    expect(head + tail).toBe('ubuntu-24.04.2-desktop-amd64-workstation.iso');
    expect(tail.endsWith('.iso')).toBe(true);
    expect(tail.length).toBeGreaterThan(8);
  });
});
