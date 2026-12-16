// @vitest-environment jsdom
import { expect, it, vi } from 'vitest';

it('passes the Rust command names and exact camelCase arguments with snake_case payloads', async () => {
  const invoke = vi.fn(async (cmd: string, _args?: unknown) => cmd === 'is_mock_mode' ? false : null);
  vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
  try {
    const { daemonClient: client } = await import('../src/lib/daemonClient');
    const start = { url: 'https://youtu.be/example', headers: { referer: 'https://youtube.com/' } };
    const download = { resolution_id: 'session', revision: 3, variant_id: '4k', audio_id: 'audio' };
    await client.pickDirectory('D:/');
    await client.pickExecutable('ffmpeg');
    await client.startMediaResolution(start);
    await client.getMediaResolution('session');
    await client.cancelMediaResolution('session');
    await client.createResolvedDownload(download);
    await client.getToolsStatus();
    await client.installTool('yt-dlp');
    await client.getThumbnailDataUrl('cover');
    await client.patchSettings({ locale: 'en-US' }, 4);
    expect(invoke.mock.calls.map(([name, args]) => [name, args])).toEqual([
      ['is_mock_mode', {}], ['pick_directory', { initialDir: 'D:/' }], ['pick_executable', { tool: 'ffmpeg' }],
      ['daemon_start_media_resolution', { payload: start }], ['daemon_get_media_resolution', { id: 'session' }],
      ['daemon_cancel_media_resolution', { id: 'session' }], ['daemon_create_resolved_download', { payload: download }],
      ['daemon_get_tools_status', {}], ['daemon_install_tool', { tool: 'yt-dlp', rollback: false }],
      ['daemon_get_thumbnail_data_url', { id: 'cover' }], ['daemon_patch_settings', { patch: { locale: 'en-US' }, rev: 4 }],
    ]);
  } finally { vi.unstubAllGlobals(); }
});
