// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { UpdateBanner } from '../src/components/UpdateBanner';
import { SettingsView } from '../src/components/SettingsView';
import { daemonClient } from '../src/lib/daemonClient';
import { usePdmStore, type PdmStore } from '../src/store/usePdmStore';
import { createI18n } from '../src/i18n';
import type { AppUpdateStatus } from '../src/types/ipc';

const container = document.createElement('div');
let root: ReturnType<typeof createRoot>;
let store: PdmStore;
const idle: AppUpdateStatus = { current_version: '1.1.2', state: 'idle', install_mode: 'installer', downloaded_bytes: 0, auto_check: true };
function Harness() {
  store = usePdmStore();
  return <><UpdateBanner store={store} /><SettingsView store={store} /></>;
}
const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
const click = async (text: string) => {
  const button = Array.from(container.querySelectorAll('button')).find(b => b.textContent === text);
  expect(button, text).toBeDefined();
  await act(async () => button!.click());
};
const about = () => container.querySelector('#about')!;
const emit = (status: AppUpdateStatus) => act(() => {
  vi.mocked(daemonClient.subscribe).mock.calls.at(-1)![0]({ type: 'update.status', payload: status });
});

beforeEach(async () => {
  vi.useFakeTimers();
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() }));
  Element.prototype.scrollIntoView = vi.fn();
  vi.spyOn(daemonClient, 'subscribe');
  vi.spyOn(daemonClient, 'getUpdateStatus').mockResolvedValue(idle);
  document.body.appendChild(container);
  root = createRoot(container);
  await act(async () => root.render(<Harness />));
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  sessionStorage.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

it('checks, navigates to About, streams mock progress and installs the verified release', async () => {
  expect(about().textContent).toContain('v1.1.2');
  expect(about().textContent).toContain('安装版');
  await click('检查更新');
  expect(about().textContent).toContain('正在检查');
  await advance(300);
  expect(container.querySelector('.banner')?.textContent).toContain('发现新版本 HaDM v1.2.0');
  await click('查看详情');
  expect(store.settingsSection).toBe('about');
  expect(store.nav).toBe('settings');
  expect(about().querySelector('details')?.textContent).toContain('HTTP/3');
  expect(about().querySelector('a')?.href).toMatch(/github.com.+v1.2.0/);
  await click('下载更新');
  await advance(800);
  expect(container.querySelector('.banner progress')?.getAttribute('value')).toBe('50');
  expect(about().querySelector('button')?.disabled).toBe(true);
  await advance(800);
  expect(container.querySelector('.banner')?.textContent).toContain('SHA-256');
  expect(about().textContent).toContain('重启并安装 v1.2.0');
  await click('立即重启安装');
  expect(store.updateStatus?.state).toBe('installing');
  expect(store.toast?.message).toContain('正在安装');
});

it('dismisses just this version across remounts and keeps settings accessible', async () => {
  const status: AppUpdateStatus = { ...idle, latest_version: '2.0.0', state: 'available' };
  emit(status);
  await click('暂不');
  expect(container.querySelector('.banner')).toBeNull();
  vi.mocked(daemonClient.getUpdateStatus).mockResolvedValue(status);
  await act(async () => root.render(<Harness key="again" />));
  expect(container.querySelector('.banner')).toBeNull();
  expect(about().textContent).toContain('下载 v2.0.0');
  emit({ ...status, state: 'ready' });
  expect(container.querySelector('.banner')).toBeTruthy();
  emit({ ...status, latest_version: '2.0.1' });
  expect(container.querySelector('.banner')).toBeTruthy();
  const patch = vi.spyOn(daemonClient, 'patchSettings');
  await act(async () => about().querySelector<HTMLInputElement>('input')!.click());
  expect(patch).toHaveBeenCalledWith({ auto_check_updates: false }, expect.any(Number));
});

it('shows localized integrity failures, and keeps Ready if the download response arrives late', async () => {
  const status: AppUpdateStatus = { ...idle, state: 'available', latest_version: '1.2.1' };
  emit(status);
  vi.spyOn(daemonClient, 'downloadUpdate').mockImplementationOnce(async () => {
    vi.mocked(daemonClient.subscribe).mock.calls.at(-1)![0]({ type: 'update.status', payload: { ...status, state: 'ready' } });
    return { ...status, state: 'downloading' };
  });
  await click('下载 v1.2.1');
  expect(store.updateStatus?.state).toBe('ready');
  emit({ ...status, state: 'error', error: { code: 'UPDATE_DIGEST_MISMATCH', message: 'test', details: {}, retryable: false } });
  expect(about().textContent).toContain('SHA-256 校验失败');
  expect(store.toast?.message).toContain('SHA-256 校验失败');
  expect(container.querySelector('.banner')).toBeNull();
  expect(createI18n('en-US').errorText('UPDATE_DIGEST_MISSING')).toContain('SHA-256');
});

it('waits for the install response before exiting Tauri and suppresses daemon respawn', async () => {
  const invoke = vi.fn().mockResolvedValue(null);
  vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
  const status: AppUpdateStatus = { ...idle, state: 'ready', latest_version: '1.3.0' };
  emit(status);
  const health = vi.spyOn(daemonClient, 'getHealth');
  vi.spyOn(daemonClient, 'installUpdate').mockResolvedValueOnce({ ...status, state: 'installing' });
  await click('重启并安装 v1.3.0');
  act(() => vi.mocked(daemonClient.subscribe).mock.calls.at(-1)![0]({ type: 'transport.closed', payload: {} }));
  await advance(349);
  expect(invoke).not.toHaveBeenCalled();
  await advance(1);
  await vi.dynamicImportSettled();
  expect(invoke.mock.calls.map(args => args[0])).toEqual(['exit_ui_process']);
  await advance(1000);
  expect(health).not.toHaveBeenCalled();
});

it('guides browser setup when clipboard and browser launch are unavailable', async () => {
  const card = container.querySelector('#browsers')!;
  await click('Edge');
  expect(card.textContent).toContain('edge://extensions/');
  await click('打开并复制路径');
  expect(card.textContent).toContain('手动复制');
  expect(card.textContent).toContain('ggajagfongigbcheckdcldgcbbffgenc');
  vi.spyOn(daemonClient, 'repairBrowserIntegration').mockResolvedValueOnce(null);
  await click('修复通信组件');
  expect(card.textContent).toContain('未能注册');
  const status = await daemonClient.getBrowserStatus();
  vi.spyOn(daemonClient, 'getBrowserStatus').mockResolvedValueOnce({
    ...status!, browsers: status!.browsers.map(b => ({ ...b, live_connected: b.id === 'edge' })),
  });
  await click('重新检测');
  expect(card.textContent).toContain('Edge · 已连接');
  expect(card.textContent).toContain('刷新已打开的网页');
  expect(card.textContent).not.toContain('未能注册');
});
