import {
  EXTENSION_VERSION,
  FRAME_LIMITS,
  NATIVE_HOST_NAME,
  PROTOCOL_VERSION,
  RECONNECT_BACKOFF_MS,
  RPC_TIMEOUTS_MS,
} from '@/config/defaults';
import { uuidv4 } from '@/shared/etld1';
import { getOrCreateProfileId } from '@/shared/storage';
import type {
  BrowserKind,
  BrowserMediaPayload,
  BrowserProbePayload,
  CapturePayload,
  ConnectionState,
  DaemonConnectionStatus,
  DecisionPayload,
  DownloadCreatePayload,
  HandoffStatePayload,
  NativeRequest, NativeEvent, MediaResolution, ResolvedDownload, HttpHeaders, TaskRow,
  ProbeInfo,
  RulesSync,
  UiOpenPayload,
  WelcomePayload,
  WireError,
} from '@/shared/types';

export class NativeRpcError extends Error {
  readonly code: string;
  readonly retryable: boolean;
  readonly details: WireError['details'];

  constructor(err: WireError) {
    super(err.message);
    this.name = 'NativeRpcError';
    this.code = err.code;
    this.retryable = err.retryable;
    this.details = err.details ?? {};
  }
}

interface PendingRpc {
  resolve: (value: unknown) => void;
  reject: (err: unknown) => void;
  timer: ReturnType<typeof setTimeout>;
  type: string;
}

export function detectBrowserKind(): BrowserKind {
  const ua = navigator.userAgent;
  if (ua.includes('Edg/')) return 'edge';
  // Brave exposes navigator.brave on pages; in SW fall back to userAgentData if present
  const uaData = (navigator as Navigator & { userAgentData?: { brands?: Array<{ brand: string }> } }).userAgentData;
  if (uaData?.brands?.some((b) => b.brand.toLowerCase().includes('brave'))) {
    return 'brave';
  }
  return 'chrome';
}

export function classifyDisconnectError(rawMessage: string | undefined): {
  status: DaemonConnectionStatus;
  code: string;
} {
  const msg = (rawMessage ?? '').toLowerCase();
  if (msg.includes('not found') || msg.includes('no such native')) {
    return { status: 'host_not_found', code: 'HOST_NOT_FOUND' };
  }
  if (msg.includes('forbidden') || msg.includes('access')) {
    return { status: 'host_forbidden', code: 'HOST_FORBIDDEN' };
  }
  if (msg.includes('exited')) {
    return { status: 'host_exited', code: 'HOST_EXITED' };
  }
  return { status: 'daemon_offline', code: 'DAEMON_UNREACHABLE' };
}

/**
 * Enforces asymmetric ext->host 1 MiB frame cap & 384 KiB manifest_body cap (D9).
 * If payload contains manifest_body and exceeds cap or total frame > 1 MiB, drops manifest_body to null.
 */
export function prepareOutgoingFrame<TType extends string, TPayload>(
  req: NativeRequest<TType, TPayload>
): NativeRequest<TType, TPayload> {
  const encoder = new TextEncoder();
  const maybeManifest = req.payload as Record<string, unknown> | null;
  if (maybeManifest && typeof maybeManifest === 'object' && typeof maybeManifest.manifest_body === 'string') {
    if (maybeManifest.manifest_body.length > FRAME_LIMITS.MANIFEST_BODY_MAX_CHARS) {
      maybeManifest.manifest_body = null;
    }
  }

  let byteLen = encoder.encode(JSON.stringify(req)).byteLength;
  if (byteLen > FRAME_LIMITS.EXT_TO_HOST_MAX_BYTES && maybeManifest && typeof maybeManifest === 'object') {
    if ('tracks' in maybeManifest) {
      delete maybeManifest.tracks;
      delete maybeManifest.hint;
      byteLen = encoder.encode(JSON.stringify(req)).byteLength;
    }
    if ('captured' in maybeManifest) {
      delete maybeManifest.captured;
      byteLen = encoder.encode(JSON.stringify(req)).byteLength;
    }
    if ('manifest_body' in maybeManifest && maybeManifest.manifest_body !== null) {
      maybeManifest.manifest_body = null;
      byteLen = encoder.encode(JSON.stringify(req)).byteLength;
    }
  }

  if (byteLen > FRAME_LIMITS.EXT_TO_HOST_MAX_BYTES) {
    throw new NativeRpcError({
      code: 'PAYLOAD_TOO_LARGE',
      message: `Outgoing Native Messaging frame (${byteLen} B) exceeds ${FRAME_LIMITS.EXT_TO_HOST_MAX_BYTES} B cap.`,
      retryable: false,
      details: {},
    });
  }
  return req;
}

