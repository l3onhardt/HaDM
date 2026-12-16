import { needsSourceRefresh } from '../types/ipc';
import { useI18n } from '../i18n';
import { useEffect, useRef, useState } from 'react';
import type { Row, SecretPayload, SpeedPoint, TaskDetail } from '../types/ipc';
import { formatByteRange, formatBytes, formatSpeed } from '../lib/format';
import { liveLayer } from '../lib/liveLayer';
import { daemonClient } from '../lib/daemonClient';
import {
  CategoryGlyph,
  ChevronRightIcon,
  CopyIcon,
  DismissIcon,
  EyeIcon,
  FolderIcon,
  LockIcon,
} from '../lib/icons';

const integrityTints = {
  hash_verified: 'bg-success-tint text-success-text',
  validator_matched: 'bg-accent-tint text-accent-text',
  sample_matched: 'bg-warning-tint text-warning-text',
  unverified: 'bg-neutral-tint text-fg-secondary',
};

interface InspectorDrawerProps {
  torrentBusy?: boolean;
  onToggleTorrentSequential?: (taskId: string, sequential: boolean) => void;
  detail: TaskDetail | null;
  open: boolean;
  onClose: () => void;
  onOpenFile: (id: string) => void;
  onRevealFile: (id: string) => void;
  onCopyUrl: (url: string) => void;
  onRetry?: (row: Row) => void;
  onDelete?: (row: Row, deleteFile: boolean) => void;
  onToggleTorrentFile?: (taskId: string, fileIndex: number, selected: boolean) => void;
}

function SpeedSparklineChart({
  history,
  limitBps,
}: {
  history: SpeedPoint[];
  limitBps: number | null;
}) {
  const w = 308;
  const h = 92;
  const pts = history.length >= 2 ? history.slice(-60) : [
    { at_ms: 0, speed_Bps: 0 },
    { at_ms: 1000, speed_Bps: 0 },
  ];
  const peak = Math.max(0, ...pts.map((p) => p.speed_Bps));
  const avg = pts.reduce((a, p) => a + p.speed_Bps, 0) / pts.length;
  const yMax = Math.max(1_000_000, Math.max(peak, limitBps ?? 0) * 1.15);

  const stepX = w / Math.max(1, pts.length - 1);
  let peakIdx = 0;
  const coords = pts.map((p, i) => {
    if (p.speed_Bps >= pts[peakIdx].speed_Bps) peakIdx = i;
    const x = i * stepX;
    const y = h - 4 - (p.speed_Bps / yMax) * (h - 14);
    return { x, y };
  });

  const linePath = `M ${coords.map((c) => `${c.x.toFixed(1)},${c.y.toFixed(1)}`).join(' L ')}`;
  const areaPath = `${linePath} L ${w},${h} L 0,${h} Z`;
  const avgY = h - 4 - (avg / yMax) * (h - 14);
  const limitY = limitBps ? h - 4 - (limitBps / yMax) * (h - 14) : null;
  const peakPt = coords[peakIdx];

  return (
    <div className="relative mt-2.5 overflow-hidden rounded-lg border border-separator bg-grouped p-2">
      <svg viewBox={`0 0 ${w} ${h}`} className="block h-[92px] w-full overflow-visible">
        <defs>
          <linearGradient id="pdmSparkGrad" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor="var(--pdm-accent)" stopOpacity="0.24" />
            <stop offset="100%" stopColor="var(--pdm-accent)" stopOpacity="0" />
          </linearGradient>
        </defs>

        {/* Horizontal 50% and 100% hairline gridlines */}
        <line x1="0" y1={h * 0.5} x2={w} y2={h * 0.5} stroke="var(--pdm-separator)" strokeWidth="1" />
        <line x1="0" y1="10" x2={w} y2="10" stroke="var(--pdm-separator)" strokeWidth="1" />

        {/* Average dashed line */}
        {avg > 0 && (
          <line
            x1="0"
            y1={avgY}
            x2={w}
            y2={avgY}
            stroke="var(--pdm-fg-tertiary)"
            strokeWidth="1"
            strokeDasharray="3 3"
          />
        )}

        {/* Speed limit dashed line */}
        {limitY != null && (
          <line
            x1="0"
            y1={limitY}
            x2={w}
            y2={limitY}
            stroke="var(--pdm-accent)"
            strokeOpacity="0.45"
            strokeWidth="1"
            strokeDasharray="4 3"
          />
        )}

        {/* Area & Line */}
        <path d={areaPath} fill="url(#pdmSparkGrad)" />
        <path
          d={linePath}
          fill="none"
          stroke="var(--pdm-accent)"
          strokeWidth="1.5"
          strokeLinecap="round"
          strokeLinejoin="round"
        />

        {/* Peak marker */}
        {peak > 0 && peakPt && (
          <circle
            cx={peakPt.x}
            cy={peakPt.y}
            r="3"
            fill="var(--pdm-accent)"
            stroke="var(--pdm-surface-inspector)"
            strokeWidth="1.5"
          />
        )}
      </svg>

      <div className="pointer-events-none absolute right-2 top-1.5 font-small text-caption metric text-fg-tertiary">
        {formatSpeed(yMax)}
      </div>
    </div>
  );
}

