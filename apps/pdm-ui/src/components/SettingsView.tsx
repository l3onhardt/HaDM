import { useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import type { Density, PdmStore } from '../store/usePdmStore';
import type { MediaPreferences, Settings, Tool, ToolPaths } from '../types/ipc';
import { useI18n } from '../i18n';
import { defaultPreferences } from '../lib/media';
import { daemonClient } from '../lib/daemonClient';
import { BrowserHealthCard } from './BrowserHealthCard';
import { EngineHealthCard } from './EngineHealthCard';
import { DirectoryField } from './DirectoryField';
import { UpdateProgress } from './UpdateBanner';
import hadmIcon from '../assets/hadm-icon.png';

const tools: [Tool, keyof ToolPaths][] = [
  ['yt-dlp', 'yt_dlp_path'], ['ffmpeg', 'ffmpeg_path'], ['ffprobe', 'ffprobe_path'], ['deno', 'deno_path'], ['node', 'node_path'],
];

function Field({ label, children }: { label: string; children: ReactNode }) {
  return <label className="setting-row"><span>{label}</span>{children}</label>;
}
function Toggle({ label, value, change }: { label: string; value: boolean; change: (value: boolean) => void }) {
  return <Field label={label}><input type="checkbox" role="switch" checked={value} onChange={e => change(e.target.checked)} /></Field>;
}
function Choice<T extends string>({ label, value, options, change }: {
  label: string; value: T; options: [T, string][]; change: (value: T) => void;
}) {
  return <Field label={label}>
    <select value={value} onChange={e => change(e.target.value as T)}>
      {options.map(([id, name]) => <option value={id} key={id}>{name}</option>)}
    </select>
  </Field>;
}

function ProxyForm({ proxy, save }: { proxy: Settings['proxy']; save: (proxy: Settings['proxy']) => void }) {
  const { t } = useI18n();
  const [scheme, setScheme] = useState<string>(proxy?.scheme ?? 'off');
  return <form className="hairline-t space-y-3 py-3" onSubmit={e => {
    e.preventDefault();
    const values = new FormData(e.currentTarget);
    save(scheme === 'off' ? null : { scheme: scheme === 'http' ? 'http' : 'socks5', host: String(values.get('host')).trim(), port: Number(values.get('port')) });
  }}>
    <div className="flex flex-wrap items-center gap-2">
      <label className="mr-auto" htmlFor="scheme">{t('proxy')}</label>
      <select id="scheme" value={scheme} onChange={e => setScheme(e.target.value)}>
        <option value="off">{t('off')}</option><option value="http">HTTP</option><option value="socks5">SOCKS5</option>
      </select>
      <button className="btn" type="submit">{t('save')}</button>
    </div>
    {scheme !== 'off' && <div className="form-grid">
      <label>{t('host')}<input name="host" required pattern=".*\S.*" defaultValue={proxy?.host} /></label>
      <label>{t('port')}<input name="port" required type="number" min="1" max="65535" defaultValue={proxy?.port} /></label>
    </div>}
  </form>;
}

export function SettingsView({ store }: { store: PdmStore }) {
  const { t, locale } = useI18n();
  const { updateSettings: patch, settingsView, nav, settingsSection, density, setDensity, report } = store;
  const root = useRef<HTMLDivElement>(null);
  const [directory, setDirectory] = useState<string>();
  const settings = settingsView?.value;
  const loaded = !!settings;
  const target = nav === 'rules' ? 'paths' : settingsSection;
  useLayoutEffect(() => {
    if (!loaded) return;
    if (target === 'browsers') root.current!.scrollTop = 0;
    else root.current?.querySelector('#' + target)?.scrollIntoView({ block: 'start' });
  }, [target, loaded]);
  if (!settings) return <p className="p-5">{t(store.daemonOffline ? 'offline' : 'starting')}</p>;
  const prefs = settings.media_preferences ?? defaultPreferences;
  const media = (changes: Partial<MediaPreferences>) => patch({ media_preferences: { ...prefs, ...changes } });
  const paths = settings.tool_paths ?? { yt_dlp_path: null, ffmpeg_path: settings.ffmpeg_path, ffprobe_path: null, deno_path: null, node_path: null };
  function updatePath(key: keyof ToolPaths, value: string) {
    const path = value.trim() || null;
    if (paths[key] !== path) void patch({ tool_paths: { ...paths, [key]: path }, ...(key === 'ffmpeg_path' ? { ffmpeg_path: path } : {}) });
  }
  const numberSetting = (key: 'max_tasks' | 'max_connections' | 'max_peers_per_torrent', label: string, max: number, min = 1) => <Field label={label}>
    <input key={settings[key]} type="number" min={min} max={max} required defaultValue={settings[key] ?? 60}
      onKeyDown={e => { if (e.key === 'Enter') e.currentTarget.blur(); }} onBlur={e => {
        if (!e.target.validity.valid) e.target.value = String(settings[key] ?? 60);
        else if (e.target.valueAsNumber !== settings[key]) void patch({ [key]: e.target.valueAsNumber });
      }} />
  </Field>;
  return <div ref={root} className="fields scroll-quiet min-h-0 min-w-0 flex-1 overflow-y-auto" data-view="settings">
    <div className="mx-auto max-w-[980px] space-y-4 px-4 pt-5 pb-10 sm:px-7">
      <h1 className="text-title1">{t('settings')}</h1>
      <BrowserHealthCard store={store} />
      <EngineHealthCard store={store} />
      <section id="paths" className="panel">
        <h2>{t('paths')}</h2>
        <p className="mt-3 mb-1">{t('defaultDir')}</p>
        <DirectoryField label={t('defaultDir')} value={directory ?? settings.default_dir} onChange={setDirectory} onError={report}
          onCommit={path => { setDirectory(undefined); if (path && path !== settings.default_dir) void patch({ default_dir: path }); }} />
        <Toggle label={locale === 'zh-CN' ? '下载前显示确认窗口' : 'Confirm browser downloads'} value={settings.confirm_downloads ?? true} change={confirm_downloads => patch({ confirm_downloads })} />
        <Toggle label={locale === 'zh-CN' ? '下载完成时通知我' : 'Notify when downloads finish'} value={settings.notify_on_complete ?? true} change={notify_on_complete => patch({ notify_on_complete })} />
        {numberSetting('max_tasks', t('maxTasks'), 64)}
        {numberSetting('max_connections', t('maxConnections'), 32)}
        {numberSetting('max_peers_per_torrent', t('maxPeers'), 200, 10)}
        <Choice label={t('clipboard')} value={settings.clipboard_mode ?? 'off'} options={[
          ['off', t('off')], ['smart', t('smart')], ['background', t('background')],
        ]} change={clipboard_mode => patch({ clipboard_mode })} />
        <Toggle label={t('limit')} value={settings.limit_enabled} change={limit_enabled => patch({ limit_enabled, speed_limit_Bps: settings.speed_limit_Bps ?? 20000000 })} />
      </section>
      <section className="panel">
        <h2>{t('preferences')}</h2>
        <Choice label={t('preset')} value={prefs.quality_preset} options={[
          ['smart', t('smartQuality')], ['best', t('best')], ['save', t('saveSpace')],
        ]} change={quality_preset => media({ quality_preset })} />
        <Field label={t('maxHeight')}><select value={prefs.max_height ?? ''} onChange={e => media({ max_height: Number(e.target.value) || null })}>
          <option value="">{t('noCap')}</option>
          {[...new Set([4320, 2160, 1440, 1080, 720, 480, 360, prefs.max_height])].map(h => h && <option key={h} value={h}>{h}P</option>)}
        </select></Field>
        <Toggle label={t('prefer60')} value={prefs.prefer_fps60} change={prefer_fps60 => media({ prefer_fps60 })} />
        <Toggle label={t('preferHdr')} value={prefs.prefer_hdr} change={prefer_hdr => media({ prefer_hdr })} />
        <Choice label={t('container')} value={prefs.default_container} options={[
          ['original', t('original')], ['mp4', 'MP4'], ['mkv', 'MKV'], ['webm', 'WebM'], ['m4a', 'M4A'],
        ]} change={default_container => media({ default_container })} />
        <Toggle label={t('autoPreferred')} value={prefs.auto_download_preferred} change={auto_download_preferred => media({ auto_download_preferred })} />
      </section>
      <section className="panel">
        <h2>{t('appearance')}</h2>
        <Choice label={t('language')} value={settings.locale ?? 'zh-CN'} options={[
          ['zh-CN', '简体中文'], ['en-US', 'English'],
        ]} change={locale => patch({ locale })} />
        <Choice label={t('theme')} value={settings.theme} options={[
          ['system', t('system')], ['light', t('light')], ['dark', t('dark')],
        ]} change={theme => patch({ theme })} />
        <Choice<Density> label={t('density')} value={density} options={[
          ['comfortable', t('comfortable')], ['compact', t('compact')],
        ]} change={setDensity} />
      </section>
      <section id="advanced" className="panel">
        <h2>{t('advanced')}</h2>
        <Toggle label={t('strictResume')} value={settings.strict_http_resume ?? false} change={strict_http_resume => patch({ strict_http_resume })} />
        <Toggle label="HTTP/3" value={settings.http3_enabled ?? true} change={http3_enabled => patch({ http3_enabled })} />
        <Choice label={t('tls')} value={settings.tls_profile ?? 'native'} options={[
          ['native', t('native')], ['chrome131', 'Chrome 131'], ['edge131', 'Edge 131'], ['safari18', 'Safari 18'],
        ]} change={tls_profile => patch({ tls_profile })} />
        <ProxyForm key={JSON.stringify(settings.proxy)} proxy={settings.proxy} save={proxy => patch({ proxy })} />
        <h3 className="hairline-t py-3 font-semibold">{t('toolPaths')}</h3>
        {tools.map(([tool, key]) => <div key={key} className="mb-2 flex flex-wrap items-center gap-2">
          <label htmlFor={key} className="w-17">{tool}</label>
          <input id={key} key={paths[key]} className="min-w-0 flex-1" defaultValue={paths[key] ?? ''} placeholder={t('original')}
            onBlur={e => updatePath(key, e.target.value)} onKeyDown={e => { if (e.key === 'Enter') e.currentTarget.blur(); }} />
          <button className="btn" onClick={async () => {
            try {
              const value = await daemonClient.pickExecutable(tool);
              if (value) updatePath(key, value);
            } catch (error) { report(error); }
          }}>{t('pickExe')}</button>
        </div>)}
        <Toggle label={t('startupLaunch')} value={settings.launch_at_startup ?? false} change={launch_at_startup => patch({ launch_at_startup })} />
        <Toggle label={t('closeToTray')} value={settings.close_to_tray} change={close_to_tray => patch({ close_to_tray })} />
      </section>
      <AboutUpdates store={store} settings={settings} />
    </div>
  </div>;
}

function AboutUpdates({ store, settings }: { store: PdmStore; settings: Settings }) {
  const { t, errorText } = useI18n();
  const { updateStatus: status, updatePending } = store;
  const state = status?.state ?? 'idle';
  const version = status?.latest_version ?? '';
  const disabled = updatePending || ['checking', 'downloading', 'installing'].includes(state);
  const action = state === 'ready' ? store.installUpdate : state === 'available' ? store.downloadUpdate : store.checkForUpdates;
  const label = state === 'ready' ? (updatePending ? t('updatePreparing') : t('updateInstallVersion', { version }))
    : state === 'available' ? t('updateDownloadVersion', { version }) : t('updateCheck');
  function description() {
    switch (state) {
      case 'idle': return t('updateIdle');
      case 'checking': return t('updateChecking');
      case 'up_to_date': return t('updateLatest');
      case 'available': return t('updateAvailable', { version });
      case 'downloading': return t('updateDownloading');
      case 'ready': return t('updateReady', { version });
      case 'installing': return t('updateInstalling');
      case 'error': return errorText(status?.error, t('updateCheckFailed'));
    }
  }
  return <section id="about" className="panel">
    <h2>{t('updateAbout')}</h2>
    <div className="my-3 flex flex-wrap items-center gap-3">
      <img src={hadmIcon} alt="" className="size-12 shrink-0 object-contain" />
      <div className="min-w-48 flex-1">
        <div className="flex flex-wrap items-center gap-2">
          <strong title={t('brandFull')}>{t('brandShort')} v{status?.current_version ?? '1.2.0'}</strong>
          {status && <span className="rounded-full bg-accent-tint px-2 py-0.5 text-meta text-accent-text">
            {t(status.install_mode === 'installer' ? 'updateInstaller' : 'updatePortable')}
          </span>}
        </div>
        <p role="status" className={state === 'error' ? 'mt-1 text-meta text-danger-text' : 'mt-1 text-meta text-fg-secondary'}>{description()}</p>
      </div>
      <button className="btn primary" disabled={disabled} onClick={action}>{disabled && !updatePending ? description() : label}</button>
    </div>
    {state === 'downloading' && status && <UpdateProgress status={status} />}
    <Toggle label={t('updateAuto')} value={settings.auto_check_updates ?? true}
      change={auto_check_updates => store.updateSettings({ auto_check_updates })} />
    {status?.release_notes && <details key={version} className="hairline-t py-2">
      <summary className="cursor-pointer font-medium">{t('updateNotes')}</summary>
      <div className="scroll-quiet mt-2 max-h-44 overflow-y-auto text-meta whitespace-pre-wrap text-fg-secondary [overflow-wrap:anywhere]">{status.release_notes}</div>
    </details>}
    {status?.release_url?.startsWith('https://github.com/') &&
      <a className="link text-meta" href={status.release_url} target="_blank" rel="noopener noreferrer">{t('updateLink')} ↗</a>}
  </section>;
}
