// Normalized TaskStore + UI State with Serenity Rule S7 hover reorder freeze
// Structural changes trigger React; byte/speed ticks stay in LiveLayer (zero row re-renders)

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type {
  AppUpdateStatus,
  BrowserIntegrationStatus,
  ToolsStatus,
  Health,
  Row,
  Settings,
  SettingsView,
  SpeedPoint,
  Stats,
  TaskCategory,
  TaskDetail,
} from '../types/ipc';
import { ACTIVE_STATUSES, needsSourceRefresh } from '../types/ipc';
import { daemonClient, isTauriRuntime } from '../lib/daemonClient';
import { getI18n, knownErrorCode } from '../i18n';
import { ResolutionSession } from '../lib/media';
import { liveLayer } from '../lib/liveLayer';

export type NavView =
  | 'all'
  | 'active'
  | 'paused'
  | 'failed'
  | 'completed'
  | 'media'
  | 'torrents'
  | 'rules'
  | 'settings'
  | `cat:${TaskCategory}`;

export type SortKey = 'created' | 'name' | 'size' | 'speed' | 'progress';
export type Density = 'comfortable' | 'compact';

export type ToastKind = 'activity' | 'status' | 'error';
export interface ToastItem {
  kind: ToastKind;
  id: string;
  message: string;
  undo?: () => void;
}

type Scope = Parameters<typeof daemonClient.updateSubscription>[0];

export function subscriptionSender(send: (scope: Scope) => void) {
  let previous = '';
  return (scope: Scope) => {
    const key = JSON.stringify(scope);
    if (key === previous) return;
    previous = key;
    send(scope);
  };
}

export function mergeRows(previous: Map<string, Row>, incoming: Row[], removed: Set<string>) {
  let next = previous;
  for (const row of incoming) {
    const current = next.get(row.id);
    if (removed.has(row.id) || (current && current.rev >= row.rev)) continue;
    if (next === previous) next = new Map(previous);
    next.set(row.id, row);
  }
  return next;
}

