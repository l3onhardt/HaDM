import { knownErrorCode, getI18n, LocaleContext, useI18n } from './i18n';
import { extractLinks } from './lib/media';
import { FirstRunGuide } from './components/FirstRunGuide';
import { SetupDialog } from './components/SetupDialog';
import { FeedbackDialog } from './components/FeedbackDialog';
import { UpdateBanner } from './components/UpdateBanner';
import { ClipboardBanner } from './components/ClipboardBanner';
import { useCallback, useEffect, useRef, useState } from 'react';
import { usePdmStore } from './store/usePdmStore';
import { daemonClient, isTauriRuntime } from './lib/daemonClient';
import { Sidebar } from './components/Sidebar';
import { FilterBar, Titlebar } from './components/Titlebar';
import { DownloadList } from './components/DownloadList';
import { InspectorDrawer } from './components/InspectorDrawer';
import { NewDownloadSheet } from './components/NewDownloadSheet';
import { SettingsView } from './components/SettingsView';
import { TrayPopover } from './components/TrayPopover';
import { ToastHost } from './components/ToastHost';
import { DeleteTaskDialog } from './components/DeleteTaskDialog';
import { TaskContextMenu } from './components/TaskContextMenu';
import type { Row } from './types/ipc';

import { RulesView } from './components/RulesView';
export function App() {
  const store = usePdmStore();
  const locale = store.settingsView?.value.locale ?? 'zh-CN';
  const { t, formatSpeed } = getI18n(locale);
  useEffect(() => {
    document.documentElement.lang = locale;
    document.title = t('app');
  }, [locale, t]);
  const paste = useCallback(async () => {
    try {
      const links = extractLinks(await navigator.clipboard.readText());
      if (links.length) store.openNewDownload(links.map(link => link.url).join('\n'));
      else store.showToast(t('invalidLink'), 'error');
    } catch { store.openNewDownload(); }
  }, [t, store.openNewDownload, store.showToast]);
  const [isMaximized, setIsMaximized] = useState(false);
  const [setup, setSetup] = useState(() => !isTauriRuntime() && new URLSearchParams(window.location.search).get('setup') === '1');
  const [feedback, setFeedback] = useState(false);
  const openFeedback = () => { store.dismissToast(); setFeedback(true); };
  const [contextMenu, setContextMenu] = useState<{ row: Row; x: number; y: number } | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);

  const urlParams =
    typeof window !== 'undefined' ? new URLSearchParams(window.location.search) : new URLSearchParams();
  const isTrayMode = urlParams.get('mode') === 'tray';

  // Detect Tauri backdrop vs browser preview Mica + bind focus/maximize/theme sync
  useEffect(() => {
    if (!isTauriRuntime()) {
      document.documentElement.setAttribute('data-backdrop', 'preview-mica');
      return;
    }

    let disposed = false;
    let unlistenActivation: (() => void) | undefined;
    const activate = (args: string[]) => {
      const value = (name: string) => args.includes(name) ? args[args.indexOf(name) + 1] : undefined;
      const view = value('--view');
      const task = value('--task');
      if (view === 'setup') setSetup(true);
      else if (view === 'engines') store.openSettings('engines');
      else if (view === 'settings') store.openSettings('browsers');
      else if (view === 'add') store.openNewDownload(task ?? null);
      else if (view === 'tasks' || task) {
        store.setNav('all');
        if (task) store.openInspector(task);
      }
    };
    let unlistenFocus: (() => void) | undefined;
    let unlistenResize: (() => void) | undefined;

    (async () => {
      try {
        const { getCurrentWindow } = await import('@tauri-apps/api/window');
        const win = getCurrentWindow();
        if (disposed) return;
        unlistenActivation = await win.listen<string[]>('pdm-activate', ({ payload }) => activate(payload));
        if (disposed) { unlistenActivation(); return; }
        const { invoke } = await import('@tauri-apps/api/core');
        // Hidden WebView2 controllers can throttle animation frames until first show.
        await new Promise<void>((done) => {
          const fallback = window.setTimeout(done, 250);
          requestAnimationFrame(() => requestAnimationFrame(() => { clearTimeout(fallback); done(); }));
        });
        if (disposed) return;
        activate(await invoke<string[]>('frontend_ready'));
        setIsMaximized(await win.isMaximized());
        unlistenFocus = await win.onFocusChanged(({ payload: focused }) => {
          document.documentElement.setAttribute('data-window-focus', focused ? 'true' : 'false');
        });
        unlistenResize = await win.onResized(async () => {
          setIsMaximized(await win.isMaximized());
        });
      } catch {
        // ignore outside Tauri
      }
    })();

    return () => {
      disposed = true;
      unlistenActivation?.();
      unlistenFocus?.();
      unlistenResize?.();
    };
  }, []);

  // Sync DWM immersive dark mode whenever theme changes
  useEffect(() => {
    if (!isTauriRuntime()) return;
    import('@tauri-apps/api/window')
      .then(({ getCurrentWindow }) => getCurrentWindow().setTheme(store.theme))
      .catch(() => {});
  }, [store.theme]);

  // Optional URL preview query params for deterministic visual verification (?nav=settings|torrents, ?inspect=1, ?new=1|magnet)
  const previewAppliedRef = useRef(false);
  const previewSheetOpened = useRef(false);
  useEffect(() => {
    const navParam = urlParams.get('nav');
    if (
      !previewAppliedRef.current &&
      (navParam === 'settings' || navParam === 'torrents' || navParam === 'media' || navParam === 'rules')
    ) {
      previewAppliedRef.current = true;
      store.setNav(navParam);
    }
    if (urlParams.get('inspect') === '1' && store.filteredSortedIds.length > 0 && !store.inspectorOpen) {
      store.openInspector(store.filteredSortedIds[0]);
    }
    if (previewSheetOpened.current || store.newSheetOpen) return;
    previewSheetOpened.current = true;
    if (urlParams.get('new') === '1') {
      store.openNewDownload('https://cdn.example.net/streams/4k-master.m3u8');
    } else if (urlParams.get('new') === 'magnet') {
      store.openNewDownload(
        'magnet:?xt=urn:btih:a88fda5954e89178c372716a6a78b8180ed4dad3&dn=Ubuntu-24.04.2-Desktop-AMD64.iso&tr=https%3A%2F%2Ftorrent.ubuntu.com%2Fannounce',
      );
    }
    // run once when initial rows populate
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [store.filteredSortedIds.length]);

  // Global keyboard map (docs/design-system.md §5.10)
  useEffect(() => {
    if (isTrayMode || setup || feedback || store.newSheetOpen || store.refreshTarget || store.deleteTarget) return;
    const onKeyDown = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null;
      const inInput =
        target != null &&
        (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.tagName === 'SELECT' || target.isContentEditable);

      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'n') {
        e.preventDefault();
        store.openNewDownload(null);
      } else if ((e.ctrlKey || e.metaKey) && (e.key.toLowerCase() === 'k' || e.key.toLowerCase() === 'f')) {
        e.preventDefault();
        searchInputRef.current?.focus();
        searchInputRef.current?.select();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'b') {
        e.preventDefault();
        store.setSidebarCollapsed((v) => !v);
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'i') {
        e.preventDefault();
        if (store.inspectorOpen) {
          store.setInspectorOpen(false);
        } else {
          const targetId = store.inspectedId ?? store.filteredSortedIds[0];
          if (targetId) store.openInspector(targetId);
        }
      } else if ((e.ctrlKey || e.metaKey) && e.key === ',') {
        e.preventDefault();
        store.openSettings('paths');
      } else if ((e.ctrlKey || e.metaKey) && !inInput && e.key.toLowerCase() === 'a') {
        if (store.nav !== 'settings' && store.nav !== 'rules' && store.filteredSortedIds.length > 0) {
          e.preventDefault();
          store.setSelectedIds(new Set(store.filteredSortedIds));
        }
      } else if ((e.ctrlKey || e.metaKey) && !inInput && e.key >= '1' && e.key <= '5') {
        e.preventDefault();
        const views = ['all', 'active', 'completed', 'media', 'torrents'] as const;
        store.setNav(views[Number(e.key) - 1]);
      } else if ((e.ctrlKey || e.metaKey) && !inInput && e.key.toLowerCase() === 'v') {
        e.preventDefault();
        void paste();
      } else if ((e.key === 'Delete' || e.key === 'Backspace') && !inInput && store.selectedIds.size > 0 && store.nav !== 'settings' && store.nav !== 'rules') {
        e.preventDefault();
        const picked = store.filteredSortedIds
          .filter((id) => store.selectedIds.has(id))
          .map((id) => store.rowsMap.get(id))
          .filter((r): r is Row => Boolean(r));
        if (picked.length > 0) store.requestDelete(picked, e.shiftKey);
      } else if (e.key === 'Escape') {
        if (contextMenu) setContextMenu(null);
        else if (store.inspectorOpen) store.setInspectorOpen(false);
        else if (store.selectedIds.size > 0) store.setSelectedIds(new Set());
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [isTrayMode, setup, feedback, store, paste, contextMenu]);

  const handleWindowAction = useCallback(
    async (action: 'minimize' | 'maximize' | 'close') => {
      if (!isTauriRuntime()) return;
      const { getCurrentWindow } = await import('@tauri-apps/api/window');
      const win = getCurrentWindow();
      if (action === 'minimize') {
        await win.minimize();
      } else if (action === 'maximize') {
        await win.toggleMaximize();
      } else if (action === 'close') {
        await win.close();
      }
    },
    [],
  );

  const reveal = useCallback((id: string) => daemonClient.revealFile(id).catch(store.report), [store.report]);
  const open = useCallback((id: string) => daemonClient.openFile(id).catch(store.report), [store.report]);
  const copyUrl = useCallback(async (id: string) => {
    try {
      const { url } = await daemonClient.revealSensitive(id, ['url']);
      if (!url) throw new Error();
      await navigator.clipboard.writeText(url);
      store.showToast(t('copied'));
    } catch { store.showToast(t('copyFail'), 'error'); }
  }, [store.showToast, t]);
  const settings = store.nav === 'settings' || store.nav === 'rules';
  const connect = () => store.openSettings('browsers');
  const online = !store.daemonOffline && store.health?.state === 'ready';
  const selectedRows = store.filteredSortedIds
    .filter((id) => store.selectedIds.has(id))
    .map((id) => store.rowsMap.get(id))
    .filter((r): r is Row => Boolean(r));
  const selectedActive = selectedRows.filter((r) => ['queued', 'probing', 'running'].includes(r.status));
  const selectedResumable = selectedRows.filter((r) => r.status === 'paused' || r.status === 'failed');
  return <LocaleContext.Provider value={locale}>
    {isTrayMode ? <TrayPopover store={store} /> :
      <div className="app-shell grid h-full min-h-0 w-full min-w-0 grid-rows-[minmax(0,1fr)] overflow-hidden" data-collapsed={store.sidebarCollapsed}
        onDragOver={event => event.preventDefault()} onDrop={event => {
          event.preventDefault();
          const file = event.dataTransfer.files[0];
          if (file && !store.refreshTarget) store.openNewDownload(null, file);
        }}>
        <Sidebar store={store} onFeedback={openFeedback} />
        <div className="grid min-h-0 min-w-0 grid-cols-[minmax(0,1fr)] grid-rows-[52px_minmax(0,1fr)] overflow-hidden">
          <Titlebar store={store} onWindowAction={handleWindowAction} isMaximized={isMaximized} searchInputRef={searchInputRef} />
          <main className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden rounded-tl-3xl border-t border-l border-separator bg-canvas">
            <div className="relative flex min-h-0 min-w-0 flex-1 overflow-hidden">
              <div className="workspace flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
                {store.daemonOffline && store.updateStatus?.state !== 'installing' && <div role="alert" className="flex shrink-0 items-center justify-between bg-warning-tint px-4 py-2 text-warning-text">
                  {t('offline')}<button className="btn" onClick={store.reconnectDaemon}>{t('reconnect')}</button>
                </div>}
                {!settings && <FilterBar store={store} />}
                {!settings && selectedRows.length > 0 && (
                  <div className="mx-3 mb-2 flex shrink-0 flex-wrap items-center gap-2 rounded-xl border border-accent-tint bg-accent-tint/50 px-3 py-1.5 text-meta">
                    <span className="font-semibold text-accent-text">{t('selectedCount', { count: selectedRows.length })}</span>
                    <div className="ml-auto flex flex-wrap items-center gap-1.5">
                      {selectedActive.length > 0 && (
                        <button className="btn h-7 min-h-0 px-2.5 text-meta" onClick={() => selectedActive.forEach(store.togglePauseRow)}>
                          {t('pause')}
                        </button>
                      )}
                      {selectedResumable.length > 0 && (
                        <button className="btn h-7 min-h-0 px-2.5 text-meta" onClick={() => selectedResumable.forEach(store.togglePauseRow)}>
                          {t('resume')}
                        </button>
                      )}
                      <button className="btn h-7 min-h-0 px-2.5 text-meta" onClick={() => store.requestDelete(selectedRows, false)}>
                        {t('removeOnly')}
                      </button>
                      <button className="btn h-7 min-h-0 px-2.5 text-meta text-danger-text" onClick={() => store.requestDelete(selectedRows, true)}>
                        {t('deleteConfirmWithFile')}
                      </button>
                      <button className="link text-meta" onClick={() => store.setSelectedIds(new Set())}>
                        {t('clearSelection')}
                      </button>
                    </div>
                  </div>
                )}
                <div className="scroll-quiet max-h-[34%] shrink-0 overflow-y-auto" hidden={settings}>
                  <UpdateBanner store={store} />
                  <ClipboardBanner store={store} />
                  <FirstRunGuide store={store} paste={paste} />
                </div>
                {store.nav === 'rules' && store.settingsView ? <RulesView store={store} /> : settings ? <SettingsView store={store} /> : <>
                  <DownloadList ids={store.filteredSortedIds} onVisibleStart={store.setVisibleStart} rowsMap={store.rowsMap}
                    nav={store.nav} density={store.density} selectedIds={store.selectedIds} onSelect={store.selectRow}
                    onInspect={store.openInspector} onTogglePause={store.togglePauseRow} onOpen={open} onReveal={reveal}
                    onRemove={row => store.requestDelete([row], false)}
                    onContextMenu={(row, x, y) => setContextMenu({ row, x, y })}
                    onHoverChange={store.setListHover} onNewDownload={() => store.openNewDownload()}
                    connect={connect} paste={paste} searching={!!store.search.trim()} connected={!!store.browserStatus?.live_connected}
                    clearSearch={() => { store.setSearch(''); searchInputRef.current?.focus(); }} viewAll={() => store.setNav('all')} />
                </>}
              </div>
              {!settings && <InspectorDrawer key={store.inspectedId} detail={store.detail?.task.id === store.inspectedId ? store.detail : null}
                open={store.inspectorOpen} onClose={() => store.setInspectorOpen(false)} onOpenFile={open} onRevealFile={reveal}
                onCopyUrl={copyUrl} onRetry={store.togglePauseRow}
                onDelete={(row, deleteFile) => store.requestDelete([row], deleteFile)}
                onToggleTorrentFile={store.toggleTorrentFile} torrentBusy={store.torrentBusy}
                onToggleTorrentSequential={store.toggleTorrentSequential} />}
            </div>
            <footer className="hairline-t flex h-8 shrink-0 items-center gap-4 px-4 text-meta text-fg-secondary">
              <span>{t('activeCount', { count: store.stats?.active ?? 0 })}</span>
              <span>↓ {formatSpeed(store.stats?.down_Bps)}</span>
              <span className="ml-auto flex items-center gap-2"><i className={'dot ' + (online ? 'text-success' : 'text-warning')} />
                {t(store.daemonOffline ? 'offline' : store.health?.state ?? 'starting')}
              </span>
            </footer>
          </main>
        </div>
      </div>}
    {store.newSheetOpen && <NewDownloadSheet key={store.newSheetInitialUrl} store={store} onTools={() => store.openSettings('engines')} />}
    {store.refreshTarget && <RefreshSourceDialog paired={store.refreshTarget.media?.manifest.protocol === 'paired'}
      filename={store.refreshTarget.task.filename} onClose={() => store.setRefreshTarget(null)} onRefresh={store.refreshSource} />}
    {store.deleteTarget && <DeleteTaskDialog rows={store.deleteTarget.rows} defaultDeleteFile={store.deleteTarget.deleteFile}
      onConfirm={store.confirmDelete} onClose={store.closeDeleteDialog} />}
    {contextMenu && <TaskContextMenu row={contextMenu.row} x={contextMenu.x} y={contextMenu.y}
      onClose={() => setContextMenu(null)} onOpen={open} onTogglePause={store.togglePauseRow}
      onReveal={reveal} onCopyUrl={copyUrl} onInspect={store.openInspector} onDelete={store.requestDelete} />}
    {setup && <SetupDialog store={store} onClose={() => { store.dismissGuide(); setSetup(false); }} />}
    {feedback && <FeedbackDialog store={store} onClose={() => setFeedback(false)} />}
    <ToastHost toast={store.toast} onDismiss={store.dismissToast} onFeedback={isTrayMode ? undefined : openFeedback} />
  </LocaleContext.Provider>;
}

export function RefreshSourceDialog({ filename, paired, onRefresh, onClose }: {
  filename: string;
  paired: boolean;
  onRefresh: (url: string, audioUrl?: string, confirmSample?: boolean) => Promise<void>;
  onClose: () => void;
}) {
  const { t, errorText } = useI18n();
  const ref = useRef<HTMLDialogElement>(null);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState('');
  const [needsSample, setNeedsSample] = useState(false);
  const [confirmSample, setConfirmSample] = useState(false);
  function resetConfirmation() {
    setNeedsSample(false);
    setConfirmSample(false);
    setFailure('');
  }
  useEffect(() => { ref.current?.showModal(); }, []);
  const inputClass = 'mt-1 h-9 w-full rounded-md border border-border bg-control px-3 text-body text-fg';
  return (
    <dialog ref={ref} onCancel={onClose} className="glass elev-dialog m-auto w-[460px] rounded-2xl p-5 text-fg" aria-label={t('refresh')}>
      <form className="space-y-4" onSubmit={async (event) => {
        event.preventDefault();
        if (busy || (needsSample && !confirmSample)) return;
        const form = new FormData(event.currentTarget);
        setBusy(true);
        try {
          await onRefresh(String(form.get('url')), paired ? String(form.get('audio')) : undefined, confirmSample);
        } catch (error) {
          const needsConfirmation = knownErrorCode(error) === 'SOURCE_IDENTITY_UNVERIFIED';
          setNeedsSample(needsConfirmation);
          setConfirmSample(false);
          setFailure(needsConfirmation ? '' : errorText(error));
          setBusy(false);
        }
      }}>
        <h2 className="text-title3 break-all">{t('refreshFor', { file: filename })}</h2>
        <label className="block">{t(paired ? 'videoUrl' : 'sourceUrl')}
          <input className={inputClass} disabled={busy} onChange={resetConfirmation} autoFocus required type="url" pattern="https?://.+" name="url" autoComplete="off" />
        </label>
        {paired && <label className="block">{t('audioUrl')}
          <input className={inputClass} disabled={busy} onChange={resetConfirmation} required type="url" pattern="https?://.+" name="audio" autoComplete="off" />
        </label>}
        {needsSample && <div role="alert" className="space-y-2 rounded-lg bg-warning-tint p-3 text-warning-text">
          <p>{t('identityUnverified')} {t('sampleWarning')}</p>
          <label className="flex items-start gap-2 font-medium">
            <input type="checkbox" name="confirmSample" required disabled={busy} checked={confirmSample}
              onChange={e => setConfirmSample(e.target.checked)} className="mt-1 accent-accent" />
            {t('confirmSample')}
          </label>
        </div>}
        {failure && <p role="alert" className="text-danger-text">{failure}</p>}
        <div className="flex justify-end gap-4">
          <button type="button" disabled={busy} onClick={onClose}>{t('cancel')}</button>
          <button type="submit" disabled={busy || (needsSample && !confirmSample)} className="rounded-lg bg-accent-fill px-4 py-2 text-white">{t('refreshResume')}</button>
        </div>
      </form>
    </dialog>
  );
}
