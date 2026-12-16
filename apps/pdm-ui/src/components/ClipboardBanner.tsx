import { useEffect, useRef, useState } from 'react';
import type { PdmStore } from '../store/usePdmStore';
import { extractLinks, type ExtractedLink, videoSite } from '../lib/media';
import { CopyIcon } from '../lib/icons';
import { useI18n } from '../i18n';

export function ClipboardBanner({ store }: { store: PdmStore }) {
  const { t } = useI18n();
  const mode = store.settingsView?.value.clipboard_mode ?? 'off';
  const [links, setLinks] = useState<ExtractedLink[]>([]);
  const last = useRef('');
  const blocked = store.newSheetOpen || !!store.refreshTarget || store.nav === 'settings' || store.nav === 'rules';
  useEffect(() => {
    if (mode === 'off') { setLinks([]); last.current = ''; return; }
    if (blocked || !navigator.clipboard?.readText) return;
    let alive = true;
    let reading = false;
    async function read() {
      if (reading || (mode === 'smart' && !document.hasFocus())) return;
      reading = true;
      try {
        const found = extractLinks(await navigator.clipboard.readText());
        const value = found.map(link => link.url).join('\n');
        if (!alive || value === last.current) return;
        last.current = value;
        setLinks(found);
      } catch { /* Clipboard permissions depend on WebView focus. */ }
      finally { reading = false; }
    }
    void read();
    const timer = window.setInterval(read, 2500);
    window.addEventListener('focus', read);
    return () => { alive = false; window.clearInterval(timer); window.removeEventListener('focus', read); };
  }, [mode, blocked]);
  if (!links.length || blocked || mode === 'off') return null;
  const site = links.length === 1 && videoSite(new URL(links[0].url).hostname);
  const kind = site ? t('videoLink', { site: site === 'bili' ? t('bili') : site }) : t(links[0].kind === 'magnet' ? 'magnetLink' : 'fileLink');
  return <div className="banner" role="status">
    <CopyIcon size={16} className="text-accent-text" />
    <span className="flex-1">{links.length > 1 ? t('clipboardBatch', { count: links.length }) : t('found', { kind })}</span>
    <button className="link" onClick={() => { store.openNewDownload(links.map(link => link.url).join('\n')); setLinks([]); }}>{t(site ? 'resolve' : 'newDownload')}</button>
    <button className="link" onClick={() => setLinks([])}>{t('ignore')}</button>
  </div>;
}
