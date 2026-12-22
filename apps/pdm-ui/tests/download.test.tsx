// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { RefreshSourceDialog } from '../src/App';
import { ClipboardBanner } from '../src/components/ClipboardBanner';
import { InspectorDrawer } from '../src/components/InspectorDrawer';
import { DownloadConfirmDialog } from '../src/components/DownloadConfirmDialog';
import type { DownloadDraft, TaskDetail, WsEvent } from '../src/types/ipc';
import { NewDownloadSheet } from '../src/components/NewDownloadSheet';
import { DeleteTaskDialog } from '../src/components/DeleteTaskDialog';
import { daemonClient } from '../src/lib/daemonClient';
import { usePdmStore, type PdmStore } from '../src/store/usePdmStore';

let store: PdmStore;
const container = document.createElement('div');
let root: ReturnType<typeof createRoot>;
function Harness() {
  store = usePdmStore();
  return <>
    <ClipboardBanner store={store} />
    <InspectorDrawer detail={store.detail} open={store.inspectorOpen} onClose={vi.fn()} onOpenFile={vi.fn()}
      onRevealFile={vi.fn()} onCopyUrl={vi.fn()} onRetry={store.togglePauseRow} torrentBusy={store.torrentBusy}
      onToggleTorrentFile={store.toggleTorrentFile} onToggleTorrentSequential={store.toggleTorrentSequential} />
    {store.refreshTarget && <RefreshSourceDialog filename={store.refreshTarget.task.filename} paired={false}
      onRefresh={store.refreshSource} onClose={() => store.setRefreshTarget(null)} />}
    {store.newSheetOpen && <NewDownloadSheet store={store} onTools={() => store.openSettings('engines')} />}
    {store.deleteTarget && <DeleteTaskDialog rows={store.deleteTarget.rows} defaultDeleteFile={store.deleteTarget.deleteFile}
      onConfirm={store.confirmDelete} onClose={store.closeDeleteDialog} />}
  </>;
}
const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
const button = () => container.querySelector<HTMLButtonElement>('footer .primary')!;
function input(selector: string, value: string) {
  const field = container.querySelector<HTMLInputElement>(selector)!;
  act(() => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), 'value')!.set!.call(field, value);
    field.dispatchEvent(new Event('input', { bubbles: true }));
  });
}

beforeEach(async () => {
  vi.useFakeTimers();
  vi.stubGlobal('navigator', { clipboard: { readText: vi.fn().mockResolvedValue('') } });
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() }));
  vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null);
  vi.spyOn(daemonClient, 'subscribe');
  HTMLDialogElement.prototype.showModal = vi.fn();
  HTMLDialogElement.prototype.close = vi.fn();
  document.body.appendChild(container);
  root = createRoot(container);
  await act(async () => root.render(<Harness />));
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  localStorage.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

it('quiet mode only hides activity and preserves undo in either language', () => {
  localStorage.setItem('pdm.quiet', 'true');
  act(() => store.showToast('已开始下载', 'activity'));
  expect(store.toast).toBeNull();
  act(() => store.showToast('Started', 'error'));
  expect(store.toast?.kind).toBe('error');
  act(() => store.showToast('正在移除', 'activity', vi.fn()));
  expect(store.toast?.undo).toBeDefined();
});

it('never submits HTML while detecting a video page or after failure', async () => {
  const create = vi.spyOn(daemonClient, 'createTask');
  const probe = vi.spyOn(daemonClient, 'probe');
  vi.spyOn(daemonClient, 'startMediaResolution').mockRejectedValue(new Error('LOGIN_REQUIRED'));
  act(() => store.openNewDownload('https://www.youtube.com/watch?v=abc'));
  expect(button().disabled).toBe(true);
  await advance(500);
  expect(button().disabled).toBe(true);
  expect(container.textContent).toContain('需要登录');
  act(() => button().click());
  expect(create).not.toHaveBeenCalled();
  expect(probe).not.toHaveBeenCalled();
});

