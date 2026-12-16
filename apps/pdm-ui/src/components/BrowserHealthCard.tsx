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
  const [hint, setHint] = useState('');
  const [checking, setChecking] = useState(false);
  useEffect(() => {
    if (isTauriRuntime()) import('@tauri-apps/api/core').then(api => api.invoke<string>('extension_folder')).then(setPath).catch(() => setHint(t('extensionMissing')));
    void refreshBrowserStatus();
    window.addEventListener('focus', refreshBrowserStatus);
    const timer = window.setInterval(refreshBrowserStatus, 15000);
    return () => {
      window.removeEventListener('focus', refreshBrowserStatus);
      clearInterval(timer);
    };
  }, [refreshBrowserStatus, t]);
  const copy = async () => {
    try { await navigator.clipboard.writeText(path); setHint(t('copied')); }
    catch { setHint(t('copyFail')); }
  };
  const connect = async (id: string) => {
    const page = (id === 'chromium' ? 'chrome' : id) + '://extensions/';
    try {
      await navigator.clipboard.writeText(path);
    } catch { setHint(t('copyFail')); return; }
    setHint(t('extensionCopied'));
    try {
      const { invoke } = await import('@tauri-apps/api/core');
      await invoke('open_extensions', { browser: id });
    } catch { setHint(t('openManually', { page })); }
  };
  const detected = status?.browsers.filter(b => b.installed || b.live_connected).map(b => b.id) ?? [];
  const visible = Object.entries(browsers).filter(([id]) => more || !detected.length || detected.includes(id));
  return <section id="browsers" className="panel">
    <header className="flex flex-wrap items-center gap-2">
      <h2 className="mr-auto">{t('browsers')}</h2>
      <button className="btn" disabled={checking || browserRepairing} onClick={async () => {
        setChecking(true); await refreshBrowserStatus(); setChecking(false);
      }}><ArrowSyncIcon size={15} />{t(checking ? 'probing' : 'recheck')}</button>
      <button className="btn" disabled={browserRepairing} onClick={store.repairBrowserIntegration}>{t(browserRepairing ? 'repairing' : 'repair')}</button>
    </header>
    <div className="browser-grid">
      {visible.map(([id, name]) => {
        const browser = status?.browsers.find(b => b.id === id);
        const state = browserState(browser, status?.native_host_present);
        return <article key={id} className="min-w-0 rounded-lg bg-grouped p-3">
          <h3 className="flex flex-wrap items-baseline gap-1 font-semibold">{name} <small className="break-all text-fg-secondary">{browser?.extension_version}</small></h3>
          <p className={'mt-1 flex items-center gap-1.5 text-meta ' + (state === 'connected' ? 'text-success-text' : state === 'needsRepair' ? 'text-warning-text' : 'text-fg-secondary')}>
            <span className="dot" />{t(state)}
          </p>
          {state !== 'connected' && <button className="btn primary mt-2 max-w-full px-2 text-meta" disabled={!path} onClick={() => connect(id)}>{t('openExtensions')}</button>}
          {browser?.installed && !!browser.profiles?.length && <div className="mt-1 text-caption text-fg-tertiary">
            {t('profiles', { live: browser.live_count ?? 0, count: browser.profiles?.length ?? 0 })}
            {!!browser.last_seen_ms && <div title={new Date(browser.last_seen_ms).toLocaleString(document.documentElement.lang)}>{t('lastSeen', { time: relativeTime(browser.last_seen_ms) })}</div>}
          </div>}
        </article>;
      })}
    </div>
    {detected.length > 0 && detected.length < Object.keys(browsers).length && <button className="link mb-2 text-meta" aria-expanded={more} onClick={() => setMore(!more)}>{t(more ? 'collapse' : 'moreBrowsers')}</button>}
    <p className="text-fg-secondary">{t('installGuide')}</p>
    <div className="mt-2 flex flex-wrap items-center gap-2">
      <code className="min-w-0 flex-1 select-text break-all text-meta">{path}{path === 'browser-extension' && ' · ' + t('relativePath')}</code>
      <button className="btn" disabled={!path} onClick={copy}><CopyIcon size={15} />{t('copyPath')}</button>
    </div>
    {hint && <p role="status" className="mt-2 select-text text-meta text-accent-text">{hint}</p>}
  </section>;
}