export function InspectorDrawer({
  detail,
  open,
  onClose,
  onOpenFile,
  onRevealFile,
  onCopyUrl,
  onRetry,
  onDelete,
  onToggleTorrentFile,
  onToggleTorrentSequential,
  torrentBusy,
}: InspectorDrawerProps) {
  const { t, errorText } = useI18n();
  const [highlightSlot, setHighlightSlot] = useState<number | null>(null);
  const [headersExpanded, setHeadersExpanded] = useState(false);
  const [secrets, setSecrets] = useState<SecretPayload | null>(null);
  const [secretNotice, setSecretNotice] = useState<string | null>(null);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);

  const task = detail?.task ?? null;
  const canvasKey = task ? `inspector:${task.id}` : '';

  useEffect(() => {
    setSecrets(null);
    setSecretNotice(null);
    setHighlightSlot(null);
  }, [task?.id]);

  // Register high-contrast 10px Inspector Segment Visualizer
  useEffect(() => {
    if (!open || !task || !canvasRef.current) return;
    const canvas = canvasRef.current;
    const unreg = liveLayer.registerCanvas(canvasKey, task.id, canvas, 14, 10, 10);
    liveLayer.updateCanvasState(canvasKey, true, highlightSlot);

    const resize = () => {
      const rect = canvas.getBoundingClientRect();
      const dpr = Math.max(1, window.devicePixelRatio || 1);
      canvas.width = Math.max(1, Math.round(rect.width * dpr));
      canvas.height = Math.max(1, Math.round(14 * dpr));
      liveLayer.markCanvasResized(canvasKey);
    };
    resize();
    const ro = new ResizeObserver(resize);
    ro.observe(canvas);
    return () => {
      ro.disconnect();
      unreg();
    };
  }, [open, task?.id, canvasKey]);

  useEffect(() => {
    if (!canvasKey) return;
    liveLayer.updateCanvasState(canvasKey, true, highlightSlot);
  }, [canvasKey, highlightSlot]);

  if (!open || !detail || !task) return null;

  const history = detail.history;
  const refresh = needsSourceRefresh(task);
  const diagnostic = task.diagnostic_code?.trim() || task.error?.code;
  const hint = task.diagnostic_hint?.trim();
  const showDiagnostic = (task.status === 'failed' && task.error) || task.diagnostic_code?.trim() || hint ||
    (task.status === 'running' && task.error?.code === 'RATE_LIMITED');
  const message = diagnostic ? errorText({ code: diagnostic }) : '';
  const bt = detail.torrent;
  const peakBps = Math.max(0, ...history.map((p) => p.speed_Bps));
  const avgBps =
    history.length > 0 ? history.reduce((a, p) => a + p.speed_Bps, 0) / history.length : 0;

  const statusPill = (() => {
    if (task.status === 'running' && task.error?.code === 'RATE_LIMITED') {
      return { label: t('rateLimited'), cls: 'bg-warning-tint text-warning-text' };
    }
    switch (task.status) {
      case 'running':
        return { label: t('running'), cls: 'bg-accent-tint text-accent-text' };
      case 'completed':
        return { label: t('completed'), cls: 'bg-success-tint text-success-text' };
      case 'muxing':
        return { label: t('muxing'), cls: 'bg-media-tint text-media-text' };
      case 'failed':
        return { label: t('failed'), cls: 'bg-danger-tint text-danger-text' };
      case 'paused':
        return { label: t('paused'), cls: 'bg-neutral-tint text-fg-secondary' };
      default:
        return { label: t(task.status), cls: 'bg-neutral-tint text-fg-secondary' };
    }
  })();

  const handleRevealSecrets = async () => {
    try {
      const res = await daemonClient.revealSensitive(task.id, ['url', 'headers']);
      setSecrets(res);
      setSecretNotice(t('visible'));
      window.setTimeout(() => {
        setSecrets(null);
        setSecretNotice(null);
      }, 30_000);
    } catch (err) {
      const code = (err as { code?: string })?.code;
      if (code === 'SECRET_EXPIRED' || String(err).includes('SECRET_EXPIRED')) {
        setSecretNotice(t('expired'));
      } else {
        setSecretNotice(t('decryptFail'));
      }
    }
  };

  return (
    <aside
      aria-label={t('inspect')}
      className="inspector hairline-l flex h-full min-h-0 min-w-0 w-inspector shrink-0 flex-col overflow-hidden bg-inspector"
    >
      {/* Sticky Header */}
      <div className="hairline-b shrink-0 p-4">
        <div className="flex items-start gap-3">
          <div className="squircle flex h-9 w-9 shrink-0 items-center justify-center border border-separator bg-grouped text-fg-secondary">
            <CategoryGlyph category={task.category} kind={task.kind} size={19} />
          </div>
          <div className="min-w-0 flex-1">
            <h2
              data-selectable
              className="line-clamp-2 break-words text-title2 text-fg"
            >
              {task.filename}
            </h2>
            <div className="mt-1.5 flex flex-wrap items-center gap-2">
              <span className={`inline-flex h-5 items-center rounded-full px-2 font-small text-badge capitalize ${statusPill.cls}`}>
                {statusPill.label}
              </span>
              {task.integrity_state && <span className={'rounded-full px-2 py-0.5 text-badge ' + integrityTints[task.integrity_state]}>
                {t(task.integrity_state)}
              </span>}
              <span className="metric text-meta text-fg-secondary">
                {formatBytes(task.total_bytes)} · <span className="capitalize">{t(task.category)}</span>
              </span>
            </div>
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label={t('close')}
            className="flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-fg-secondary hover:bg-fill-hover"
          >
            <DismissIcon size={14} />
          </button>
        </div>

        {/* Primary file actions */}
        <div className="mt-3 grid grid-cols-3 gap-2">
          <button
            type="button"
            disabled={task.status !== 'completed'}
            onClick={() => onOpenFile(task.id)}
            className="elev-control h-7 rounded-md border border-border bg-control text-body font-medium text-fg hover:bg-fill-hover disabled:text-fg-disabled disabled:opacity-60"
          >
            {t('open')}
          </button>
          <button
            type="button"
            onClick={() => onRevealFile(task.id)}
            className="elev-control flex h-7 items-center justify-center gap-1 rounded-md border border-border bg-control text-body font-medium text-fg hover:bg-fill-hover"
          >
            <FolderIcon size={13} />
            <span>{t('folder')}</span>
          </button>
          <button
            type="button"
            disabled={!detail.has_secrets}
            onClick={() => onCopyUrl(task.id)}
            className="elev-control flex h-7 items-center justify-center gap-1 rounded-md border border-border bg-control text-body font-medium text-fg hover:bg-fill-hover"
          >
            <CopyIcon size={13} />
            <span>{t('copyUrl')}</span>
          </button>
        </div>
        {onDelete && (
          <div className="mt-2 flex gap-2">
            <button
              type="button"
              onClick={() => onDelete(task, false)}
              className="elev-control flex h-7 flex-1 items-center justify-center rounded-md border border-border bg-control text-meta font-medium text-fg-secondary hover:bg-fill-hover hover:text-fg"
            >
              {t('removeOnly')}
            </button>
            <button
              type="button"
              onClick={() => onDelete(task, true)}
              className="elev-control flex h-7 flex-1 items-center justify-center rounded-md border border-danger-tint bg-danger-tint text-meta font-medium text-danger-text hover:opacity-90"
            >
              {t('deleteConfirmWithFile')}
            </button>
          </div>
        )}
      </div>

      {/* Scrollable Inspector Sections */}
      <div className="scroll-quiet min-h-0 flex-1 overflow-y-auto p-4 pb-8 [overflow-wrap:anywhere]">
        {showDiagnostic && (
          <section aria-label={t('xray')} className={'mb-4 space-y-1.5 rounded-lg p-3 text-meta ' +
            (task.status === 'failed' ? 'bg-danger-tint text-danger-text' : 'bg-warning-tint text-warning-text')}>
            <div className="flex items-center justify-between gap-2">
              <h3 className="font-semibold">{t('xray')}</h3>
              {onRetry && (refresh || (task.status === 'failed' && task.error?.retryable)) && (
                <button type="button" onClick={() => onRetry(task)}
                  className="elev-control h-7 shrink-0 rounded-md border border-border bg-control px-2.5 text-meta font-semibold text-fg hover:bg-fill-hover">
                  {t(refresh ? 'refresh' : 'retry')}
                </button>
              )}
            </div>
            {diagnostic && <p data-selectable className="font-mono text-mono-sm">{diagnostic}
              {task.error?.details?.upstream_status ? ' (HTTP ' + task.error.details.upstream_status + ')' : ''}
            </p>}
            {message && <p data-selectable>{message}</p>}
            {hint && hint !== message && <p data-selectable className="text-fg">{hint}</p>}
          </section>
        )}

        {/* 1. Speed Sparkline */}
        <section>
          <h3 className="font-small text-section text-fg-secondary">{t('speed')}</h3>
          <div className="mt-2 grid grid-cols-3 gap-2">
            <div>
              <div className="font-small text-caption text-fg-secondary">{t('current')}</div>
              <div className="metric text-metric-lg text-fg">{formatSpeed(task.speed_Bps)}</div>
            </div>
            <div>
              <div className="font-small text-caption text-fg-secondary">{t('average')}</div>
              <div className="metric text-metric-lg text-fg">{formatSpeed(avgBps)}</div>
            </div>
            <div>
              <div className="font-small text-caption text-fg-secondary">{t('peak')}</div>
              <div className="metric text-metric-lg text-fg">{formatSpeed(peakBps)}</div>
            </div>
          </div>
          <SpeedSparklineChart history={history} limitBps={detail.speed_limit_Bps} />
        </section>

        {/* 2. Segments & Active Connections (or BitTorrent Pieces & Swarm) */}
        <section className="hairline-t mt-4 pt-4">
          <div className="flex items-center justify-between">
            <h3 className="font-small text-section text-fg-secondary">
              {task.kind === 'bittorrent' ? t('pieces') : t('segments')}
            </h3>
            <span className="metric font-small text-caption text-fg-secondary">
              {task.kind === 'bittorrent' && bt
                ? t('peers', { s: bt.seeds_connected, p: bt.peers_connected })
                : t('workers', { count: detail.workers.length })}
            </span>
          </div>

          <div className="mt-2.5 h-[14px] w-full overflow-hidden rounded-full">
            <canvas ref={canvasRef} aria-hidden="true" className="block h-full w-full" />
          </div>
          <div className="metric mt-1 flex justify-between font-small text-caption text-fg-tertiary">
            <span>0%</span>
            <span>25%</span>
            <span>50%</span>
            <span>75%</span>
            <span>100%</span>
          </div>

          {/* BitTorrent Swarm Metrics & Selectable Multi-File Checklist */}
          {bt && (
            <div className="mt-3 space-y-3">
              <div className="space-y-2 rounded-lg border border-separator p-2.5 text-meta">
                <div className="flex flex-wrap items-center justify-between gap-1">
                  <span>{t('trackers')} <strong className="metric">{bt.trackers_ok ?? 0}/{bt.trackers_total ?? 0}</strong></span>
                  <span className="rounded-full bg-torrent-tint px-2 py-0.5 text-badge text-torrent-text">
                    {t(bt.is_private ? 'privateDht' : bt.dht_active ? 'dhtRunning' : 'dhtIdle')}
                  </span>
                </div>
                <p className="metric text-fg-secondary">{t('peerFunnel', {
                  found: bt.discovered_peers ?? 0, handshakes: bt.handshaked_peers ?? 0, active: bt.active_downloading_peers ?? 0,
                })}</p>
                <div className="flex items-center gap-2">
                  <span>{t('availability')}</span>
                  <div className="h-1.5 flex-1 overflow-hidden rounded-full bg-neutral-tint">
                    <div className="h-full rounded-full bg-torrent" style={{ width: (bt.known_availability_pct ?? 0) + '%' }} />
                  </div>
                  <strong className="metric">{bt.known_availability_pct ?? 0}%</strong>
                </div>
                {task.status === 'running' && (bt.active_downloading_peers === 0 || bt.known_availability_pct === 0) &&
                  <p className="rounded-md bg-warning-tint p-2 text-warning-text">
                    {t(bt.known_availability_pct === 0 ? 'waitingPieces' : 'waitingPeers')}
                  </p>}
              </div>
              <div className="fields">
                <label className="flex items-center justify-between gap-2 font-medium">
                  {t('sequential')}
                  <input type="checkbox" role="switch" checked={bt.sequential ?? false}
                    disabled={torrentBusy || !bt.files.length || !onToggleTorrentSequential}
                    onChange={e => onToggleTorrentSequential?.(task.id, e.target.checked)} />
                </label>
                <p className="mt-1 text-meta text-fg-secondary">{t('firstPieces')}</p>
              </div>
              <div className="grid grid-cols-2 gap-2 rounded-lg border border-separator bg-grouped p-2.5">
                <div>
                  <div className="font-small text-caption text-fg-secondary">{t('swarm')}</div>
                  <div className="metric text-body font-medium text-torrent-text">
                    {bt.seeds_connected} · {bt.peers_connected}
                  </div>
                </div>
                <div>
                  <div className="font-small text-caption text-fg-secondary">{t('upload')}</div>
                  <div className="metric text-body font-medium text-fg">
                    ↑ {formatSpeed(bt.upload_speed_Bps)}
                  </div>
                </div>
                <div>
                  <div className="font-small text-caption text-fg-secondary">{t('uploaded')}</div>
                  <div className="metric text-body text-fg">
                    {formatBytes(bt.uploaded_bytes)}
                  </div>
                </div>
                <div>
                  <div className="font-small text-caption text-fg-secondary">{t('ratio')}</div>
                  <div className="metric text-body font-medium text-fg">
                    {bt.share_ratio.toFixed(2)}×
                  </div>
                </div>
              </div>

              <div className="flex items-center justify-between gap-2 text-meta">
                <span className="font-small text-caption text-fg-secondary">{t('hash')}</span>
                <span
                  data-selectable
                  title={bt.info_hash}
                  className="truncate font-mono text-mono-sm text-fg-secondary"
                >
                  {bt.info_hash}
                </span>
              </div>

              {bt.files.length > 0 && (
                <div>
                  <div className="mb-1.5 flex items-center justify-between">
                    <span className="font-small text-section text-fg-secondary">{t('files')}</span>
                    <span className="metric font-small text-caption text-fg-secondary">
                      {bt.files.filter((f) => f.selected).length}/{bt.files.length} {t('selected')}
                    </span>
                  </div>
                  <div className="max-h-[180px] overflow-y-auto rounded-lg border border-separator bg-grouped divide-y divide-separator scroll-quiet">
                    {bt.files.map((file) => (
                      <label
                        key={file.index}
                        className="flex cursor-pointer items-center gap-2 px-2.5 py-1.5 hover:bg-row-hover"
                      >
                        <input
                          type="checkbox"
                          disabled={torrentBusy}
                          checked={file.selected}
                          onChange={(e) => onToggleTorrentFile?.(task.id, file.index, e.target.checked)}
                          className="h-3.5 w-3.5 shrink-0 accent-torrent"
                        />
                        <span
                          title={file.path}
                          className={`min-w-0 flex-1 truncate text-meta ${
                            file.selected ? 'text-fg' : 'text-fg-tertiary line-through'
                          }`}
                        >
                          {file.path}
                        </span>
                        <span className="metric shrink-0 font-small text-caption text-fg-secondary">
                          {formatBytes(file.length)}
                        </span>
                      </label>
                    ))}
                  </div>
                </div>
              )}
            </div>
          )}

          {detail.workers.length > 0 && (
            <div className="mt-2.5 flex flex-col gap-0.5">
              {detail.workers.map((w) => (
                <div
                  key={w.slot}
                  onMouseEnter={() => setHighlightSlot(w.slot)}
                  onMouseLeave={() => setHighlightSlot(null)}
                  className="grid h-7 grid-cols-[20px_minmax(0,1fr)_72px_30px] items-center gap-2 rounded-sm px-1.5 hover:bg-row-hover"
                >
                  <span className="metric font-mono text-mono-sm text-fg-tertiary">#{w.slot + 1}</span>
                  <span className="metric truncate font-mono text-mono-sm text-fg">
                    {formatByteRange(w.start_byte, w.end_excl)}
                  </span>
                  <span className="metric text-right text-meta text-fg-secondary">
                    {formatSpeed(w.ewma_Bps)}
                  </span>
                  <span className="flex h-4 items-center justify-center rounded-xs bg-fill-control font-small text-micro uppercase text-fg-secondary">
                    {w.protocol}
                  </span>
                </div>
              ))}
            </div>
          )}
        </section>

        {/* 3. Media Tracks (HLS/DASH) */}
        {detail.media && (
          <section className="hairline-t mt-4 pt-4">
            <h3 className="font-small text-section text-fg-secondary">{t('tracks')}</h3>
            <dl className="mt-2 grid grid-cols-[88px_1fr] gap-y-1.5 text-meta">
              <dt className="text-fg-secondary">{t('protocol')}</dt>
              <dd className="text-value uppercase text-fg">{['hls', 'dash'].includes(detail.media.manifest.protocol) ? detail.media.manifest.protocol : t(detail.media.manifest.protocol as 'paired' | 'progressive')}</dd>
              {detail.media.manifest.tracks.map((tr) => (
                <div key={tr.id} className="contents">
                  <dt className="capitalize text-fg-secondary">{t(tr.role)}</dt>
                  <dd className="text-value text-fg">
                    {tr.label ?? tr.codec ?? tr.id}
                    {tr.width && tr.height ? ` · ${tr.width}×${tr.height}` : ''}
                    {tr.fps_milli ? ' · ' + t('fps', { n: Math.round(tr.fps_milli / 1000) }) : ''}
                    {tr.hdr ? ' · HDR' : ''}
                    {tr.language ? ` · ${tr.language.toUpperCase()}` : ''}
                  </dd>
                </div>
              ))}
              <dt className="text-fg-secondary">{t('encryption')}</dt>
              <dd className="flex items-center gap-1 text-value text-fg">
                {detail.media.manifest.tracks.some((t) => t.encryption === 'aes128') ? (
                  <>
                    <LockIcon size={12} className="text-success" />
                    <span className="text-success-text">AES-128</span>
                  </>
                ) : (
                  t('none')
                )}
              </dd>
              <dt className="text-fg-secondary">{t('output')}</dt>
              <dd className="flex flex-wrap items-center gap-1.5 text-value text-fg">
                <span className="uppercase">{detail.media.selection.container === 'original' ? t('original') : detail.media.selection.container}</span>
                {detail.muxer?.toLowerCase().includes('fmp4') ? (
                  <span className="rounded-full bg-success-tint px-1.5 py-px font-small text-badge text-success-text">
                    {t('fastMux')}
                  </span>
                ) : (
                  <span className="text-fg-secondary">· {t('lossless')}</span>
                )}
              </dd>
            </dl>
          </section>
        )}

        {/* 4. Request & Headers Accordion (Click-to-Reveal DPAPI) */}
        <section className="hairline-t mt-4 pt-4">
          <button
            type="button"
            onClick={() => setHeadersExpanded((v) => !v)}
            className="flex w-full items-center justify-between text-left"
          >
            <span className="font-small text-section text-fg-secondary">{t('request')}</span>
            <ChevronRightIcon
              size={14}
              className={`text-fg-secondary transition-transform duration-(--pdm-dur-base) ${
                headersExpanded ? 'rotate-90' : ''
              }`}
            />
          </button>

          {headersExpanded && (
            <div className="mt-2.5 flex flex-col gap-2 text-meta">
              <div>
                <div className="font-small text-caption text-fg-secondary">URL</div>
                <div
                  data-selectable
                  className="mt-0.5 break-all font-mono text-mono-sm text-fg"
                >
                  {secrets?.url ?? detail.display_url ?? '—'}
                </div>
              </div>
              <div>
                <div className="font-small text-caption text-fg-secondary">{t('directory')}</div>
                <div
                  data-selectable
                  className="mt-0.5 break-all font-mono text-mono-sm text-fg-secondary"
                >
                  {detail.final_path}
                </div>
              </div>
              <div>
                <div className="flex items-center justify-between">
                  <span className="font-small text-caption text-fg-secondary">
                    {t('headers')} ({detail.header_names.length})
                  </span>
                  {detail.has_secrets && (
                    <button
                      type="button"
                      onClick={handleRevealSecrets}
                      className="flex items-center gap-1 rounded-sm px-1.5 py-0.5 font-small text-caption font-medium text-accent-text hover:bg-accent-tint"
                    >
                      <EyeIcon size={12} />
                      <span>{secrets ? t('shown') : t('show')}</span>
                    </button>
                  )}
                </div>
                <div className="mt-1 flex flex-col gap-1 rounded-md border border-separator bg-grouped p-2 font-mono text-mono-sm">
                  {detail.header_names.map((name) => {
                    const revealedVal = secrets?.headers?.[name as keyof typeof secrets.headers];
                    const isSecret = name === 'cookie' || name === 'authorization';
                    return (
                      <div key={name} className="flex justify-between gap-2">
                        <span className="shrink-0 text-fg-secondary">{name}:</span>
                        <span data-selectable className="truncate text-fg">
                          {revealedVal ?? (isSecret ? '••••••••••••' : t('present'))}
                        </span>
                      </div>
                    );
                  })}
                </div>
                {secretNotice && (
                  <p className="mt-1 font-small text-caption text-fg-tertiary">{secretNotice}</p>
                )}
              </div>
            </div>
          )}
        </section>
      </div>
    </aside>
  );
}
