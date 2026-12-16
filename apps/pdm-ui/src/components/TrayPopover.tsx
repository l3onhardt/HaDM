import { liveLayer } from '../lib/liveLayer';
import { useState } from 'react';
import { useI18n } from '../i18n';
import { ACTIVE_STATUSES } from '../types/ipc';
import { isTauriRuntime } from '../lib/daemonClient';
import { linkKind } from '../lib/media';
import { PauseIcon, PlayIcon, PlusIcon } from '../lib/icons';
import hadmIcon from '../assets/hadm-icon.png';
import type { PdmStore } from '../store/usePdmStore';
import { MiniSparkline } from './Titlebar';
import { EngineHealthCard } from './EngineHealthCard';

export function TrayPopover({ store }: { store: PdmStore }) {
  const { t, formatSpeed } = useI18n();
  const [quiet, setQuiet] = useState(() => localStorage.getItem('pdm.quiet') === 'true');
  const [input, setInput] = useState('');
  const settings = store.settingsView?.value;
  const rows = Array.from(store.rowsMap.values(), row => liveLayer.currentRow(row));
  const active = rows.filter(row => ACTIVE_STATUSES.has(row.status) || row.status === 'paused');
  const display = active.length ? active : rows.filter(row => row.status === 'completed');
  const open = (value: string) => {
    store.openNewDownload(value.trim() || null);
    setInput('');
  };
  const openMain = async () => {
    if (!isTauriRuntime()) { location.search = ''; return; }
    const { invoke } = await import('@tauri-apps/api/core');
    await invoke('open_main_window');
  };
  return <div className="sheet flex h-full min-h-0 flex-col overflow-hidden rounded-xl">
    <header className="hairline-b flex shrink-0 items-center gap-2 p-3">
      <img src={hadmIcon} alt={t('brandShort')} className="size-6 shrink-0 object-contain" />
      <strong className="mr-auto text-title2" title={t('brandFull')}>{t('brandShort')}</strong><MiniSparkline points={store.globalHistory} />
      <strong className="text-accent-text">{formatSpeed(store.stats?.down_Bps)}</strong>
    </header>
    <div className="scroll-quiet min-h-0 flex-1 overflow-y-auto p-3">
      {store.nav === 'settings' ? <EngineHealthCard store={store} /> : <>
        <p className="text-meta text-fg-secondary">{t(active.length ? 'downloads' : 'recent')}</p>
        {!display.length && <p className="py-5 text-center">{t(store.daemonOffline ? 'offline' : 'empty')}</p>}
        {display.map(row => <div key={row.id} className="hairline-b flex items-center gap-2 py-2">
          <div className="min-w-0 flex-1">
            <h3 className="truncate font-medium" title={row.filename}>{row.filename}</h3>
            <p className="text-meta text-fg-secondary">{t(row.status)} · {formatSpeed(row.speed_Bps)}</p>
            <progress className="block h-1.5 w-full accent-accent" value={row.fraction_ppm ?? undefined} max={1000000} />
          </div>
          {['running','paused','queued','probing'].includes(row.status) && <button className="icon-btn" aria-label={t(row.status === 'paused' ? 'resume' : 'pause')} onClick={() => store.togglePauseRow(row)}>
            {row.status === 'paused' ? <PlayIcon size={16} /> : <PauseIcon size={16} />}
          </button>}
        </div>)}
      </>}
    </div>
    <footer className="hairline-t shrink-0 space-y-2 p-3">
      {store.nav === 'settings' ? <button className="btn" onClick={() => store.setNav('all')}>{t('downloads')}</button> :
        <div className="fields flex gap-2">
          <input className="min-w-0 flex-1" value={input} placeholder={t('paste')} aria-label={t('link')}
            onChange={e => setInput(e.target.value)} onKeyDown={e => { if (e.key === 'Enter') open(input); }}
            onPaste={e => { const url = e.clipboardData.getData('text'); if (linkKind(url)) { e.preventDefault(); open(url); } }} />
          <button className="btn primary" aria-label={t('newDownload')} onClick={() => open(input)}><PlusIcon size={16} /></button>
        </div>}
      <div className="flex flex-wrap items-center justify-between gap-1 text-meta">
        <button className="link" aria-pressed={!!settings?.limit_enabled} onClick={() => store.updateSettings({ limit_enabled: !settings?.limit_enabled, speed_limit_Bps: settings?.speed_limit_Bps ?? 20000000 })}>{settings?.limit_enabled && '✓ '}{t('limit')}</button>
        <button className="link" aria-pressed={quiet} onClick={() => { localStorage.setItem('pdm.quiet', String(!quiet)); setQuiet(!quiet); }}>{quiet && '✓ '}{t('quiet')}</button>
        <button className="link" onClick={() => openMain().catch(store.report)}>{t('mainWindow')}</button>
      </div>
    </footer>
  </div>;
}
