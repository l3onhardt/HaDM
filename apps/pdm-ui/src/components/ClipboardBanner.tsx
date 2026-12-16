import { useEffect, useRef, useState } from 'react';
import type { PdmStore } from '../store/usePdmStore';
import { linkKind, normalizeLink, videoSite } from '../lib/media';
import { CopyIcon } from '../lib/icons';
import { useI18n } from '../i18n';

export function ClipboardBanner({ store }: { store: PdmStore }) {
  const { t } = useI18n();
  const mode = store.settingsView?.value.clipboard_mode ?? 'off';
  const [url, setUrl] = useState('');
  const last = useRef('');
  const blocked = store.newSheetOpen || !!store.refreshTarget || store.nav === 'settings' || store.nav === 'rules';
  useEffect(() => {
    if (mode === 'off') { setUrl(''); last.current = ''; return; }
    if (blocked || !navigator.clipboard?.readText) return;
    let alive = true;
    let reading = false;
    async function read() {
      if (reading || (mode === 'smart' && !document.hasFocus())) return;
      reading = true;
      try {
        const value = normalizeLink(await navigator.clipboard.readText());
        if (!alive || value === last.current) return;
        last.current = linkKind(value) ? value : '';
        setUrl(last.current);
      } catch { /* Clipboard permissions depend on WebView focus. */ }
      finally { reading = false; }
    }
    void read();
    const timer = window.setInterval(read, 2500);
    window.addEventListener('focus', read);
    return () => { alive = false; window.clearInterval(timer); window.removeEventListener('focus', read); };
  }, [mode, blocked]);
  if (!url || blocked || mode === 'off') return null;
  const site = videoSite(new URL(url).hostname);
  const kind = site ? t('videoLink', { site: site === 'bili' ? t('bili') : site }) : t(linkKind(url) === 'magnet' ? 'magnetLink' : 'fileLink');
  return <div className="banner" role="status">
    <CopyIcon size={16} className="text-accent-text" />
    <span className="flex-1">{t('found', { kind })}</span>
    <button className="link" onClick={() => { store.openNewDownload(url); setUrl(''); }}>{t(site ? 'resolve' : 'newDownload')}</button>
    <button className="link" onClick={() => setUrl('')}>{t('ignore')}</button>
  </div>;
}
