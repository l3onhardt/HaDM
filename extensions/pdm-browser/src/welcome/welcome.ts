import type { ConnectionState, ExtensionSettings } from '@/shared/types';
import { localizePage, t, errorText, type MessageKey, type Locale } from '@/shared/i18n';
import { element } from '@/shared/dom';
import { loadSettings } from '@/shared/storage';
import { NATIVE_HOST_NAME } from '@/config/defaults';

const el = (id: string) => document.getElementById(id)!;
let connection: ConnectionState | undefined;
let probing = false;
function diagnostic() {
  const online = connection?.status === 'connected';
  el('status').textContent = t(probing || connection?.status === 'connecting' ? 'connecting' : online ? 'connected' : 'offline');
  el('meta').textContent = ['HaDM ' + chrome.runtime.getManifest().version, connection?.daemonVersion && t('desktopVersion') + connection.daemonVersion, connection?.lastErrorCode].filter(Boolean).join(' · ');
  el('dot').textContent = online ? '✓' : '•';
  el('dot').classList.toggle('ok', online);
  el('hint').textContent = online ? t('connectedHelp') : probing ? '' : errorText(connection?.lastErrorCode || 'DAEMON_UNREACHABLE');
  el('launch').hidden = online || probing;
  (el('check') as HTMLButtonElement).disabled = probing;
}
async function probe() {
  if (probing) return;
  probing = true;
  connection = undefined;
  diagnostic();
  const response = await chrome.runtime.sendMessage({ type: 'popup.probe_connection' }).catch(() => null);
  probing = false;
  connection = response?.connection;
  diagnostic();
}
async function patch(patch: Partial<ExtensionSettings>) {
  const response = await chrome.runtime.sendMessage({ type: 'popup.update_settings', patch });
  if (!response?.ok) el('hint').textContent = errorText(response?.error);
}
function render(settings: ExtensionSettings) {
  localizePage(settings.locale);
  diagnostic();
  const prefs = el('prefs');
  prefs.replaceChildren();
  function row(key: MessageKey, control: HTMLElement) {
    const label = element('label', '', 'pref-row');
    label.append(element('span', t(key), 'pref-title'), control);
    prefs.append(label);
  }
  const lang = element('select');
  lang.add(new Option('简体中文', 'zh-CN'));
  lang.add(new Option('English', 'en-US'));
  lang.value = settings.locale;
  lang.onchange = () => void patch({ locale: lang.value as Locale });
  row('language', lang);
  const quality = element('select');
  for (const [height, name] of [[1080,t('smart')],[2160,'4K'],[1440,'1440P'],[720,'720P'],[480,'480P'],[0,t('highest')]] as const) {
    quality.add(new Option(name, String(height)));
  }
  quality.value = String(settings.qualityHeight);
  if (!quality.value) quality.add(new Option(settings.qualityHeight + 'P', String(settings.qualityHeight), true, true));
  quality.onchange = () => void patch({ qualityHeight: Number(quality.value) });
  row('quality', quality);
  function toggle(key: MessageKey, checked: boolean, update: (value: boolean) => Partial<ExtensionSettings>) {
    const input = element('input', '', 'switch');
    input.type = 'checkbox';
    input.checked = checked;
    input.onchange = () => void patch(update(input.checked));
    row(key, input);
  }
  toggle('pill', settings.pillMode === 'smart', on => ({ pillMode: on ? 'smart' : 'toolbar-only' }));
  toggle('quiet', settings.lowInterference, lowInterference => ({ lowInterference }));
  toggle('compat', settings.codecPreference === 'compatibility', on => ({ codecPreference: on ? 'compatibility' : 'efficiency' }));
  toggle('hdr', settings.preferHdr, preferHdr => ({ preferHdr }));
  toggle('fast', settings.preferFps60, preferFps60 => ({ preferFps60 }));
  toggle('force', settings.forceShiftAlt, forceShiftAlt => ({ forceShiftAlt }));
  toggle('magnet', settings.interceptMagnet, interceptMagnet => ({ interceptMagnet }));
  toggle('cookies', settings.allowSiteCookies, allowSiteCookies => ({ allowSiteCookies }));
}
el('check').onclick = () => void probe();
el('launch').onclick = () => { location.assign('pdm://launch'); setTimeout(probe, 1500); };
el('copy').onclick = async () => {
  try {
    await navigator.clipboard.writeText(JSON.stringify({ host: NATIVE_HOST_NAME, version: chrome.runtime.getManifest().version, connection }, null, 2));
    el('copy').textContent = t('copied');
    setTimeout(() => { el('copy').textContent = t('copy'); }, 2200);
  } catch { el('hint').textContent = t('copyFailed'); }
};
el('shortcuts').onclick = () => void chrome.tabs.create({ url: 'chrome://extensions/shortcuts' });
el('private').onclick = () => void chrome.tabs.create({ url: 'chrome://extensions/?id=' + chrome.runtime.id });
chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'sync' && changes.settings) void loadSettings().then(render);
});
void loadSettings().then(render).then(probe);
