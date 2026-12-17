import { describe, expect, it } from 'vitest';
import { createI18n, formatErrorCode } from '../src/i18n';
import { zhCN } from '../src/i18n/zh-CN';
import { enUS } from '../src/i18n/en-US';
import { browserState } from '../src/components/BrowserHealthCard';

describe('Desktop translations', () => {
  it('covers both languages including every interpolation slot', () => {
    expect(Object.keys(enUS).sort()).toEqual(Object.keys(zhCN).sort());
    const slots = (text: string) => (text.match(/\{\w+\}/g) ?? []).sort();
    for (const key of Object.keys(zhCN) as (keyof typeof zhCN)[]) {
      expect(enUS[key].trim(), key).not.toBe('');
      expect(zhCN[key].trim(), key).not.toBe('');
      expect(slots(enUS[key]), key).toEqual(slots(zhCN[key]));
    }
  });
  it('formats states, duration, bytes, errors and names in context', () => {
    const zh = createI18n();
    const en = createI18n('en-US');
    expect(zh.errorText({ code: 'ORIGIN_REJECTED' })).toContain('内网');
    expect(en.errorText('UPSTREAM_ERROR')).toContain('source');
    expect(zh.status('paused')).toBe('已暂停');
    expect(en.status('paused')).toBe('Paused');
    expect(zh.t('started', { file: '电影.mp4' })).toContain('电影.mp4');
    expect(zh.eta(86400000)).toBe('1天 0小时');
    expect(en.eta(86400000)).toBe('1d 0h');
    expect(zh.formatBytes(620000000)).toBe('620\u00a0MB');
    expect(en.formatErrorCode('DISK_FULL', '')).toContain('disk');
    expect(formatErrorCode('DISK_FULL', '')).toContain('磁盘');
    expect(formatErrorCode('OTHER', 'fallback')).toBe('fallback');
  });
});

it('only a live handshake lights the browser indicator', () => {
  const entry = { id: 'edge', name: 'Edge', installed: true, extension_registered: true,
    native_host_registered: true, live_connected: false, live_count: 1, profiles: [{}] };
  expect(browserState(entry)).toBe('pending');
  expect(browserState({ ...entry, extension_present: true })).toBe('disconnected');
  expect(browserState({ ...entry, native_host_registered: false })).toBe('needsRepair');
  expect(browserState({ ...entry, live_connected: true })).toBe('connected');
});
