import { useI18n } from '../i18n';
import { daemonClient } from '../lib/daemonClient';
import { FolderIcon } from '../lib/icons';

export function DirectoryField({ label, value, onChange, onError, onCommit }: {
  label: string; value: string; onChange: (path: string) => void;
  onError: (error: unknown) => void; onCommit?: (path: string) => void;
}) {
  const { t } = useI18n();
  const pick = async () => {
    try {
      const directory = await daemonClient.pickDirectory(value || null);
      if (directory) { onChange(directory); onCommit?.(directory); }
    } catch (error) { onError(error); }
  };
  return <div className="flex min-w-0 items-center gap-2">
    <input className="min-w-0 flex-1" value={value} aria-label={label} onChange={e => onChange(e.target.value)}
      onBlur={() => onCommit?.(value.trim())} onKeyDown={e => { if (onCommit && e.key === 'Enter') e.currentTarget.blur(); }} />
    <button className="btn" type="button" onClick={pick}><FolderIcon size={16} />{t('browse')}</button>
  </div>;
}