it('re-resolves on header changes and preserves the user filename through completion', async () => {
  const start = vi.spyOn(daemonClient, 'startMediaResolution');
  const cancel = vi.spyOn(daemonClient, 'cancelMediaResolution');
  const create = vi.spyOn(daemonClient, 'createResolvedDownload');
  act(() => store.openNewDownload('https://b23.tv/sample'));
  await advance(320);
  input('[name=filename]', 'my-video.mp4');
  input('[type=password]', 'example=one');
  expect(cancel).toHaveBeenCalledTimes(1);
  await advance(800);
  expect(start).toHaveBeenLastCalledWith({ url: 'https://b23.tv/sample', headers: { cookie: 'example=one' } });
  expect(container.querySelector<HTMLInputElement>('[name=filename]')!.value).toBe('my-video.mp4');
  expect(button().disabled).toBe(false);
  await act(async () => button().click());
  expect(create).toHaveBeenCalledWith(expect.objectContaining({ filename: 'my-video.mp4', variant_id: 'v1', start: true }));
});

it('keeps regular downloads on the direct task API', async () => {
  const create = vi.spyOn(daemonClient, 'createTask');
  const resolve = vi.spyOn(daemonClient, 'startMediaResolution');
  act(() => store.openNewDownload('https://files.test/a.zip'));
  await advance(550);
  await act(async () => button().click());
  expect(create).toHaveBeenCalledWith(expect.objectContaining({ source: { type: 'http', url: 'https://files.test/a.zip', headers: {} } }));
  expect(resolve).not.toHaveBeenCalled();
});

it('receives external language changes and sends local changes to the daemon', async () => {
  const saved = await daemonClient.getSettings();
  const patch = vi.spyOn(daemonClient, 'patchSettings');
  await act(async () => { await store.updateSettings({ locale: 'en-US' }); });
  expect(patch).toHaveBeenCalledWith({ locale: 'en-US' }, saved.rev);
  expect(store.settingsView?.value.locale).toBe('en-US');
  await act(async () => { await daemonClient.patchSettings({ locale: 'zh-CN' }, saved.rev + 1); });
  expect(store.settingsView?.value.locale).toBe('zh-CN');
});

it('routes an unrecognized HTML response through resolution without creating an HTTP task', async () => {
  const create = vi.spyOn(daemonClient, 'createTask');
  const probe = daemonClient.probe;
  vi.spyOn(daemonClient, 'probe').mockImplementation(async url => ({
    ...await probe.call(daemonClient, url), mime: 'text/html; charset=utf-8',
  }));
  const resolve = vi.spyOn(daemonClient, 'startMediaResolution').mockRejectedValue(new Error('TOOL_MISSING'));
  act(() => store.openNewDownload('https://video.test/watch/abc'));
  await advance(600);
  expect(resolve).toHaveBeenCalledOnce();
  expect(container.textContent).toContain('检查或安装组件');
  expect(button().disabled).toBe(true);
  expect(create).not.toHaveBeenCalled();
});

it('cancels active tasks automatically and passes deleteFile=true when checked in DeleteTaskDialog', async () => {
  const rows = await daemonClient.listTasks();
  const active = rows.find((r) => r.status === 'running') ?? rows[0];
  const cancelSpy = vi.spyOn(daemonClient, 'cancelTask');
  const deleteSpy = vi.spyOn(daemonClient, 'deleteTask');

  act(() => store.requestDelete([active], false));
  const checkbox = container.querySelector<HTMLInputElement>('dialog input[type="checkbox"]')!;
  expect(checkbox.checked).toBe(false);
  act(() => checkbox.click());
  expect(checkbox.checked).toBe(true);

  const submit = container.querySelector<HTMLButtonElement>('dialog button[type="submit"]')!;
  const pending = act(async () => {
    submit.click();
    await vi.advanceTimersByTimeAsync(250);
  });
  await pending;

  if (active.status === 'running') {
    expect(cancelSpy).toHaveBeenCalledWith(active.id, active.rev);
  }
  expect(deleteSpy).toHaveBeenCalledWith(active.id, expect.any(Number), true);
  expect(store.deleteTarget).toBeNull();
});

