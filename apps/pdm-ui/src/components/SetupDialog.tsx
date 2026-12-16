import { useEffect, useRef } from 'react';
import type { PdmStore } from '../store/usePdmStore';
import { useI18n } from '../i18n';
import { BrowserHealthCard } from './BrowserHealthCard';
import icon from '../assets/hadm-icon.png';

export function SetupDialog({ store, onClose }: { store: PdmStore; onClose: () => void }) {
  const { t } = useI18n();
  const ref = useRef<HTMLDialogElement>(null);
  const { tools, refreshTools, health } = store;
  const missing: string[] = [];
  if (tools) {
    if (!tools.js_runtime.available) missing.push('deno');
    if (!tools.yt_dlp.available || !tools.ejs_available) missing.push('yt-dlp');
    if (!tools.ffmpeg.available || !tools.ffprobe.available) missing.push('ffmpeg');
  }
  useEffect(() => { ref.current?.showModal(); }, []);
  useEffect(() => {
    if (health?.state === 'ready') void refreshTools();
  }, [health?.state, refreshTools]);
  return <dialog ref={ref} className="glass elev-dialog scroll-quiet m-auto w-[650px] space-y-4 rounded-2xl p-5 text-fg" onCancel={onClose} aria-labelledby="setup-title">
    <header className="flex items-center gap-3">
      <img src={icon} alt="" className="size-12" />
      <div><h1 id="setup-title" className="text-title1">{t('setupTitle')}</h1>
        <p className="text-fg-secondary">{t('setupHint')}</p></div>
    </header>
    <BrowserHealthCard store={store} />
    {missing.length > 0 && <section className="panel flex flex-wrap items-center gap-3">
      <div className="min-w-0 flex-1">
        <h2>{t('engines')}</h2>
        <p className="mt-1 text-meta text-fg-secondary">{t('optionalTools', { names: missing.map(name => name === 'ffmpeg' ? 'FFmpeg + FFprobe' : name).join(' · ') })}</p>
      </div>
      <button className="btn" disabled={!!store.installing} onClick={() => {
        onClose();
        store.openSettings('engines');
        void store.installTools(missing);
      }}>{t('installMissing')}</button>
    </section>}
    <footer className="flex flex-wrap items-center justify-end gap-3">
      {tools?.youtube_ready && <span className="mr-auto text-success-text">{t('youtubeReady')}</span>}
      <button autoFocus className="btn primary" onClick={onClose}>{t('startUsing')}</button>
    </footer>
  </dialog>;
}