export const CAPABILITIES = [
  'download.draft', 'download.confirm',
  'media.resolve.start', 'media.resolve.status', 'media.resolve.cancel', 'media.resolve.download',
  'media.task.status', 'media.task.reveal', 'media.resolve.updated', 'media.task.updated', 'settings.updated',
];

export class NativeClient {
  private capabilities = new Set<string>();
  supports(name: string) { return this.capabilities.has(name); }
  private eventHandler?: (event: NativeEvent) => void;
  onEvent(handler: (event: NativeEvent) => void) { this.eventHandler = handler; }

  resolveStart(payload: { url: string; headers?: HttpHeaders; captured?: unknown; force_refresh?: boolean; page_title?: string }): Promise<MediaResolution> {
    if (!this.supports('download.draft')) {
      const { url, headers, captured } = payload;
      return this.request('media.resolve.start', { url, headers, captured });
    }
    return this.request('media.resolve.start', payload);
  }
  resolveStatus(resolution_id: string): Promise<MediaResolution> {
    return this.request('media.resolve.status', { resolution_id });
  }
  resolveCancel(resolution_id: string): Promise<MediaResolution> {
    return this.request('media.resolve.cancel', { resolution_id });
  }
  resolveDownload(payload: ResolvedDownload): Promise<{ task_id: string; draft_id?: string }> {
    return this.request('media.resolve.download', this.supports('download.draft') ? { confirm: true, ...payload } : payload);
  }
  draftRetried(task_id: string, success: boolean) { return this.request('draft.retried', { task_id, success }); }
  taskStatus(task_id: string): Promise<TaskRow> {
    return this.request('media.task.status', { task_id });
  }
  taskReveal(task_id: string): Promise<{ id: string; launched: boolean }> {
    return this.request('media.task.reveal', { task_id });
  }

  private port: chrome.runtime.Port | null = null;
  private pending = new Map<string, PendingRpc>();
  private reconnectAttempt = 0;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private state: ConnectionState = {
    status: 'connecting',
    daemonVersion: null,
    bootId: null,
    rulesRev: 1,
    lastErrorCode: null,
    explicitlyQuit: false,
  };

  private onRulesSyncCb: ((rules: RulesSync) => void) | null = null;
  private onStateChangeCb: ((state: ConnectionState) => void) | null = null;

  getState(): ConnectionState {
    return { ...this.state };
  }

  isConnected(): boolean {
    return this.state.status === 'connected' && this.port !== null;
  }

  onRulesSync(cb: (rules: RulesSync) => void): void {
    this.onRulesSyncCb = cb;
  }

  onStateChange(cb: (state: ConnectionState) => void): void {
    this.onStateChangeCb = cb;
  }

  private updateState(patch: Partial<ConnectionState>): void {
    this.state = { ...this.state, ...patch };
    this.onStateChangeCb?.(this.getState());
  }

  private connecting?: Promise<WelcomePayload | null>;
  connect(userInitiated = false) {
    return this.connecting ??= this.open(userInitiated).finally(() => { this.connecting = undefined; });
  }

