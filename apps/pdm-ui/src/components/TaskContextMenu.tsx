import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { useI18n } from '../i18n';
import { needsSourceRefresh, type Row } from '../types/ipc';

interface TaskContextMenuProps {
  row: Row;
  x: number;
  y: number;
  onClose: () => void;
  onOpen: (id: string) => void;
  onTogglePause: (row: Row) => void;
  onReveal: (id: string) => void;
  onCopyUrl: (id: string) => void;
  onInspect: (id: string) => void;
  onDelete: (rows: Row[], deleteFile: boolean) => void;
}

export function TaskContextMenu({
  row,
  x,
  y,
  onClose,
  onOpen,
  onTogglePause,
  onReveal,
  onCopyUrl,
  onInspect,
  onDelete,
}: TaskContextMenuProps) {
  const { t } = useI18n();
  const ref = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState({ left: x, top: y });

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const pad = 8;
    const left = Math.min(Math.max(pad, x), Math.max(pad, window.innerWidth - rect.width - pad));
    const top = Math.min(Math.max(pad, y), Math.max(pad, window.innerHeight - rect.height - pad));
    setPos({ left, top });
  }, [x, y]);

  useEffect(() => {
    const onPointer = (e: PointerEvent) => {
      if (!ref.current?.contains(e.target as Node)) onClose();
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    const onDismiss = () => onClose();
    window.addEventListener('pointerdown', onPointer, true);
    window.addEventListener('keydown', onKey);
    window.addEventListener('blur', onDismiss);
    window.addEventListener('scroll', onDismiss, true);
    return () => {
      window.removeEventListener('pointerdown', onPointer, true);
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('blur', onDismiss);
      window.removeEventListener('scroll', onDismiss, true);
    };
  }, [onClose]);

  const completed = row.status === 'completed';
  const failed = row.status === 'failed';
  const canPause = ['queued', 'running', 'probing'].includes(row.status);
  const toggleLabel = canPause
    ? t('pause')
    : row.status === 'canceled'
      ? t('newDownload')
      : needsSourceRefresh(row)
        ? t('refresh')
        : failed
          ? t('retry')
          : t('resume');

  const run = (fn: () => void) => {
    onClose();
    fn();
  };

  return (
    <div
      ref={ref}
      role="menu"
      style={{ position: 'fixed', left: pos.left, top: pos.top, zIndex: 80 }}
      className="ctx-menu glass elev-popover min-w-[208px] rounded-xl p-1.5 text-body text-fg"
      onContextMenu={(e) => e.preventDefault()}
    >
      {completed && (
        <button role="menuitem" onClick={() => run(() => onOpen(row.id))}>
          {t('openFile')}
        </button>
      )}
      {(canPause || failed || row.status === 'paused' || row.status === 'canceled') && (
        <button role="menuitem" onClick={() => run(() => onTogglePause(row))}>
          {toggleLabel}
        </button>
      )}
      <button role="menuitem" onClick={() => run(() => onReveal(row.id))}>
        {t('reveal')}
      </button>
      <button role="menuitem" onClick={() => run(() => onCopyUrl(row.id))}>
        {t('copyUrl')}
      </button>
      <button role="menuitem" onClick={() => run(() => onInspect(row.id))}>
        {t('inspect')}
      </button>
      <div className="my-1 border-t border-separator" role="separator" />
      <button role="menuitem" onClick={() => run(() => onDelete([row], false))}>
        {t('removeOnly')}
      </button>
      <button
        role="menuitem"
        className="text-danger-text"
        onClick={() => run(() => onDelete([row], true))}
      >
        {t('deleteWithFile')}
      </button>
    </div>
  );
}
