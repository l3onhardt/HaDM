import type { PdmStore } from '../store/usePdmStore';
import { DismissIcon, LinkIcon } from '../lib/icons';
import { useI18n } from '../i18n';

export function FirstRunGuide({ store, paste }: { store: PdmStore; paste: () => void }) {
  const { t } = useI18n();
  const { browserStatus: status } = store;
  if (!store.rowsMap.size || store.search.trim() || !status || store.guideHidden || status.live_connected || status.browsers.some(b => b.live_connected || b.last_seen_ms)) return null;
  return <div className="banner">
    <span className="banner-icon"><LinkIcon size={20} /></span>
    <div className="min-w-0 flex-1"><strong>{t('guide')}</strong><p className="text-meta text-fg-secondary">{t('guideHint')}</p></div>
    <button className="btn" onClick={() => store.openSettings('browsers')}>{t('connect')}</button>
    <button className="link" onClick={paste}>{t('paste')}</button>
    <button className="icon-btn" aria-label={t('ignore')} onClick={store.dismissGuide}><DismissIcon size={14} /></button>
  </div>;
}
