import { useI18n } from '../i18n';
import { videoSite } from '../lib/media';
import { Thumbnail } from './MediaPreview';
import { memo, useEffect, useRef, useState } from 'react';
import { needsSourceRefresh, type Row } from '../types/ipc';
import type { Density } from '../store/usePdmStore';
import { splitMiddleTruncate } from '../lib/format';
import { liveLayer } from '../lib/liveLayer';
import {
  CategoryGlyph,
  CheckCircleIcon,
  DismissIcon,
  FolderIcon,
  InfoIcon,
  PauseIcon,
  PlayIcon,
  RefreshIcon,
} from '../lib/icons';

interface DownloadRowProps {
  row: Row;
  selected: boolean;
  density: Density;
  onSelect: (id: string, multi: boolean) => void;
  onInspect: (id: string) => void;
  onTogglePause: (row: Row) => void;
  onOpen: (id: string) => void;
  onReveal: (id: string) => void;
  onRemove: (row: Row) => void;
  onContextMenu?: (row: Row, x: number, y: number) => void;
}

function getProtocolBadge(row: Row): { label: string; className: string } | null {
  if (row.kind === 'media_hls') return { label: 'HLS', className: 'bg-media-tint text-media-text' };
  if (row.kind === 'media_dash') return { label: 'DASH', className: 'bg-media-tint text-media-text' };
  if (row.kind === 'bittorrent') return { label: 'BT', className: 'bg-torrent-tint text-torrent-text' };
  if (row.protocol === 'h3') return { label: 'H3', className: 'bg-accent-tint text-accent-text' };
  return null;
}

