import { useEffect, useRef, useState } from 'react';
import { useI18n } from '../i18n';
import { diagnostics, feedbackKinds, sendReport, type FeedbackKind } from '../lib/feedback';
import { isTauriRuntime } from '../lib/daemonClient';
import type { PdmStore } from '../store/usePdmStore';
import { DismissIcon } from '../lib/icons';
import { version } from '../../package.json';

const endpoint = import.meta.env.VITE_HADM_FEEDBACK_URL as string | undefined;

export function FeedbackDialog({ store, onClose }: { store: PdmStore; onClose: () => void }) {
  const { t } = useI18n();
  const ref = useRef<HTMLDialogElement>(null);
  const [snapshot] = useState(() => diagnostics(store));
  const [kind, setKind] = useState<FeedbackKind>('downloadIssue');
  const [message, setMessage] = useState('');
  const [contact, setContact] = useState('');
  const [include, setInclude] = useState(false);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState('');
  const [sent, setSent] = useState(false);
  const [id, setId] = useState(() => crypto.randomUUID());
  const body = JSON.stringify({ schema: 1, id, version, kind, message: message.trim(), contact: contact.trim() || undefined,
    diagnostics: include ? snapshot : undefined }, null, 2);
  useEffect(() => { ref.current?.showModal(); }, []);
  const ready = message.trim().length > 0 || (include && (snapshot.failures.length > 0 || !!snapshot.lastError));
  async function handle(action: 'save' | 'copy' | 'send') {
    if (busy || !ready) return;
    setBusy(true);
    setNotice('');
    try {
      if (action === 'copy') {
        await navigator.clipboard.writeText(body);
        setNotice(t('copied'));
      } else if (action === 'save') {
        const { invoke } = await import('@tauri-apps/api/core');
        const path = await invoke<string>('export_feedback', { report: body });
        setNotice(t('reportSaved', { path }));
      } else if (endpoint) {
        await sendReport(endpoint, body, id);
        setSent(true);
        setNotice(t('received', { id }));
      }
    } catch {
      setNotice(t(action === 'copy' ? 'copyFail' : action === 'send' ? 'sendFailed' : 'saveFailed'));
    } finally { setBusy(false); }
  }
  return <dialog ref={ref} onCancel={event => busy ? event.preventDefault() : onClose()}
    className="glass elev-dialog scroll-quiet m-auto w-[540px] space-y-4 rounded-2xl p-6 text-fg" aria-labelledby="feedback-title">
    <header className="flex items-center justify-between">
      <h1 className="text-title1" id="feedback-title">{t('feedback')}</h1>
      <button className="icon-btn" disabled={busy} onClick={onClose} aria-label={t('close')}><DismissIcon size={16} /></button>
    </header>
    <fieldset className="fields min-w-0 space-y-3" disabled={busy || sent} onChange={() => { setNotice(''); setId(crypto.randomUUID()); }}>
      <label className="setting-row">{t('feedbackKind')}
        <select value={kind} onChange={e => setKind(e.target.value as FeedbackKind)}>
          {feedbackKinds.map(key => <option key={key} value={key}>{t(key)}</option>)}
        </select>
      </label>
      <label className="block">{t('experience')}
        <textarea autoFocus className="mt-2 block min-h-24 w-full resize-y rounded-lg border border-border bg-control p-3" maxLength={1200}
          placeholder={t('experienceHint')} value={message} onChange={e => setMessage(e.target.value)} />
      </label>
      <label className="setting-row">{t('contact')}
        <input className="min-w-0 flex-1" value={contact} maxLength={120} onChange={e => setContact(e.target.value)} />
      </label>
      <label className="setting-row">{t('includeDiagnostics')}<input type="checkbox" role="switch" checked={include} onChange={e => setInclude(e.target.checked)} /></label>
      <p className="text-meta text-fg-secondary">{t('diagnosticsHint')}</p>
    </fieldset>
    <details>
      <summary className="cursor-pointer text-accent-text">{t('previewReport')}</summary>
      <pre className="mt-2 max-h-28 select-text overflow-auto rounded-lg bg-grouped p-3 text-caption break-all whitespace-pre-wrap">{body}</pre>
    </details>
    <p className="text-meta text-fg-secondary">{endpoint ? t('destination', { host: new URL(endpoint).host }) : t('manualReport')}</p>
    {notice && <p role="status" className="select-text text-meta break-all text-accent-text">{notice}</p>}
    <footer className="sticky -bottom-6 -mx-6 -mb-6 flex flex-wrap justify-end gap-2 bg-canvas px-6 py-3">
      <button className="btn" disabled={busy || !ready} onClick={() => handle('copy')}>{t('copyReport')}</button>
      {isTauriRuntime() && <button className={endpoint ? 'btn' : 'btn primary'} disabled={busy || !ready} onClick={() => handle('save')}>{t('saveReport')}</button>}
      {endpoint && !sent && <button className="btn primary" disabled={busy || !ready} onClick={() => handle('send')}>{t('sendReport')}</button>}
      {sent && <button className="btn primary" onClick={onClose}>{t('close')}</button>}
    </footer>
  </dialog>;
}
