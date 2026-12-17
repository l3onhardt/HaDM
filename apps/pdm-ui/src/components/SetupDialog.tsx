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
  useEffect(() => {
    ref.current?.showModal();
    ref.current?.querySelector<HTMLButtonElement>('footer .primary')?.focus({ preventScroll: true });
  }, []);
  useEffect(() => {
    if (health?.state === 'ready') void refreshTools();
  }, [health?.state, refreshTools]);
  return <dialog ref={ref} className="sheet elev-dialog m-auto flex max-h-[calc(100dvh-24px)] w-[650px] flex-col overflow-hidden rounded-2xl text-fg" onCancel={onClose} aria-labelledby="setup-title">
    <header className="flex shrink-0 items-center gap-3 px-5 pt-4 pb-3">
      <img src={icon} alt="" className="size-12" />
      <div><h1 id="setup-title" className="text-title1">{t('setupTitle')}</h1>
        <p className="text-fg-secondary">{t('setupHint')}</p></div>
    </header>
    <div className="scroll-quiet min-h-0 space-y-3 overflow-y-auto px-5 pb-3">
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
    </div>
    <footer className="hairline-t flex shrink-0 flex-wrap items-center justify-end gap-3 bg-grouped px-5 py-3">
      {tools?.youtube_ready && <span className="mr-auto text-success-text">{t('youtubeReady')}</span>}
      <button className="btn" onClick={onClose}>{t('startUsing')}</button>
      <button className="btn primary" onClick={() => { onClose(); store.openNewDownload(); }}>{t('newDownload')}</button>
    </footer>
  </dialog>;
}