export const DownloadRow = memo(function DownloadRow({
  row,
  selected,
  density,
  onSelect,
  onInspect,
  onTogglePause,
  onReveal,
  onOpen,
  onRemove,
  onContextMenu,
}: DownloadRowProps) {
  const { t, status, locale, relativeTime, errorText } = useI18n();
  const [hovered, setHovered] = useState(false);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const speedRef = useRef<HTMLDivElement | null>(null);
  const etaRef = useRef<HTMLSpanElement | null>(null);
  const pctRef = useRef<HTMLSpanElement | null>(null);
  const bytesRef = useRef<HTMLSpanElement | null>(null);

  const compact = density === 'compact';
  const slotHeight = compact ? 8 : 10;
  const restHeight = compact ? 4 : 6;
  const expandedHeight = compact ? 8 : 10;
  const canvasKey = `row:${row.id}`;

  // Register Canvas 2D with single shared rAF scheduler in LiveLayer
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const unreg = liveLayer.registerCanvas(
      canvasKey,
      row.id,
      canvas,
      slotHeight,
      restHeight,
      expandedHeight,
    );

    const resize = () => {
      const rect = canvas.getBoundingClientRect();
      const dpr = Math.max(1, window.devicePixelRatio || 1);
      const w = Math.max(1, Math.round(rect.width * dpr));
      const h = Math.max(1, Math.round(slotHeight * dpr));
      if (canvas.width !== w || canvas.height !== h) {
        canvas.width = w;
        canvas.height = h;
      }
      liveLayer.markCanvasResized(canvasKey);
    };
    resize();

    const ro = new ResizeObserver(resize);
    ro.observe(canvas);
    return () => {
      ro.disconnect();
      unreg();
    };
  }, [canvasKey, row.id, slotHeight, restHeight, expandedHeight]);

  useEffect(() => {
    liveLayer.updateCanvasState(canvasKey, hovered || selected, null);
  }, [canvasKey, hovered, selected, compact]);

  // Register imperative 4Hz metric DOM nodes (zero React re-renders on byte ticks)
  useEffect(() => {
    return liveLayer.registerText(row.id, {
      speedEl: speedRef.current,
      etaEl: etaRef.current,
      pctEl: pctRef.current,
      bytesEl: bytesRef.current,
    });
  }, [row.id, row.status, compact, locale]);

  const { head, tail } = splitMiddleTruncate(row.filename);
  const badge = getProtocolBadge(row);
  const site = videoSite(row.host ?? '') ?? row.host;
  const source = site === 'bili' ? t('bili') : site;
  const completed = row.status === 'completed';
  const failed = row.status === 'failed';
  const canPause = ['queued', 'running', 'probing'].includes(row.status);
  const transitioning = row.status === 'pausing' || row.status === 'deleting';
  const action = transitioning ? status(row.status) : canPause ? t('pause') : row.status === 'canceled' ? t('newDownload') :
    needsSourceRefresh(row) ? t('refresh') : failed ? t('retry') : t('resume');
  const label = row.error?.code === 'RATE_LIMITED' ? t('rateLimited') : status(row.status);
  const failureReason = failed && row.error ? errorText(row.error) : null;
  const note = row.diagnostic_hint?.trim() || (row.diagnostic_code ? errorText({ code: row.diagnostic_code }) :
    row.integrity_state && row.integrity_state !== 'unverified' ? t(row.integrity_state) : null);
  const meta = [source, row.quality_label, !failureReason && note, completed && row.completed_ms && relativeTime(row.completed_ms)].filter(Boolean).join(' · ');
  const glyph = <div className="file-glyph" data-category={row.category}>
    <CategoryGlyph category={row.category} kind={row.kind} size={compact ? 19 : 23} />
  </div>;
  return <div role="option" aria-selected={selected} tabIndex={0} className="download-row group"
    onClick={e => onSelect(row.id, e.ctrlKey || e.metaKey)} onDoubleClick={() => completed ? onOpen(row.id) : onInspect(row.id)}
    onContextMenu={e => {
      if (!onContextMenu) return;
      e.preventDefault();
      if (!selected) onSelect(row.id, false);
      onContextMenu(row, e.clientX, e.clientY);
    }}
    onMouseEnter={() => setHovered(true)} onMouseLeave={() => setHovered(false)}
    onKeyDown={e => {
      if (e.target !== e.currentTarget) return;
      if (e.key === ' ' && !transitioning) { e.preventDefault(); onTogglePause(row); }
      if (e.key === 'Enter') onInspect(row.id);
    }}>
    {row.thumbnail_id ? <div className="cover"><Thumbnail id={row.thumbnail_id} fallback={glyph} /></div> : glyph}
    <div className="min-w-0 flex-1">
      <div className="flex items-center gap-2">
        <h3 title={row.filename} className="flex min-w-0 text-row-title font-semibold"><span className="overflow-hidden text-ellipsis whitespace-pre">{head}</span><span className="shrink-0 whitespace-pre">{tail}</span></h3>
        {badge && <span className={'rounded-xs px-1 text-badge ' + badge.className}>{badge.label}</span>}
      </div>
      <canvas ref={canvasRef} aria-hidden="true" className="my-1 block w-full" style={{ height: slotHeight }} />
      <div className="flex items-center gap-2 text-meta text-fg-secondary">
        <span className={`min-w-0 flex-1 truncate ${failureReason ? 'text-danger-text' : ''}`} title={row.diagnostic_hint || (failureReason ? `${meta} · ${failureReason}` : meta)}>
          {failureReason ? `${meta ? `${meta} · ` : ''}${failureReason}` : meta}
        </span>
        <span ref={bytesRef} className="shrink-0" /><span ref={pctRef} className="min-w-9 text-right font-semibold" />
      </div>
    </div>
    <div className="row-state" data-status={row.status} title={row.error ? errorText(row.error) : label}>
      <div className="flex items-center justify-end gap-1 font-medium">{completed && <CheckCircleIcon size={15} />}{label}</div>
      <div className={row.status === 'running' ? 'text-metric' : 'hidden'} ref={speedRef} />
      <span className="text-meta text-fg-secondary" ref={etaRef} />
    </div>
    <div className="row-actions" onClick={e => e.stopPropagation()} onDoubleClick={e => e.stopPropagation()}>
      {completed && <button className="icon-btn" title={t('openFile')} aria-label={t('openFile')} onClick={() => onOpen(row.id)}><CheckCircleIcon size={17} /></button>}
      {(transitioning || canPause || failed || row.status === 'paused' || row.status === 'canceled') && <button disabled={transitioning} className="icon-btn" title={action} aria-label={action} onClick={() => onTogglePause(row)}>
        {canPause || transitioning ? <PauseIcon size={16} /> : failed ? <RefreshIcon size={16} /> : <PlayIcon size={16} />}
      </button>}
      <button className="icon-btn" title={t('reveal')} aria-label={t('reveal')} onClick={() => onReveal(row.id)}><FolderIcon size={17} /></button>
      <button className="icon-btn" title={t('inspect')} aria-label={t('inspect')} onClick={() => onInspect(row.id)}><InfoIcon size={17} /></button>
      <button className="icon-btn text-danger-text" title={t('remove')} aria-label={t('remove')} onClick={() => onRemove(row)}><DismissIcon size={15} /></button>
    </div>
  </div>;
});
