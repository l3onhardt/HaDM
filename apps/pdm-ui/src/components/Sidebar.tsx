import type { NavView, PdmStore } from '../store/usePdmStore';
import type { TaskCategory } from '../types/ipc';
import { CategoryGlyph, DownloadIcon, InfoIcon, LinkIcon, MagnetIcon, PanelLeftIcon, SettingsIcon, TopSpeedIcon, VideoClipIcon } from '../lib/icons';
import { useI18n } from '../i18n';
import hadmIcon from '../assets/hadm-icon.png';
import type { ReactNode } from 'react';

const categories: TaskCategory[] = ['video', 'audio', 'documents', 'archives', 'software', 'images', 'other'];
export const filters = ['all', 'active', 'paused', 'completed', 'failed'] as const;

export function Sidebar({ store, onFeedback }: { store: PdmStore; onFeedback: () => void }) {
  const { t } = useI18n();
  const { nav, stats, sidebarCollapsed } = store;
  function item(id: NavView, label: string, icon: ReactNode, count?: number) {
    const active = id === nav || (id === 'all' && filters.some(value => value === nav));
    return <button key={id} title={label} aria-label={label} aria-current={active ? 'page' : undefined}
      className="side-item" onClick={() => {
        if (id === 'settings') store.openSettings('paths');
        else store.setNav(id);
      }}>
      {icon}<span className="side-label flex-1 truncate text-left">{label}</span>
      {count != null && <span className="side-label text-meta">{count}</span>}
    </button>;
  }
  return <aside className="flex min-h-0 min-w-0 flex-col overflow-hidden px-2 pb-2">
    <div className="flex h-toolbar shrink-0 items-center gap-2 pl-1.5" data-tauri-drag-region>
      <button className="brand" title={`${t('brandFull')} · ${t(sidebarCollapsed ? 'expand' : 'collapse')}`} aria-label={t(sidebarCollapsed ? 'expand' : 'collapse')} onClick={() => store.setSidebarCollapsed(v => !v)}>
        <img src={hadmIcon} alt={t('brandShort')} className="size-8 object-contain" />
      </button>
      <div className="side-label min-w-0 flex-1 leading-tight" data-tauri-drag-region>
        <div className="truncate text-title2" data-tauri-drag-region>{t('brandShort')}</div>
        <div className="truncate text-[10px] text-fg-tertiary" data-tauri-drag-region>{t('brandFull')}</div>
      </div>
      <button className="side-label icon-btn" aria-label={t('collapse')} onClick={() => store.setSidebarCollapsed(true)}><PanelLeftIcon size={16} /></button>
    </div>
    <nav className="scroll-quiet min-h-0 flex-1 overflow-y-auto pt-2 pb-5" aria-label={t('library')}>
      {item('all', t('downloads'), <DownloadIcon size={18} />, stats?.total)}
      {item('media', t('media'), <VideoClipIcon size={18} />, stats?.media)}
      {item('torrents', t('torrents'), <MagnetIcon size={18} />, stats?.torrents)}
      <div className="hairline-t mx-2 mt-4 mb-2 pt-3 text-section text-fg-tertiary"><span className="side-label">{t('categories')}</span></div>
      {categories.map(cat => item('cat:' + cat as NavView, t(cat), <CategoryGlyph category={cat} kind="http" size={17} />, stats?.by_category[cat]))}
    </nav>
    <div className="hairline-t shrink-0 pt-2">
      <button className="side-item" title={t('connect')} aria-label={t('connect')} onClick={() => store.openSettings('browsers')}>
        <LinkIcon size={17} /><span className="side-label">{t('browsers')}</span>
      </button>
      {item('rules', t('rules'), <TopSpeedIcon size={17} />)}
      <button className="side-item" title={t('feedback')} aria-label={t('feedback')} onClick={onFeedback}>
        <InfoIcon size={17} /><span className="side-label">{t('feedback')}</span>
      </button>
      {item('settings', t('settings'), <SettingsIcon size={17} />)}
    </div>
  </aside>;
}
