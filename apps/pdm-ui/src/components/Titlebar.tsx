import { useEffect, useRef, useState, type RefObject } from 'react';
import type { SpeedPoint } from '../types/ipc';
import type { PdmStore } from '../store/usePdmStore';
import { useI18n } from '../i18n';
import { daemonClient } from '../lib/daemonClient';
import { extractLinks } from '../lib/media';
import { DismissIcon, MoonIcon, OptionsIcon, PlusIcon, SearchIcon, SunIcon } from '../lib/icons';
import { filters } from './Sidebar';

export function MiniSparkline({ points }: { points: SpeedPoint[] }) {
  const w = 36;
  const h = 14;
  if (points.length < 2) {
    return <svg width={w} height={h} aria-hidden="true" />;
  }
  const slice = points.slice(-30);
  const max = Math.max(1_000_000, ...slice.map((p) => p.speed_Bps));
  const step = w / Math.max(1, slice.length - 1);
  const coords = slice.map((p, i) => {
    const x = i * step;
    const y = h - 1.5 - (p.speed_Bps / max) * (h - 3);
    return `${x.toFixed(1)},${y.toFixed(1)}`;
  });
  const linePath = `M ${coords.join(' L ')}`;
  const areaPath = `${linePath} L ${w},${h} L 0,${h} Z`;

  return (
    <svg width={w} height={h} viewBox={`0 0 ${w} ${h}`} aria-hidden="true" className="shrink-0 overflow-visible">
      <path d={areaPath} fill="var(--pdm-accent)" fillOpacity="0.16" />
      <path d={linePath} fill="none" stroke="var(--pdm-accent)" strokeWidth="1.25" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

export function Titlebar({ store, searchInputRef, isMaximized, onWindowAction }: {
  store: PdmStore; searchInputRef: RefObject<HTMLInputElement | null>; isMaximized: boolean;
  onWindowAction: (action: 'minimize' | 'maximize' | 'close') => void;
}) {
  const { t, formatSpeed } = useI18n();
  const { search, setSearch, stats, theme, updateSettings, openNewDownload } = store;
  const [menu, setMenu] = useState<'speed' | 'options' | null>(null);
  const menus = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const outside = (e: PointerEvent) => { if (!menus.current?.contains(e.target as Node)) setMenu(null); };
    const key = (e: KeyboardEvent) => { if (e.key === 'Escape') setMenu(null); };
    window.addEventListener('pointerdown', outside);
    window.addEventListener('keydown', key);
    return () => { window.removeEventListener('pointerdown', outside); window.removeEventListener('keydown', key); };
  }, []);
  const add = (value: string) => { setSearch(''); openNewDownload(value); };
  const selected = store.filteredSortedIds.filter(id => store.selectedIds.has(id)).map(id => store.rowsMap.get(id)!);
  const limited = store.settingsView?.value.limit_enabled;
  const speed = stats?.down_Bps ? formatSpeed(stats.down_Bps) : '0 B/s';
  return <header className="relative z-30 flex min-w-0 items-center gap-2 pl-3" data-tauri-drag-region>
    <div className="search-box">
      <SearchIcon size={16} className="shrink-0" />
      <input ref={searchInputRef} className="min-w-0 flex-1 text-fg" aria-label={t('search')} placeholder={t('search')} value={search}
        onPaste={e => { const links = extractLinks(e.clipboardData.getData('text')); if (links.length) { e.preventDefault(); add(links.map(link => link.url).join('\n')); } }}
        onKeyDown={e => { if (e.key === 'Enter' && !e.nativeEvent.isComposing && extractLinks(search).length) add(search); }}
        onChange={e => { setSearch(e.target.value); if (store.nav === 'settings' || store.nav === 'rules') store.setNav('all'); }} />
      {search && <button aria-label={t('clear')} onClick={() => setSearch('')}><DismissIcon size={13} /></button>}
    </div>
    <div className="min-w-1 flex-1 self-stretch" data-tauri-drag-region />
    <div className="relative flex items-center gap-1" ref={menus}>
      <button className="speed-pill" aria-label={t('limit')} aria-expanded={menu === 'speed'} title={t('limit')} onClick={() => setMenu(menu === 'speed' ? null : 'speed')}>
        <MiniSparkline points={store.globalHistory} />{limited && '↓'} {speed}
      </button>
      <button className="icon-btn" aria-label={t('options')} title={t('options')} aria-expanded={menu === 'options'} onClick={() => setMenu(menu === 'options' ? null : 'options')}><OptionsIcon size={18} /></button>
      {menu && <div className="flyout scroll-quiet fields elev-popover" onClick={e => { if (e.target instanceof HTMLButtonElement) setMenu(null); }}>
        {menu === 'speed' ? <>
          <h3>{t('limit')}</h3>
          {[0, 1, 5, 10, 20, 50, 100].map(n => <button key={n} aria-pressed={limited ? store.settingsView?.value.speed_limit_Bps === n * 1e6 : n === 0}
            onClick={() => updateSettings({ limit_enabled: !!n, speed_limit_Bps: n * 1e6 || null })}>{n ? n + ' MB/s' : t('unlimited')}</button>)}
        </> : <>
          <label>{t('sort')}<select value={store.sortBy} onChange={e => store.setSortBy(e.target.value as typeof store.sortBy)}>
            {(['created','name','size','speed','progress'] as const).map(value => <option key={value} value={value}>{t(value)}</option>)}
          </select></label>
          <button onClick={() => store.setDensity(store.density === 'compact' ? 'comfortable' : 'compact')}>{t('density')} · {t(store.density)}</button>
          {selected.length > 0 && <>
            <button onClick={() => selected.filter(r => r.status === 'running').forEach(store.togglePauseRow)}>{t('pauseSelected')}</button>
            <button onClick={() => selected.filter(r => r.status === 'paused').forEach(store.togglePauseRow)}>{t('resumeSelected')}</button>
            <button onClick={() => store.requestDelete(selected, false)}>{t('removeSelected')}</button>
          </>}
          {([['pause_all','pauseAll'], ['resume_all','resumeAll'], ['clear_completed','clearCompleted']] as const).map(([op, key]) =>
            <button key={op} onClick={() => daemonClient.batchOp(op).catch(store.report)}>{t(key)}</button>)}
        </>}
      </div>}
    </div>
    <button className="icon-btn hidden sm:flex" aria-label={t('theme')} title={t('theme')} onClick={() => updateSettings({ theme: theme === 'dark' ? 'light' : 'dark' })}>
      {theme === 'dark' ? <SunIcon size={16} /> : <MoonIcon size={16} />}
    </button>
    <button className="btn primary" title={t('newDownload') + ' (Ctrl+N)'} aria-label={t('newDownload')} onClick={() => openNewDownload()}>
      <PlusIcon size={16} strokeWidth={2} /><span className="hidden sm:inline">{t('newDownload')}</span>
    </button>
      {/* Native Windows 11 Caption Buttons (3 x 46x52px, flush top-right) */}
      <div className="flex h-toolbar shrink-0 items-stretch">
        <button
          type="button"
          aria-label={t('minimize')}
          onClick={() => onWindowAction('minimize')}
          className="flex h-full w-caption items-center justify-center text-fg transition-colors hover:bg-caption-hover active:bg-caption-pressed"
        >
          <span style={{ fontFamily: 'var(--font-glyphs)', fontSize: '10px', lineHeight: 1 }}>
            &#xE921;
          </span>
        </button>
        <button
          type="button"
          aria-label={t(isMaximized ? 'restore' : 'maximize')}
          onClick={() => onWindowAction('maximize')}
          data-pdm-maximize-btn="true"
          className="flex h-full w-caption items-center justify-center text-fg transition-colors hover:bg-caption-hover active:bg-caption-pressed"
        >
          <span style={{ fontFamily: 'var(--font-glyphs)', fontSize: '10px', lineHeight: 1 }}>
            {isMaximized ? '\uE923' : '\uE922'}
          </span>
        </button>
        <button
          type="button"
          aria-label={t('close')}
          onClick={() => onWindowAction('close')}
          className="group flex h-full w-caption items-center justify-center text-fg transition-colors hover:bg-close-hover hover:text-white active:bg-close-pressed"
        >
          <span style={{ fontFamily: 'var(--font-glyphs)', fontSize: '10px', lineHeight: 1 }}>
            &#xE8BB;
          </span>
        </button>
      </div>
    </header>;
}

export function FilterBar({ store }: { store: PdmStore }) {
  const { t } = useI18n();
  const { nav } = store;
  const label = nav.startsWith('cat:') ? t(nav.slice(4) as keyof NonNullable<typeof store.stats>['by_category'])
    : nav === 'media' || nav === 'torrents' ? t(nav) : t('downloads');
  return <div className="filter-bar">
    <h1 className="text-title2">{label}<span className="ml-2 text-body text-fg-secondary">{store.filteredSortedIds.length}</span></h1>
    <div className="flex gap-1">{filters.map(id => <button key={id} aria-pressed={nav === id} onClick={() => store.setNav(id)}>{t(id)}</button>)}</div>
  </div>;
}