it('extracts one HTTP URL from chat, probes with custom headers and submits on plain Enter only', async () => {
  const probe = vi.spyOn(daemonClient, 'probe');
  const create = vi.spyOn(daemonClient, 'createTask');
  act(() => store.openNewDownload());
  input('#link', 'Check this out: https://files.test/a.zip!');
  input('details input[autocomplete=off]', 'https://files.test/');
  input('[type=password]', 'id=one');
  await advance(550);
  expect(probe).toHaveBeenLastCalledWith('https://files.test/a.zip', undefined,
    { cookie: 'id=one', referer: 'https://files.test/' });
  const field = container.querySelector('textarea')!;
  expect(field.rows).toBe(1);
  expect(document.activeElement).toBe(field);
  for (const extra of [{ shiftKey: true }, { isComposing: true }, {}]) {
    expect(create).not.toHaveBeenCalled();
    await act(async () => { field.dispatchEvent(new KeyboardEvent('keydown', { bubbles: true, key: 'Enter', ...extra })); });
  }
  expect(create).toHaveBeenCalledOnce();
});

it('previews mixed batches, toggles selection and resolves video without creating an HTML download', async () => {
  const create = vi.spyOn(daemonClient, 'createTask');
  const resolve = vi.spyOn(daemonClient, 'createResolvedDownload');
  act(() => store.openNewDownload());
  input('#link', ['https://test.org/a.zip', 'magnet:?xt=urn:btih:abc', 'https://test.org/b.torrent',
    'https://test.org/stream.m3u8', 'youtu.be/abc', 'https://test.org/skip.zip'].join('\n'));
  expect(container.textContent).toContain('检测到 6 个链接');
  expect(container.querySelector('textarea')?.rows).toBe(3);
  expect(container.querySelector('[name=filename]')).toBeNull();
  const checks = container.querySelectorAll<HTMLInputElement>('section input[type=checkbox]');
  expect(checks).toHaveLength(7);
  act(() => checks[0].click());
  expect(button().disabled).toBe(true);
  act(() => checks[0].click());
  act(() => checks[6].click());
  input('[type=password]', 'id=one');
  await act(async () => {
    container.querySelector<HTMLButtonElement>('footer button')!.click();
    await vi.advanceTimersByTimeAsync(1500);
  });
  expect(create.mock.calls.map(([payload]) => payload.source)).toEqual([
    { type: 'http', url: 'https://test.org/a.zip', headers: { cookie: 'id=one' } },
    { type: 'magnet', uri: 'magnet:?xt=urn:btih:abc' },
    { type: 'torrent', url: 'https://test.org/b.torrent' },
    { type: 'http', url: 'https://test.org/stream.m3u8', headers: { cookie: 'id=one' } },
  ]);
  expect(create.mock.calls.every(([payload]) => payload.start === false && !payload.filename)).toBe(true);
  expect(resolve).toHaveBeenCalledWith(expect.objectContaining({ variant_id: 'v1', start: false }));
  expect(store.newSheetOpen).toBe(false);
  expect(store.toast?.message).toContain('5');
  const first = await create.mock.results[0].value;
  expect(store.selectedIds).toEqual(new Set([first.id]));
  expect(store.rowsMap.has(first.id)).toBe(true);
});

it('keeps successes, cancels stalled resolutions and never submits a page as HTML on timeout', async () => {
  const create = vi.spyOn(daemonClient, 'createTask');
  const state = { resolution_id: 'slow', status: 'resolving' as const, revision: 1, plan: null, error: null };
  vi.spyOn(daemonClient, 'startMediaResolution').mockResolvedValue(state);
  vi.spyOn(daemonClient, 'getMediaResolution').mockResolvedValue(state);
  const cancel = vi.spyOn(daemonClient, 'cancelMediaResolution').mockResolvedValue({ ...state, status: 'canceled' });
  act(() => store.openNewDownload('youtu.be/a\nhttps://test.org/file.zip'));
  await act(async () => { button().click(); await vi.advanceTimersByTimeAsync(44000); expect(cancel).not.toHaveBeenCalled(); await vi.advanceTimersByTimeAsync(2000); });
  expect(cancel).toHaveBeenCalledWith('slow');
  expect(create).toHaveBeenCalledOnce();
  expect(create.mock.calls[0][0].source).toMatchObject({ url: 'https://test.org/file.zip' });
  expect(container.querySelector('[role=alert]')?.textContent).toContain('失败 1');
  expect(store.newSheetOpen).toBe(true);
  expect(container.querySelector<HTMLTextAreaElement>('#link')?.value).toBe('https://youtu.be/a');
  expect(store.rowsMap.has((await create.mock.results[0].value).id)).toBe(true);
});

