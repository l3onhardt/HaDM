import { useEffect } from 'react';
import type { PdmStore } from '../store/usePdmStore';
import type { ToolStatus } from '../types/ipc';
import { useI18n } from '../i18n';
import { ArrowSyncIcon } from '../lib/icons';

export function EngineHealthCard({ store }: { store: PdmStore }) {
  const { tools, installing, installTools, refreshTools } = store;
  const { t, locale } = useI18n();
  useEffect(() => { void refreshTools(); }, [refreshTools]);
  function toolLine(title: string, entries: ToolStatus[], packages: string[]) {
    const available = entries.every(item => item.available);
    return <div className="setting-row">
      <div className="min-w-0 flex-1">
        <p className="font-medium">{title}</p>
        <div className="mt-1 flex flex-wrap gap-x-3 gap-y-1 text-meta">
          {entries.map(item => <span key={item.name} title={item.path ?? undefined} className={item.available ? 'text-success-text' : 'text-warning-text'}>
            {item.name} · {item.available ? item.version || t('available') : t('missing')}
          </span>)}
        </div>
      </div>
      <button className="btn" disabled={!!installing} onClick={() => installTools(packages)}>{t(available ? 'update' : 'install')}</button>
    </div>;
  }
  const runtime = tools?.js_runtime.name.toLowerCase().includes('node') ? 'node' : 'deno';
  const runtimePackages = [];
  if (!tools?.js_runtime.available || tools.ejs_available) runtimePackages.push(runtime);
  if (!tools?.ejs_available) runtimePackages.push('yt-dlp');
  const missing = tools ? [
    ...(!tools.yt_dlp.available || !tools.ejs_available ? ['yt-dlp'] : []),
    ...(!tools.js_runtime.available ? [runtime] : []),
    ...(!tools.ffmpeg.available || !tools.ffprobe.available ? ['ffmpeg'] : []),
  ] : [];
  return <section className="panel" id="engines">
    <header className="flex flex-wrap items-center gap-2">
      <h2 className="mr-auto">{t('engines')}</h2>
      {missing.length > 0 && <button className="btn primary" disabled={!!installing} onClick={() => installTools(missing)}>{locale === 'zh-CN' ? '一键补齐组件' : 'Install missing tools'}</button>}
      <button className="btn" disabled={!!installing} onClick={refreshTools}><ArrowSyncIcon size={15} />{t('recheck')}</button>
    </header>
    {!tools ? <p>{t('unknown')}</p> : <>
      <p className="mb-2 text-meta text-fg-secondary">{t(tools.youtube_ready ? 'youtubeReady' : 'youtubePending')}</p>
      {toolLine(t('extractor'), [{ ...tools.yt_dlp, name: 'yt-dlp' }], ['yt-dlp'])}
      {toolLine(t('runtime'), [
        { ...tools.js_runtime, name: tools.js_runtime.available ? tools.js_runtime.name : 'Node / Deno' },
        { name: 'EJS', available: tools.ejs_available, version: null, path: null },
      ], runtimePackages)}
      {toolLine(t('merger'), [{ ...tools.ffmpeg, name: 'FFmpeg' }, { ...tools.ffprobe, name: 'FFprobe' }], ['ffmpeg'])}
    </>}
    {installing && <p role="status" className="loading text-accent-text">{t('installing', { tool: installing })}</p>}
  </section>;
}
