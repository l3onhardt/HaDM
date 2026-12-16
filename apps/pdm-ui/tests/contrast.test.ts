import fs from 'node:fs';
import path from 'node:path';
import { describe, expect, it } from 'vitest';

const tokensCss = fs.readFileSync(
  path.resolve(__dirname, '../src/styles/tokens.css'),
  'utf8',
);

function parseBlock(selector: string): Record<string, string> {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const re = new RegExp(`${escaped}\\s*\\{([\\s\\S]*?)\\n\\}`, 'm');
  const m = tokensCss.match(re);
  if (!m) throw new Error(`Block not found for ${selector}`);
  const out: Record<string, string> = {};
  for (const line of m[1].split('\n')) {
    const kv = line.match(/(--pdm-[a-z0-9-]+)\s*:\s*([^;]+);/g);
    if (!kv) continue;
    for (const pair of kv) {
      const p = pair.match(/(--pdm-[a-z0-9-]+)\s*:\s*([^;]+);/);
      if (p) out[p[1]] = p[2].trim();
    }
  }
  return out;
}

function hexToRgb(hex: string): [number, number, number] {
  const clean = hex.replace('#', '');
  return [
    parseInt(clean.slice(0, 2), 16),
    parseInt(clean.slice(2, 4), 16),
    parseInt(clean.slice(4, 6), 16),
  ];
}

function luminance([r, g, b]: [number, number, number]): number {
  const f = (c: number) => {
    const s = c / 255;
    return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
  };
  return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
}

function contrastRatio(fgHex: string, bgHex: string): number {
  const l1 = luminance(hexToRgb(fgHex));
  const l2 = luminance(hexToRgb(bgHex));
  const hi = Math.max(l1, l2);
  const lo = Math.min(l1, l2);
  return (hi + 0.05) / (lo + 0.05);
}

describe('WCAG 2.x AA Contrast Audit (tokens.css)', () => {
  const light = parseBlock(':root');
  const dark = parseBlock('[data-theme="dark"]');

  it('passes >= 4.5:1 for all text tokens on canvas in Light Mode', () => {
    const canvas = light['--pdm-canvas'];
    for (const token of [
      '--pdm-fg',
      '--pdm-fg-secondary',
      '--pdm-fg-tertiary',
      '--pdm-accent-text',
      '--pdm-success-text',
      '--pdm-warning-text',
      '--pdm-danger-text',
      '--pdm-media-text',
      '--pdm-torrent-text',
    ]) {
      expect(contrastRatio(light[token], canvas), `Light ${token} on canvas`).toBeGreaterThanOrEqual(4.5);
    }
    expect(contrastRatio(light['--pdm-on-accent'], light['--pdm-accent-fill'])).toBeGreaterThanOrEqual(4.5);
  });

  it('passes >= 4.5:1 for all text tokens on canvas in Dark Mode', () => {
    const canvas = dark['--pdm-canvas'];
    for (const token of [
      '--pdm-fg',
      '--pdm-fg-secondary',
      '--pdm-fg-tertiary',
      '--pdm-accent-text',
      '--pdm-success-text',
      '--pdm-warning-text',
      '--pdm-danger-text',
      '--pdm-media-text',
      '--pdm-torrent-text',
    ]) {
      expect(contrastRatio(dark[token], canvas), `Dark ${token} on canvas`).toBeGreaterThanOrEqual(4.5);
    }
    expect(contrastRatio(light['--pdm-on-accent'], dark['--pdm-accent-fill'])).toBeGreaterThanOrEqual(4.5);
  });

  it('passes >= 3.0:1 for all semantic graphic/visualizer tokens on canvas', () => {
    for (const [mode, map] of [
      ['Light', light],
      ['Dark', dark],
    ] as const) {
      const canvas = map['--pdm-canvas'];
      for (const token of [
        '--pdm-accent',
        '--pdm-success',
        '--pdm-warning',
        '--pdm-danger',
        '--pdm-media',
        '--pdm-torrent',
        '--pdm-seg-done',
      ]) {
        expect(contrastRatio(map[token], canvas), `${mode} ${token}`).toBeGreaterThanOrEqual(3.0);
      }
    }
  });
});