async function inspectTorrent() {
  const row = [...store.rowsMap.values()].find(item => item.kind === 'bittorrent' && item.filename.includes('Blender'))!;
  const detail = await daemonClient.getTaskDetail(row.id);
  vi.spyOn(daemonClient, 'getTaskDetail').mockResolvedValueOnce(detail);
  await act(async () => store.openInspector(row.id));
  return detail;
}

function tick(detail: TaskDetail, fields: Partial<Extract<WsEvent, { type: 'task.inspector_tick' }>['payload']['progress']>) {
  const receive = vi.mocked(daemonClient.subscribe).mock.calls[0][0];
  act(() => receive({ type: 'task.inspector_tick', payload: {
    at_ms: Date.now(), progress: { ...detail.task, ...fields }, workers: [],
  } }));
}

it('keeps the checklist and sequential mode across sparse ticks and shows private swarm health', async () => {
  const detail = await inspectTorrent();
  const torrent = detail.torrent!;
  tick(detail, { torrent: { ...torrent, sequential: true, files: [] } });
  tick(detail, { torrent: { ...torrent, sequential: undefined, files: [], is_private: true, trackers_ok: 2,
    trackers_total: 5, known_availability_pct: 71, active_downloading_peers: 0 } });
  expect(store.detail?.torrent?.files).toEqual(torrent.files);
  expect(store.detail?.torrent?.sequential).toBe(true);
  for (const label of ['2/5', '71%', '私有种子 · DHT 已禁用', '发现 86 · 握手 34 · 下载中 0', '正在等待可用节点', torrent.files[0].path]) {
    expect(container.textContent).toContain(label);
  }
  expect(container.querySelector<HTMLInputElement>('[role=switch]')!.checked).toBe(true);
});

it('sends the current mask for both edits and rolls back optimistic changes on rejection and null', async () => {
  const { task } = await inspectTorrent();
  const patch = vi.spyOn(daemonClient, 'updateTorrentFiles');
  const mode = container.querySelector<HTMLInputElement>('[role=switch]')!;
  const file = container.querySelector<HTMLInputElement>('aside input[type=checkbox]:not([role])')!;
  for (const control of [mode, file]) {
    const before = control.checked;
    let reject!: (error: Error) => void;
    patch.mockReturnValueOnce(new Promise((_, fail) => { reject = fail; }));
    act(() => control.click());
    expect(control.checked).toBe(!before);
    await act(async () => reject(new Error('VALIDATION_ERROR')));
    expect(control.checked).toBe(before);
    expect(store.toast?.kind).toBe('error');
    act(() => store.dismissToast());
  }
  expect(patch).toHaveBeenNthCalledWith(1, task.id, task.rev, [true, true, false, true], true);
  expect(patch).toHaveBeenNthCalledWith(2, task.id, task.rev, [false, true, false, true]);
  patch.mockResolvedValueOnce(null);
  await act(async () => mode.click());
  expect(mode.checked).toBe(false);
  expect(store.toast?.kind).toBe('error');
});

it('renders integrity and X-Ray messages for live diagnostics and retryable failures', async () => {
  const detail = await inspectTorrent();
  tick(detail, { integrity_state: 'sample_matched', diagnostic_code: 'NO_PEERS', diagnostic_hint: '等待 Tracker 响应' });
  expect(container.textContent).toContain('多点采样续传');
  expect(container.textContent).toContain('X-Ray 诊断');
  expect(container.textContent).toContain('等待 Tracker 响应');
  const failed: TaskDetail = { ...detail, task: { ...detail.task, status: 'failed', integrity_state: 'hash_verified',
    error: { code: 'HASH_MISMATCH', retryable: true, message: '', details: {} } } };
  vi.spyOn(daemonClient, 'getTaskDetail').mockResolvedValueOnce(failed);
  act(() => store.setInspectorOpen(false));
  await act(async () => store.openInspector(detail.task.id));
  expect(container.textContent).toContain('SHA-256 已校验');
  expect(container.textContent).toContain('文件校验失败');
  expect(container.querySelector('section[aria-label] button')?.textContent).toBe('重试');
});