export function usePdmStore() {
  const [rowsMap, setRowsMap] = useState<Map<string, Row>>(() => new Map());
  const currentRows = useRef(rowsMap);
  const removed = useRef(new Set<string>());
  const [connectSeq, setConnectSeq] = useState(0);
  const retryCount = useRef(0);
  const [visibleStart, setVisibleStart] = useState(0);
  const sendScope = useMemo(() => subscriptionSender((scope) => daemonClient.updateSubscription(scope)), [connectSeq]);
  const acceptRows = useCallback((rows: Row[]) => {
    const previous = currentRows.current;
    const next = mergeRows(previous, rows, removed.current);
    if (next === previous) return;
    for (const row of rows) {
      if (previous.get(row.id) !== row && next.get(row.id) === row) liveLayer.ingestRow(row);
    }
    currentRows.current = next;
    setRowsMap(next);
  }, []);
  const [health, setHealth] = useState<Health | null>(null);
  const [stats, setStats] = useState<Stats | null>(null);
  const [globalHistory, setGlobalHistory] = useState<SpeedPoint[]>([]);
  const [settingsView, setSettingsView] = useState<SettingsView | null>(null);
  const [browserStatus, setBrowserStatus] = useState<BrowserIntegrationStatus | null>(null);
  const [guideHidden, setGuideHidden] = useState(() => localStorage.getItem('pdm.guide') === 'hidden');
  const dismissGuide = useCallback(() => {
    localStorage.setItem('pdm.guide', 'hidden');
    setGuideHidden(true);
  }, []);
  const [browserRepairing, setBrowserRepairing] = useState(false);

  const [session] = useState(() => new ResolutionSession(daemonClient));
  const [tools, setTools] = useState<ToolsStatus | null>(null);
  const [installing, setInstalling] = useState('');
  const toolsSeq = useRef(0);
  const browserSeq = useRef(0);
  const [settingsSection, setSettingsSection] = useState('browsers');
  const [nav, setNav] = useState<NavView>('all');
  const [search, setSearch] = useState('');
  const [sortBy, setSortBy] = useState<SortKey>('created');
  const [density, setDensity] = useState<Density>(() => localStorage.getItem('pdm.density') === 'compact' ? 'compact' : 'comfortable');
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);

  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set());
  const [inspectedId, setInspectedId] = useState<string | null>(null);
  const [inspectorOpen, setInspectorOpen] = useState(false);
  const [savedDetail, setDetail] = useState<TaskDetail | null>(null);
  // Overlay edits on live telemetry. Clearing the overlay rolls back only the edited fields.
  const [torrentEdit, setTorrentEdit] = useState<{
    id: string; files: NonNullable<TaskDetail['torrent']>['files']; sequential?: boolean;
  } | null>(null);
  const torrentBusy = !!torrentEdit;
  const detail = torrentEdit && savedDetail?.task.id === torrentEdit.id && savedDetail.torrent
    ? { ...savedDetail, torrent: { ...savedDetail.torrent, files: torrentEdit.files,
        sequential: torrentEdit.sequential ?? savedDetail.torrent.sequential } }
    : savedDetail;

  const [refreshTarget, setRefreshTarget] = useState<TaskDetail | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<{ rows: Row[]; deleteFile: boolean } | null>(null);
  const [droppedTorrent, setDroppedTorrent] = useState<File>();
  const [newSheetOpen, setNewSheetOpen] = useState(false);
  const [newSheetInitialUrl, setNewSheetInitialUrl] = useState<string | null>(null);
  const [toast, setToast] = useState<ToastItem | null>(null);
  const [daemonOffline, setDaemonOffline] = useState(false);
  const [theme, setTheme] = useState<'light' | 'dark'>(() => {
    if (typeof window !== 'undefined') {
      const urlTheme = new URLSearchParams(window.location.search).get('theme');
      if (urlTheme === 'dark' || urlTheme === 'light') return urlTheme;
    }
    return 'light';
  });

  // Serenity Rule S7: Freeze list order while pointer/focus is inside list
  const [orderFrozen, setOrderFrozen] = useState(false);
  const frozenOrderRef = useRef<string[] | null>(null);
  const unfreezeTimerRef = useRef<number | null>(null);

  const { t, errorText } = getI18n(settingsView?.value.locale);
  const showToast = useCallback((message: string, kind: ToastKind = 'status', undo?: () => void) => {
    if (kind === 'activity' && !undo && localStorage.getItem('pdm.quiet') === 'true') return;
    setToast({ id: String(Date.now()), message, undo, kind });
  }, []);

  const lastError = useRef<string | null>(null);
  const report = useCallback((error: unknown) => {
    lastError.current = knownErrorCode(error);
    showToast(errorText(error), 'error');
  }, [showToast, errorText]);
  const refreshBrowserStatus = useCallback(async () => {
    const seq = ++browserSeq.current;
    const status = await daemonClient.getBrowserStatus().catch(() => null);
    if (seq === browserSeq.current) setBrowserStatus(status);
    return status;
  }, []);
  const refreshTools = useCallback(async () => {
    const seq = ++toolsSeq.current;
    try {
      const status = await daemonClient.getToolsStatus();
      if (seq === toolsSeq.current) setTools(status);
    } catch (error) {
      if (seq === toolsSeq.current) { setTools(null); report(error); }
    }
  }, [report]);
  const installTools = async (names: string[]) => {
    if (installing) return;
    try {
      for (const name of names) {
        setInstalling(name);
        const seq = ++toolsSeq.current;
        const status = await daemonClient.installTool(name, false);
        if (seq === toolsSeq.current) setTools(status);
        if ((name === 'yt-dlp' && !status.yt_dlp.available) ||
            (name === 'ffmpeg' && (!status.ffmpeg.available || !status.ffprobe.available)) ||
            ((name === 'node' || name === 'deno') && !status.js_runtime.available)) {
          throw new Error('TOOL_UNAVAILABLE');
        }
      }
      showToast(t('installed'));
    } catch (error) { report(error); }
    finally { setInstalling(''); }
  };
  const [updateStatus, setUpdateStatus] = useState<AppUpdateStatus | null>(null);
  const restarting = updateStatus?.state === 'installing';
  const [updatePending, setUpdatePending] = useState(false);
  const updateSeq = useRef(0);
  const previousUpdate = useRef<AppUpdateStatus | null>(null);
  useEffect(() => {
    // Background checks stay quiet. Surface failed downloads even when the banner disappears.
    if (updateStatus?.state === 'error' && updateStatus.error &&
        ['available', 'downloading', 'ready'].includes(previousUpdate.current?.state ?? '')) {
      report(updateStatus.error);
    }
    previousUpdate.current = updateStatus;
  }, [updateStatus, report]);
  const [dismissedUpdateVersion, setDismissedUpdateVersion] = useState(() => sessionStorage.getItem('pdm.dismissedUpdateVersion'));
  const dismissUpdate = () => {
    if (!updateStatus?.latest_version) return;
    sessionStorage.setItem('pdm.dismissedUpdateVersion', updateStatus.latest_version);
    setDismissedUpdateVersion(updateStatus.latest_version);
  };
  const runUpdate = async (action: 'checkForUpdates' | 'downloadUpdate' | 'installUpdate') => {
    if (updatePending) return;
    setUpdatePending(true);
    const seq = ++updateSeq.current;
    try {
      const status = await daemonClient[action]();
      // A cached download can already be ready by the time the POST returns.
      if (seq === updateSeq.current || status.state !== 'downloading') setUpdateStatus(status);
      if (action === 'installUpdate' && status.state === 'installing') {
        showToast(t('updateInstalling'));
        if (isTauriRuntime()) window.setTimeout(() => {
          void import('@tauri-apps/api/core').then(({ invoke }) => invoke('exit_ui_process')).catch(report);
        }, 350);
      }
    } catch (error) { report(error); }
    finally { setUpdatePending(false); }
  };
  const openSettings = (section: 'browsers' | 'engines' | 'paths' | 'about') => {
    if (nav === 'settings' && section === settingsSection) {
      document.getElementById(section)?.scrollIntoView({ block: 'start' });
    }
    setSettingsSection(section);
    setInspectorOpen(false);
    setNewSheetOpen(false);
    setNav('settings');
  };

  useEffect(() => {
    if (!newSheetOpen) setDroppedTorrent(undefined);
  }, [newSheetOpen]);

  useEffect(() => {
    if (browserStatus?.live_connected || browserStatus?.browsers.some(b => b.live_connected || b.last_seen_ms)) {
      dismissGuide();
    }
  }, [browserStatus, dismissGuide]);

  const savedSettings = useRef<SettingsView | null>(null);
  const pendingPatches = useRef<Partial<Settings>[]>([]);
  const syncSettings = useCallback((incoming?: SettingsView) => {
    if (incoming && incoming.rev >= (savedSettings.current?.rev ?? 0)) savedSettings.current = incoming;
    const saved = savedSettings.current;
    if (saved) setSettingsView({ ...saved, value: Object.assign({}, saved.value, ...pendingPatches.current) });
  }, []);

  const dismissToast = useCallback(() => setToast(null), []);

  const preference = settingsView?.value.theme;
  useEffect(() => {
    if (!preference || new URLSearchParams(window.location.search).has('theme')) return;
    const media = window.matchMedia('(prefers-color-scheme: dark)');
    const sync = () => setTheme(preference === 'system' ? (media.matches ? 'dark' : 'light') : preference);
    sync();
    if (preference !== 'system') return;
    media.addEventListener('change', sync);
    return () => media.removeEventListener('change', sync);
  }, [preference]);

  // Sync HTML data attributes for theme & density
  useEffect(() => {
    document.documentElement.setAttribute('data-theme', theme);
  }, [theme]);

  useEffect(() => {
    localStorage.setItem('pdm.density', density);
    document.documentElement.setAttribute('data-density', density);
  }, [density]);

  const reconnectDaemon = useCallback(() => {
    setHealth(null);
    setDaemonOffline(false);
    setConnectSeq((n) => n + 1);
  }, []);

  // Initial load + live telemetry subscription
  useEffect(() => {
    let alive = true;
    let unsub: (() => void) | null = null;

    const hydrateCatalog = async () => {
      const before = currentRows.current;
      const [tasks, st, sv] = await Promise.all([
        daemonClient.listTasks(),
        daemonClient.getStats(),
        daemonClient.getSettings().catch(() => null),
        refreshBrowserStatus(),
      ]);
      if (!alive) return;
      const ids = new Set(tasks.map((row) => row.id));
      const missing = [...before].filter(([id, row]) => !ids.has(id) && currentRows.current.get(id) === row);
      if (missing.length) {
        const next = new Map(currentRows.current);
        for (const [id] of missing) next.delete(id);
        currentRows.current = next;
        setRowsMap(next);
      }
      acceptRows(tasks);
      setStats(st);
      if (sv) syncSettings(sv);
      setGlobalHistory((prev) => prev.length ? prev : [{ at_ms: st.at_ms, speed_Bps: st.down_Bps }]);
    };

    const connect = async () => {
      try {
        const h = await daemonClient.getHealth();
        if (!alive) return;
        await hydrateCatalog();
        if (!alive) return;
        setHealth(h);
        setDaemonOffline(false);

        let initialSnapshot = true;
        unsub = daemonClient.subscribe((ev) => {
          if (!alive) return;
          switch (ev.type) {
            case 'snapshot': {
              if (initialSnapshot) {
                initialSnapshot = false;
                const seq = ++updateSeq.current;
                void daemonClient.getUpdateStatus().catch(() => null).then(status => {
                  if (alive && seq === updateSeq.current) setUpdateStatus(status);
                });
              }
              retryCount.current = 0;
              acceptRows(ev.payload.rows);
              if (ev.payload.stats) setStats(ev.payload.stats);
              break;
            }
            case 'task.created':
            case 'task.updated':
            case 'task.completed':
            case 'task.failed': {
              acceptRows([ev.payload]);
              break;
            }
            case 'task.state_changed': {
              acceptRows([ev.payload.row]);
              break;
            }
            case 'task.removed': {
              const { id, rev } = ev.payload;
              if ((currentRows.current.get(id)?.rev ?? 0) > rev) break;
              removed.current.add(id);
              const next = new Map(currentRows.current);
              next.delete(id);
              currentRows.current = next;
              setRowsMap(next);
              setSelectedIds((prev) => {
                if (!prev.has(id)) return prev;
                const next = new Set(prev);
                next.delete(id);
                return next;
              });
              setInspectedId((cur) => (cur === id ? null : cur));
              break;
            }
            case 'task.progress_batch': {
              // Byte ticks stay imperative. Only a change in diagnostic metadata affects the list.
              let next = currentRows.current;
              for (const p of ev.payload.items) {
                const row = next.get(p.id);
                if (!row || row.rev !== p.rev) continue;
                liveLayer.ingestProgress(p);
                if ((p.integrity_state !== undefined && p.integrity_state !== row.integrity_state) ||
                    (p.diagnostic_code !== undefined && p.diagnostic_code !== row.diagnostic_code) ||
                    (p.diagnostic_hint !== undefined && p.diagnostic_hint !== row.diagnostic_hint)) {
                  if (next === currentRows.current) next = new Map(next);
                  next.set(p.id, { ...row, ...p });
                }
              }
              if (next !== currentRows.current) {
                currentRows.current = next;
                setRowsMap(next);
              }
              break;
            }
            case 'task.segment_map': {
              if (currentRows.current.get(ev.payload.id)?.rev !== ev.payload.rev) break;
              liveLayer.ingestSegmentMap(ev.payload.id, ev.payload.map);
              break;
            }
            case 'task.inspector_tick': {
              if (currentRows.current.get(ev.payload.progress.id)?.rev !== ev.payload.progress.rev) break;
              liveLayer.ingestProgress(ev.payload.progress);
              liveLayer.ingestWorkers(ev.payload.progress.id, ev.payload.workers);
              setDetail((prev) => {
                if (!prev || prev.task.id !== ev.payload.progress.id) return prev;
                const incoming = ev.payload.progress.torrent;
                const lastPt = prev.history[prev.history.length - 1];
                const nextHistory =
                  !lastPt || ev.payload.at_ms - lastPt.at_ms >= 900
                    ? [...prev.history.slice(-59), { at_ms: ev.payload.at_ms, speed_Bps: ev.payload.progress.speed_Bps }]
                    : prev.history;
                return {
                  ...prev,
                  task: { ...prev.task, ...ev.payload.progress },
                  torrent: incoming ? {
                    ...prev.torrent,
                    ...incoming,
                    files: incoming.files.length ? incoming.files : prev.torrent?.files ?? [],
                    sequential: incoming.sequential ?? prev.torrent?.sequential,
                  } : prev.torrent,
                  workers: ev.payload.workers,
                  history: nextHistory,
                };
              });
              break;
            }
            case 'global.stats': {
              setStats(ev.payload);
              setGlobalHistory((prev) => [
                ...prev.slice(-59),
                { at_ms: ev.payload.at_ms, speed_Bps: ev.payload.down_Bps },
              ]);
              break;
            }
            case 'media.resolve.updated':
              session.update(ev.payload);
              break;
            case 'update.status':
              updateSeq.current++;
              setUpdateStatus(ev.payload);
              break;
            case 'tools.updated':
              toolsSeq.current++;
              setTools(ev.payload);
              break;
            case 'extension.status':
              void refreshBrowserStatus();
              break;
            case 'settings.updated': {
              daemonClient.getSettings().then((s) => alive && syncSettings(s)).catch(() => {});
              break;
            }
            case 'catalog.invalidated': {
              hydrateCatalog().catch(() => {});
              break;
            }
            case 'transport.closed': {
              setHealth(null);
              setDaemonOffline(true);
              break;
            }
          }
        });
      } catch {
        if (!alive) return;
        setHealth(null);
        setDaemonOffline(true);
      }
    };

    connect();

    return () => {
      alive = false;
      unsub?.();
    };
  }, [connectSeq, acceptRows, refreshBrowserStatus, session, syncSettings]);

  useEffect(() => {
    if (daemonOffline) {
      browserSeq.current++;
      toolsSeq.current++;
      setBrowserStatus(null);
      setTools(null);
    }
  }, [daemonOffline]);

  // Automatic background reconnect if daemon is still booting or restarted
  useEffect(() => {
    if (!daemonOffline || restarting) return;
    const timer = window.setTimeout(() => {
      setConnectSeq((n) => n + 1);
    }, Math.min(15_000, 500 * 2 ** Math.min(5, retryCount.current++)));
    return () => clearTimeout(timer);
  }, [daemonOffline, connectSeq, restarting]);

  // Periodic live RSS / health heartbeat every 10s while connected
  useEffect(() => {
    if (daemonOffline || !health || restarting) return;
    let alive = true;
    const id = window.setInterval(async () => {
      try {
        const h = await daemonClient.getHealth();
        if (alive) setHealth(h);
      } catch {
        if (alive) {
          setHealth(null);
          setDaemonOffline(true);
        }
      }
    }, 10_000);
    return () => {
      alive = false;
      clearInterval(id);
    };
  }, [daemonOffline, health?.boot_id, restarting]);

  const inspectedRev = inspectedId ? rowsMap.get(inspectedId)?.rev : undefined;
  // Load Inspector detail whenever inspectedId or inspectorOpen changes
  useEffect(() => {
    if (!inspectorOpen || !inspectedId) {
      setDetail(null);
      return;
    }
    let alive = true;
    daemonClient
      .getTaskDetail(inspectedId)
      .then((d) => {
        if (!alive || d.task.rev < (currentRows.current.get(inspectedId)?.rev ?? 0)) return;
        setDetail(d);
        liveLayer.ingestWorkers(d.task.id, d.workers);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [inspectorOpen, inspectedId, inspectedRev]);

  // Magnets may gain a file tree after the drawer opens. Ticks never carry that tree.
  const waitingForFiles = detail?.task.kind === 'bittorrent' && detail.task.status === 'running' &&
    !detail.torrent?.files.length && detail.task.id === inspectedId;
  useEffect(() => {
    if (!inspectorOpen || !inspectedId || !waitingForFiles) return;
    let active = true;
    let timer: number;
    const loadFiles = async () => {
      const next = await daemonClient.getTaskDetail(inspectedId).catch(() => null);
      if (!active) return;
      if (next?.torrent?.files.length && next.task.rev === inspectedRev) {
        setDetail(prev => prev?.task.id === inspectedId && !prev.torrent?.files.length
          ? { ...prev, torrent: next.torrent } : prev);
      } else {
        timer = window.setTimeout(loadFiles, 2500);
      }
    };
    timer = window.setTimeout(loadFiles, 1500);
    return () => { active = false; window.clearTimeout(timer); };
  }, [inspectorOpen, inspectedId, inspectedRev, waitingForFiles]);

  // Keep scoped WS subscription aligned with visible list & Inspector
  const filteredSortedIds = useMemo(() => {
    const q = search.trim().toLowerCase();
    const matched: Row[] = [];
    for (const r of rowsMap.values()) {
      if (nav === 'active' && !ACTIVE_STATUSES.has(r.status)) continue;
      if ((nav === 'paused' || nav === 'failed' || nav === 'completed') && r.status !== nav) continue;
      if (nav === 'media' && !r.is_media) continue;
      if (nav === 'torrents' && r.kind !== 'bittorrent') continue;
      if (nav.startsWith('cat:')) {
        const cat = nav.slice(4) as TaskCategory;
        if (r.category !== cat) continue;
      }
      if (q) {
        const hay = `${r.filename} ${r.host ?? ''} ${r.category}`.toLowerCase();
        if (!hay.includes(q)) continue;
      }
      matched.push(r);
    }

    matched.sort((a, b) => {
      switch (sortBy) {
        case 'name':
          return a.filename.localeCompare(b.filename);
        case 'size':
          return (b.total_bytes ?? 0) - (a.total_bytes ?? 0);
        case 'speed':
          return b.speed_Bps - a.speed_Bps;
        case 'progress':
          return (b.fraction_ppm ?? 0) - (a.fraction_ppm ?? 0);
        default: {
          // Active first, then newest
          const aAct = ACTIVE_STATUSES.has(a.status) ? 1 : 0;
          const bAct = ACTIVE_STATUSES.has(b.status) ? 1 : 0;
          if (aAct !== bAct) return bAct - aAct;
          return b.created_ms - a.created_ms;
        }
      }
    });

    const freshIds = matched.map((r) => r.id);
    if (orderFrozen && frozenOrderRef.current) {
      const allowed = new Set(freshIds);
      const kept = frozenOrderRef.current.filter((id) => allowed.has(id));
      const keptSet = new Set(kept);
      const added = freshIds.filter((id) => !keptSet.has(id));
      return [...added, ...kept];
    }
    return freshIds;
  }, [rowsMap, nav, search, sortBy, orderFrozen]);

  const setListHover = useCallback(
    (inside: boolean) => {
      if (unfreezeTimerRef.current !== null) {
        clearTimeout(unfreezeTimerRef.current);
        unfreezeTimerRef.current = null;
      }
      if (inside) {
        frozenOrderRef.current = filteredSortedIds;
        setOrderFrozen(true);
      } else {
        unfreezeTimerRef.current = window.setTimeout(() => {
          frozenOrderRef.current = null;
          setOrderFrozen(false);
        }, 400);
      }
    },
    [filteredSortedIds],
  );

  // Sync WS subscription scope (docs/protocol-and-ipc.md §4.1)
  useEffect(() => {
    if (!health || daemonOffline) return;
    const start = Math.min(visibleStart, Math.max(0, filteredSortedIds.length - 64));
    const visible = filteredSortedIds.slice(start, start + 64);
    const activeMaps = visible
      .filter((id) => {
        const r = rowsMap.get(id);
        return r && ACTIVE_STATUSES.has(r.status);
      })
      .slice(0, 16);
    sendScope({
      rows: visible,
      maps: activeMaps,
      inspect: inspectorOpen ? inspectedId : null,
      hz: inspectorOpen ? 20 : 10,
    });
  }, [filteredSortedIds, rowsMap, inspectorOpen, inspectedId, visibleStart, sendScope, health, daemonOffline]);

  const selectRow = useCallback((id: string, multi: boolean) => {
    setSelectedIds((prev) => {
      if (multi) {
        const next = new Set(prev);
        if (next.has(id)) next.delete(id);
        else next.add(id);
        return next;
      }
      return new Set([id]);
    });
    setInspectedId(id);
  }, []);

  const openInspector = useCallback((id: string) => {
    setSelectedIds(new Set([id]));
    setInspectedId(id);
    setInspectorOpen(true);
  }, []);

  const togglePauseRow = useCallback(
    async (row: Row) => {
      try {
        let updated: Row | null = null;
        if (row.status === 'running' || row.status === 'queued' || row.status === 'probing') {
          updated = await daemonClient.pauseTask(row.id, row.rev);
        } else if (row.status === 'paused') {
          updated = await daemonClient.resumeTask(row.id, row.rev);
        } else if (needsSourceRefresh(row)) {
          const target = await daemonClient.getTaskDetail(row.id);
          if (target.task.rev === currentRows.current.get(row.id)?.rev) setRefreshTarget(target);
        } else if (row.status === 'canceled') {
          setNewSheetInitialUrl(null);
          setNewSheetOpen(true);
          showToast(t('recapture'));
        } else if (row.status === 'failed' && ['UNSUPPORTED_ENCRYPTION', 'UNSUPPORTED_LIVE', 'INVALID_TRACK_SELECTION'].includes(row.error?.code ?? '')) {
          report(row.error);
          openInspector(row.id);
        } else if (row.status === 'failed') {
          updated = await daemonClient.retryTask(row.id, row.rev);
        }
        if (updated) acceptRows([updated]);
      } catch (err) {
        report(err);
        // Refresh catalog to re-sync revision numbers after any conflict
        daemonClient
          .listTasks()
          .then(acceptRows)
          .catch(() => {});
      }
    },
    [showToast, acceptRows, openInspector, report, t],
  );

  const refreshSource = async (url: string, audioUrl?: string, confirmSampleResume?: boolean) => {
    if (!refreshTarget) return;
    const { id, rev } = refreshTarget.task;
    const row = await daemonClient.refreshSource(id, rev, url, audioUrl, confirmSampleResume);
    acceptRows([row]);
    setRefreshTarget(null);
  };

  const requestDelete = useCallback((rows: Row[], defaultDeleteFile = false) => {
    const unique = Array.from(new Map(rows.map((r) => [r.id, r])).values());
    if (unique.length === 0) return;
    setDeleteTarget({ rows: unique, deleteFile: defaultDeleteFile });
  }, []);

  const closeDeleteDialog = useCallback(() => setDeleteTarget(null), []);

  const confirmDelete = useCallback(
    async (rows: Row[], deleteFile: boolean) => {
      let okCount = 0;
      let hadError = false;
      for (const initial of rows) {
        let target = currentRows.current.get(initial.id) ?? initial;
        try {
          if (ACTIVE_STATUSES.has(target.status)) {
            target = await daemonClient.cancelTask(target.id, target.rev);
            acceptRows([target]);
            for (let attempt = 0; target.status === 'pausing' && attempt < 60; attempt++) {
              await new Promise(resolve => window.setTimeout(resolve, 200));
              target = (await daemonClient.getTaskDetail(target.id)).task;
            }
          }
          await daemonClient.deleteTask(target.id, target.rev, deleteFile);
          okCount += 1;
          if (inspectedId === target.id) setInspectorOpen(false);
        } catch (error) {
          hadError = true;
          report(error);
        }
      }
      if (hadError) {
        daemonClient.listTasks().then(acceptRows).catch(() => {});
      }
      if (okCount > 0) {
        if (okCount === 1) {
          const file = rows[0].filename;
          showToast(
            deleteFile ? t('deletedFileName', { file }) : t('removed', { file }),
            'activity',
          );
        } else {
          showToast(
            deleteFile
              ? t('deletedCount', { count: okCount })
              : t('removedCount', { count: okCount }),
            'activity',
          );
        }
      }
    },
    [acceptRows, inspectedId, report, showToast, t],
  );

  const removeRow = useCallback(
    async (row: Row, deleteFile = false) => {
      if (deleteFile) {
        await confirmDelete([row], true);
        return;
      }
      requestDelete([row], false);
    },
    [confirmDelete, requestDelete],
  );

  const openNewDownload = useCallback((initialUrl: string | null = null, file?: File) => {
    setDroppedTorrent(file);
    setNewSheetInitialUrl(initialUrl);
    setNewSheetOpen(true);
  }, []);

  const downloadsCreated = (rows: Row[], start: boolean, single = false) => {
    const [row] = rows;
    if (!row) return;
    acceptRows(rows);
    setNewSheetOpen(false);
    setNewSheetInitialUrl(null);
    setSelectedIds(new Set([row.id]));
    setInspectedId(row.id);
    setSearch('');
    setNav('all');
    showToast(single ? t(start ? 'started' : 'added', { file: row.filename })
      : t(start ? 'batchStarted' : 'batchAdded', { count: rows.length }), 'activity');
  };
  const downloadCreated = (row: Row, start: boolean) => downloadsCreated([row], start, true);

  // Apply edits immediately, but issue revision-checked PATCHes one at a time.
  const settingsQueue = useRef(Promise.resolve());
  const updateSettings = useCallback((patch: Partial<Settings>) => {
    pendingPatches.current.push(patch);
    syncSettings();
    settingsQueue.current = settingsQueue.current.then(async () => {
      try {
        const updated = await daemonClient.patchSettings(patch, savedSettings.current?.rev ?? 1);
        syncSettings(updated);
        if (patch.launch_at_startup != null) void refreshBrowserStatus();
        if (patch.tool_paths) void refreshTools();
      } catch (error) {
        report(error);
        await daemonClient.getSettings().then(syncSettings).catch(() => {});
      } finally {
        pendingPatches.current.shift();
        syncSettings();
      }
    });
    return settingsQueue.current;
  }, [syncSettings, refreshBrowserStatus, refreshTools, report]);

  const repairBrowserIntegration = async () => {
    setBrowserRepairing(true);
    const seq = ++browserSeq.current;
    try {
      const status = await daemonClient.repairBrowserIntegration();
      if (!status) throw new Error();
      if (seq === browserSeq.current) setBrowserStatus(status);
      else await refreshBrowserStatus();
      return status;
    } catch (error) { report(error); }
    finally { setBrowserRepairing(false); }
  };

  async function editTorrent(taskId: string, change: { index: number; selected: boolean } | { sequential: boolean }) {
    if (torrentBusy || detail?.task.id !== taskId || !detail.torrent) return;
    const files = 'index' in change
      ? detail.torrent.files.map(f => f.index === change.index ? { ...f, selected: change.selected } : f)
      : detail.torrent.files;
    const mask = files.map(f => f.selected);
    setTorrentEdit({ id: taskId, files, sequential: 'sequential' in change ? change.sequential : undefined });
    try {
      const updated = 'sequential' in change
        ? await daemonClient.updateTorrentFiles(taskId, detail.task.rev, mask, change.sequential)
        : await daemonClient.updateTorrentFiles(taskId, detail.task.rev, mask);
      if (!updated) throw new Error('VALIDATION_ERROR');
      if (updated.task.rev >= (currentRows.current.get(taskId)?.rev ?? 0)) {
        acceptRows([updated.task]);
        setDetail(prev => prev?.task.id === taskId ? updated : prev);
      }
    } catch (error) {
      report(error);
    } finally {
      setTorrentEdit(null);
    }
  }

  const toggleTorrentFile = (taskId: string, index: number, selected: boolean) =>
    editTorrent(taskId, { index, selected });
  const toggleTorrentSequential = (taskId: string, sequential: boolean) =>
    editTorrent(taskId, { sequential });

  return {
    rowsMap,
    filteredSortedIds,
    setVisibleStart,
    health,
    stats,
    globalHistory,
    settingsView,
    browserStatus,
    browserRepairing,
    guideHidden, dismissGuide,
    refreshBrowserStatus,
    repairBrowserIntegration,
    toggleTorrentFile, toggleTorrentSequential, torrentBusy,
    nav,
    setNav,
    search,
    setSearch,
    sortBy,
    setSortBy,
    density,
    setDensity,
    sidebarCollapsed,
    setSidebarCollapsed,
    selectedIds,
    setSelectedIds,
    inspectedId,
    inspectorOpen,
    setInspectorOpen,
    detail,
    refreshTarget,
    setRefreshTarget,
    refreshSource,
    deleteTarget,
    requestDelete,
    closeDeleteDialog,
    confirmDelete,
    newSheetOpen,
    setNewSheetOpen,
    newSheetInitialUrl,
    droppedTorrent,
    openNewDownload,
    acceptRows, downloadCreated, downloadsCreated, session, tools, refreshTools, installing, installTools,
    updateStatus, updatePending, dismissedUpdateVersion, dismissUpdate,
    checkForUpdates: () => runUpdate('checkForUpdates'),
    downloadUpdate: () => runUpdate('downloadUpdate'),
    installUpdate: () => runUpdate('installUpdate'),
    openSettings, settingsSection, report, lastError,
    toast,
    showToast,
    dismissToast,
    daemonOffline,
    reconnectDaemon,
    theme,
    setTheme,
    setListHover,
    selectRow,
    openInspector,
    togglePauseRow,
    removeRow,
    updateSettings,
  };
}

export type PdmStore = ReturnType<typeof usePdmStore>;