  private async open(userInitiated = false): Promise<WelcomePayload | null> {
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (userInitiated) {
      this.updateState({ explicitlyQuit: false });
    }

    // Reuse already-open Native Messaging port (e.g., if host previously replied { running: false }
    // before pdm-daemon.exe started) and ALWAYS apply the new WelcomePayload to connection state!
    if (this.port) {
      try {
        const welcome = await this.sendHello();
        this.applyWelcome(welcome);
        return welcome;
      } catch {
        this.disconnectPort();
      }
    }

    this.updateState({ status: 'connecting', lastErrorCode: null });

    try {
      const port = chrome.runtime.connectNative(NATIVE_HOST_NAME);
      this.port = port;
      port.onMessage.addListener((msg: unknown) => { if (this.port === port) this.handleMessage(msg); });
      port.onDisconnect.addListener(() => { if (this.port === port) this.handleDisconnect(); });
      const welcome = await this.sendHello();
      this.applyWelcome(welcome);
      return welcome;
    } catch (err) {
      const code = err instanceof NativeRpcError ? err.code : 'DAEMON_UNREACHABLE';
      if (this.state.status === 'connecting') {
        this.updateState({ status: 'daemon_offline', lastErrorCode: code });
      }
      this.scheduleReconnect();
      return null;
    }
  }

  private applyWelcome(welcome: WelcomePayload): void {
    this.capabilities = new Set(welcome.capabilities ?? []);
    if (welcome.running) {
      this.reconnectAttempt = 0;
      this.updateState({
        status: 'connected',
        daemonVersion: welcome.daemon_version,
        bootId: welcome.boot_id,
        rulesRev: welcome.rules?.rev ?? this.state.rulesRev,
        lastErrorCode: null,
        explicitlyQuit: false,
      });
      if (welcome.rules) {
        this.onRulesSyncCb?.(welcome.rules);
      }
    } else {
      this.updateState({
        status: 'daemon_offline',
        daemonVersion: welcome.daemon_version,
        bootId: null,
        lastErrorCode: 'DAEMON_UNREACHABLE',
      });
      // Keep polling with backoff so launching pdm-daemon.exe later auto-connects immediately
      this.scheduleReconnect();
    }
  }

  private disconnectPort(): void {
    if (this.port) {
      try {
        this.port.disconnect();
      } catch {
        // ignore
      }
      this.port = null;
    }
  }

  private handleDisconnect(): void {
    this.capabilities.clear();
    const rawErr = chrome.runtime.lastError?.message;
    const { status, code } = classifyDisconnectError(rawErr);
    this.port = null;

    for (const [id, entry] of this.pending.entries()) {
      clearTimeout(entry.timer);
      entry.reject(
        new NativeRpcError({
          code,
          message: rawErr ?? 'Native messaging port disconnected.',
          retryable: status === 'daemon_offline' || status === 'host_exited',
          details: {},
        })
      );
      this.pending.delete(id);
    }

    this.updateState({
      status,
      lastErrorCode: code,
    });

    if (status === 'daemon_offline' || status === 'host_exited') {
      this.scheduleReconnect();
    }
  }