it.each(['SOURCE_IDENTITY_UNVERIFIED', 'MEDIA_URL_EXPIRED'])('opens refresh for %s and scopes consent to one URL', async code => {
  const row = [...store.rowsMap.values()][0];
  const detail = await daemonClient.getTaskDetail(row.id);
  const failed = { ...row, status: 'failed' as const, error: { code, retryable: false, message: '', details: {} } };
  vi.spyOn(daemonClient, 'getTaskDetail').mockResolvedValue({ ...detail, task: failed });
  const refresh = vi.spyOn(daemonClient, 'refreshSource')
    .mockRejectedValueOnce('SOURCE_IDENTITY_UNVERIFIED: confirm')
    .mockRejectedValueOnce({ code: 'SOURCE_IDENTITY_UNVERIFIED' })
    .mockResolvedValue(row);
  await act(async () => store.togglePauseRow(failed));
  const submit = container.querySelector<HTMLButtonElement>('[type=submit]')!;
  const confirm = () => container.querySelector<HTMLInputElement>('[name=confirmSample]');
  input('[name=url]', 'https://other.test/a');
  await act(async () => submit.click());
  expect(refresh).toHaveBeenCalledWith(row.id, row.rev, 'https://other.test/a', undefined, false);
  expect(container.textContent).toContain('48 KiB');
  expect(submit.disabled).toBe(true);
  act(() => confirm()!.click());
  input('[name=url]', 'https://other.test/b');
  expect(confirm()).toBeNull();
  await act(async () => submit.click());
  expect(confirm()!.checked).toBe(false);
  act(() => confirm()!.click());
  await act(async () => submit.click());
  expect(refresh).toHaveBeenLastCalledWith(row.id, row.rev, 'https://other.test/b', undefined, true);
  expect(store.refreshTarget).toBeNull();
});

it('opens a normalized clipboard batch and ignores duplicate URLs', async () => {
  vi.mocked(navigator.clipboard.readText).mockResolvedValue('See https://test.org/f.zip! youtu.be/x\nhttps://test.org/f.zip');
  vi.spyOn(document, 'hasFocus').mockReturnValue(true);
  await act(async () => { window.dispatchEvent(new Event('focus')); });
  expect(container.textContent).toContain('检测到剪贴板中的 2 个链接');
  act(() => container.querySelector<HTMLButtonElement>('.banner button')!.click());
  expect(container.querySelector('textarea')?.value).toBe('https://test.org/f.zip\nhttps://youtu.be/x');
});

it('loads a newly available magnet checklist once and stops requesting detail after it arrives', async () => {
  const row = [...store.rowsMap.values()].find(item => item.filename.includes('Blender'))!;
  const detail = await daemonClient.getTaskDetail(row.id);
  const get = vi.spyOn(daemonClient, 'getTaskDetail')
    .mockResolvedValueOnce({ ...detail, torrent: { ...detail.torrent!, files: [] } })
    .mockResolvedValueOnce(detail);
  await act(async () => store.openInspector(row.id));
  expect(store.detail?.torrent?.files).toEqual([]);
  await advance(1600);
  expect(store.detail?.torrent?.files).toEqual(detail.torrent?.files);
  await advance(4000);
  expect(get).toHaveBeenCalledTimes(2);
});

it('retains only unfinished links when the user stops a batch', async () => {
  const create = vi.spyOn(daemonClient, 'createTask');
  act(() => store.openNewDownload('youtu.be/a\nhttps://test.org/b.zip\nhttps://test.org/c.zip'));
  await act(async () => button().click());
  expect(container.querySelector('progress')?.max).toBe(3);
  await act(async () => container.querySelector<HTMLButtonElement>('footer button')!.click());
  await advance(2000);
  expect(container.querySelector<HTMLTextAreaElement>('#link')?.value).toBe('https://test.org/b.zip\nhttps://test.org/c.zip');
  expect(create).not.toHaveBeenCalled();
  await act(async () => button().click());
  await advance(1000);
  expect(container.querySelector('progress')).toBeNull();
  expect(create).toHaveBeenCalledTimes(2);
  expect(store.newSheetOpen).toBe(false);
});

