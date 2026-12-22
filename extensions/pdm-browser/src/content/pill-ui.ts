import { PILL_TIMING, type PillSlot } from '@/config/defaults';
import type { TaskRow, ConnectionState, ExtensionSettings, SafeMediaItem, SessionView } from '@/shared/types';
import { button, element } from '@/shared/dom';
import { progress, choiceText, choicesFor, qualityName, rank, type Choice } from '@/shared/quality';
import { errorKey, errorText, t } from '@/shared/i18n';
import { formatDuration } from '@/shared/format';
import { computePopoverCoords, selectBestSlot, snapToNearestSlot } from './placement';
import { pillStyles } from './pill-styles';

interface View {
  video: HTMLVideoElement;
  item?: SafeMediaItem;
  candidates: SafeMediaItem[];
  ambiguous: boolean;
  protectedContent: boolean;
  session?: SessionView;
  connection: ConnectionState;
  settings: ExtensionSettings;
  slot: PillSlot | null;
  site: string;
}
interface Actions {
  select: (item: SafeMediaItem) => void;
  resolve: (retry: boolean, cookies?: boolean) => void;
  tools: () => void;
  download: (choice: Choice, audio: string, remember: boolean, container?: string) => Promise<void>;
  dismiss: (scope: 'video' | 'site' | 'global') => void;
  saveSlot: (slot: PillSlot) => void;
  launch: () => void;
  notify: (text: string) => void;
}

export class FloatingPillUi {
  private host = document.createElement('pdm-sniffer');
  private shadow = this.host.attachShadow({ mode: 'closed' });
  private bar = element('div', '', 'bar glass');
  private main = button('', () => this.sendBestQuality());
  private arrow = button('▾', () => this.pop.hidden ? this.openPopover() : this.close());
  private pop = element('div', '', 'pop glass');
  private view?: View;
  private ranked!: ReturnType<typeof rank>;
  private remember = false;
  private audio = '';
  private busy = false;
  private waiting = false;
  private dragging = false;
  private menuKey = '';

