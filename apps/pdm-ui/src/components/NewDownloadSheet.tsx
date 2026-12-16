import { useEffect, useRef, useState } from 'react';
import type { AudioTrack, HttpHeaders, MediaContainer, MediaResolution, ProbeInfo, Row, TaskSource } from '../types/ipc';
import { daemonClient } from '../lib/daemonClient';
import { defaultPreferences, linkKind, manifestVariants, normalizeLink, preferredVariant } from '../lib/media';
import { DismissIcon, MagnetIcon, PlusIcon } from '../lib/icons';
import { useI18n } from '../i18n';
import type { PdmStore } from '../store/usePdmStore';
import { DirectoryField } from './DirectoryField';
import { MediaPreview } from './MediaPreview';
import { QualityPicker } from './QualityPicker';

interface SourceResult {
  key: string;
  probe?: ProbeInfo;
  resolvingPage?: boolean;
  resolution?: MediaResolution;
  error?: unknown;
}

export function NewDownloadSheet({ store, onTools }: { store: PdmStore; onTools: () => void }) {
  const { t, errorText, formatBytes } = useI18n();
  const { session, newSheetInitialUrl, settingsView } = store;
  const settings = settingsView?.value;
  const prefs = settings?.media_preferences ?? defaultPreferences;
  const [input, setInput] = useState(newSheetInitialUrl ?? '');
  const [torrent, setTorrent] = useState<{ name: string; base64: string }>();
  const [reading, setReading] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [name, setName] = useState<string>();
  const [directory, setDirectory] = useState<string>();
  const [connections, setConnections] = useState('');
  const [limit, setLimit] = useState('');
  const [cookie, setCookie] = useState('');
  const [referer, setReferer] = useState('');
  const [attempt, setAttempt] = useState(0);
  const [result, setResult] = useState<SourceResult>();
  const [variantId, setVariantId] = useState('');
  const [audio, setAudio] = useState('');
  const [format, setFormat] = useState<MediaContainer>();
  const [failure, setFailure] = useState('');
  const [busy, setBusy] = useState(false);
  const dialog = useRef<HTMLDialogElement>(null);
  const fileInput = useRef<HTMLInputElement>(null);
  const seq = useRef(0);
  const submission = useRef<{ key: string; id: string } | null>(null);
  const url = normalizeLink(input);
  const kind = torrent ? 'torrent' : linkKind(url);
  const headers: HttpHeaders = {};
  if (cookie.trim()) headers.cookie = cookie.trim();
  if (referer.trim()) headers.referer = referer.trim();
  const sourceKey = JSON.stringify([url, cookie, referer, attempt]);
  const current = result?.key === sourceKey ? result : undefined;
  const showError = (error: unknown) => setFailure(errorText(error));
  useEffect(() => {
    if (failure) dialog.current?.querySelector('[role=alert]')?.scrollIntoView?.({ block: 'nearest' });
  }, [failure]);
  const close = () => { if (!busy) store.setNewSheetOpen(false); };

  useEffect(() => {
    const modal = dialog.current!;
    modal.showModal();
    if (store.droppedTorrent) readTorrent(store.droppedTorrent);
    modal.querySelector('input')?.focus();
    return () => { modal.close(); seq.current++; };
  }, []);

  function changeSource(value: string) {
    seq.current++;
    if (URL.canParse(url) && (!URL.canParse(value) || new URL(url).origin !== new URL(value).origin)) {
      setCookie('');
      setReferer('');
    }
    setReading(false);
    setTorrent(undefined);
    setInput(value);
    setFailure('');
    setAttempt(n => n + 1);
  }
  async function paste() {
    const request = ++seq.current;
    try {
      const value = await navigator.clipboard.readText();
      if (request !== seq.current) return;
      if (linkKind(value)) changeSource(value.trim());
      else setFailure(t('invalidLink'));
    } catch { if (request === seq.current) setFailure(t('clipFail')); }
  }
  function readTorrent(file?: File) {
    if (!file || busy) return;
    changeSource('');
    if (!file.size || !/\.torrent$/i.test(file.name)) { setFailure(t('invalidTorrent')); return; }
    const request = seq.current;
    setReading(true);
    const reader = new FileReader();
    reader.onloadend = () => {
      if (request !== seq.current) return;
      setReading(false);
      if (typeof reader.result !== 'string') { setFailure(t('invalidTorrent')); return; }
      setTorrent({ name: file.name, base64: reader.result.split(',')[1] });
      setInput(file.name);
    };
    reader.readAsDataURL(file);
  }

  useEffect(() => {
    setResult(undefined);
    setVariantId('');
    setAudio('');
    setFormat(undefined);
    if (!kind || reading) return;
    let alive = true;
    const receive = (next: Omit<SourceResult, 'key'>) => {
      if (alive) setResult({ ...next, key: sourceKey });
    };
    const resolve = () => {
      receive({ resolvingPage: true });
      return session.start({ url, headers }, resolution => receive({ resolution }), error => receive({ error, resolvingPage: true }));
    };
    const timer = window.setTimeout(async () => {
      if (kind === 'page') return resolve();
      try {
        const probe = await daemonClient.probe(url, torrent?.base64);
        if (!alive) return;
        if (kind === 'http' && /^(text\/html|application\/xhtml)/i.test(probe.mime ?? '')) return resolve();
        receive({ probe });
      } catch (error) {
        // Magnet metadata may require peers. The transfer itself can acquire it.
        if (kind === 'magnet') receive({});
        else receive({ error });
      }
    }, 300);
    return () => { alive = false; window.clearTimeout(timer); session.cancel(); };
  }, [sourceKey, kind, reading, torrent, session]);

  const probe = current?.probe;
  const resolution = current?.resolution;
  const plan = resolution?.status === 'ready' ? resolution.plan : null;
  const manifest = probe?.media;
  const media = kind === 'page' || current?.resolvingPage || !!resolution || kind === 'manifest' || !!manifest || probe?.kind.startsWith('media_');
  const pending = reading || (!!kind && (!current || (current.resolvingPage && !current.error) || resolution?.status === 'resolving'));
  const variants = plan?.variants ?? (manifest ? manifestVariants(manifest) : []);
  const variant = variants.find(v => v.id === variantId) ?? preferredVariant(variants, prefs);
  const selected = manifest?.variants.find(v => v.id === variant?.id);
  const audioId = variant?.audio_ids.includes(audio) ? audio : variant?.audio_ids[0];
  const tracks: AudioTrack[] = plan?.audio_tracks ?? manifest?.tracks.filter(v => v.role === 'audio').map(v => ({
    id: v.id, codec: v.codec ?? '', language: v.language, bitrate_bps: v.bitrate_bps, estimated_bytes: v.estimated_bytes, container: '',
  })) ?? [];
  const containers: MediaContainer[] = selected?.containers ?? (variant?.audio_only ? ['original', 'm4a', 'mkv'] : ['original', 'mp4', 'mkv', 'webm']);
  const preferred = format ?? prefs.default_container;
  const container = containers.includes(preferred) ? preferred : containers[0];
  const suffix = container === 'original' ? variant?.container : container;
  const extension = suffix && suffix !== 'original' && /^[a-z0-9]{1,6}$/i.test(suffix) ? suffix : null;
  const title = plan?.metadata.title || probe?.filename || '';
  const stem = title.replace(/[<>:"/\\|?*\x00-\x1f]/g, '_').replace(/[. ]+$/, '').slice(0, 180);
  const suggested = media && extension && stem ? stem.replace(/\.(mp4|webm|mkv|m4a|m3u8|mpd)$/i, '') + '.' + extension : stem;
  const filename = name ?? (media ? suggested : title);
  const path = directory ?? settings?.default_dir ?? '';
  const problem = current?.error ?? resolution?.error;
  const error = problem ? errorText(problem, t('resolveFailed')) : manifest?.is_live ? t('live') :
    media && !pending && !variant ? t('resolveFailed') : !kind && input.trim() ? t('invalidLink') : '';
  const canSubmit = !!kind && !!current && !pending && !error && !busy && (!media || !!variant);

  async function submit(start: boolean) {
    if (!canSubmit || !dialog.current) return;
    for (const control of dialog.current.querySelectorAll('input')) {
      if (!control.checkValidity()) { control.closest('details')?.setAttribute('open', ''); control.reportValidity(); return; }
    }
    setBusy(true);
    setFailure('');
    const common = { start, directory: path.trim() || undefined, filename: filename.trim() || undefined };
    const limits = { max_connections: Number(connections) || undefined, speed_limit_Bps: limit ? Math.round(Number(limit) * 1e6) : null };
    try {
      let row: Row;
      if (resolution && plan && variant) {
        const payload = { ...common, resolution_id: resolution.resolution_id,
          revision: resolution.revision, variant_id: variant.id, audio_id: audioId, container };
        const key = JSON.stringify(payload);
        if (submission.current?.key !== key) submission.current = { key, id: crypto.randomUUID() };
        row = await daemonClient.createResolvedDownload({ ...payload, request_id: submission.current.id });
      } else if (manifest && selected) {
        row = await daemonClient.createMediaTask({ ...common, ...limits, source: { type: 'http', url, headers },
          selection: { fingerprint: manifest.fingerprint, variant_id: selected.id, primary_id: selected.primary_id, audio_id: audioId ?? null, container } });
      } else {
        if (media) throw new Error('INVALID_TRACK_SELECTION');
        let source: TaskSource;
        if (kind === 'torrent') source = { type: 'torrent', url, torrent_base64: torrent?.base64 };
        else if (kind === 'magnet') source = { type: 'magnet', uri: url };
        else source = { type: 'http', url, headers };
        row = await daemonClient.createTask({ ...common, ...limits, source, category: probe?.suggested_category });
      }
      store.downloadCreated(row, start);
    } catch (err) { showError(err); setBusy(false); }
  }

  return <dialog ref={dialog} aria-label={t('newDownload')} onCancel={e => { e.preventDefault(); close(); }}
    onClick={e => { if (e.target === e.currentTarget) close(); }}
    onDragOver={e => { e.preventDefault(); setDragging(true); }} onDragLeave={() => setDragging(false)}
    onDrop={e => { e.preventDefault(); setDragging(false); readTorrent(e.dataTransfer.files[0]); }}
    onKeyDown={e => {
      if (e.key === 'Enter' && !e.nativeEvent.isComposing && e.target instanceof HTMLInputElement && ['link', 'filename'].includes(e.target.name)) {
        e.preventDefault(); void submit(true);
      }
    }}
    className={'sheet elev-dialog m-auto flex max-h-[calc(100dvh-32px)] w-[min(600px,calc(100vw-32px))] flex-col overflow-hidden rounded-3xl text-fg ' + (dragging ? 'ring-2 ring-accent' : '')}>
    <header className="hairline-b flex shrink-0 items-center gap-2 px-4 py-3">
      <PlusIcon className="text-accent-text" size={19} /><h2 className="flex-1 text-title2">{t('newDownload')}</h2>
      <button className="icon-btn" disabled={busy} onClick={close} aria-label={t('close')}><DismissIcon size={16} /></button>
    </header>
    <div className="scroll-quiet min-h-0 flex-1 overflow-y-auto p-4">
      <fieldset disabled={busy} className="fields min-w-0 space-y-4">
        <div>
          <div className="mb-1 flex items-center justify-between gap-1">
            <label htmlFor="link" className="font-semibold">{t('link')}</label>
            <button type="button" className="link" disabled={reading} onClick={paste}>{t('paste')}</button>
            <input ref={fileInput} hidden type="file" accept=".torrent,application/x-bittorrent" onChange={e => { readTorrent(e.target.files?.[0]); e.target.value = ''; }} />
            <button type="button" className="link flex items-center gap-1" title={t('torrentFile')} onClick={() => fileInput.current?.click()}><MagnetIcon size={14} />.torrent</button>
          </div>
          <input id="link" name="link" autoComplete="off" placeholder={t('linkHint')} value={input} onChange={e => changeSource(e.target.value)} />
        </div>
        {pending && <p role="status" className="loading text-accent-text">{t(media ? 'resolving' : 'probing')}</p>}
        {(failure || error) && <div role="alert" className="flex flex-wrap items-center gap-2 rounded-md bg-warning-tint p-3 text-warning-text">
          <span className="w-full break-words">{failure || error}</span>
          {kind && <button className="btn" onClick={() => { setFailure(''); setAttempt(n => n + 1); }}>{t('retry')}</button>}
          {media && <button className="link" onClick={onTools}>{t('installHint')}</button>}
        </div>}
        {media && title && <MediaPreview title={title} site={plan?.metadata.site_name || new URL(url).hostname}
          thumbnail={plan?.metadata.thumbnail_id ?? probe?.thumbnail_id} thumbnailUrl={!plan?.metadata.thumbnail_id ? plan?.metadata.thumbnail_url : undefined} duration={plan?.metadata.duration_ms ?? manifest?.duration_ms} />}
        {!media && probe && <p className="text-meta text-fg-secondary">{[probe.mime, probe.protocol?.toUpperCase(), formatBytes(probe.total_bytes)].filter(Boolean).join(' · ')}</p>}
        {variant && <QualityPicker variants={variants} variant={variant} audioTracks={tracks} audioId={audioId}
          containers={containers} container={container} onVariant={id => { setVariantId(id); setAudio(''); }} onAudio={setAudio} onContainer={setFormat} />}
        <label className="block">{t('name')}<input name="filename" autoComplete="off" value={filename} onChange={e => setName(e.target.value)} /></label>
        <div><p className="mb-1">{t('directory')}</p><DirectoryField label={t('directory')} value={path} onChange={setDirectory} onError={showError} /></div>
        <details>
          <summary className="cursor-pointer font-medium text-accent-text">{t('more')}</summary>
          <div className="form-grid mt-3">
            {kind !== 'page' && !resolution && <>
              <label>{t('connections')}<input type="number" placeholder={t('original')} min={1} max={32} value={connections} onChange={e => setConnections(e.target.value)} /></label>
              <label>{t('taskLimit')}<input type="number" placeholder={t('unlimited')} min="0.000001" step="any" value={limit} onChange={e => setLimit(e.target.value)} /></label>
            </>}
            {kind !== 'magnet' && kind !== 'torrent' && <>
              <label>Referer<input autoComplete="off" value={referer} onChange={e => { setFailure(''); setReferer(e.target.value); }} /></label>
              <label>Cookie<input type="password" autoComplete="off" value={cookie} onChange={e => { setFailure(''); setCookie(e.target.value); }} /></label>
            </>}
          </div>
        </details>
      </fieldset>
    </div>
    <footer className="hairline-t flex shrink-0 items-center justify-end gap-2 bg-grouped p-3">
      <button type="button" className="btn" disabled={!canSubmit} onClick={() => submit(false)}>{t('later')}</button>
      <button type="button" className="btn primary" disabled={!canSubmit} onClick={() => submit(true)}>{t(busy ? 'creating' : 'now')}</button>
    </footer>
  </dialog>;
}
