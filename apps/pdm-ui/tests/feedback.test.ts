import { expect, it, vi } from 'vitest';
import { diagnostics, sendReport } from '../src/lib/feedback';
import { knownErrorCode } from '../src/i18n';
import type { Row } from '../src/types/ipc';

it('only includes recognized codes and the five most recent failed task summaries', () => {
  const rowsMap = new Map<string, Row>();
  for (let i = 0; i < 7; i++) {
    rowsMap.set(String(i), {
      filename: 'private.txt', host: 'private.example', status: 'failed', kind: 'http', updated_ms: i,
      error: { code: i < 2 ? 'DISK_FULL' : 'PRIVATE_VALUE', message: 'secret', retryable: true, details: {} },
    } as Row);
  }
  const result = diagnostics({ rowsMap, health: null, daemonOffline: true, browserStatus: null,
    lastError: { current: knownErrorCode(new Error('NETWORK_TIMEOUT https://private.example')) } });
  expect(result).toEqual({ daemonReady: false, browserConnected: false, lastError: 'NETWORK_TIMEOUT',
    failures: Array(5).fill({ type: 'http', code: 'UNKNOWN', retryable: true }) });
});

it('requires a matching delivery receipt', async () => {
  vi.stubGlobal('fetch', vi.fn().mockResolvedValueOnce(Response.json({ id: 'wrong' }))
    .mockResolvedValueOnce(Response.json({ id: 'expected' })));
  try {
    await expect(sendReport('/test', '{}', 'expected')).rejects.toThrow('Missing receipt');
    await expect(sendReport('/test', '{}', 'expected')).resolves.toBeUndefined();
  } finally { vi.unstubAllGlobals(); }
});
