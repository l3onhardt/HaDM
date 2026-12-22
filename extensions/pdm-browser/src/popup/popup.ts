import type { ConnectionState, ContentToSwMessage, ExtensionSettings, LocalPauseState, SafeMediaItem,
  SentTaskRecord, SessionView, SiteOverride, TaskRow } from '@/shared/types';
import { button, element } from '@/shared/dom';
import { errorText, localizePage, t } from '@/shared/i18n';
import { choicesFor, choiceText, downloadMessage, progress, rank, type Choice } from '@/shared/quality';
import { isHttpUrl } from '@/shared/etld1';

interface State {
  tabId: number;
  url: string;
  etld1: string;
  settings: ExtensionSettings;
  connection: ConnectionState;
  localPause: LocalPauseState | null;
  siteOverride: SiteOverride | null;
  items: SafeMediaItem[];
  sessions: SessionView[];
  sentTasks: SentTaskRecord[];
  tasks: TaskRow[];
}
const el = (id: string) => document.getElementById(id)!;
const input = (id: string) => el(id) as HTMLInputElement;
let state: State;
let audioOnly = false;
let revision = 0;
const send = (msg: ContentToSwMessage) => chrome.runtime.sendMessage(msg).catch(() => null);
function notify(text: string) {
  el('notice').hidden = !text;
  el('notice').textContent = text;
}
async function run(msg: ContentToSwMessage) {
  const response = await send(msg);
  if (!response?.ok || response.launched === false) notify(errorText(response?.error));
  else notify(response.draft_id ? t('waiting') : response.task_id ? '✓ ' + t('downloading') : '');
  return response;
}
async function download(choice: Choice) {
  const msg = downloadMessage(choice, state.settings);
  if (msg.type !== 'media.download_item' && msg.type !== 'resolve.download') return;
  notify(t('sending'));
  await run({ ...msg, tabId: state.tabId });
}
function stream(view?: SessionView, item?: SafeMediaItem) {
  const card = element('div', '', 'card stream');
  const title = view?.result?.plan?.metadata.title || item?.pageTitle || view?.url || state.etld1;
  card.append(element('strong', title));
  const { tiers, audio, all, best } = rank(choicesFor(view, item), state.settings);
  if (item?.drmScheme) card.append(element('small', t('drmHelp')));
  else if (view && (!view.result || view.result.status === 'resolving') && !view.error) card.append(element('small', t('resolving')));
  else if (all.length) {
    const list = audioOnly ? audio : [...tiers, ...audio];
    const more = element('details');
    more.append(element('summary', t('more')));
    for (const choice of list) {
      const label = choiceText(choice) + (choice === best ? '  ✓' : '');
      const action = button(label, () => void download(choice));
      if (list.indexOf(choice) < 3) card.append(action);
      else more.append(action);
    }
    if (!audioOnly) {
      for (const choice of all.filter(c => !list.includes(c))) {
        more.append(button(choiceText(choice) + ' · ' + choice.codec, () => void download(choice)));
      }
    }
    if (more.childElementCount > 1) card.append(more);
    if (!list.length && audioOnly) return;
  } else if (item) {
    card.append(button(t('quality') + ' · ' + item.protocol.toUpperCase(), () => void run({
      type: 'media.probe_item', tabId: state.tabId, mediaKey: item.mediaKey,
    })));
  } else {
    card.append(element('small', errorText(view?.error || view?.result?.error?.code || 'NO_FORMAT')),
      button(t('retry'), () => void run({ type: 'resolve.start', tabId: state.tabId, frameId: view?.frameId, retry: true })));
  }
  const code = view?.error || view?.result?.error?.code || '';
  const low = view?.result?.plan?.identity.provider === 'bilibili' && (best?.height ?? 0) <= 720;
  if (low || /AUTH|RATE_LIMIT|LOGIN/.test(code)) {
    if (low) card.append(element('small', t('lowQuality')));
    card.append(button(t('retryLogin'), () => void run({ type: 'resolve.start', tabId: state.tabId, frameId: view?.frameId, retry: true, cookies: true })));
  }
  if (/MISSING|UNAVAILABLE/.test(code)) card.append(button(t('getTools'), () => void run({ type: 'ui.open_pdm', view: 'engines' })));
  el('media-list').append(card);
}
function renderMedia() {
  el('media-list').replaceChildren();
  for (const view of state.sessions) stream(view);
  for (const item of state.items) {
    if (!state.sessions.some(s => s.frameId === item.frameId && s.result?.status === 'ready' && item.siteGroupKey?.match(/^(bili|yt):/))) stream(undefined, item);
  }
  if (!el('media-list').childElementCount) el('media-list').append(element('div', t('empty'), 'empty-card'));
  if (isHttpUrl(state.url) && !state.sessions.some(s => s.frameId === 0)) {
    el('media-list').append(button(t('resolve'), () => void run({ type: 'resolve.start', tabId: state.tabId }), 'cta-btn'));
  }
}
function renderTasks() {
  const list = el('sent-list');
  list.replaceChildren();
  el('sent-section').hidden = state.sentTasks.length === 0;
  for (const rec of state.sentTasks) {
    const task = state.tasks.find(x => x.id === rec.task_id);
    const row = element('div', '', 'recent');
    row.append(element('strong', task?.filename || rec.filename));
    if (task) {
      const { percent, detail } = progress(task);
      const bar = element('progress');
      bar.max = 100;
      if (percent != null) bar.value = percent;
      row.append(bar, element('small', t(task.status) + ' · ' + (task.error ? errorText(task.error) : detail)));
      row.append(button(t('folder'), () => void run({ type: 'task.reveal', task_id: task.id })));
    }
    const waiting = !task && rec.waiting;
    if (waiting) row.append(element('small', t('waiting')));
    row.append(button(t('open'), () => void run({ type: 'ui.open_pdm', view: waiting ? 'confirm' : 'tasks', task_id: rec.task_id })));
    list.append(row);
  }
}
function render() {
  localizePage(state.settings.locale);
  const conn = state.connection;
  const online = conn.status === 'connected';
  el('status-pill').dataset.status = conn.status;
  el('status-text').textContent = online ? t('connected') + ' · ' + (conn.daemonVersion ?? 'PDM') : t(conn.status === 'connecting' ? 'connecting' : 'offline');
  el('status-cta').hidden = online;
  el('status-cta').textContent = t('launch');
  el('status-pill').title = online ? t('check') : errorText(conn.lastErrorCode ?? 'DAEMON_UNREACHABLE');
  el('site-controls').hidden = !isHttpUrl(state.url);
  input('toggle-pill').checked = state.siteOverride?.pill !== 'off' && state.settings.pillMode === 'smart';
  input('toggle-intercept').checked = state.siteOverride?.intercept !== false;
  el('pause-trigger').title = t('pause');
  el('pause-banner').hidden = !state.localPause;
  const scope = state.localPause?.scope;
  const end = state.localPause?.until_ms;
  el('pause-banner-text').textContent = [t('paused'), scope === 'global' ? t('everywhere') : scope,
    end && new Date(end).toLocaleTimeString(state.settings.locale)].filter(Boolean).join(' · ');
  renderMedia();
  renderTasks();
}
async function hydrate() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const start = ++revision;
  const response = await send({ type: 'popup.get_state', tabId: tab?.id ?? -1 });
  if (revision !== start) return;
  if (!response?.ok) return notify(t('offlineHelp'));
  state = response;
  render();
}
async function pause(durationMs: number | null, scope = 'global') {
  el('pause-menu').hidden = true;
  await run({ type: 'popup.set_pause', durationMs, scope });
  await hydrate();
}
el('pause-trigger').onclick = () => {
  const menu = el('pause-menu');
  menu.hidden = !menu.hidden;
  menu.replaceChildren();
  for (const minutes of [15, 60]) menu.append(button(t('pause') + ' ' + minutes + t('minutes'), () => void pause(minutes * 60000), 'pause-menu-item'));
  if (state.etld1) menu.append(button(t('pause') + ' · ' + state.etld1, () => void pause(null, state.etld1), 'pause-menu-item'));
  menu.append(button(t('pause') + ' · ' + t('until'), () => void pause(null), 'pause-menu-item'),
    button(t('resume'), () => void pause(0), 'pause-menu-item'));
};
el('pause-resume-btn').onclick = () => void pause(0);
el('status-pill').onclick = async () => { await run({ type: 'popup.probe_connection' }); await hydrate(); };
el('status-cta').onclick = () => location.assign('pdm://launch');
el('settings-btn').onclick = () => void chrome.runtime.openOptionsPage();
el('open-pdm-btn').onclick = () => void run({ type: 'ui.open_pdm' });
el('sent-toggle').onclick = () => {
  const hidden = el('sent-list').hidden = !el('sent-list').hidden;
  el('sent-toggle').setAttribute('aria-expanded', String(!hidden));
  el('sent-chevron').textContent = hidden ? '›' : '⌄';
};
for (const field of ['pill', 'intercept'] as const) {
  const toggle = input('toggle-' + field);
  toggle.onchange = async () => {
    if (field === 'pill' && toggle.checked && state.settings.pillMode === 'toolbar-only') await run({ type: 'popup.update_settings', patch: { pillMode: 'smart' } });
    await run({ type: 'popup.toggle_site', etld1: state.etld1, field, value: toggle.checked });
    await hydrate();
  };
}
for (const filter of ['all', 'audio']) {
  el('filter-' + filter).onclick = () => {
    audioOnly = filter === 'audio';
    for (const node of document.querySelectorAll('.seg-btn')) {
      const active = node.id === 'filter-' + filter;
      node.classList.toggle('active', active);
      node.setAttribute('aria-selected', String(active));
    }
    renderMedia();
  };
}
chrome.runtime.onMessage.addListener(msg => {
  if (!state || (msg.type === 'popup.media_updated' && msg.tabId !== state.tabId)) return;
  if (msg.type === 'popup.media_updated') {
    Object.assign(state, msg);
    render();
  } else if (msg.type === 'popup.history') {
    state.sentTasks = msg.sentTasks;
    renderTasks();
  } else if (msg.type === 'sw.started') {
    state.sentTasks.unshift({ task_id: msg.id, filename: msg.filename, waiting: msg.waiting, sent_at_ms: Date.now() });
    renderTasks();
  } else if (msg.type === 'sw.task') {
    state.tasks = [msg.task, ...state.tasks.filter(x => x.id !== msg.task.id)];
    renderTasks();
  }
});
void hydrate();