it('keeps custom credentials on one selected origin and blocks mixed origins', async () => {
  act(() => store.openNewDownload('https://a.example/f\nhttps://b.example/g'));
  input('[type=password]', 'id=one');
  expect(button().disabled).toBe(true);
  act(() => container.querySelectorAll<HTMLInputElement>('section input[type=checkbox]')[2].click());
  expect(button().disabled).toBe(false);
  input('#link', 'https://new.example/f');
  expect(container.querySelector<HTMLInputElement>('[type=password]')?.value).toBe('');
});

it('keeps a custom destination when the category changes and restores the automatic folder', async () => {
  act(() => store.openNewDownload('https://files.test/a.zip'));
  await advance(650);
  const select = container.querySelector<HTMLSelectElement>('select[aria-label="分类"]')!;
  const field = container.querySelector<HTMLInputElement>('input[aria-label="保存位置"]')!;
  const change = (value:string) => act(() => {select.value=value; select.dispatchEvent(new Event('change',{bubbles:true}));});
  change('video');await advance(120);
  expect(field.value.endsWith('视频')).toBe(true);
  input('input[aria-label="保存位置"]','D:\\Custom');
  change('audio');await advance(120);
  expect(field.value).toBe('D:\\Custom');
  act(() => Array.from(container.querySelectorAll('button')).find(b => b.textContent === '恢复自动分类目录')!.click());
  expect(field.value.endsWith('音乐')).toBe(true);
});

function draft(id: string): DownloadDraft {
  return { id, rev: 2, filename: id + '.zip', host: 'example.org', mime: null, size_bytes: 500,
    resumable: true, category: 'archives', directory: 'D:/files', free_bytes: 100, max_connections: 6,
    is_media: false, browser_retry: true, plan: null };
}

it('keeps edits across confirmation queue switches and starts each with its current revision', async () => {
  vi.spyOn(daemonClient, 'drafts').mockResolvedValue([draft('first'), draft('second')]);
  const confirm = vi.spyOn(daemonClient, 'confirmDraft').mockImplementation(vi.fn());
  await act(async () => root.render(<DownloadConfirmDialog />));
  const name = () => container.querySelector<HTMLInputElement>('input[required]')!;
  expect(name().selectionEnd).toBe(5);
  expect(container.textContent).toMatch(/空间不足|Insufficient space/);
  const queue = container.querySelector<HTMLSelectElement>('header select')!;
  const choose = (id: string) => act(() => {
    queue.value = id;
    queue.dispatchEvent(new Event('change', { bubbles: true }));
  });
  input('input[required]', 'renamed.pdf');
  choose('second');
  input('input[required]', 'another.zip');
  choose('first');
  expect(name().value).toBe('renamed.pdf');
  const all = Array.from(container.querySelectorAll('footer button')).find(b => /全部开始|Start all/.test(b.textContent!)) as HTMLButtonElement;
  await act(async () => all.click());
  expect(confirm).toHaveBeenCalledWith('first', expect.objectContaining({rev:2, start:true, filename:'renamed.pdf', category:'documents'}));
  expect(confirm).toHaveBeenCalledWith('second', expect.objectContaining({rev:2, start:true, filename:'another.zip', category:'archives'}));
});

it('keeps browser fallback separate from Esc cancellation in the confirmation window', async () => {
  vi.spyOn(daemonClient, 'drafts').mockResolvedValue([draft('sample')]);
  const cancel = vi.spyOn(daemonClient, 'cancelDraft').mockResolvedValue();
  await act(async () => root.render(<DownloadConfirmDialog />));
  await act(async () => container.querySelector<HTMLButtonElement>('footer button.link')!.click());
  expect(cancel).toHaveBeenCalledWith('sample', true);
  await act(async () => {
    container.querySelector('input')!.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape', bubbles:true}));
  });
  expect(cancel).toHaveBeenCalledWith('sample', false);
});
