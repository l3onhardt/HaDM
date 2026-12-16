import type { TaskRow } from '@/shared/types';
import { PILL_TIMING } from '@/config/defaults';
import { button, element } from '@/shared/dom';
import { t, errorText } from '@/shared/i18n';
import { progress } from '@/shared/quality';
import { glass } from './pill-styles';

const styles = glass + `
.stack { position:fixed; right:16px; bottom:20px; width:min(322px,calc(100vw - 32px)); max-height:60dvh; display:flex; flex-direction:column; gap:9px; }
.dim { opacity:.48; transition:opacity .2s; }
.dim:hover,.dim:focus-within { opacity:1; }
.list { min-height:0; overflow:auto; scrollbar-width:thin; overscroll-behavior:contain; pointer-events:auto; }
.list:empty { display:none; }
.card { padding:13px 15px; margin-top:6px; border-radius:15px; }
.done { background:linear-gradient(130deg,#105442ed,#102d2eea); border-color:#84ffd456; }
.done b { color:#91ffcf; }
strong { margin:4px 0; font-size:13px; }
b { color:#91defb; }
.line { height:4px; background:#ffffff20; border-radius:5px; overflow:hidden; margin:9px 0; }
.fill { height:100%; transition:width .34s linear; background:linear-gradient(90deg,#61acff,#72f3e7); }
button { color:#aff0ff; padding:4px 8px; margin:4px 6px 0 -6px; font-size:12px; }
.close { float:right; color:#f0f6ff; font-size:17px; margin:-8px -8px 0 0; }
`;

interface Notice {
  text: string;
  filename?: string;
  taskId?: string | null;
  durationMs?: number;
  undo?: { label: string; onUndo: () => void };
}
export class FloatingToast {
  private host = document.createElement('pdm-toast');
  private stack = element('div', '', 'stack');
  private list = element('div', '', 'list');
  private banner = element('div', '', 'glass card');
  private timer?: number;
  private cards = new Map<string, HTMLElement>();
  private dismissed = new Set<string>();
  constructor() {
    const root = this.host.attachShadow({ mode: 'closed' });
    root.append(element('style', styles), this.stack);
    this.banner.hidden = true;
    this.banner.role = 'status';
    this.stack.append(this.banner, this.list);
    document.addEventListener('fullscreenchange', () => { if (this.host.isConnected) this.mount(); });
  }
  private mount() {
    const parent = document.fullscreenElement ?? document.documentElement;
    if (this.host.parentElement !== parent) parent.append(this.host);
    this.stack.classList.toggle('dim', !!document.fullscreenElement);
  }
  private async action(type: 'ui.open_pdm' | 'task.reveal', task_id: string) {
    const res = await chrome.runtime.sendMessage({ type, task_id }).catch(() => null);
    if (!res?.ok || res.launched === false) this.show({ text: errorText(res?.error) });
  }
  show(msg: Notice) {
    this.mount();
    clearTimeout(this.timer);
    this.banner.hidden = false;
    this.banner.replaceChildren(element('strong', msg.text));
    if (msg.filename) this.banner.append(element('small', msg.filename));
    if (msg.taskId) this.banner.append(button(t('open'), () => void this.action('ui.open_pdm', msg.taskId!)));
    if (msg.undo) this.banner.append(button(msg.undo.label, () => { this.banner.hidden = true; msg.undo?.onUndo(); }));
    this.timer = window.setTimeout(() => { this.banner.hidden = true; }, msg.durationMs ?? PILL_TIMING.TOAST_DEFAULT_MS);
  }
  task(id: string, filename: string, task?: TaskRow) {
    if (this.dismissed.has(id)) return;
    if (!task) this.banner.hidden = true;
    this.mount();
    if (!this.cards.has(id)) {
      const card = element('div', '', 'glass card');
      const bar = element('div', '', 'line');
      bar.append(element('div', '', 'fill'));
      const actions = element('div');
      actions.append(button(t('folder'), () => void this.action('task.reveal', id)), button(t('open'), () => void this.action('ui.open_pdm', id)));
      const close = button('×', () => { card.remove(); this.cards.delete(id); this.dismissed.add(id); }, 'close');
      close.title = t('close');
      card.append(close, element('b'), element('strong'), bar, element('small'), actions);
      this.cards.set(id, card);
      this.list.prepend(card);
    }
    const card = this.cards.get(id)!;
    const [close, folder, open] = card.querySelectorAll('button');
    close.title = t('close');
    folder.textContent = t('folder');
    open.textContent = t('open');
    const done = task?.status === 'completed';
    card.classList.toggle('done', done);
    card.querySelector('b')!.textContent = (done ? '✓ ' : '') + t(task?.status ?? 'queued');
    card.querySelector('strong')!.textContent = filename;
    if (!task) return;
    const { percent, detail } = progress(task);
    card.querySelector<HTMLElement>('.fill')!.style.width = (percent ?? 0) + '%';
    card.querySelector('small')!.textContent = task.error ? errorText(task.error) : detail;
    if (done || task.status === 'canceled') window.setTimeout(() => { this.cards.delete(id); card.remove(); }, 9000);
  }
}
