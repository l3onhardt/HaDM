import type { PdmStore } from '../store/usePdmStore';
import type { AppUpdateStatus } from '../types/ipc';
import { useI18n } from '../i18n';
import { ArrowSyncIcon, CheckCircleIcon } from '../lib/icons';

export function UpdateProgress({ status }: { status: AppUpdateStatus }) {
  const { t, formatBytes } = useI18n();
  const { total_bytes: total, downloaded_bytes: done } = status;
  const percent = total ? Math.min(100, Math.floor(done * 100 / total)) : undefined;
  return <div className="flex flex-1 flex-wrap items-center gap-x-3 gap-y-1 text-meta">
    <span>{t('updateProgress')}</span>
    <progress className="h-2 min-w-20 flex-1 accent-[var(--pdm-accent-fill)]" aria-label={t('updateProgress')} max={100} value={percent} />
    <span className="tabular-nums">{formatBytes(done)} / {formatBytes(total)} {percent != null && `(${percent}%)`}</span>
  </div>;
}

export function UpdateBanner({ store }: { store: PdmStore }) {
  const { t } = useI18n();
  const status = store.updateStatus;
  const version = status?.latest_version;
  if (!status || !version || (status.state === 'available' && store.dismissedUpdateVersion === version) ||
      !['available', 'downloading', 'ready', 'installing'].includes(status.state)) return null;
  const Icon = status.state === 'ready' ? CheckCircleIcon : ArrowSyncIcon;
  return <div className="banner flex-wrap" role="status">
    <Icon size={17} className="text-accent-text" />
    {status.state === 'available' && <>
      <strong className="mr-auto font-medium">{t('updateBanner', { version })}</strong>
      <button className="btn primary" disabled={store.updatePending} onClick={store.downloadUpdate}>{t('updateDownload')}</button>
      <button className="link" onClick={() => store.openSettings('about')}>{t('updateDetails')}</button>
      <button className="link" onClick={store.dismissUpdate}>{t('updateDismiss')}</button>
    </>}
    {status.state === 'downloading' && <UpdateProgress status={status} />}
    {status.state === 'ready' && <>
      <span className="mr-auto">{t('updateReady', { version })}</span>
      <button className="btn primary" disabled={store.updatePending} onClick={store.installUpdate}>
        {t(store.updatePending ? 'updatePreparing' : 'updateInstall')}
      </button>
    </>}
    {status.state === 'installing' && <span>{t('updateInstalling')}</span>}
  </div>;
}
