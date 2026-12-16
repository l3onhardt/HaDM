// Imperative LiveLayer: 4Hz DOM text updates + single idle-sleeping rAF Canvas scheduler
// Zero React re-renders on byte/speed telemetry ticks (docs/design-system.md §7.3)

import type { Progress, Row, WorkerInfo } from '../types/ipc';
import { formatBytes, formatEta, formatPercent, formatSpeed, type UnitSystem } from './format';
import {
  decodeSegmentMap,
  drawSegmentBar,
  readVisualizerPalette,
  SEGMENT_MAP_BYTES,
  type VisualizerPalette,
} from './segmentMap';

interface CanvasEntry {
  key: string;
  taskId: string;
  canvas: HTMLCanvasElement;
  ctx: CanvasRenderingContext2D;
  restHeight: number;
  expandedHeight: number;
  slotHeight: number;
  currentHeight: number;
  targetHeight: number;
  emphasized: boolean;
  highlightSlot: number | null;
  dirty: boolean;
}

interface TextBindings {
  speedEl: HTMLElement | null;
  etaEl: HTMLElement | null;
  pctEl: HTMLElement | null;
  bytesEl: HTMLElement | null;
  lastSpeed: string;
  lastEta: string;
  lastEtaAt: number;
  lastPct: string;
  lastBytes: string;
}

class LiveLayer {
  private canvases = new Map<string, CanvasEntry>();
  private textBindings = new Map<string, TextBindings>();
  private maps = new Map<string, Uint8Array>();
  private rows = new Map<string, Row>();
  private workers = new Map<string, WorkerInfo[]>();
  private completedAt = new Map<string, number>();

  private palette: VisualizerPalette | null = null;
  private unitSystem: UnitSystem = 'si';
  private rafId: number | null = null;
  private textTimerId: number | null = null;
  private dirtyTextIds = new Set<string>();
  private observerInstalled = false;

