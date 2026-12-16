// 96-byte (128-char Base64URL) 128-bin SegmentMap codec & Canvas 2D renderer
// Aligned 1-to-1 with docs/protocol-and-ipc.md §4.3 & docs/design-system.md §5.6

import type { TaskStatus, WorkerInfo } from '../types/ipc';

export const SEGMENT_MAP_BYTES = 96;
export const SEGMENT_BIN_COUNT = 128;
export const SEGMENT_CURSOR_SLOTS = 32;

const B64URL_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';
const B64URL_LOOKUP = new Uint8Array(128).fill(255);
for (let i = 0; i < B64URL_ALPHABET.length; i++) {
  B64URL_LOOKUP[B64URL_ALPHABET.charCodeAt(i)] = i;
}

/**
 * Decodes a 128-char Base64URL string into a reused 96-byte Uint8Array without heap allocation.
 * Bytes [0..64): 128 x 4-bit completion bins (0..15)
 * Bytes [64..96): 32 x 8-bit worker cursors (0..254 normalized, 255 = inactive)
 */
export function decodeSegmentMap(encoded: string, out: Uint8Array): boolean {
  if (encoded.length !== 128 || out.length < SEGMENT_MAP_BYTES) return false;
  let o = 0;
  for (let i = 0; i < 128; i += 4) {
    const c0 = encoded.charCodeAt(i);
    const c1 = encoded.charCodeAt(i + 1);
    const c2 = encoded.charCodeAt(i + 2);
    const c3 = encoded.charCodeAt(i + 3);
    if (c0 >= 128 || c1 >= 128 || c2 >= 128 || c3 >= 128) return false;
    const v0 = B64URL_LOOKUP[c0];
    const v1 = B64URL_LOOKUP[c1];
    const v2 = B64URL_LOOKUP[c2];
    const v3 = B64URL_LOOKUP[c3];
    if ((v0 | v1 | v2 | v3) === 255) return false;
    out[o++] = (v0 << 2) | (v1 >> 4);
    out[o++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
    out[o++] = ((v2 & 0x03) << 6) | v3;
  }
  return true;
}

/**
 * Encodes a 96-byte buffer into a 128-char Base64URL string (used by MockDaemon & unit tests).
 */
export function encodeSegmentMap(bytes: Uint8Array): string {
  if (bytes.length < SEGMENT_MAP_BYTES) {
    throw new Error(`Expected ${SEGMENT_MAP_BYTES} bytes, got ${bytes.length}`);
  }
  let out = '';
  for (let i = 0; i < SEGMENT_MAP_BYTES; i += 3) {
    const b0 = bytes[i];
    const b1 = bytes[i + 1];
    const b2 = bytes[i + 2];
    out +=
      B64URL_ALPHABET[b0 >> 2] +
      B64URL_ALPHABET[((b0 & 0x03) << 4) | (b1 >> 4)] +
      B64URL_ALPHABET[((b1 & 0x0f) << 2) | (b2 >> 6)] +
      B64URL_ALPHABET[b2 & 0x3f];
  }
  return out;
}

export function getBinValue(buf: Uint8Array, binIndex: number): number {
  const byte = buf[binIndex >> 1];
  return (binIndex & 1) === 0 ? byte & 0x0f : (byte >> 4) & 0x0f;
}

export function setBinValue(buf: Uint8Array, binIndex: number, val: number): void {
  const clamped = Math.max(0, Math.min(15, val | 0));
  const idx = binIndex >> 1;
  if ((binIndex & 1) === 0) {
    buf[idx] = (buf[idx] & 0xf0) | clamped;
  } else {
    buf[idx] = (buf[idx] & 0x0f) | (clamped << 4);
  }
}

export interface VisualizerPalette {
  track: string;
  done: string;
  reserved: string;
  head: string;
  headGlow: string;
  sheen: string;
  stalled: string;
  stalledReserved: string;
  paused: string;
  failed: string;
  failedTrack: string;
  complete: string;
  completeFlash: string;
  mux: string;
  torrent: string;
  isDark: boolean;
  forcedColors: boolean;
}

export function readVisualizerPalette(): VisualizerPalette {
  const html = document.documentElement;
  const cs = getComputedStyle(html);
  const forcedColors =
    typeof window !== 'undefined' &&
    typeof window.matchMedia === 'function' &&
    window.matchMedia('(forced-colors: active)').matches;
  const isDark = html.getAttribute('data-theme') === 'dark';

  if (forcedColors) {
    return {
      track: 'Canvas',
      done: 'Highlight',
      reserved: 'Highlight',
      head: 'CanvasText',
      headGlow: 'transparent',
      sheen: 'Highlight',
      stalled: 'Highlight',
      stalledReserved: 'Highlight',
      paused: 'GrayText',
      failed: 'Mark',
      failedTrack: 'Canvas',
      complete: 'Highlight',
      completeFlash: 'Highlight',
      mux: 'Highlight',
      torrent: 'Highlight',
      isDark,
      forcedColors: true,
    };
  }

  const get = (name: string, fallback: string) => cs.getPropertyValue(name).trim() || fallback;
  return {
    track: get('--pdm-seg-track', 'rgba(0,0,0,0.075)'),
    done: get('--pdm-seg-done', '#007AFF'),
    reserved: get('--pdm-seg-reserved', 'rgba(0,122,255,0.28)'),
    head: get('--pdm-seg-head', '#0047C2'),
    headGlow: get('--pdm-seg-head-glow', 'rgba(0,122,255,0)'),
    sheen: get('--pdm-seg-sheen', '#5AA9FF'),
    stalled: get('--pdm-seg-stalled', '#C77700'),
    stalledReserved: get('--pdm-seg-stalled-reserved', 'rgba(199,119,0,0.26)'),
    paused: get('--pdm-seg-paused', '#8E8E95'),
    failed: get('--pdm-seg-failed', '#E0352B'),
    failedTrack: get('--pdm-seg-failed-track', 'rgba(224,53,43,0.12)'),
    complete: get('--pdm-seg-complete', '#1E9E4A'),
    completeFlash: get('--pdm-seg-complete-flash', '#34C759'),
    mux: get('--pdm-seg-mux', '#9B4FD9'),
    torrent: get('--pdm-seg-torrent', '#0E8FA6'),
    isDark,
    forcedColors: false,
  };
}

export interface DrawSegmentBarOptions {
  ctx: CanvasRenderingContext2D;
  widthPx: number;
  slotHeightPx: number;
  barHeightPx: number;
  dpr: number;
  palette: VisualizerPalette;
  status: TaskStatus;
  kind: 'http' | 'media_hls' | 'media_dash' | 'bittorrent';
  rateLimited: boolean;
  fractionPpm: number | null;
  totalBytes: number | null;
  mapBuf: Uint8Array | null;
  workers?: WorkerInfo[];
  highlightSlot?: number | null;
  emphasized: boolean; // hovered / selected / inspector (controls S8 glow & sheen)
  completeElapsedMs: number | null; // ms since completion for 0ms snap -> 420ms settle -> 2s fade
  nowMs: number;
}

function drawRoundedRectPath(
  ctx: CanvasRenderingContext2D,
  x: number,
  y: number,
  w: number,
  h: number,
  r: number,
) {
  const radius = Math.min(r, h / 2, w / 2);
  ctx.beginPath();
  ctx.moveTo(x + radius, y);
  ctx.lineTo(x + w - radius, y);
  ctx.arcTo(x + w, y, x + w, y + radius, radius);
  ctx.lineTo(x + w, y + h - radius);
  ctx.arcTo(x + w, y + h, x + w - radius, y + h, radius);
  ctx.lineTo(x + radius, y + h);
  ctx.arcTo(x, y + h, x, y + h - radius, radius);
  ctx.lineTo(x, y + radius);
  ctx.arcTo(x, y, x + radius, y, radius);
  ctx.closePath();
}

export function drawSegmentBar(opts: DrawSegmentBarOptions): void {
  const {
    ctx,
    widthPx,
    slotHeightPx,
    barHeightPx,
    dpr,
    palette,
    status,
    kind,
    rateLimited,
    fractionPpm,
    totalBytes,
    mapBuf,
    workers,
    highlightSlot,
    emphasized,
    completeElapsedMs,
    nowMs,
  } = opts;

  ctx.clearRect(0, 0, widthPx, slotHeightPx);
  if (widthPx <= 2 || barHeightPx <= 0) return;

  // Completed rows fade bar out after 2s (or stay serene if already completed prior) unless hovered/selected (S2)
  let globalBarAlpha = 1;
  if (status === 'completed' && !emphasized) {
    if (completeElapsedMs == null) return;
    if (completeElapsedMs > 2000) {
      const fadeProgress = Math.min(1, (completeElapsedMs - 2000) / 320);
      globalBarAlpha = 1 - fadeProgress;
      if (globalBarAlpha <= 0.01) return;
    }
  }

  const y = Math.round((slotHeightPx - barHeightPx) / 2);
  const h = Math.max(2, Math.round(barHeightPx));
  const r = h / 2;

  ctx.save();
  ctx.globalAlpha = globalBarAlpha;
  drawRoundedRectPath(ctx, 0, y, widthPx, h, r);
  ctx.clip();

  // 1. Track background
  ctx.fillStyle = status === 'failed' ? palette.failedTrack : palette.track;
  ctx.fillRect(0, y, widthPx, h);

  // Completed snap -> settle
  if (status === 'completed') {
    const isFlash = completeElapsedMs != null && completeElapsedMs < 420;
    ctx.fillStyle = isFlash ? palette.completeFlash : palette.complete;
    ctx.fillRect(0, y, widthPx, h);
    ctx.restore();
    return;
  }

  // Muxing or Verifying determinate bar
  if (status === 'muxing' || status === 'verifying' || status === 'finalizing') {
    const frac = fractionPpm != null ? Math.min(1, Math.max(0.05, fractionPpm / 1_000_000)) : 0.72;
    ctx.fillStyle = status === 'muxing' ? palette.mux : palette.complete;
    if (status === 'verifying') ctx.globalAlpha = 0.6;
    ctx.fillRect(0, y, Math.round(widthPx * frac), h);
    ctx.restore();
    return;
  }

  // Pick fill hue by state/kind
  let doneColor = kind === 'bittorrent' ? palette.torrent : palette.done;
  if (status === 'paused' || status === 'pausing' || status === 'queued' || status === 'canceled') {
    doneColor = palette.paused;
  } else if (status === 'failed') {
    doneColor = palette.failed;
  }

  // 2. Done coverage from 128-bin SegmentMap (or fallback single progress fraction)
  if (mapBuf) {
    ctx.fillStyle = doneColor;
    const binW = widthPx / SEGMENT_BIN_COUNT;
    let runStart = -1;

    for (let i = 0; i < SEGMENT_BIN_COUNT; i++) {
      const v = getBinValue(mapBuf, i);
      if (v === 15) {
        if (runStart === -1) runStart = i;
      } else {
        if (runStart !== -1) {
          const rx = Math.floor(runStart * binW);
          const rxEnd = Math.ceil(i * binW);
          ctx.globalAlpha = globalBarAlpha;
          ctx.fillRect(rx, y, Math.max(1, rxEnd - rx), h);
          runStart = -1;
        }
        if (v > 0) {
          const rx = Math.floor(i * binW);
          const rxEnd = Math.ceil((i + 1) * binW);
          ctx.globalAlpha = globalBarAlpha * (v / 15);
          ctx.fillRect(rx, y, Math.max(1, rxEnd - rx), h);
        }
      }
    }
    if (runStart !== -1) {
      const rx = Math.floor(runStart * binW);
      ctx.globalAlpha = globalBarAlpha;
      ctx.fillRect(rx, y, widthPx - rx, h);
    }
    ctx.globalAlpha = globalBarAlpha;
  } else if (fractionPpm != null && fractionPpm > 0) {
    ctx.fillStyle = doneColor;
    ctx.fillRect(0, y, Math.round(widthPx * (fractionPpm / 1_000_000)), h);
  }

  // 3. Reserved ranges & 1-device-px worker seams (when Inspector Worker[] present)
  const isRunning = status === 'running';
  if (isRunning && workers && workers.length > 0 && totalBytes && totalBytes > 0) {
    for (const w of workers) {
      const dimmed = highlightSlot != null && highlightSlot !== w.slot;
      const startX = Math.floor((w.cursor_byte / totalBytes) * widthPx);
      const endX =
        w.end_excl != null
          ? Math.ceil((w.end_excl / totalBytes) * widthPx)
          : widthPx;
      if (endX > startX) {
        ctx.fillStyle = rateLimited ? palette.stalledReserved : palette.reserved;
        ctx.globalAlpha = globalBarAlpha * (dimmed ? 0.3 : 1);
        ctx.fillRect(startX, y, endX - startX, h);
      }
    }

    // 1-device-px destination-out seams at worker start boundaries (Serenity Rule S2: see N workers in 1 hue)
    ctx.save();
    ctx.globalCompositeOperation = 'destination-out';
    ctx.fillStyle = '#000';
    for (const w of workers) {
      if (w.start_byte > 0) {
        const sx = Math.round((w.start_byte / totalBytes) * widthPx);
        ctx.fillRect(sx, y, Math.max(1, Math.round(dpr)), h);
      }
    }
    ctx.restore();
    ctx.globalAlpha = globalBarAlpha;
  }

  // 4. Write-head ticks & earned glow/sheen (S8)
  if (isRunning && mapBuf) {
    const headWidth = Math.max(2, Math.round(2 * dpr));
    const sheenWidth = Math.round(12 * dpr);
    const pulseAlpha = rateLimited
      ? 0.45 + 0.55 * (0.5 + 0.5 * Math.sin((nowMs / 1600) * Math.PI * 2))
      : 1;

    for (let slot = 0; slot < SEGMENT_CURSOR_SLOTS; slot++) {
      const posByte = mapBuf[64 + slot];
      if (posByte === 255) continue;
      const cx = Math.round((posByte / 254) * (widthPx - headWidth));
      const dimmed = highlightSlot != null && highlightSlot !== slot;

      // Leading-edge sheen on hovered / selected / inspector only
      if (emphasized && !rateLimited && !palette.forcedColors && cx > 4) {
        const grad = ctx.createLinearGradient(cx - sheenWidth, y, cx, y);
        grad.addColorStop(0, 'rgba(90, 169, 255, 0)');
        grad.addColorStop(1, palette.sheen);
        ctx.save();
        ctx.globalAlpha = globalBarAlpha * (dimmed ? 0.25 : 0.75);
        ctx.fillStyle = grad;
        ctx.fillRect(Math.max(0, cx - sheenWidth), y, sheenWidth, h);
        ctx.restore();
      }

      // 2px write-head tick
      ctx.save();
      ctx.globalAlpha = globalBarAlpha * pulseAlpha * (dimmed ? 0.3 : 1);
      ctx.fillStyle = rateLimited ? palette.stalled : palette.head;
      if (emphasized && palette.isDark && !rateLimited && !palette.forcedColors) {
        ctx.shadowColor = palette.headGlow;
        ctx.shadowBlur = 6 * dpr;
      }
      ctx.fillRect(cx, y, headWidth, h);
      ctx.restore();
    }
  }

  // High-contrast Windows Contrast Theme border
  if (palette.forcedColors) {
    ctx.strokeStyle = 'CanvasText';
    ctx.lineWidth = Math.max(1, dpr);
    drawRoundedRectPath(ctx, 0.5, y + 0.5, widthPx - 1, h - 1, r);
    ctx.stroke();
  }

  ctx.restore();
}
