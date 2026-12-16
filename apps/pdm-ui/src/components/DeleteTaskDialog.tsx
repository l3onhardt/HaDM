import { useEffect, useRef, useState } from 'react';
import { useI18n } from '../i18n';
import type { Row } from '../types/ipc';
import { formatBytes } from '../lib/format';

const ACTIVE = new Set(['queued', 'probing', 'running', 'pausing', 'muxing', 'verifying', 'finalizing']);

interface DeleteTaskDialogProps {
  rows: Row[];
  defaultDeleteFile: boolean;
  onConfirm: (rows: Row[], deleteFile: boolean) => Promise<void>;
  onClose: () => void;
}

export function DeleteTaskDialog({
  rows,
  defaultDeleteFile,
  onConfirm,
  onClose,
}: DeleteTaskDialogProps) {
  const { t, status } = useI18n();
  const ref = useRef<HTMLDialogElement>(null);
  const [deleteFile, setDeleteFile] = useState(defaultDeleteFile);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    setDeleteFile(defaultDeleteFile);
  }, [defaultDeleteFile, rows]);

  useEffect(() => {
    const dialog = ref.current;
    if (dialog && !dialog.open) {
      dialog.showModal();
    }
  }, []);

  if (rows.length === 0) return null;

  const hasActive = rows.some((r) => ACTIVE.has(r.status));
  const title = rows.length === 1 ? t('deleteTitle') : t('deleteTitleMulti', { count: rows.length });
  const preview = rows.slice(0, 5);
  const extraCount = rows.length - preview.length;

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (busy) return;
    setBusy(true);
    try {
      await onConfirm(rows, deleteFile);
      onClose();
    } finally {
      setBusy(false);
    }
  };

  return (
    <dialog
      ref={ref}
      onCancel={(e) => {
        if (busy) e.preventDefault();
        else onClose();
      }}
      onClick={(e) => {
        if (e.target === ref.current && !busy) onClose();
      }}
      className="sheet elev-dialog m-auto w-[min(460px,calc(100vw-32px))] rounded-2xl p-5 text-fg"
      aria-label={title}
    >
      <form className="space-y-4" onSubmit={submit}>
        <header>
          <h2 className="text-title2 font-semibold text-fg">{title}</h2>
        </header>

        <div className="scroll-quiet max-h-40 space-y-1.5 overflow-y-auto rounded-xl border border-separator bg-grouped p-3">
          {preview.map((row) => (
            <div key={row.id} className="flex items-center justify-between gap-2 text-body">
              <span className="min-w-0 flex-1 truncate font-medium" title={row.filename}>
                {row.filename}
              </span>
              <span className="shrink-0 text-meta text-fg-secondary">
                {row.total_bytes != null
                  ? formatBytes(row.total_bytes)
                  : row.done_bytes > 0
                    ? formatBytes(row.done_bytes)
                    : status(row.status)}
              </span>
            </div>
          ))}
          {extraCount > 0 && (
            <div className="pt-1 text-meta text-fg-secondary">
              {t('moreItems', { count: rows.length })}
            </div>
          )}
        </div>

        {hasActive && (
          <div className="rounded-xl bg-warning-tint px-3 py-2 text-meta text-warning-text">
            {t('deleteActiveNotice')}
          </div>
        )}

        <label className="flex cursor-pointer items-start gap-3 rounded-xl border border-border bg-control p-3 transition-colors hover:border-border-strong">
          <input
            type="checkbox"
            checked={deleteFile}
            disabled={busy}
            onChange={(e) => setDeleteFile(e.target.checked)}
            className="mt-0.5 size-4 shrink-0 accent-danger"
          />
          <span className="min-w-0 flex-1">
            <span className={`block text-body font-medium ${deleteFile ? 'text-danger-text' : 'text-fg'}`}>
              {t('deleteAlsoFile')}
            </span>
            <span className="mt-0.5 block text-meta text-fg-secondary">
              {t('deleteAlsoFileHint')}
            </span>
          </span>
        </label>

        <footer className="flex justify-end gap-2 pt-1">
          <button type="button" className="btn" disabled={busy} onClick={onClose}>
            {t('cancel')}
          </button>
          <button
            type="submit"
            disabled={busy}
            className={deleteFile ? 'btn danger' : 'btn primary'}
          >
            {busy
              ? t('deletingAction')
              : deleteFile
                ? t('deleteConfirmWithFile')
                : t('deleteConfirmOnly')}
          </button>
        </footer>
      </form>
    </dialog>
  );
}