  private ensurePalette(): VisualizerPalette {
    if (!this.palette) {
      this.palette = readVisualizerPalette();
    }
    if (!this.observerInstalled && typeof MutationObserver !== 'undefined') {
      this.observerInstalled = true;
      const mo = new MutationObserver(() => {
        this.palette = readVisualizerPalette();
        this.markAllCanvasesDirty();
      });
      mo.observe(document.documentElement, {
        attributes: true,
        attributeFilter: ['data-theme', 'data-backdrop'],
      });
      if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
        window.matchMedia('(forced-colors: active)').addEventListener('change', () => {
          this.palette = readVisualizerPalette();
          this.markAllCanvasesDirty();
        });
      }
    }
    return this.palette;
  }

  setUnitSystem(system: UnitSystem): void {
    this.unitSystem = system;
    for (const id of this.textBindings.keys()) this.dirtyTextIds.add(id);
    this.flushTextNow();
  }

  ingestRow(row: Row): void {
    const prev = this.rows.get(row.id);
    if (prev && prev.status !== 'completed' && row.status === 'completed') {
      this.completedAt.set(row.id, performance.now());
    }
    this.rows.set(row.id, row);
    this.dirtyTextIds.add(row.id);
    this.markTaskCanvasesDirty(row.id);
    this.ensureTextLoop();
  }

  currentRow(row: Row): Row {
    const latest = this.rows.get(row.id);
    return latest?.rev === row.rev ? latest : row;
  }

  ingestProgress(p: Progress): void {
    const existing = this.rows.get(p.id);
    if (!existing) return;
    if (p.rev < existing.rev) return;
    this.rows.set(p.id, { ...existing, ...p });
    this.dirtyTextIds.add(p.id);
    this.markTaskCanvasesDirty(p.id);
    this.ensureTextLoop();
  }

  ingestSegmentMap(taskId: string, encoded: string): void {
    let buf = this.maps.get(taskId);
    if (!buf) {
      buf = new Uint8Array(SEGMENT_MAP_BYTES);
      this.maps.set(taskId, buf);
    }
    if (decodeSegmentMap(encoded, buf)) {
      this.markTaskCanvasesDirty(taskId);
    }
  }

  ingestWorkers(taskId: string, workers: WorkerInfo[]): void {
    this.workers.set(taskId, workers);
    this.markTaskCanvasesDirty(taskId);
  }

  registerCanvas(
    key: string,
    taskId: string,
    canvas: HTMLCanvasElement,
    slotHeight: number,
    restHeight: number,
    expandedHeight: number,
  ): () => void {
    const ctx = canvas.getContext('2d');
    if (!ctx) return () => {};
    const entry: CanvasEntry = {
      key,
      taskId,
      canvas,
      ctx,
      slotHeight,
      restHeight,
      expandedHeight,
      currentHeight: restHeight,
      targetHeight: restHeight,
      emphasized: false,
      highlightSlot: null,
      dirty: true,
    };
    this.canvases.set(key, entry);
    this.scheduleRaf();
    return () => {
      this.canvases.delete(key);
    };
  }

  updateCanvasState(
    key: string,
    emphasized: boolean,
    highlightSlot: number | null = null,
  ): void {
    const entry = this.canvases.get(key);
    if (!entry) return;
    const nextTarget = emphasized ? entry.expandedHeight : entry.restHeight;
    if (
      entry.emphasized !== emphasized ||
      entry.targetHeight !== nextTarget ||
      entry.highlightSlot !== highlightSlot
    ) {
      entry.emphasized = emphasized;
      entry.targetHeight = nextTarget;
      entry.highlightSlot = highlightSlot;
      entry.dirty = true;
      this.scheduleRaf();
    }
  }

  markCanvasResized(key: string): void {
    const entry = this.canvases.get(key);
    if (!entry) return;
    entry.dirty = true;
    this.scheduleRaf();
  }

  registerText(
    taskId: string,
    refs: {
      speedEl?: HTMLElement | null;
      etaEl?: HTMLElement | null;
      pctEl?: HTMLElement | null;
      bytesEl?: HTMLElement | null;
    },
  ): () => void {
    this.textBindings.set(taskId, {
      speedEl: refs.speedEl ?? null,
      etaEl: refs.etaEl ?? null,
      pctEl: refs.pctEl ?? null,
      bytesEl: refs.bytesEl ?? null,
      lastSpeed: '',
      lastEta: '',
      lastEtaAt: 0,
      lastPct: '',
      lastBytes: '',
    });
    this.dirtyTextIds.add(taskId);
    this.flushTextNow();
    return () => {
      this.textBindings.delete(taskId);
    };
  }

  private markTaskCanvasesDirty(taskId: string): void {
    let any = false;
    for (const entry of this.canvases.values()) {
      if (entry.taskId === taskId) {
        entry.dirty = true;
        any = true;
      }
    }
    if (any) this.scheduleRaf();
  }

  private markAllCanvasesDirty(): void {
    for (const entry of this.canvases.values()) entry.dirty = true;
    if (this.canvases.size > 0) this.scheduleRaf();
  }

  private scheduleRaf(): void {
    if (this.rafId !== null || typeof requestAnimationFrame === 'undefined') return;
    this.rafId = requestAnimationFrame(this.tick);
  }

  private tick = (nowMs: number): void => {
    this.rafId = null;
    if (typeof document !== 'undefined' && document.hidden) return;

    const palette = this.ensurePalette();
    const dpr = Math.max(1, window.devicePixelRatio || 1);
    const reducedMotion =
      typeof window !== 'undefined' &&
      typeof window.matchMedia === 'function' &&
      window.matchMedia('(prefers-reduced-motion: reduce)').matches;

    let keepRunning = false;

    for (const entry of this.canvases.values()) {
      const row = this.rows.get(entry.taskId);
      if (!row) continue;

      // Height tween inside fixed slot (zero DOM reflow)
      const hDiff = entry.targetHeight - entry.currentHeight;
      if (Math.abs(hDiff) > 0.08) {
        entry.currentHeight = reducedMotion
          ? entry.targetHeight
          : entry.currentHeight + hDiff * 0.24;
        entry.dirty = true;
        keepRunning = true;
      } else if (entry.currentHeight !== entry.targetHeight) {
        entry.currentHeight = entry.targetHeight;
        entry.dirty = true;
      }

      const rateLimited = row.status === 'running' && row.error?.code === 'RATE_LIMITED';
      if (rateLimited && !reducedMotion) {
        entry.dirty = true;
        keepRunning = true;
      }

      const compAt = this.completedAt.get(entry.taskId);
      let completeElapsedMs: number | null = null;
      if (row.status === 'completed' && compAt != null) {
        completeElapsedMs = nowMs - compAt;
        if (completeElapsedMs < 2400) {
          entry.dirty = true;
          keepRunning = true;
        }
      }

      if (!entry.dirty) continue;
      entry.dirty = false;

      drawSegmentBar({
        ctx: entry.ctx,
        widthPx: entry.canvas.width,
        slotHeightPx: entry.canvas.height,
        barHeightPx: entry.currentHeight * dpr,
        dpr,
        palette,
        status: row.status,
        kind: row.kind,
        rateLimited,
        fractionPpm: row.fraction_ppm,
        totalBytes: row.total_bytes,
        mapBuf: this.maps.get(entry.taskId) ?? null,
        workers: this.workers.get(entry.taskId),
        highlightSlot: entry.highlightSlot,
        emphasized: entry.emphasized,
        completeElapsedMs,
        nowMs,
      });
    }

    if (keepRunning) {
      this.scheduleRaf();
    }
  };

  private ensureTextLoop(): void {
    if (this.textTimerId !== null || typeof window === 'undefined') return;
    this.textTimerId = window.setInterval(() => {
      if (this.dirtyTextIds.size === 0) {
        if (this.textTimerId !== null) {
          clearInterval(this.textTimerId);
          this.textTimerId = null;
        }
        return;
      }
      this.flushTextNow();
    }, 250); // Strict 4 Hz numeric text update cap (Serenity Rule S4)
  }

  private flushTextNow(): void {
    const now = performance.now();
    for (const id of this.dirtyTextIds) {
      const bind = this.textBindings.get(id);
      const row = this.rows.get(id);
      if (!bind || !row) continue;

      const speedStr = row.status === 'running' ? formatSpeed(row.speed_Bps, this.unitSystem) : '—';
      if (bind.speedEl && speedStr !== bind.lastSpeed) {
        bind.speedEl.textContent = speedStr;
        bind.lastSpeed = speedStr;
      }

      const pctStr = formatPercent(row.fraction_ppm, row.status);
      if (bind.pctEl && pctStr !== bind.lastPct) {
        bind.pctEl.textContent = pctStr;
        bind.lastPct = pctStr;
      }

      const etaStr = row.status === 'running' ? formatEta(row.eta_ms, document.documentElement.lang === 'en-US' ? 'en-US' : 'zh-CN') : '';
      if (bind.etaEl && (etaStr !== bind.lastEta && (now - bind.lastEtaAt >= 900 || bind.lastEta === ''))) {
        bind.etaEl.textContent = etaStr;
        bind.lastEta = etaStr;
        bind.lastEtaAt = now;
      }

      const bytesStr =
        row.total_bytes != null
          ? `${formatBytes(row.done_bytes, this.unitSystem)} / ${formatBytes(row.total_bytes, this.unitSystem)}`
          : formatBytes(row.done_bytes, this.unitSystem);
      if (bind.bytesEl && bytesStr !== bind.lastBytes) {
        bind.bytesEl.textContent = bytesStr;
        bind.lastBytes = bytesStr;
      }
    }
    this.dirtyTextIds.clear();
  }
}

export const liveLayer = new LiveLayer();
