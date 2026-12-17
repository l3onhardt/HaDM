import { useI18n } from '../i18n';
import { useEffect } from 'react';
import type { ToastItem } from '../store/usePdmStore';

interface ToastHostProps {
  toast: ToastItem | null;
  onDismiss: () => void;
  onFeedback?: () => void;
}

export function ToastHost({ toast, onDismiss, onFeedback }: ToastHostProps) {
  const { t } = useI18n();
  useEffect(() => {
    if (!toast) return;
    const t = window.setTimeout(onDismiss, 6000);
    return () => clearTimeout(t);
  }, [toast, onDismiss]);

  if (!toast) return null;

  return (
    <div
      role={toast.kind === 'error' ? 'alert' : 'status'}
      aria-live="polite"
      className="glass elev-popover fixed bottom-4 left-1/2 z-60 flex min-h-10 w-max max-w-[90vw] -translate-x-1/2 items-center gap-3 rounded-2xl px-4 py-2 text-body text-fg"
    >
      <span title={toast.message} className="min-w-0 max-w-[460px] break-words">{toast.message}</span>
      {toast.kind === 'error' && onFeedback && <button className="link" onClick={onFeedback}>{t('feedback')}</button>}
      {toast.undo && (
        <button
          type="button"
          onClick={() => {
            toast.undo?.();
            onDismiss();
          }}
          className="font-semibold text-accent-text hover:underline"
        >
          {t('undo')}
        </button>
      )}
    </div>
  );
}