  constructor(private actions: Actions) {
    this.pop.hidden = true;
    this.bar.append(this.main, this.arrow);
    this.shadow.append(element('style', pillStyles), this.bar, this.pop);
    document.addEventListener('pointerdown', e => {
      if (!e.composedPath().includes(this.host)) this.close();
    }, true);
    document.addEventListener('keydown', e => { if (e.key === 'Escape') this.close(); }, true);
    this.bar.addEventListener('pointerdown', e => this.drag(e));
    this.shadow.addEventListener('click', e => e.stopPropagation());
    this.shadow.addEventListener('wheel', e => e.stopPropagation());
  }
  getActiveVideo() { return this.view?.video; }
  detach() {
    this.close();
    this.host.remove();
    this.view = undefined;
    this.waiting = false;
  }
  private get error() {
    const s = this.view?.session;
    return s?.error || s?.result?.error?.code || (s?.result && s.result.status !== 'resolving' && !this.ranked.best ? 'NO_FORMAT' : '');
  }
  private get state() {
    const v = this.view!;
    if (v.protectedContent || v.item?.drmScheme || errorKey(this.error) === 'drmHelp') return 'protected';
    if (v.connection.status !== 'connected' && v.connection.status !== 'connecting') return 'launch';
    if (v.ambiguous) return 'choose';
    if (errorKey(this.error) === 'authHelp') return 'login';
    if (v.session && !this.error && (!v.session.result || v.session.result.status === 'resolving')) return 'resolving';
    if (this.ranked.best) return 'download';
    if (this.error) return 'retry';
    return v.session ? 'resolving' : 'downloadVideo';
  }
  private taskLabel = '';
  private taskId?: string;
  clearTask(id: string) {
    if (this.taskId !== id) return;
    this.taskId = undefined;
    this.taskLabel = '';
    if (this.view) this.update(this.view);
  }
  showTask(id: string, task?: TaskRow, waiting = false) {
    if (task && id !== this.taskId) return;
    this.taskId = id;
    this.taskLabel = task ? t(task.status) + (task.status === 'running' ? ' · ' + progress(task).detail : '') : t(waiting ? 'waiting' : 'downloading');
    this.main.textContent = this.taskLabel;
  }
  update(view: View) {
    if (this.view?.video !== view.video || this.view?.session?.url !== view.session?.url) {
      this.taskLabel = '';
      this.taskId = undefined;
      this.close();
      this.audio = '';
    }
    this.view = view;
    const parent = document.fullscreenElement ?? document.documentElement;
    if (this.host.parentElement !== parent) parent.append(this.host);
    const options = choicesFor(view.session, view.item);
    this.ranked = rank(options, view.settings);
    const state = this.state;
    this.main.textContent = state === 'download' && this.ranked.best
      ? '↓ ' + t('download') + ' ' + (this.ranked.best.kind === 'audio' ? t('onlyAudio') : qualityName(this.ranked.best.height)) : t(state);
    if (this.taskLabel && this.view?.video === view.video) this.main.textContent = this.taskLabel;
    this.main.title = this.error && !this.ranked.best ? errorText(this.error) : this.main.textContent;
    this.arrow.title = t('quality');
    this.bar.classList.toggle('quiet', view.settings.lowInterference);
    if (this.waiting && state !== 'resolving' && state !== 'downloadVideo') {
      this.waiting = false;
      this.actions.notify(state === 'download' ? t('ready') : this.main.title);
    }
    if (!this.pop.hidden) {
      const key = JSON.stringify([view.item?.updatedMs, view.session?.result?.resolution_id, view.session?.result?.revision,
        state, view.settings, view.candidates.map(c => c.mediaKey)]);
      if (key !== this.menuKey) { this.menuKey = key; this.render(); }
    }
    this.place();
  }
  private place() {
    if (!this.view || this.dragging) return;
    const { video, slot, site } = this.view;
    const pos = selectBestSlot({ videoRect: video.getBoundingClientRect(), pillWidth: this.bar.offsetWidth,
      pillHeight: 36, etld1: site, savedSlot: slot });
    this.bar.style.left = pos.x + 'px';
    this.bar.style.top = pos.y + 'px';
    if (this.pop.hidden) return;
    const rect = this.bar.getBoundingClientRect();
    const available = Math.max(rect.top, innerHeight - rect.bottom) - 14;
    this.pop.style.maxHeight = Math.min(innerHeight - 16, Math.max(140, available)) + 'px';
    const p = computePopoverCoords(rect, this.pop.offsetWidth, this.pop.offsetHeight);
    this.pop.style.left = p.left + 'px';
    this.pop.style.top = p.top + 'px';
  }
  private drag(e: PointerEvent) {
    if (!this.view || e.button !== 0) return;
    const rect = this.bar.getBoundingClientRect();
    const start = this.view.video;
    const target = e.target as HTMLElement;
    target.setPointerCapture(e.pointerId);
    this.bar.onpointermove = move => {
      const dx = move.clientX - e.clientX, dy = move.clientY - e.clientY;
      if (Math.hypot(dx, dy) < PILL_TIMING.DRAG_THRESHOLD_PX) return;
      this.dragging = true;
      this.close();
      this.bar.style.left = rect.left + dx + 'px';
      this.bar.style.top = rect.top + dy + 'px';
    };
    this.bar.onpointerup = this.bar.onpointercancel = () => {
      this.bar.onpointermove = null;
      if (!this.dragging) return;
      const r = this.bar.getBoundingClientRect();
      this.actions.saveSlot(snapToNearestSlot(start.getBoundingClientRect(), r.left, r.top, r.width, r.height));
      setTimeout(() => { this.dragging = false; this.place(); }, 0);
    };
  }
  private close() {
    this.pop.hidden = true;
    this.bar.classList.remove('open');
    this.arrow.setAttribute('aria-expanded', 'false');
    this.menuKey = '';
  }
  openPopover() {
    if (!this.view || this.dragging) return;
    this.pop.hidden = false;
    this.bar.classList.add('open');
    this.arrow.setAttribute('aria-expanded', 'true');
    this.update(this.view);
    if (!this.view.session && !this.view.ambiguous && this.state !== 'protected' && this.state !== 'launch') this.actions.resolve(false);
  }
  sendBestQuality() {
    if (!this.view || this.dragging || this.busy) return;
    switch (this.state) {
      case 'launch': return this.actions.launch();
      case 'download':
        if (this.ranked.best) void this.submit(this.ranked.best);
        return;
      case 'resolving': this.waiting = true; return this.openPopover();
      case 'choose': case 'protected': case 'login': return this.openPopover();
      default:
        this.waiting = true;
        if (this.view.session) this.actions.resolve(true);
        this.openPopover();
    }
  }
  private async submit(choice: Choice, container?: string) {
    if (this.busy) return;
    this.busy = this.main.disabled = true;
    this.close();
    try { await this.actions.download(choice, this.audio, this.remember, container); }
    finally { this.busy = this.main.disabled = false; }
  }
  private render() {
    const { video, session, item, site, candidates } = this.view!;
    const meta = session?.result?.plan?.metadata;
    const header = element('header');
    const duration = meta?.duration_ms ?? item?.manifest?.duration_ms ?? video.duration * 1000;
    header.append(element('strong', meta?.title || item?.pageTitle || document.title || t('video')),
      element('small', [meta?.site_name || site, formatDuration(duration)].filter(Boolean).join(' · ')));
    const body = element('div', '', 'pop-body');
    this.pop.replaceChildren(header, body);
    if (this.state === 'choose') {
      for (const [i, source] of candidates.entries()) {
        const label = (source.pageTitle || t('video')) + ' · ' + (new URL(source.url).pathname.split('/').pop() || source.protocol);
        body.append(button((i + 1) + '. ' + label, () => this.actions.select(source)));
      }
      if (!candidates.length) body.append(button(t('resolve'), () => this.actions.resolve(false)));
    } else if (this.state === 'protected') body.append(element('div', t('drmHelp'), 'hint'));
    else if (this.state === 'launch') body.append(button(t('launch'), this.actions.launch));
    else this.renderChoices(body);
    const hide = element('details');
    hide.append(element('summary', t('hide')));
    for (const [scope, label] of [['video','thisVideo'],['site','thisSite'],['global','everywhere']] as const) {
      hide.append(button(t(label), () => this.actions.dismiss(scope)));
    }
    body.append(hide);
  }
  private renderChoices(body: HTMLElement) {
    const { tiers, audio, all, best } = this.ranked;
    const low = this.view?.session?.result?.plan?.identity.provider === 'bilibili' && (best?.height ?? 0) <= 720;
    if (low) body.append(element('div', t('lowQuality'), 'hint'));
    if (low || /AUTH|RATE_LIMIT|LOGIN/.test(this.error)) body.append(button(t('retryLogin'), () => this.actions.resolve(true, true)));
    if (/MISSING|UNAVAILABLE/.test(this.error)) body.append(button(t('getTools'), this.actions.tools));
    if (this.state === 'login' || this.state === 'resolving' || !best) {
      body.append(element('div', this.error ? errorText(this.error) : t('resolving'), 'hint'));
      if (this.error) body.append(button(t('retry'), () => this.actions.resolve(true)));
    }
    for (const choice of tiers) body.append(button(choiceText(choice) + (choice === best ? '  ✓' : ''),
      () => void this.submit(choice), choice === best ? 'best' : ''));
    const tracks = new Map(all.flatMap(c => c.audio.map(a => [a.id, a.label] as const)));
    if (tracks.size > 1) {
      const label = element('label', t('track'));
      const select = element('select');
      for (const [id, text] of tracks) select.add(new Option(text, id));
      select.value = tracks.has(this.audio) ? this.audio : best?.audio[0]?.id ?? select.value;
      select.onchange = () => { this.audio = select.value; };
      label.append(select);
      body.append(label);
    }
    const more = element('details');
    more.append(element('summary', t('more')));
    for (const choice of all.filter(c => c.kind !== 'audio')) {
      for (const container of choice.containers) {
        const label = [choiceText(choice), container].filter(Boolean).join(' · ');
        more.append(button(label, () => void this.submit(choice, container)));
      }
    }
    if (more.childElementCount > 1) body.append(more);
    if (audio.length) {
      const group = element('section');
      group.append(element('small', t('audio')));
      for (const choice of audio) group.append(button(choiceText(choice), () => void this.submit(choice)));
      body.append(group);
    }
    if (best) {
      const label = element('label');
      const remember = element('input');
      remember.type = 'checkbox';
      remember.checked = this.remember;
      remember.onchange = () => { this.remember = remember.checked; };
      label.append(remember, t('remember'));
      body.append(label);
    }
  }
}
