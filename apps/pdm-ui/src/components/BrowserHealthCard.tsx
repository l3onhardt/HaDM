import { useEffect, useState } from 'react';
import type { BrowserEntry } from '../types/ipc';
import { useI18n } from '../i18n';
import type { PdmStore } from '../store/usePdmStore';
import { isTauriRuntime } from '../lib/daemonClient';
import { ArrowSyncIcon, CopyIcon } from '../lib/icons';

const browsers: Record<string, string> = { chrome: 'Chrome', edge: 'Edge', brave: 'Brave', vivaldi: 'Vivaldi', opera: 'Opera', chromium: 'Chromium' };

export function browserState(entry?: BrowserEntry, hostPresent = true) {
  if (!entry) return 'unknown';
  if (entry.live_connected === true) return 'connected';
  if (!entry.installed) return 'notInstalled';
  if (!hostPresent || !entry.native_host_registered) return 'needsRepair';
  return entry.extension_present ? 'disconnected' : 'pending';
}

export function BrowserHealthCard({ store }: { store: PdmStore }) {
  const { t, relativeTime } = useI18n();
  const { browserStatus: status, refreshBrowserStatus, browserRepairing } = store;
  const [path, setPath] = useState(isTauriRuntime() ? '' : 'browser-extension');
  const [more, setMore] = useState(false);
  const [choice, setChoice] = useState('');
  const [hint, setHint] = useState('');
  const [missing, setMissing] = useState(false);
  const [checking, setChecking] = useState(false);
  const detected = status?.browsers.filter(b => b.installed || b.live_connected).map(b => b.id) ?? [];
  const primary = detected.length ? detected : ['chrome', 'edge'];
  const visible = Object.keys(browsers).filter(id => more || primary.includes(id) || id === choice);
  const selected = visible.includes(choice) ? choice : visible.find(id => status?.browsers.some(b => b.id === id && b.live_connected)) ?? visible[0];
  const entry = status?.browsers.find(b => b.id === selected);
  const state = browserState(entry, status?.native_host_present);
  const connected = state === 'connected';
  const page = (selected === 'chromium' ? 'chrome' : selected) + '://extensions/';
  useEffect(() => {
    if (isTauriRuntime()) import('@tauri-apps/api/core').then(api => api.invoke<string>('extension_folder')).then(setPath).catch(() => setMissing(true));
    void refreshBrowserStatus();
    window.addEventListener('focus', refreshBrowserStatus);
    const timer = window.setInterval(refreshBrowserStatus, 15000);
    return () => {
      window.removeEventListener('focus', refreshBrowserStatus);
      clearInterval(timer);
    };
  }, [refreshBrowserStatus]);
  useEffect(() => { setHint(''); }, [selected, connected]);
  const copy = async () => {
    try { await navigator.clipboard.writeText(path); setHint(t('extensionCopied')); return true; }
    catch { setHint(t('pathManual')); return false; }
  };
  const connect = async () => {
    const copied = await copy();
    try {
      const { invoke } = await import('@tauri-apps/api/core');
      await invoke('open_extensions', { browser: selected });
    } catch { setHint(t(copied ? 'openManually' : 'bothManual', { page })); }
  };
  const repair = async () => {
    const result = await store.repairBrowserIntegration();
    setHint(t(result?.native_host_present && result.browsers.some(b => b.id === selected && b.native_host_registered) ? 'repaired' : 'repairIncomplete'));
  };
  return <section id="browsers" className="panel">
    <header className="flex flex-wrap items-center gap-2">
      <h2 className="mr-auto">{t('browsers')}</h2>
      <button className="link inline-flex items-center gap-1 text-meta" disabled={checking || browserRepairing} onClick={async () => {
        setChecking(true);
        const result = await refreshBrowserStatus();
        setHint(t(result ? 'checked' : 'checkFailed'));
        setChecking(false);
      }}><ArrowSyncIcon size={14} />{t(checking ? 'probing' : 'recheck')}</button>
    </header>
    <div className="flex flex-wrap items-center gap-2" role="group" aria-label={t('browsers')}>
      {visible.map(id => {
        const current = status?.browsers.find(b => b.id === id);
        const live = !!current?.live_connected;
        return <button key={id} className="browser-choice" aria-pressed={id === selected}
          onClick={() => setChoice(id)} disabled={browserRepairing || checking}>
          <span className={'dot ' + (live ? 'text-success' : 'text-fg-tertiary')} />
          {browsers[id]}{live && <span className="sr-only"> {t('connected')}</span>}
        </button>;
      })}
      {(more || visible.length < Object.keys(browsers).length) && <button className="link text-meta" aria-expanded={more} onClick={() => { if (more && !primary.includes(choice)) setChoice(''); setMore(!more); }}>{t(more ? 'collapse' : 'moreBrowsers')}</button>}
    </div>
    <div className="mt-3 flex flex-wrap items-center gap-2">
      <div className="min-w-0 flex-1" role="status">
        <strong className={connected ? 'text-success-text' : state === 'needsRepair' ? 'text-warning-text' : ''}>
          {browsers[selected]} · {t(state)}
        </strong>
        {entry?.extension_version && <span className="ml-2 text-meta">v{entry.extension_version}</span>}
        {(!!entry?.profiles?.length || !!entry?.last_seen_ms) && <p className="text-meta text-fg-secondary">
          {connected && t('profiles', { live: entry.live_count ?? 0, count: entry.profiles?.length ?? 0 })}
          {!!entry.last_seen_ms && !connected && t('lastSeen', { time: relativeTime(entry.last_seen_ms) })}
        </p>}
      </div>
      {state === 'needsRepair' ? <button className="btn primary" disabled={browserRepairing} onClick={repair}>{t(browserRepairing ? 'repairing' : 'repair')}</button>
        : !connected && <button className="btn primary" disabled={!path} onClick={connect}><CopyIcon size={15} />{t('openExtensions')}</button>}
    </div>
    {connected ? <p className="mt-2 text-meta text-success-text">{t('connectedNext')}</p> : <>
      <ol className="browser-steps">
        <li>{t('developerStep')} <code className="select-text">{page}</code></li>
        <li>{t('loadStep')}</li>
      </ol>
      {missing ? <p role="alert" className="mt-2 text-warning-text">{t('extensionMissing')}</p> :
        <div className="mt-2 flex items-center gap-2 rounded-lg bg-grouped py-1 pl-3 pr-1">
          <code className="min-w-0 flex-1 select-text break-all text-meta">{path}{path === 'browser-extension' && ' · ' + t('relativePath')}</code>
          <button className="btn" disabled={!path} onClick={copy}>{t('copyPath')}</button>
        </div>}
    </>}
    {hint && <p role="status" className="mt-2 select-text break-words text-meta text-accent-text">{hint}</p>}
    <details className="mt-3 text-meta" key={selected + state} open={state === 'disconnected'}
      onToggle={event => {
        const panel = event.currentTarget;
        if (panel.open && panel.matches(':focus-within')) panel.scrollIntoView?.({ block: 'nearest' });
      }}>
      <summary className="cursor-pointer font-medium text-accent-text">{t(connected ? 'moreProfiles' : 'blockedHelp')}</summary>
      <p className="my-2 text-fg-secondary">{t(connected ? 'profileHelp' : 'offlineSteps')}</p>
      {!connected && <p className="mb-2 select-text break-words text-fg-secondary">{t('oldWarning', { id: status?.fixed_extension_id ?? 'ggajagfongigbcheckdcldgcbbffgenc' })}</p>}
      <div className="flex flex-wrap items-center gap-3">
        {connected && <code className="w-full select-text break-all">{path || (missing ? t('extensionMissing') : '')}</code>}
        {(connected || state === 'needsRepair') && <button className="btn" disabled={!path} onClick={connect}>{t('openExtensions')}</button>}
        {state !== 'needsRepair' && <button className="btn" disabled={browserRepairing} onClick={repair}>{t(browserRepairing ? 'repairing' : 'repair')}</button>}
      </div>
    </details>
  </section>;
}
