// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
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
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(field, value);
    field.dispatchEvent(new Event('input', { bubbles: true }));
  });
}

beforeEach(async () => {
  vi.useFakeTimers();
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() }));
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