  private scheduleReconnect(): void {
    if (this.reconnectTimer || this.state.explicitlyQuit) return;
    const delay = RECONNECT_BACKOFF_MS[Math.min(this.reconnectAttempt, RECONNECT_BACKOFF_MS.length - 1)];
    this.reconnectAttempt++;
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      void this.connect(false);
    }, delay);
  }

  private handleMessage(raw: unknown): void {
    if (!raw || typeof raw !== 'object') return;
    const msg = raw as { id?: string | null; type?: string; payload?: unknown };

    // Unsolicited server push (id === null)
    if (msg.id === null && msg.type === 'rules.sync' && msg.payload) {
      const sync = msg.payload as RulesSync;
      this.updateState({ rulesRev: sync.rev });
      this.onRulesSyncCb?.(sync);
      void this.ackRules(sync.rev).catch(() => {});
      return;
    }

    if (msg.id === null && msg.payload && (msg.type === 'draft.retry' || msg.type === 'draft.removed' || msg.type?.endsWith('.updated') && CAPABILITIES.includes(msg.type))) {
      this.eventHandler?.(raw as NativeEvent);
    }
    if (typeof msg.id !== 'string') return;
    const entry = this.pending.get(msg.id);
    if (!entry) return;
    clearTimeout(entry.timer);
    this.pending.delete(msg.id);

    if (msg.type === 'error') {
      const wireErr = (msg.payload ?? {
        code: 'UPSTREAM_ERROR',
        message: 'Unknown native host error',
        retryable: false,
        details: {},
      }) as WireError;
      if (wireErr.code === 'DAEMON_DRAINING') {
        this.updateState({ status: 'daemon_offline', explicitlyQuit: false, lastErrorCode: wireErr.code });
        this.scheduleReconnect();
      }
      entry.reject(new NativeRpcError(wireErr));
      return;
    }

    entry.resolve(msg.payload);
  }

  private async request<TType extends keyof typeof RPC_TIMEOUTS_MS, TPayload, TResult>(
    type: TType,
    payload: TPayload,
    idOverride?: string
  ): Promise<TResult> {
    if (!this.port) {
      throw new NativeRpcError({
        code: this.state.lastErrorCode ?? 'DAEMON_UNREACHABLE',
        message: 'PDM native host is not connected.',
        retryable: true,
        details: {},
      });
    }

    const id = idOverride ?? uuidv4();
    const frame = prepareOutgoingFrame({
      id,
      type,
      version: PROTOCOL_VERSION,
      payload,
    });
    const timeoutMs = RPC_TIMEOUTS_MS[type];

    return new Promise<TResult>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(
          new NativeRpcError({
            code: 'TIMEOUT',
            message: `RPC ${type} timed out after ${timeoutMs} ms`,
            retryable: true,
            details: {},
          })
        );
      }, timeoutMs);

      this.pending.set(id, {
        resolve: resolve as (v: unknown) => void,
        reject,
        timer,
        type,
      });

      try {
        this.port!.postMessage(frame);
      } catch (err) {
        clearTimeout(timer);
        this.pending.delete(id);
        reject(
          new NativeRpcError({
            code: 'DAEMON_UNREACHABLE',
            message: err instanceof Error ? err.message : 'Failed to postMessage to native host',
            retryable: true,
            details: {},
          })
        );
      }
    });
  }

  async sendHello(): Promise<WelcomePayload> {
    const profile_id = await getOrCreateProfileId();
    return this.request('hello', {
      profile_id,
      capabilities: CAPABILITIES,
      browser: detectBrowserKind(),
      extension_version: EXTENSION_VERSION,
    });
  }

  async ping(): Promise<WelcomePayload> {
    return this.request('ping', {});
  }

  async interceptDownload(capture: CapturePayload): Promise<DecisionPayload> {
    return this.request('intercept.download', capture);
  }

  async interceptCommit(capture_id: string): Promise<HandoffStatePayload> {
    return this.request('intercept.commit', { capture_id });
  }

  async interceptAbort(capture_id: string): Promise<HandoffStatePayload> {
    return this.request('intercept.abort', { capture_id });
  }

  async interceptStatus(capture_id: string): Promise<HandoffStatePayload> {
    return this.request('intercept.status', { capture_id });
  }

  async mediaProbe(payload: BrowserProbePayload): Promise<ProbeInfo> {
    return this.request('media.probe', payload);
  }

  async mediaDownload(payload: BrowserMediaPayload, idempotencyId?: string): Promise<{ task_id: string; draft_id?: string }> {
    return this.request('media.download', this.supports('download.draft') ? { confirm: true, ...payload } : payload, idempotencyId);
  }

  async downloadCreate(payload: DownloadCreatePayload, idempotencyId?: string): Promise<{ task_ids: string[]; draft_ids?: string[]; results?: Array<{ index: number; task_id?: string; draft_id?: string; filename?: string; error?: WireError }> }> {
    return this.request('download.create', this.supports('download.draft') ? { confirm: true, ...payload } : payload, idempotencyId);
  }

  async uiOpen(payload: UiOpenPayload): Promise<{ launched: boolean }> {
    return this.request('ui.open', payload);
  }

  async ackRules(rev: number): Promise<Record<string, never>> {
    return this.request('rules.ack', { rev });
  }
}
