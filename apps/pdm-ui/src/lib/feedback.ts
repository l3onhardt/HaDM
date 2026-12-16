import { knownErrorCode } from '../i18n';
import type { PdmStore } from '../store/usePdmStore';

export const feedbackKinds = ['downloadIssue', 'browserIssue', 'mediaIssue', 'otherIssue', 'suggestion'] as const;
export type FeedbackKind = typeof feedbackKinds[number];

// Build a new allowlisted snapshot. Never serialize task objects, log text or exception messages.
export function diagnostics(store: Pick<PdmStore, 'rowsMap' | 'lastError' | 'health' | 'browserStatus' | 'daemonOffline'>) {
  const failures = Array.from(store.rowsMap.values())
    .filter(row => row.status === 'failed')
    .sort((a, b) => b.updated_ms - a.updated_ms)
    .slice(0, 5)
    .map(row => ({
      type: ['http', 'bittorrent', 'media_hls', 'media_dash'].includes(row.kind) ? row.kind : 'other',
      code: knownErrorCode(row.error),
      retryable: row.error?.retryable === true,
    }));
  return {
    daemonReady: !store.daemonOffline && store.health?.state === 'ready',
    browserConnected: store.browserStatus?.live_connected === true,
    lastError: store.lastError.current,
    failures,
  };
}

export async function sendReport(endpoint: string, body: string, id: string) {
  const response = await fetch(endpoint, {
    method: 'POST', body, headers: { 'Content-Type': 'application/json' },
    credentials: 'omit', redirect: 'error', referrerPolicy: 'no-referrer', signal: AbortSignal.timeout(12000),
  });
  if (!response.ok || (await response.json()).id !== id) throw new Error('Missing receipt');
}
