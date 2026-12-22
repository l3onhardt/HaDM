// Dual-mode Daemon Client:
// 1. Inside Tauri v2: typed invoke() + ipc::Channel backed by Named Pipe HTTP/1.1+WS in src-tauri/
// 2. Standalone / Dev / Visual Preview: deterministic live MockDaemon simulating real work-stealing segments,
//    HLS/DASH media tracks, 429 rate-limited retry, 60-sample sparkline, and full REST/WS contracts.

import type {
  AppUpdateStatus,
  BrowserIntegrationStatus,
  Tool, ToolsStatus, MediaResolution, StartMediaResolutionRequest, CreateResolvedDownloadRequest,
  CreateMediaPayload,
  CreateTaskPayload,
  Health,
  HttpHeaders,
  ProbeInfo,
  Row,
  SecretPayload,
  Settings,
  SettingsView,
  SpeedPoint,
  Stats,
  TaskDetail,
  TorrentStats,
  WorkerInfo,
  WsEvent,
} from '../types/ipc';
import { ACTIVE_STATUSES } from '../types/ipc';
import { encodeSegmentMap, SEGMENT_MAP_BYTES, setBinValue } from './segmentMap';

import type { Rules, Preview, DestinationInput, DownloadDraft } from '../types/ipc';
import { fullPath, previewLocal, defaultRouting } from './destination';
export interface DaemonClient {
  getRules(): Promise<{rev: number; value: Rules}>;
  putRules(payload: Rules, rev: number): Promise<{rev: number; value: Rules}>;
  destination(payload: DestinationInput): Promise<Preview>;
  drafts(): Promise<DownloadDraft[]>;
  draft(id: string): Promise<DownloadDraft>;
  confirmDraft(id: string, payload: Partial<DownloadDraft> & { start: boolean; skip?: boolean; speed_limit_bps?: number }): Promise<Row>;
  cancelDraft(id: string, browser?: boolean): Promise<void>;
  readonly isMock: boolean;
  pickDirectory(initialDir: string | null): Promise<string | null>;
  pickExecutable(tool: Tool): Promise<string | null>;
  startMediaResolution(payload: StartMediaResolutionRequest): Promise<MediaResolution>;
  getMediaResolution(id: string): Promise<MediaResolution>;
  cancelMediaResolution(id: string): Promise<MediaResolution>;
  createResolvedDownload(payload: CreateResolvedDownloadRequest): Promise<Row>;
  getUpdateStatus(): Promise<AppUpdateStatus>;
  checkForUpdates(): Promise<AppUpdateStatus>;
  downloadUpdate(): Promise<AppUpdateStatus>;
  installUpdate(): Promise<AppUpdateStatus>;
  getToolsStatus(): Promise<ToolsStatus>;
  installTool(tool: string, rollback?: boolean): Promise<ToolsStatus>;
  getThumbnailDataUrl(id: string): Promise<string>;
  getHealth(): Promise<Health>;
  getStats(): Promise<Stats>;
  listTasks(): Promise<Row[]>;
  getTaskDetail(id: string): Promise<TaskDetail>;
  revealSensitive(id: string, fields: Array<'url' | 'headers'>): Promise<SecretPayload>;
  probe(url: string, torrentBase64?: string, headers?: HttpHeaders): Promise<ProbeInfo>;
  createTask(payload: CreateTaskPayload): Promise<Row>;
  createMediaTask(payload: CreateMediaPayload): Promise<Row>;
  pauseTask(id: string, rev: number): Promise<Row>;
  resumeTask(id: string, rev: number): Promise<Row>;
  retryTask(id: string, rev: number): Promise<Row>;
  refreshSource(id: string, rev: number, url: string, audioUrl?: string, confirmSampleResume?: boolean): Promise<Row>;
  cancelTask(id: string, rev: number): Promise<Row>;
  deleteTask(id: string, rev: number, deleteFile: boolean): Promise<void>;
  batchOp(op: 'pause_all' | 'resume_all' | 'clear_completed'): Promise<void>;
  openFile(id: string): Promise<void>;
  revealFile(id: string): Promise<void>;
  getSettings(): Promise<SettingsView>;
  patchSettings(patch: Partial<Settings>, rev: number): Promise<SettingsView>;
  getBrowserStatus(): Promise<BrowserIntegrationStatus | null>;
  repairBrowserIntegration(): Promise<BrowserIntegrationStatus | null>;
  updateTorrentFiles(id: string, rev: number, selected: boolean[], sequential?: boolean): Promise<TaskDetail | null>;
  shutdownDaemon(): Promise<void>;
  subscribe(onEvent: (ev: WsEvent) => void): () => void;
  updateSubscription(params: { rows: string[]; maps: string[]; inspect: string | null; hz: number }): void;
}

export function isTauriRuntime(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

// ============================================================================
// Rich Realistic MockDaemon (for offline dev, Playwright tests, & visual audit)
// ============================================================================

interface MockTaskState {
  row: Row;
  displayUrl: string;
  realUrl: string;
  finalPath: string;
  mime: string;
  resumable: boolean;
  maxConnections: number;
  speedLimitBps: number | null;
  headerNames: string[];
  hasSecrets: boolean;
  workers: WorkerInfo[];
  bins: Uint8Array; // 128 bins (0..15)
  history: SpeedPoint[];
  media: TaskDetail['media'];
  torrent?: TorrentStats | null;
  muxer?: string | null;
}

function makeSegmentedBins(ranges: Array<[number, number, number]>): Uint8Array {
  const bins = new Uint8Array(128);
  for (const [start, end, val] of ranges) {
    for (let i = Math.max(0, start); i < Math.min(128, end); i++) {
      bins[i] = val;
    }
  }
  return bins;
}

function encodeMockMap(bins: Uint8Array, workers: WorkerInfo[], totalBytes: number): string {
  const buf = new Uint8Array(SEGMENT_MAP_BYTES);
  for (let i = 0; i < 128; i++) setBinValue(buf, i, bins[i]);
  buf.fill(255, 64, 96);
  if (totalBytes > 0) {
    for (const w of workers) {
      if (w.slot >= 0 && w.slot < 32) {
        buf[64 + w.slot] = Math.min(254, Math.max(0, Math.floor((w.cursor_byte / totalBytes) * 254)));
      }
    }
  }
  return encodeSegmentMap(buf);
}

function seedHistory(baseBps: number, now: number): SpeedPoint[] {
  const pts: SpeedPoint[] = [];
  for (let i = 59; i >= 0; i--) {
    const wave =
      Math.sin(i * 0.24) * 0.14 +
      Math.cos(i * 0.53) * 0.08 +
      (i < 12 ? 0.06 : 0);
    pts.push({
      at_ms: now - i * 1000,
      speed_Bps: Math.max(0, Math.round(baseBps * (1 + wave))),
    });
  }
  return pts;
}

class MockDaemonClient implements DaemonClient {
  readonly isMock = true;
  private tasks = new Map<string, MockTaskState>();
  private listeners = new Set<(ev: WsEvent) => void>();
  private inspectedId: string | null = null;
  private settingsRev = 1;
  private rules = { rev: 1, value: { categories: [], hosts: [], interception: {}, schedules: [] } as Rules };
  async getRules() { return structuredClone(this.rules); }
  async putRules(value: Rules, rev: number) {
    if (rev !== this.rules.rev) throw new Error('REVISION_CONFLICT');
    this.rules = { value, rev: rev + 1 };
    return this.getRules();
  }
  async destination(payload: DestinationInput) { return previewLocal(payload, this.settings, this.rules.value); }
  private pending = new Map<string, DownloadDraft>();
  async drafts() { return [...this.pending.values()]; }
  async draft(id: string) {
    const d = this.pending.get(id);
    if (!d) throw new Error('NOT_FOUND');
    return d;
  }
  async confirmDraft(id: string, payload: Partial<DownloadDraft> & { start: boolean; skip?: boolean }) {
    const draft = { ...await this.draft(id), ...payload };
    const row = await this.addMockTask({ source: { type: 'http', url: 'https://' + draft.host }, filename: draft.filename,
      category: draft.category, directory: draft.directory, start: payload.start, is_media: draft.is_media });
    if (payload.skip) await this.patchSettings({ confirm_downloads: false });
    this.pending.delete(id);
    return row;
  }
  async cancelDraft(id: string) { this.pending.delete(id); }
  private settings: Settings = {
    category_routing: defaultRouting, confirm_downloads: true, notify_on_complete: true,
    auto_check_updates: true,
    locale: 'zh-CN',
    clipboard_mode: 'smart',
    media_preferences: { quality_preset: 'smart', max_height: null, prefer_hdr: false, prefer_fps60: true, default_container: 'original', auto_download_preferred: false },
    tool_paths: { yt_dlp_path: null, ffmpeg_path: null, ffprobe_path: null, deno_path: null, node_path: null },
    default_dir: 'C:\\Users\\User\\Downloads',
    max_tasks: 4,
    strict_http_resume: false,
    max_peers_per_torrent: 60,
    max_connections: 8,
    speed_limit_Bps: null,
    limit_enabled: false,
    proxy: null,
    theme: 'system',
    tray: true,
    close_to_tray: true,
    ffmpeg_path: 'ffmpeg',
    http3_enabled: true,
    tls_profile: 'native',
    launch_at_startup: false,
  };
  private browserStatus: BrowserIntegrationStatus = {
    fixed_extension_id: 'ggajagfongigbcheckdcldgcbbffgenc',
    crx_present: false,
    native_host_present: true,
    protocol_registered: true,
    launch_at_startup: false,
    discovered_extension_ids: ['ggajagfongigbcheckdcldgcbbffgenc'],
    browsers: [
      { id: 'chrome', name: 'Google Chrome', installed: true, native_host_registered: true, extension_registered: true, detected_extension_ids: ['ggajagfongigbcheckdcldgcbbffgenc'] },
      { id: 'edge', name: 'Microsoft Edge', installed: true, native_host_registered: true, extension_registered: true, detected_extension_ids: ['ggajagfongigbcheckdcldgcbbffgenc'] },
      { id: 'brave', name: 'Brave Browser', installed: true, native_host_registered: true, extension_registered: true, detected_extension_ids: [] },
      { id: 'vivaldi', name: 'Vivaldi', installed: false, native_host_registered: false, extension_registered: false, detected_extension_ids: [] },
      { id: 'opera', name: 'Opera', installed: false, native_host_registered: false, extension_registered: false, detected_extension_ids: [] },
    ],
  };
  private timer: number | null = null;
  private globalHistory: SpeedPoint[] = [];

  constructor() {
    this.seedInitialTasks();
  }

  private sessions = new Map<string, { url: string; state: MediaResolution }>();
  private tools: ToolsStatus = {
    yt_dlp: { name: 'yt-dlp', available: true, version: '2026.01', path: null },
    ffmpeg: { name: 'FFmpeg', available: true, version: '7.1', path: null },
    ffprobe: { name: 'FFprobe', available: true, version: '7.1', path: null },
    js_runtime: { name: 'Node', available: false, version: null, path: null },
    youtube_ready: false, ejs_available: true,
  };

  async pickDirectory(initialDir: string | null) { return window.prompt('📂', initialDir ?? ''); }
  async pickExecutable(tool: Tool) { return window.prompt(tool + '.exe'); }
  async getThumbnailDataUrl(id: string) {
    if (id !== 'lake') throw new Error('THUMBNAIL_UNAVAILABLE');
    const poster = '<svg xmlns="http://www.w3.org/2000/svg" width="320" height="180">' +
      '<defs><linearGradient id="sky" x2="0" y2="1"><stop stop-color="#689ede"/><stop offset="1" stop-color="#ffe5bb"/></linearGradient></defs>' +
      '<rect width="320" height="180" fill="url(#sky)"/><circle cx="208" cy="79" r="29" fill="#fff2cb"/>' +
      '<path fill="#537aa4" d="M0 82L58 65L93 78L141 27L202 99L261 60L320 90V180H0Z"/>' +
      '<path fill="#eff5ff" d="M104 66L141 27L171 63L146 51L135 61L130 54Z"/>' +
      '<path fill="#284f71" d="M0 63L106 109L184 117L320 74V180H0Z"/>' +
      '<path fill="#7bc4d8" d="M0 123H320V180H0Z"/><path fill="#174461" d="M0 102L115 127L31 138L180 180H0ZM320 115L238 139L320 150Z"/></svg>';
    return 'data:image/svg+xml;base64,' + btoa(poster);
  }
  private update: AppUpdateStatus = {
    state: 'idle', current_version: '1.2.0', downloaded_bytes: 0, install_mode: 'portable', auto_check: true,
  };
  private publishUpdate(patch: Partial<AppUpdateStatus>) {
    this.update = { ...this.update, ...patch };
    this.emit({ type: 'update.status', payload: this.update });
    return this.update;
  }
  async getUpdateStatus() { return this.update; }
  async checkForUpdates() {
    this.publishUpdate({ state: 'checking', downloaded_bytes: 0 });
    await new Promise(resolve => setTimeout(resolve, 300));
    return this.publishUpdate({
      state: 'available', latest_version: '1.2.0', release_name: 'HaDM v1.2.0', checked_at_ms: Date.now(),
      release_notes: 'HaDM v1.2.0\nHTTP/3 · BitTorrent · WebSocket',
      release_url: 'https://github.com/l3onhardt/HaDM/releases/tag/v1.2.0',
      asset_name: 'HaDM-v1.2.0-win64.zip', asset_size: 24000000, total_bytes: 24000000, sha256: 'ab'.repeat(32),
    });
  }
  async downloadUpdate() {
    if (this.update.state !== 'available') throw new Error('UPDATE_NOT_AVAILABLE');
    let tick = 0;
    const timer = setInterval(() => {
      tick++;
      this.publishUpdate({ state: tick === 10 ? 'ready' : 'downloading', downloaded_bytes: tick * 2400000 });
      if (tick === 10) clearInterval(timer);
    }, 160);
    return this.publishUpdate({ state: 'downloading' });
  }
  async installUpdate() {
    if (this.update.state !== 'ready') throw new Error('UPDATE_NOT_AVAILABLE');
    return this.publishUpdate({ state: 'installing' });
  }

  async getToolsStatus() { return this.tools; }
  async installTool(tool: string, rollback = false) {
    await new Promise(resolve => window.setTimeout(resolve, 600));
    const next = { ...this.tools };
    if (tool === 'deno' || tool === 'node') {
      next.js_runtime = { name: tool, available: !rollback, version: rollback ? null : '2.4', path: null };
    } else if (tool === 'yt-dlp') {
      next.yt_dlp = { ...next.yt_dlp, available: true, version: rollback ? '2026.01' : '2026.02' };
      next.ejs_available = true;
    } else if (tool === 'ffmpeg') {
      const version = rollback ? '7.1' : '8.0';
      next.ffmpeg = { ...next.ffmpeg, available: true, version };
      next.ffprobe = { ...next.ffprobe, available: true, version };
    } else throw new Error('TOOL_UNAVAILABLE');
    next.youtube_ready = next.js_runtime.available && next.ejs_available && next.yt_dlp.available;
    this.tools = next;
    this.emit({ type: 'tools.updated', payload: next });
    return next;
  }

  async startMediaResolution({ url }: StartMediaResolutionRequest) {
    const id = crypto.randomUUID();
    const state: MediaResolution = { resolution_id: id, revision: 1, status: 'resolving', error: null, plan: null };
    const session = { url, state };
    this.sessions.set(id, session);
    window.setTimeout(() => {
      if (!this.sessions.has(id)) return;
      const site = new URL(url).hostname;
      session.state = {
        ...state, revision: 2, status: 'ready',
        plan: {
          identity: { provider: site, id, part: null }, subtitles: [],
          metadata: { title: 'Alpine Lakes', duration_ms: 305000, thumbnail_id: 'lake', uploader: null, site_name: site },
          variants: [2160, 1080, 720, 0].map((height, index) => ({
            id: 'v' + index, quality_label: height ? height + 'P' : 'AAC', width: null, height,
            fps: height ? 60 : null, hdr: false, codec: height ? 'AVC' : 'AAC', container: height ? 'mp4' : 'm4a',
            estimated_bytes: [1800, 620, 280, 18][index] * 1e6, is_exact_size: false, has_audio: !height,
            audio_only: !height, audio_ids: height ? ['a1'] : [], delivery_plan: height ? 'paired' : 'progressive', format_selector: '',
          })),
          audio_tracks: [{ id: 'a1', language: 'en', codec: 'AAC', container: 'm4a', bitrate_bps: 192000, estimated_bytes: 18000000 }],
        },
      };
      this.emit({ type: 'media.resolve.updated', payload: session.state });
    }, 450);
    return state;
  }
  async getMediaResolution(id: string) {
    const session = this.sessions.get(id);
    if (!session) throw new Error('RESOLUTION_EXPIRED');
    return session.state;
  }
  async cancelMediaResolution(id: string): Promise<MediaResolution> {
    const state = await this.getMediaResolution(id);
    this.sessions.delete(id);
    return { ...state, revision: state.revision + 1, status: 'canceled' };
  }
  async createResolvedDownload(payload: CreateResolvedDownloadRequest) {
    const session = this.sessions.get(payload.resolution_id);
    const variant = session?.state.plan?.variants.find(v => v.id === payload.variant_id);
    if (!session || session.state.revision !== payload.revision || !variant) throw new Error('INVALID_TRACK_SELECTION');
    const row = await this.addMockTask({
      source: { type: 'http', url: session.url }, is_media: true, category: variant.audio_only ? 'audio' : 'video',
      directory: payload.directory, filename: payload.filename || session.state.plan?.metadata.title + '.' + variant.container,
      start: payload.start,
    });
    const task = this.tasks.get(row.id)!;
    task.row.quality_label = variant.quality_label;
    task.row.thumbnail_id = session.state.plan?.metadata.thumbnail_id ?? null;
    task.row.rev++;
    this.emit({ type: 'task.updated', payload: { ...task.row } });
    return { ...task.row };
  }

  private seedInitialTasks() {
    const now = Date.now();
    const total1 = 4_200_000_000;
    const workers1: WorkerInfo[] = [
      { slot: 0, host: 'releases.ubuntu.com', protocol: 'h3', rtt_ms: 14, ewma_Bps: 14_200_000, start_byte: 0, end_excl: 525_000_000, cursor_byte: 392_000_000, track_id: null, ordinal: null },
      { slot: 1, host: 'releases.ubuntu.com', protocol: 'h3', rtt_ms: 16, ewma_Bps: 12_800_000, start_byte: 525_000_000, end_excl: 1_050_000_000, cursor_byte: 840_000_000, track_id: null, ordinal: null },
      { slot: 2, host: 'releases.ubuntu.com', protocol: 'h3', rtt_ms: 15, ewma_Bps: 13_400_000, start_byte: 1_050_000_000, end_excl: 1_575_000_000, cursor_byte: 1_410_000_000, track_id: null, ordinal: null },
      { slot: 3, host: 'releases.ubuntu.com', protocol: 'h2', rtt_ms: 21, ewma_Bps: 11_100_000, start_byte: 1_575_000_000, end_excl: 2_100_000_000, cursor_byte: 1_850_000_000, track_id: null, ordinal: null },
      { slot: 4, host: 'releases.ubuntu.com', protocol: 'h3', rtt_ms: 14, ewma_Bps: 13_900_000, start_byte: 2_100_000_000, end_excl: 2_625_000_000, cursor_byte: 2_430_000_000, track_id: null, ordinal: null },
      { slot: 5, host: 'releases.ubuntu.com', protocol: 'h2', rtt_ms: 19, ewma_Bps: 10_600_000, start_byte: 2_625_000_000, end_excl: 3_150_000_000, cursor_byte: 2_890_000_000, track_id: null, ordinal: null },
      { slot: 6, host: 'releases.ubuntu.com', protocol: 'h3', rtt_ms: 15, ewma_Bps: 12_400_000, start_byte: 3_150_000_000, end_excl: 3_675_000_000, cursor_byte: 3_420_000_000, track_id: null, ordinal: null },
      { slot: 7, host: 'releases.ubuntu.com', protocol: 'h3', rtt_ms: 17, ewma_Bps: 11_800_000, start_byte: 3_675_000_000, end_excl: 4_200_000_000, cursor_byte: 3_910_000_000, track_id: null, ordinal: null },
    ];
    const bins1 = makeSegmentedBins([
      [0, 12, 15], [12, 13, 8],
      [16, 26, 15], [26, 27, 10],
      [32, 43, 15], [43, 44, 6],
      [48, 56, 15], [56, 57, 11],
      [64, 74, 15], [74, 75, 9],
      [80, 88, 15], [88, 89, 7],
      [96, 104, 15], [104, 105, 12],
      [112, 119, 15], [119, 120, 9],
    ]);
    this.tasks.set('0195a001-0000-7000-8000-000000000001', {
      row: {
        thumbnail_id: null, quality_label: null,
        id: '0195a001-0000-7000-8000-000000000001',
        rev: 14,
        kind: 'http',
        is_media: false,
        status: 'running',
        category: 'software',
        filename: 'ubuntu-24.04.2-desktop-amd64-workstation.iso',
        host: 'releases.ubuntu.com',
        done_bytes: 2_394_000_000,
        total_bytes: total1,
        speed_Bps: 100_200_000,
        eta_ms: 18_000,
        fraction_ppm: 570_000,
        protocol: 'h3',
        active_connections: 8,
        priority: 5,
        created_ms: now - 90_000,
        updated_ms: now - 400,
        completed_ms: null,
        error: null,
      },
      displayUrl: 'https://releases.ubuntu.com/24.04.2/ubuntu-24.04.2-desktop-amd64-workstation.iso',
      realUrl: 'https://releases.ubuntu.com/24.04.2/ubuntu-24.04.2-desktop-amd64-workstation.iso?mirror=cf-edge',
      finalPath: 'C:\\Users\\User\\Downloads\\Software\\ubuntu-24.04.2-desktop-amd64-workstation.iso',
      mime: 'application/x-iso9660-image',
      resumable: true,
      maxConnections: 8,
      speedLimitBps: null,
      headerNames: ['user-agent', 'accept', 'accept-language', 'referer'],
      hasSecrets: true,
      workers: workers1,
      bins: bins1,
      history: seedHistory(100_200_000, now),
      media: null,
    });

    // 2. 4K HLS Stream (Active, Media Purple micro-badge)
    const total2 = 2_140_000_000;
    const workers2: WorkerInfo[] = [
      { slot: 0, host: 'cdn.vimeo-edge.net', protocol: 'h2', rtt_ms: 24, ewma_Bps: 16_400_000, start_byte: 0, end_excl: 713_000_000, cursor_byte: 590_000_000, track_id: 'v2160', ordinal: 142 },
      { slot: 1, host: 'cdn.vimeo-edge.net', protocol: 'h2', rtt_ms: 27, ewma_Bps: 14_800_000, start_byte: 713_000_000, end_excl: 1_426_000_000, cursor_byte: 1_190_000_000, track_id: 'v2160', ordinal: 288 },
      { slot: 2, host: 'cdn.vimeo-edge.net', protocol: 'h2', rtt_ms: 22, ewma_Bps: 12_100_000, start_byte: 1_426_000_000, end_excl: 2_140_000_000, cursor_byte: 1_610_000_000, track_id: 'a1', ordinal: 390 },
    ];
    const bins2 = makeSegmentedBins([
      [0, 35, 15], [35, 36, 9],
      [42, 71, 15], [71, 72, 12],
      [85, 96, 15], [96, 97, 7],
    ]);
    this.tasks.set('0195a001-0000-7000-8000-000000000002', {
      row: {
        thumbnail_id: 'lake', quality_label: '4K 60 HDR',
        id: '0195a001-0000-7000-8000-000000000002',
        rev: 9,
        kind: 'media_hls',
        is_media: true,
        status: 'running',
        category: 'video',
        filename: 'Alpine Lakes — 4K 60fps HDR Remaster.mp4',
        host: 'cdn.vimeo-edge.net',
        done_bytes: 1_369_600_000,
        total_bytes: total2,
        speed_Bps: 43_300_000,
        eta_ms: 17_800,
        fraction_ppm: 640_000,
        protocol: 'h2',
        active_connections: 6,
        priority: 0,
        created_ms: now - 160_000,
        updated_ms: now - 200,
        completed_ms: null,
        error: null,
      },
      displayUrl: 'https://cdn.vimeo-edge.net/hls/99412/master.m3u8',
      realUrl: 'https://cdn.vimeo-edge.net/hls/99412/master.m3u8?token=redacted_signed_token_99412',
      finalPath: 'C:\\Users\\User\\Downloads\\Video\\Alpine Lakes — 4K 60fps HDR Remaster.mp4',
      mime: 'application/vnd.apple.mpegurl',
      resumable: true,
      maxConnections: 6,
      speedLimitBps: null,
      headerNames: ['user-agent', 'referer', 'origin', 'cookie'],
      hasSecrets: true,
      workers: workers2,
      bins: bins2,
      history: seedHistory(43_300_000, now),
      media: {
        manifest: {
          protocol: 'hls',
          is_live: false,
          duration_ms: 634_000,
          fingerprint: 'a'.repeat(64),
          tracks: [
            { id: 'v2160', role: 'video', codec: 'avc1.640033', language: null, label: '4K 60fps', hdr: true, width: 3840, height: 2160, fps_milli: 60000, bitrate_bps: 18_500_000, estimated_bytes: 2_040_000_000, encryption: 'aes128', drm_scheme: null, segment_count: 317 },
            { id: 'a1', role: 'audio', codec: 'mp4a.40.2', language: 'en', label: 'English Stereo', hdr: false, width: null, height: null, fps_milli: null, bitrate_bps: 256_000, estimated_bytes: 100_000_000, encryption: 'aes128', drm_scheme: null, segment_count: 317 },
          ],
          variants: [
            { id: 'v1', primary_id: 'v2160', audio_ids: ['a1'], containers: ['mp4', 'mkv'], estimated_bytes: 2_140_000_000 },
          ],
        },
        selection: { fingerprint: 'a'.repeat(64), variant_id: 'v1', primary_id: 'v2160', audio_id: 'a1', container: 'mp4' },
        counts: [
          { track_id: 'v2160', completed: 204, total: 317 },
          { track_id: 'a1', completed: 219, total: 317 },
        ],
      },
    });

    // 3. DASH Stream currently Muxing (Lossless copy purple bar)
    this.tasks.set('0195a001-0000-7000-8000-000000000003', {
      row: {
        thumbnail_id: null, quality_label: null,
        id: '0195a001-0000-7000-8000-000000000003',
        rev: 12,
        kind: 'media_dash',
        is_media: true,
        status: 'muxing',
        category: 'video',
        filename: 'Apple WWDC Keynote — Spatial Design Session.mkv',
        host: 'events-delivery.cdn.net',
        done_bytes: 892_000_000,
        total_bytes: 892_000_000,
        speed_Bps: 0,
        eta_ms: 4_000,
        fraction_ppm: 740_000,
        protocol: 'h2',
        active_connections: 0,
        priority: 0,
        created_ms: now - 240_000,
        updated_ms: now - 300,
        completed_ms: null,
        error: null,
      },
      displayUrl: 'https://events-delivery.cdn.net/dash/session-204.mpd',
      realUrl: 'https://events-delivery.cdn.net/dash/session-204.mpd',
      finalPath: 'C:\\Users\\User\\Downloads\\Video\\Apple WWDC Keynote — Spatial Design Session.mkv',
      mime: 'application/dash+xml',
      resumable: true,
      maxConnections: 8,
      speedLimitBps: null,
      headerNames: ['user-agent', 'referer'],
      hasSecrets: false,
      workers: [],
      bins: makeSegmentedBins([[0, 128, 15]]),
      history: seedHistory(0, now),
      media: {
        manifest: {
          protocol: 'dash',
          is_live: false,
          duration_ms: 2_120_000,
          fingerprint: 'b'.repeat(64),
          tracks: [
            { id: 'v1080', role: 'video', codec: 'vp09.00.41.08', language: null, label: '1080p60 VP9', hdr: false, width: 1920, height: 1080, fps_milli: 60000, bitrate_bps: 4_800_000, estimated_bytes: 812_000_000, encryption: 'none', drm_scheme: null, segment_count: 424 },
            { id: 'a1', role: 'audio', codec: 'opus', language: 'en', label: 'English Opus', hdr: false, width: null, height: null, fps_milli: null, bitrate_bps: 160_000, estimated_bytes: 80_000_000, encryption: 'none', drm_scheme: null, segment_count: 424 },
          ],
          variants: [{ id: 'v1', primary_id: 'v1080', audio_ids: ['a1'], containers: ['mkv', 'webm'], estimated_bytes: 892_000_000 }],
        },
        selection: { fingerprint: 'b'.repeat(64), variant_id: 'v1', primary_id: 'v1080', audio_id: 'a1', container: 'mkv' },
        counts: [
          { track_id: 'v1080', completed: 424, total: 424 },
          { track_id: 'a1', completed: 424, total: 424 },
        ],
      },
    });

    // 4. Rate-Limited (429 Backoff) during running
    const total4 = 1_840_000_000;
    const workers4: WorkerInfo[] = [
      { slot: 0, host: 'objects.githubusercontent.com', protocol: 'h2', rtt_ms: 68, ewma_Bps: 4_100_000, start_byte: 0, end_excl: 920_000_000, cursor_byte: 515_000_000, track_id: null, ordinal: null },
      { slot: 1, host: 'objects.githubusercontent.com', protocol: 'h2', rtt_ms: 92, ewma_Bps: 2_300_000, start_byte: 920_000_000, end_excl: 1_840_000_000, cursor_byte: 1_040_000_000, track_id: null, ordinal: null },
    ];
    this.tasks.set('0195a001-0000-7000-8000-000000000004', {
      row: {
        thumbnail_id: null, quality_label: null,
        id: '0195a001-0000-7000-8000-000000000004',
        rev: 8,
        kind: 'http',
        is_media: false,
        status: 'running',
        category: 'archives',
        filename: 'llvm-20.1.0-windows-x86_64-msvc-symbols.tar.zst',
        host: 'objects.githubusercontent.com',
        done_bytes: 635_000_000,
        total_bytes: total4,
        speed_Bps: 6_400_000,
        eta_ms: 188_000,
        fraction_ppm: 345_000,
        protocol: 'h2',
        active_connections: 2,
        priority: 0,
        created_ms: now - 310_000,
        updated_ms: now - 1000,
        completed_ms: null,
        error: {
          code: 'RATE_LIMITED',
          message: 'Origin returned HTTP 429 Too Many Requests; OriginGovernor AIMD scaled back.',
          retryable: true,
          details: { upstream_status: 429, retry_after_ms: 12_000 },
        },
      },
      displayUrl: 'https://objects.githubusercontent.com/releases/llvm-20.1.0-windows-x86_64-msvc-symbols.tar.zst',
      realUrl: 'https://objects.githubusercontent.com/releases/llvm-20.1.0-windows-x86_64-msvc-symbols.tar.zst',
      finalPath: 'C:\\Users\\User\\Downloads\\Archives\\llvm-20.1.0-windows-x86_64-msvc-symbols.tar.zst',
      mime: 'application/zstd',
      resumable: true,
      maxConnections: 4,
      speedLimitBps: 20_000_000,
      headerNames: ['user-agent', 'accept'],
      hasSecrets: false,
      workers: workers4,
      bins: makeSegmentedBins([[0, 36, 15], [36, 37, 5], [64, 72, 15], [72, 73, 8]]),
      history: seedHistory(6_400_000, now),
      media: null,
    });

    // 5. Paused archive preserving durable chunks
    this.tasks.set('0195a001-0000-7000-8000-000000000005', {
      row: {
        thumbnail_id: null, quality_label: null,
        id: '0195a001-0000-7000-8000-000000000005',
        rev: 6,
        kind: 'http',
        is_media: false,
        status: 'paused',
        category: 'archives',
        filename: 'UnrealEngine-5.5.2-StarterContent-Assets.7z',
        host: 'cdn.epicgames.dev',
        done_bytes: 3_120_000_000,
        total_bytes: 6_400_000_000,
        speed_Bps: 0,
        eta_ms: null,
        fraction_ppm: 487_500,
        protocol: 'h2',
        active_connections: 0,
        priority: 0,
        created_ms: now - 900_000,
        updated_ms: now - 420_000,
        completed_ms: null,
        error: null,
      },
      displayUrl: 'https://cdn.epicgames.dev/assets/UnrealEngine-5.5.2-StarterContent-Assets.7z',
      realUrl: 'https://cdn.epicgames.dev/assets/UnrealEngine-5.5.2-StarterContent-Assets.7z',
      finalPath: 'C:\\Users\\User\\Downloads\\Archives\\UnrealEngine-5.5.2-StarterContent-Assets.7z',
      mime: 'application/x-7z-compressed',
      resumable: true,
      maxConnections: 8,
      speedLimitBps: null,
      headerNames: ['user-agent'],
      hasSecrets: false,
      workers: [],
      bins: makeSegmentedBins([[0, 20, 15], [32, 48, 15], [64, 80, 15], [96, 108, 15]]),
      history: seedHistory(0, now),
      media: null,
    });

    // 6. Completed Rust toolchain (clean green check, credentials scrubbed)
    this.tasks.set('0195a001-0000-7000-8000-000000000006', {
      row: {
        thumbnail_id: null, quality_label: null,
        id: '0195a001-0000-7000-8000-000000000006',
        rev: 18,
        kind: 'http',
        is_media: false,
        status: 'completed',
        category: 'software',
        filename: 'rust-1.96.0-x86_64-pc-windows-msvc.msi',
        host: 'static.rust-lang.org',
        done_bytes: 284_000_000,
        total_bytes: 284_000_000,
        speed_Bps: 0,
        eta_ms: null,
        fraction_ppm: 1_000_000,
        protocol: 'h3',
        active_connections: 0,
        priority: 0,
        created_ms: now - 1_200_000,
        updated_ms: now - 180_000,
        completed_ms: now - 180_000,
        error: null,
      },
      displayUrl: 'https://static.rust-lang.org/dist/rust-1.96.0-x86_64-pc-windows-msvc.msi',
      realUrl: 'https://static.rust-lang.org/dist/rust-1.96.0-x86_64-pc-windows-msvc.msi',
      finalPath: 'C:\\Users\\User\\Downloads\\Software\\rust-1.96.0-x86_64-pc-windows-msvc.msi',
      mime: 'application/x-msi',
      resumable: true,
      maxConnections: 8,
      speedLimitBps: null,
      headerNames: ['user-agent'],
      hasSecrets: false,
      workers: [],
      bins: makeSegmentedBins([[0, 128, 15]]),
      history: seedHistory(0, now),
      media: null,
    });

    // 7. Completed Audio Album FLAC
    this.tasks.set('0195a001-0000-7000-8000-000000000007', {
      row: {
        thumbnail_id: null, quality_label: null,
        id: '0195a001-0000-7000-8000-000000000007',
        rev: 10,
        kind: 'http',
        is_media: true,
        status: 'completed',
        category: 'audio',
        filename: 'Daft Punk — Random Access Memories (24-bit Master).m4a',
        host: 'audio.lossless-vault.io',
        done_bytes: 146_000_000,
        total_bytes: 146_000_000,
        speed_Bps: 0,
        eta_ms: null,
        fraction_ppm: 1_000_000,
        protocol: 'h2',
        active_connections: 0,
        priority: 0,
        created_ms: now - 3_600_000,
        updated_ms: now - 3_400_000,
        completed_ms: now - 3_400_000,
        error: null,
      },
      displayUrl: 'https://audio.lossless-vault.io/tracks/ram-24bit.m4a',
      realUrl: 'https://audio.lossless-vault.io/tracks/ram-24bit.m4a',
      finalPath: 'C:\\Users\\User\\Downloads\\Audio\\Daft Punk — Random Access Memories (24-bit Master).m4a',
      mime: 'audio/mp4',
      resumable: true,
      maxConnections: 4,
      speedLimitBps: null,
      headerNames: ['user-agent'],
      hasSecrets: false,
      workers: [],
      bins: makeSegmentedBins([[0, 128, 15]]),
      history: seedHistory(0, now),
      media: null,
    });

    // 8. Failed Auth Expired (preserves verified chunks, offers Refresh Link)
    this.tasks.set('0195a001-0000-7000-8000-000000000008', {
      row: {
        thumbnail_id: null, quality_label: null,
        id: '0195a001-0000-7000-8000-000000000008',
        rev: 5,
        kind: 'http',
        is_media: false,
        status: 'failed',
        category: 'documents',
        filename: 'ISO-IEC-23009-1-MPEG-DASH-Specification-2026.pdf',
        host: 'portal.standards-archive.org',
        done_bytes: 34_200_000,
        total_bytes: 82_000_000,
        speed_Bps: 0,
        eta_ms: null,
        fraction_ppm: 417_000,
        protocol: 'h2',
        active_connections: 0,
        priority: 0,
        created_ms: now - 7_200_000,
        updated_ms: now - 6_900_000,
        completed_ms: null,
        error: {
          code: 'AUTH_EXPIRED',
          message: 'Signed download token expired (HTTP 403). Use Refresh Link to resume without losing 34.2 MB.',
          retryable: false,
          details: { upstream_status: 403 },
        },
      },
      displayUrl: 'https://portal.standards-archive.org/docs/ISO-IEC-23009-1.pdf',
      realUrl: 'https://portal.standards-archive.org/docs/ISO-IEC-23009-1.pdf?exp=expired',
      finalPath: 'C:\\Users\\User\\Downloads\\Documents\\ISO-IEC-23009-1-MPEG-DASH-Specification-2026.pdf',
      mime: 'application/pdf',
      resumable: true,
      maxConnections: 4,
      speedLimitBps: null,
      headerNames: ['user-agent', 'cookie', 'referer'],
      hasSecrets: true,
      workers: [],
      bins: makeSegmentedBins([[0, 53, 15]]),
      history: seedHistory(0, now),
      media: null,
    });

    // 9. Active BitTorrent / Magnet task (Phase 4 unlocked, Teal piece map & multi-file checklist)
    const btId = '0195a001-0009-7000-8000-000000000009';
    const btStats: TorrentStats = {
      trackers_ok: 3, trackers_total: 4, dht_active: true,
      discovered_peers: 86, handshaked_peers: 34, active_downloading_peers: 12,
      known_availability_pct: 100, is_private: false, sequential: false,
      info_hash: 'a88fda5954e89178c372716a6a78b8180ed4dad3',
      peers_connected: 18,
      seeds_connected: 42,
      upload_speed_Bps: 4_800_000,
      uploaded_bytes: 612_000_000,
      share_ratio: 0.42,
      files: [
        { index: 0, path: 'Blender-4.3-OpenMovies/Charge-4K-HDR.mp4', length: 1_420_000_000, selected: true },
        { index: 1, path: 'Blender-4.3-OpenMovies/Wing-It-4K.mp4', length: 980_000_000, selected: true },
        { index: 2, path: 'Blender-4.3-OpenMovies/Production-Assets.zip', length: 640_000_000, selected: false },
        { index: 3, path: 'Blender-4.3-OpenMovies/README.txt', length: 12_400, selected: true },
      ],
    };
    this.tasks.set(btId, {
      row: {
        thumbnail_id: null, quality_label: null,
        id: btId,
        rev: 6,
        kind: 'bittorrent',
        is_media: false,
        status: 'running',
        category: 'video',
        filename: 'Blender-4.3-OpenMovies-Pack',
        host: 'bt · dht+tracker',
        done_bytes: 1_460_000_000,
        total_bytes: 2_400_012_400,
        speed_Bps: 38_400_000,
        eta_ms: 24_500,
        fraction_ppm: 608_330,
        protocol: 'bt',
        active_connections: 18,
        torrent: btStats,
        priority: 0,
        created_ms: now - 140_000,
        updated_ms: now,
        completed_ms: null,
        error: null,
      },
      displayUrl: 'magnet:?xt=urn:btih:a88fda5954e89178c372716a6a78b8180ed4dad3&dn=Blender-4.3-OpenMovies-Pack',
      realUrl: 'magnet:?xt=urn:btih:a88fda5954e89178c372716a6a78b8180ed4dad3&dn=Blender-4.3-OpenMovies-Pack',
      finalPath: 'C:\\Users\\User\\Downloads\\Video\\Blender-4.3-OpenMovies-Pack',
      mime: 'application/x-bittorrent',
      resumable: true,
      maxConnections: 32,
      speedLimitBps: null,
      headerNames: [],
      hasSecrets: false,
      workers: [],
      bins: makeSegmentedBins([
        [0, 22, 15],
        [24, 38, 15],
        [41, 44, 10],
        [52, 74, 15],
        [78, 86, 12],
        [94, 110, 15],
        [114, 119, 9],
      ]),
      history: seedHistory(38_400_000, now),
      media: null,
      torrent: btStats,
    });

    // Mark HLS/DASH mock tasks as using pure-Rust fMP4 fast remuxer
    for (const st of this.tasks.values()) {
      if (st.row.kind === 'http') {
        st.row.integrity_state = st.row.status === 'completed' ? 'hash_verified'
          : st.row.status === 'running' ? 'validator_matched' : 'unverified';
      }
      if (st.media) {
        st.muxer = 'rust_fmp4';
      }
    }

    this.globalHistory = seedHistory(149_900_000, now);
  }

  private computeStats(): Stats {
    const by_category = {
      documents: 0,
      video: 0,
      audio: 0,
      archives: 0,
      software: 0,
      images: 0,
      other: 0,
    };
    let active = 0;
    let queued = 0;
    let paused = 0;
    let completed = 0;
    let failed = 0;
    let media = 0;
    let torrents = 0;
    let down_Bps = 0;

    for (const { row } of this.tasks.values()) {
      by_category[row.category]++;
      if (row.status !== 'queued' && ACTIVE_STATUSES.has(row.status)) active++;
      if (row.status === 'queued') queued++;
      if (row.status === 'paused') paused++;
      if (row.status === 'completed') completed++;
      if (row.status === 'failed') failed++;
      if (row.is_media) media++;
      if (row.kind === 'bittorrent') torrents++;
      if (row.status === 'running') down_Bps += row.speed_Bps;
    }

    if (this.settings.limit_enabled && this.settings.speed_limit_Bps) {
      down_Bps = Math.min(down_Bps, this.settings.speed_limit_Bps);
    }

    return {
      at_ms: Date.now(),
      total: this.tasks.size,
      active,
      queued,
      paused,
      completed,
      failed,
      media,
      torrents,
      by_category,
      down_Bps,
      up_Bps: Array.from(this.tasks.values()).reduce(
        (sum, st) => sum + (st.row.status === 'running' ? (st.torrent?.upload_speed_Bps ?? 0) : 0),
        0,
      ),
      effective_limit_Bps: this.settings.limit_enabled ? this.settings.speed_limit_Bps : null,
      session_rx_bytes: 8_420_000_000,
    };
  }

  private emit(ev: WsEvent) {
    for (const fn of this.listeners) fn(ev);
  }

  private ensureLoop() {
    if (this.timer !== null || typeof window === 'undefined') return;
    let tickCount = 0;
    this.timer = window.setInterval(() => {
      tickCount++;
      const now = Date.now();
      const progressItems: Row[] = [];

      for (const st of this.tasks.values()) {
        if (st.row.status !== 'running' || !st.row.total_bytes) continue;
        const limitFactor =
          this.settings.limit_enabled && this.settings.speed_limit_Bps
            ? Math.min(1, this.settings.speed_limit_Bps / 150_000_000)
            : 1;

        let totalSpeed = 0;
        if (st.row.kind === 'bittorrent' && st.workers.length === 0) {
          const jitter = 0.9 + Math.sin(tickCount * 0.35) * 0.12;
          totalSpeed = Math.round(38_400_000 * jitter * limitFactor);
          const delta = Math.round(totalSpeed * 0.25);
          st.row.done_bytes = Math.min(st.row.total_bytes - 1024, st.row.done_bytes + delta);
          if (st.torrent) {
            const upBps = Math.round(4_800_000 * (0.92 + Math.cos(tickCount * 0.3) * 0.1));
            st.torrent = {
              ...st.torrent,
              upload_speed_Bps: upBps,
              uploaded_bytes: st.torrent.uploaded_bytes + Math.round(upBps * 0.25),
              share_ratio: Number((st.torrent.uploaded_bytes / Math.max(1, st.row.done_bytes)).toFixed(2)),
            };
            st.row.torrent = st.torrent;
          }
          const activeBin = (41 + (tickCount % 70)) % 128;
          st.bins[activeBin] = Math.min(15, st.bins[activeBin] + 3);
        } else {
          for (const w of st.workers) {
            const jitter = 0.92 + Math.sin(tickCount * 0.4 + w.slot * 1.7) * 0.08;
            const stepBps = Math.round(w.ewma_Bps * jitter * limitFactor);
            const delta = Math.round(stepBps * 0.25);
            const end = w.end_excl ?? st.row.total_bytes;
            w.cursor_byte = Math.min(end, w.cursor_byte + delta);
            if (w.cursor_byte >= end) {
              // Wrap worker cleanly in demo mode so visualizer stays alive & smooth
              w.cursor_byte = w.start_byte + Math.round((end - w.start_byte) * 0.25);
            }
            totalSpeed += stepBps;

            // Update bin coverage at cursor
            const binIdx = Math.min(127, Math.floor((w.cursor_byte / st.row.total_bytes) * 128));
            const startBin = Math.floor((w.start_byte / st.row.total_bytes) * 128);
            for (let b = startBin; b < binIdx; b++) st.bins[b] = 15;
            st.bins[binIdx] = Math.min(14, (st.bins[binIdx] + 2) % 15);
          }

          const doneSum = st.workers.reduce((acc, w) => acc + (w.cursor_byte - w.start_byte), 0);
          st.row.done_bytes = Math.min(st.row.total_bytes - 1024, Math.max(st.row.done_bytes, doneSum));
        }
        st.row.speed_Bps = totalSpeed;
        st.row.fraction_ppm = Math.min(990_000, Math.floor((st.row.done_bytes / st.row.total_bytes) * 1_000_000));
        st.row.eta_ms = totalSpeed > 0 ? Math.round(((st.row.total_bytes - st.row.done_bytes) / totalSpeed) * 1000) : null;
        progressItems.push({ ...st.row });

        this.emit({
          type: 'task.segment_map',
          payload: {
            id: st.row.id,
            rev: st.row.rev,
            map: encodeMockMap(st.bins, st.workers, st.row.total_bytes),
          },
        });

        if (tickCount % 4 === 0) {
          st.history.push({ at_ms: now, speed_Bps: totalSpeed });
          if (st.history.length > 60) st.history.shift();
        }

        if (this.inspectedId === st.row.id) {
          this.emit({
            type: 'task.inspector_tick',
            payload: {
              at_ms: now,
              progress: { ...st.row, torrent: st.torrent ? { ...st.torrent, files: [] } : null },
              workers: st.workers.map((w) => ({ ...w })),
            },
          });
        }
      }

      if (progressItems.length > 0) {
        this.emit({ type: 'task.progress_batch', payload: { at_ms: now, items: progressItems } });
      }
      if (tickCount % 4 === 0) {
        const stats = this.computeStats();
        this.globalHistory.push({ at_ms: now, speed_Bps: stats.down_Bps });
        if (this.globalHistory.length > 60) this.globalHistory.shift();
        this.emit({ type: 'global.stats', payload: stats });
      }
    }, 250);
  }

  async getHealth(): Promise<Health> {
    return {
      api: 1,
      version: '1.2.0',
      boot_id: '0195a001-boot-7000-8000-000000000001',
      state: 'ready',
      capabilities: [
        'update.status',
        'http',
        'https',
        'http2',
        'http3',
        'bittorrent',
        'torrents',
        'magnet',
        'tls.profile',
        'media.hls.vod',
        'media.dash.vod',
        'media.progressive',
        'media.mux.fmp4',
        'media.mux.mp4',
        'media.mux.mkv',
        'browser.auto_integration',
        'source.refresh',
        'telemetry.map128',
        'native.handoff.v1',
      ],
      daemon_rss_bytes: 9_420_800, // 9.4 MB Private Working Set (<12 MiB gate)
    };
  }

  async getStats(): Promise<Stats> {
    return this.computeStats();
  }

  async listTasks(): Promise<Row[]> {
    return Array.from(this.tasks.values()).map((t) => ({ ...t.row }));
  }

  async getTaskDetail(id: string): Promise<TaskDetail> {
    const st = this.tasks.get(id);
    if (!st) throw new Error('TASK_NOT_FOUND');
    return {
      task: { ...st.row },
      display_url: st.displayUrl,
      header_names: [...st.headerNames],
      mime: st.mime,
      final_path: st.finalPath,
      output_bytes: st.row.status === 'completed' ? st.row.total_bytes : null,
      resumable: st.resumable,
      max_connections: st.maxConnections,
      speed_limit_Bps: st.speedLimitBps,
      workers: st.workers.map((w) => ({ ...w })),
      media: st.media,
      torrent: st.torrent
        ? {
            ...st.torrent,
            files: st.torrent.files.map((f) => ({ ...f })),
          }
        : null,
      muxer: st.muxer ?? null,
      history: st.history.map((p) => ({ ...p })),
      has_secrets: st.hasSecrets,
    };
  }

  async revealSensitive(id: string, fields: Array<'url' | 'headers'>): Promise<SecretPayload> {
    const st = this.tasks.get(id);
    if (!st) throw new Error('TASK_NOT_FOUND');
    if (st.row.status === 'completed' || st.row.status === 'canceled') {
      const err = new Error('SECRET_EXPIRED') as Error & { code?: string };
      err.code = 'SECRET_EXPIRED';
      throw err;
    }
    const out: SecretPayload = {};
    if (fields.includes('url')) out.url = st.realUrl;
    if (fields.includes('headers')) {
      out.headers = {
        'user-agent': 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/131.0.0.0',
        referer: `https://${st.row.host ?? 'example.com'}/`,
        cookie: 'session_id=pdm_dpapi_protected_demo_cookie; cf_clearance=verified',
      };
    }
    return out;
  }

  async probe(url: string, torrentBase64?: string, _headers?: HttpHeaders): Promise<ProbeInfo> {
    await new Promise((r) => setTimeout(r, 220));
    const trimmed = url.trim();
    if (torrentBase64 || /\.torrent(\?|$)/i.test(trimmed)) {
      const name = (trimmed.split(/[\\/]/).pop() || 'archive.torrent').replace(/\.torrent$/i, '');
      return {
        kind: 'bittorrent',
        filename: name,
        total_bytes: 2_400_012_400,
        resumable: true,
        mime: 'application/x-bittorrent',
        protocol: 'bt',
        suggested_category: 'other',
        suggested_path: `${this.settings.default_dir}\\${name}`,
        media: null,
      };
    }
    if (/^magnet:\?/i.test(trimmed)) {
      const params = new URLSearchParams(trimmed.slice('magnet:?'.length));
      const dn = params.get('dn') || 'Magnet Transfer';
      const xl = params.get('xl');
      return {
        kind: 'bittorrent',
        filename: dn,
        total_bytes: xl ? Number(xl) || null : null,
        resumable: true,
        mime: 'application/x-bittorrent',
        protocol: 'bt',
        suggested_category: 'other',
        suggested_path: `${this.settings.default_dir}\\${dn}`,
        media: null,
      };
    }
    let parsed: URL;
    try {
      parsed = new URL(trimmed);
    } catch {
      throw new Error('VALIDATION_ERROR');
    }
    const isHls = /\.m3u8(\?|$)/i.test(trimmed);
    const isDash = /\.mpd(\?|$)/i.test(trimmed);
    const baseName = decodeURIComponent(parsed.pathname.split('/').filter(Boolean).pop() || 'download.bin');
    const filename = isHls || isDash ? baseName.replace(/\.(m3u8|mpd)$/i, '.mp4') : baseName;
    const { destination } = await this.destination({ filename, url: trimmed, is_media: isHls || isDash });
    return {
      kind: isHls ? 'media_hls' : isDash ? 'media_dash' : 'http',
      filename,
      total_bytes: isHls || isDash ? null : 1_480_000_000,
      resumable: true,
      mime: isHls ? 'application/vnd.apple.mpegurl' : isDash ? 'application/dash+xml' : 'application/octet-stream',
      protocol: 'h3',
      suggested_category: destination.category,
      suggested_path: fullPath(destination.directory, filename),
      media:
        isHls || isDash
          ? {
              protocol: isHls ? 'hls' : 'dash',
              is_live: false,
              duration_ms: 920_000,
              fingerprint: 'c'.repeat(64),
              tracks: [
                { id: 'v2160', role: 'video', codec: 'avc1.640033', language: null, label: '4K 60fps', hdr: false, width: 3840, height: 2160, fps_milli: 60000, bitrate_bps: 16_000_000, estimated_bytes: 1_840_000_000, encryption: 'none', drm_scheme: null, segment_count: 153 },
                { id: 'v1080', role: 'video', codec: 'avc1.640028', language: null, label: '1080p60', hdr: false, width: 1920, height: 1080, fps_milli: 60000, bitrate_bps: 6_500_000, estimated_bytes: 748_000_000, encryption: 'none', drm_scheme: null, segment_count: 153 },
                { id: 'a1', role: 'audio', codec: 'mp4a.40.2', language: 'en', label: 'English AAC', hdr: false, width: null, height: null, fps_milli: null, bitrate_bps: 192_000, estimated_bytes: 22_000_000, encryption: 'none', drm_scheme: null, segment_count: 153 },
              ],
              variants: [
                { id: 'v1', primary_id: 'v2160', audio_ids: ['a1'], containers: ['mp4', 'mkv'], estimated_bytes: 1_862_000_000 },
                { id: 'v2', primary_id: 'v1080', audio_ids: ['a1'], containers: ['mp4', 'mkv'], estimated_bytes: 770_000_000 },
              ],
            }
          : null,
    };
  }

  async createTask(payload: CreateTaskPayload): Promise<Row> {
    return this.addMockTask(payload);
  }

  private async addMockTask(payload: CreateTaskPayload): Promise<Row> {
    const now = Date.now();
    const id = `0195a001-${String(now).slice(-4)}-7000-8000-${Math.random().toString(16).slice(2, 14).padEnd(12, '0')}`;
    const isBt = payload.source.type === 'magnet' || payload.source.type === 'torrent';
    const urlStr =
      payload.source.type === 'http'
        ? payload.source.url
        : payload.source.type === 'torrent'
          ? (payload.source.url ?? 'local.torrent')
          : payload.source.uri;
    let host = isBt ? 'bt · dht+tracker' : 'cdn.example.com';
    let derivedName = isBt ? 'Magnet Transfer' : 'download.bin';
    if (payload.source.type === 'magnet') {
      const params = new URLSearchParams(urlStr.slice('magnet:?'.length));
      derivedName = params.get('dn') || derivedName;
    } else if (payload.source.type === 'torrent') {
      derivedName = (urlStr.split(/[\\/]/).pop() || 'torrent').replace(/\.torrent$/i, '');
    } else {
      try {
        const u = new URL(urlStr);
        host = u.hostname;
        derivedName = decodeURIComponent(u.pathname.split('/').filter(Boolean).pop() || derivedName);
      } catch {
        // keep defaults
      }
    }
    const filename = payload.filename || derivedName;
    const {destination} = await this.destination({filename, url:urlStr, category:payload.category, directory:payload.directory, is_media:payload.is_media});
    const total = 1_480_000_000;
    const isStart = payload.start !== false;
    const workers: WorkerInfo[] =
      isStart && !isBt
        ? [0, 1, 2, 3].map((slot) => ({
            slot,
            host,
            protocol: 'h3',
            rtt_ms: 18 + slot * 2,
            ewma_Bps: 12_500_000,
            start_byte: slot * 370_000_000,
            end_excl: (slot + 1) * 370_000_000,
            cursor_byte: slot * 370_000_000 + 20_000_000,
            track_id: null,
            ordinal: null,
          }))
        : [];
    const torrent: TorrentStats | null = isBt
      ? {
          info_hash: 'c0ffee1234567890abcdef1234567890abcdef12',
          trackers_ok: isStart ? 2 : 0, trackers_total: 3, dht_active: isStart,
          discovered_peers: isStart ? 48 : 0, handshaked_peers: isStart ? 16 : 0,
          active_downloading_peers: isStart ? 8 : 0, known_availability_pct: isStart ? 94 : 0,
          is_private: false, sequential: false,
          peers_connected: isStart ? 12 : 0,
          seeds_connected: isStart ? 28 : 0,
          upload_speed_Bps: isStart ? 2_100_000 : 0,
          uploaded_bytes: 0,
          share_ratio: 0,
          files: [{ index: 0, path: filename, length: total, selected: true }],
        }
      : null;
    const row: Row = {
      thumbnail_id: null, quality_label: null,
      id,
      rev: 1,
      kind: isBt ? 'bittorrent' : 'http',
      integrity_state: isBt ? null : 'unverified',
      is_media: payload.is_media ?? false,
      status: isStart ? 'running' : 'paused',
      category: destination.category,
      filename,
      host,
      done_bytes: isStart ? 80_000_000 : 0,
      total_bytes: total,
      speed_Bps: isStart ? (isBt ? 24_000_000 : 50_000_000) : 0,
      eta_ms: isStart ? 28_000 : null,
      fraction_ppm: isStart ? 54_000 : 0,
      protocol: isBt ? 'bt' : 'h3',
      active_connections: isStart ? (isBt ? 12 : 4) : 0,
      torrent,
      priority: payload.priority ?? 0,
      created_ms: now,
      updated_ms: now,
      completed_ms: null,
      error: null,
    };
    this.tasks.set(id, {
      row,
      displayUrl: urlStr,
      realUrl: urlStr,
      finalPath: fullPath(destination.directory, filename),
      mime: isBt ? 'application/x-bittorrent' : 'application/octet-stream',
      resumable: true,
      maxConnections: payload.max_connections ?? destination.max_connections ?? this.settings.max_connections,
      speedLimitBps: payload.speed_limit_Bps ?? null,
      headerNames: isBt ? [] : ['user-agent'],
      hasSecrets: false,
      workers,
      bins: new Uint8Array(128),
      history: seedHistory(isStart ? (isBt ? 24_000_000 : 50_000_000) : 0, now),
      media: null,
      torrent,
    });
    this.emit({ type: 'task.created', payload: { ...row } });
    this.emit({ type: 'global.stats', payload: this.computeStats() });
    return { ...row };
  }

  async createMediaTask(payload: CreateMediaPayload): Promise<Row> {
    const row = await this.createTask({
      source: payload.source,
      filename: payload.filename || `stream-${payload.selection.variant_id}.${payload.selection.container}`,
      directory: payload.directory,
      category: payload.category ?? 'video',
      is_media: true,
      priority: payload.priority,
      max_connections: payload.max_connections,
      speed_limit_Bps: payload.speed_limit_Bps,
      start: payload.start,
    });
    const st = this.tasks.get(row.id);
    if (st) {
      st.row.rev++;
      st.row.kind = payload.source.url.includes('.mpd') ? 'media_dash' : 'media_hls';
      this.emit({ type: 'task.updated', payload: { ...st.row } });
      return { ...st.row };
    }
    return row;
  }

  async pauseTask(id: string): Promise<Row> {
    const st = this.tasks.get(id);
    if (!st) throw new Error('TASK_NOT_FOUND');
    const from = st.row.status;
    st.row = { ...st.row, rev: st.row.rev + 1, status: 'paused', speed_Bps: 0, eta_ms: null, active_connections: 0 };
    this.emit({ type: 'task.state_changed', payload: { from, row: { ...st.row } } });
    this.emit({ type: 'global.stats', payload: this.computeStats() });
    return { ...st.row };
  }

  async resumeTask(id: string): Promise<Row> {
    const st = this.tasks.get(id);
    if (!st) throw new Error('TASK_NOT_FOUND');
    const from = st.row.status;
    if (st.workers.length === 0 && st.row.total_bytes) {
      st.workers = [0, 1, 2, 3].map((slot) => ({
        slot,
        host: st.row.host ?? 'cdn.example.com',
        protocol: 'h2',
        rtt_ms: 20,
        ewma_Bps: 11_000_000,
        start_byte: Math.floor((st.row.total_bytes! / 4) * slot),
        end_excl: Math.floor((st.row.total_bytes! / 4) * (slot + 1)),
        cursor_byte: Math.floor((st.row.total_bytes! / 4) * slot + st.row.total_bytes! * 0.08),
        track_id: null,
        ordinal: null,
      }));
    }
    st.row = { ...st.row, rev: st.row.rev + 1, status: 'running', error: null, active_connections: st.workers.length || 4 };
    this.emit({ type: 'task.state_changed', payload: { from, row: { ...st.row } } });
    this.emit({ type: 'global.stats', payload: this.computeStats() });
    return { ...st.row };
  }

  async refreshSource(id: string, _rev: number, url: string, _audioUrl?: string, confirmSampleResume?: boolean): Promise<Row> {
    const task = this.tasks.get(id);
    if (!task) throw new Error('Task not found');
    const previous = new URL(task.realUrl);
    const next = new URL(url);
    if (task.row.kind === 'http' && !task.row.is_media && task.row.done_bytes > 0 &&
        (task.row.integrity_state === 'unverified' || task.row.integrity_state === 'sample_matched') &&
        (previous.origin !== next.origin || previous.pathname !== next.pathname)) {
      if (!confirmSampleResume) throw new Error('SOURCE_IDENTITY_UNVERIFIED');
      task.row.integrity_state = 'sample_matched';
    }
    task.realUrl = url;
    task.displayUrl = next.origin;
    task.row.host = next.hostname;
    return this.retryTask(id);
  }

  async retryTask(id: string): Promise<Row> {
    return this.resumeTask(id);
  }

  async cancelTask(id: string): Promise<Row> {
    const st = this.tasks.get(id);
    if (!st) throw new Error('TASK_NOT_FOUND');
    const from = st.row.status;
    st.row = { ...st.row, rev: st.row.rev + 1, status: 'canceled', speed_Bps: 0, eta_ms: null, active_connections: 0 };
    this.emit({ type: 'task.state_changed', payload: { from, row: { ...st.row } } });
    this.emit({ type: 'global.stats', payload: this.computeStats() });
    return { ...st.row };
  }

  async deleteTask(id: string): Promise<void> {
    const st = this.tasks.get(id);
    if (!st) return;
    this.tasks.delete(id);
    this.emit({ type: 'task.removed', payload: { id, rev: st.row.rev + 1 } });
    this.emit({ type: 'global.stats', payload: this.computeStats() });
  }

  async batchOp(op: 'pause_all' | 'resume_all' | 'clear_completed'): Promise<void> {
    if (op === 'pause_all') {
      for (const st of this.tasks.values()) {
        if (st.row.status === 'running' || st.row.status === 'queued') {
          await this.pauseTask(st.row.id);
        }
      }
    } else if (op === 'resume_all') {
      for (const st of this.tasks.values()) {
        if (st.row.status === 'paused') {
          await this.resumeTask(st.row.id);
        }
      }
    } else if (op === 'clear_completed') {
      for (const st of Array.from(this.tasks.values())) {
        if (st.row.status === 'completed') {
          await this.deleteTask(st.row.id);
        }
      }
    }
  }

  async openFile(): Promise<void> {}
  async revealFile(): Promise<void> {}

  async getSettings(): Promise<SettingsView> {
    return { rev: this.settingsRev, value: { ...this.settings } };
  }

  async patchSettings(patch: Partial<Settings>): Promise<SettingsView> {
    this.settings = { ...this.settings, ...patch };
    if (patch.auto_check_updates != null) this.publishUpdate({ auto_check: patch.auto_check_updates });
    if (patch.launch_at_startup != null) {
      this.browserStatus = { ...this.browserStatus, launch_at_startup: patch.launch_at_startup };
    }
    this.settingsRev++;
    this.emit({ type: 'settings.updated', payload: { rev: this.settingsRev } });
    this.emit({ type: 'global.stats', payload: this.computeStats() });
    return { rev: this.settingsRev, value: { ...this.settings } };
  }

  async getBrowserStatus(): Promise<BrowserIntegrationStatus | null> {
    return {
      ...this.browserStatus,
      browsers: this.browserStatus.browsers.map((b) => ({ ...b })),
    };
  }

  async repairBrowserIntegration(): Promise<BrowserIntegrationStatus | null> {
    this.browserStatus = {
      ...this.browserStatus,
      protocol_registered: true,
      browsers: this.browserStatus.browsers.map((b) =>
        b.installed ? { ...b, native_host_registered: true, extension_registered: true } : { ...b },
      ),
    };
    return this.getBrowserStatus();
  }

  async updateTorrentFiles(id: string, _rev: number, selected: boolean[], sequential?: boolean): Promise<TaskDetail | null> {
    const st = this.tasks.get(id);
    if (!st || !st.torrent) return null;
    if (!selected.some(Boolean)) throw new Error('VALIDATION_ERROR');
    st.torrent = {
      ...st.torrent,
      sequential: sequential ?? st.torrent.sequential,
      files: st.torrent.files.map((f, idx) => ({
        ...f,
        selected: selected[idx] ?? f.selected,
      })),
    };
    st.row = { ...st.row, rev: st.row.rev + 1, torrent: st.torrent };
    this.emit({ type: 'task.updated', payload: { ...st.row } });
    return this.getTaskDetail(id);
  }

  async shutdownDaemon(): Promise<void> {}

  subscribe(onEvent: (ev: WsEvent) => void): () => void {
    this.listeners.add(onEvent);
    this.ensureLoop();
    // Emit initial snapshot + initial segment maps immediately for instant first frame
    onEvent({
      type: 'snapshot',
      payload: {
        boot_id: '0195a001-boot-7000-8000-000000000001',
        stats: this.computeStats(),
        rows: Array.from(this.tasks.values()).map((t) => ({ ...t.row })),
      },
    });
    for (const st of this.tasks.values()) {
      if (st.row.total_bytes) {
        onEvent({
          type: 'task.segment_map',
          payload: {
            id: st.row.id,
            rev: st.row.rev,
            map: encodeMockMap(st.bins, st.workers, st.row.total_bytes),
          },
        });
      }
    }
    return () => {
      this.listeners.delete(onEvent);
      if (this.listeners.size === 0 && this.timer !== null) {
        clearInterval(this.timer);
        this.timer = null;
      }
    };
  }

  updateSubscription(params: { rows: string[]; maps: string[]; inspect: string | null; hz: number }): void {
    this.inspectedId = params.inspect;
  }
}

// ============================================================================
// Tauri v2 IPC Bridge Client (invokes Rust Named Pipe adapter in src-tauri/)
// ============================================================================

class TauriDaemonClient implements DaemonClient {
  readonly isMock = false;
  private mockClient: MockDaemonClient | null = null;
  async getRules() {
    if (await this.isExplicitMock()) return this.mockClient!.getRules();
    return this.invokeCmd<{rev:number;value:Rules}>('daemon_rules');
  }
  async putRules(payload: Rules, rev: number) {
    if (await this.isExplicitMock()) return this.mockClient!.putRules(payload, rev);
    return this.invokeCmd<{rev:number;value:Rules}>('daemon_rules', { payload, rev });
  }
  async destination(payload: DestinationInput) {
    if (await this.isExplicitMock()) return this.mockClient!.destination(payload);
    return this.invokeCmd<Preview>('daemon_destination', {payload});
  }
  async drafts() { return this.invokeCmd<DownloadDraft[]>('daemon_drafts'); }
  async draft(id: string) { return this.invokeCmd<DownloadDraft>('daemon_drafts', {id}); }
  async confirmDraft(id: string, payload: Parameters<DaemonClient['confirmDraft']>[1]) {
    return this.invokeCmd<Row>('daemon_drafts', {id, action: 'confirm', payload});
  }
  async cancelDraft(id: string, browser = false) {
    await this.invokeCmd('daemon_drafts', {id, action: browser ? 'browser' : 'cancel'});
  }
  private disconnected?: () => void;
  private mockCheckPromise: Promise<boolean> | null = null;

  async pickDirectory(initialDir: string | null): Promise<string | null> {
    if (await this.isExplicitMock()) return this.mockClient!.pickDirectory(initialDir);
    return this.invokeCmd<string | null>('pick_directory', { initialDir });
  }

  async pickExecutable(tool: Tool): Promise<string | null> {
    if (await this.isExplicitMock()) return this.mockClient!.pickExecutable(tool);
    return this.invokeCmd<string | null>('pick_executable', { tool });
  }

  async startMediaResolution(payload: StartMediaResolutionRequest): Promise<MediaResolution> {
    if (await this.isExplicitMock()) return this.mockClient!.startMediaResolution(payload);
    return this.invokeCmd<MediaResolution>('daemon_start_media_resolution', { payload });
  }

  async getMediaResolution(id: string): Promise<MediaResolution> {
    if (await this.isExplicitMock()) return this.mockClient!.getMediaResolution(id);
    return this.invokeCmd<MediaResolution>('daemon_get_media_resolution', { id });
  }

  async cancelMediaResolution(id: string): Promise<MediaResolution> {
    if (await this.isExplicitMock()) return this.mockClient!.cancelMediaResolution(id);
    return this.invokeCmd<MediaResolution>('daemon_cancel_media_resolution', { id });
  }

  async createResolvedDownload(payload: CreateResolvedDownloadRequest): Promise<Row> {
    if (await this.isExplicitMock()) return this.mockClient!.createResolvedDownload(payload);
    return this.invokeCmd<Row>('daemon_create_resolved_download', { payload });
  }

  async getUpdateStatus(): Promise<AppUpdateStatus> {
    if (await this.isExplicitMock()) return this.mockClient!.getUpdateStatus();
    return this.invokeCmd<AppUpdateStatus>('daemon_update_status');
  }

  async checkForUpdates(): Promise<AppUpdateStatus> {
    if (await this.isExplicitMock()) return this.mockClient!.checkForUpdates();
    return this.invokeCmd<AppUpdateStatus>('daemon_update_check');
  }

  async downloadUpdate(): Promise<AppUpdateStatus> {
    if (await this.isExplicitMock()) return this.mockClient!.downloadUpdate();
    return this.invokeCmd<AppUpdateStatus>('daemon_update_download');
  }

  async installUpdate(): Promise<AppUpdateStatus> {
    if (await this.isExplicitMock()) return this.mockClient!.installUpdate();
    return this.invokeCmd<AppUpdateStatus>('daemon_update_install');
  }

  async getToolsStatus(): Promise<ToolsStatus> {
    if (await this.isExplicitMock()) return this.mockClient!.getToolsStatus();
    return this.invokeCmd<ToolsStatus>('daemon_get_tools_status');
  }

  async installTool(tool: string, rollback = false): Promise<ToolsStatus> {
    if (await this.isExplicitMock()) return this.mockClient!.installTool(tool, rollback);
    return this.invokeCmd<ToolsStatus>('daemon_install_tool', { tool, rollback });
  }

  async getThumbnailDataUrl(id: string): Promise<string> {
    if (await this.isExplicitMock()) return this.mockClient!.getThumbnailDataUrl(id);
    return this.invokeCmd<string>('daemon_get_thumbnail_data_url', { id });
  }

  private async invokeCmd<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
    const { invoke } = await import('@tauri-apps/api/core');
    return invoke<T>(cmd, args);
  }

  /**
   * Mock mode is STRICTLY opt-in (`--mock`, `PDM_MOCK=1`, or `?mock=1`).
   * Real release `pdm-ui.exe` NEVER falls back to hardcoded fake tasks.
   */
  private async isExplicitMock(): Promise<boolean> {
    if (typeof window !== 'undefined' && new URLSearchParams(window.location.search).get('mock') === '1') {
      this.mockClient ??= new MockDaemonClient();
      return true;
    }
    if (!this.mockCheckPromise) {
      this.mockCheckPromise = this.invokeCmd<boolean>('is_mock_mode').catch(() => false);
    }
    const enabled = await this.mockCheckPromise;
    if (enabled && !this.mockClient) {
      this.mockClient = new MockDaemonClient();
    }
    return enabled;
  }

  async getHealth(): Promise<Health> {
    if (await this.isExplicitMock()) return this.mockClient!.getHealth();
    return this.invokeCmd<Health>('daemon_health');
  }

  async getStats(): Promise<Stats> {
    if (await this.isExplicitMock()) return this.mockClient!.getStats();
    return this.invokeCmd<Stats>('daemon_stats');
  }

  async listTasks(): Promise<Row[]> {
    if (await this.isExplicitMock()) return this.mockClient!.listTasks();
    const rows: Row[] = [];
    let cursor: string | null = null;
    do {
      const page: { items: Row[]; next_cursor?: string } = await this.invokeCmd('daemon_list_tasks', { cursor });
      rows.push(...page.items);
      cursor = page.next_cursor ?? null;
    } while (cursor);
    return rows;
  }

  async getTaskDetail(id: string): Promise<TaskDetail> {
    if (await this.isExplicitMock()) return this.mockClient!.getTaskDetail(id);
    return this.invokeCmd<TaskDetail>('daemon_task_detail', { id });
  }

  async revealSensitive(id: string, fields: Array<'url' | 'headers'>): Promise<SecretPayload> {
    if (await this.isExplicitMock()) return this.mockClient!.revealSensitive(id, fields);
    return this.invokeCmd<SecretPayload>('daemon_reveal_sensitive', { id, fields });
  }

  async probe(url: string, torrentBase64?: string, headers?: HttpHeaders): Promise<ProbeInfo> {
    if (await this.isExplicitMock()) return this.mockClient!.probe(url, torrentBase64, headers);
    return this.invokeCmd<ProbeInfo>('daemon_probe', { url, torrentBase64: torrentBase64 ?? null, headers: headers ?? null });
  }

  async createTask(payload: CreateTaskPayload): Promise<Row> {
    if (await this.isExplicitMock()) return this.mockClient!.createTask(payload);
    return this.invokeCmd<Row>('daemon_create_task', { payload });
  }

  async createMediaTask(payload: CreateMediaPayload): Promise<Row> {
    if (await this.isExplicitMock()) return this.mockClient!.createMediaTask(payload);
    return this.invokeCmd<Row>('daemon_create_media_task', { payload });
  }

  async pauseTask(id: string, rev: number): Promise<Row> {
    if (await this.isExplicitMock()) return this.mockClient!.pauseTask(id);
    return this.invokeCmd<Row>('daemon_task_action', { id, rev, action: 'pause' });
  }

  async resumeTask(id: string, rev: number): Promise<Row> {
    if (await this.isExplicitMock()) return this.mockClient!.resumeTask(id);
    return this.invokeCmd<Row>('daemon_task_action', { id, rev, action: 'resume' });
  }

  async refreshSource(id: string, rev: number, url: string, audioUrl?: string, confirmSampleResume?: boolean): Promise<Row> {
    if (await this.isExplicitMock()) return this.mockClient!.refreshSource(id, rev, url, audioUrl, confirmSampleResume);
    return this.invokeCmd<Row>('daemon_refresh_source', { id, rev, url, audioUrl: audioUrl ?? null, confirmSampleResume: confirmSampleResume ?? false });
  }

  async retryTask(id: string, rev: number): Promise<Row> {
    if (await this.isExplicitMock()) return this.mockClient!.retryTask(id);
    return this.invokeCmd<Row>('daemon_task_action', { id, rev, action: 'retry' });
  }

  async cancelTask(id: string, rev: number): Promise<Row> {
    if (await this.isExplicitMock()) return this.mockClient!.cancelTask(id);
    return this.invokeCmd<Row>('daemon_task_action', { id, rev, action: 'cancel' });
  }

  async deleteTask(id: string, rev: number, deleteFile: boolean): Promise<void> {
    if (await this.isExplicitMock()) return this.mockClient!.deleteTask(id);
    await this.invokeCmd('daemon_delete_task', { id, rev, deleteFile });
  }

  async batchOp(op: 'pause_all' | 'resume_all' | 'clear_completed'): Promise<void> {
    if (await this.isExplicitMock()) return this.mockClient!.batchOp(op);
    await this.invokeCmd('daemon_batch_op', { op });
  }

  async openFile(id: string): Promise<void> {
    if (await this.isExplicitMock()) return this.mockClient!.openFile();
    await this.invokeCmd('daemon_file_action', { id, action: 'open' });
  }

  async revealFile(id: string): Promise<void> {
    if (await this.isExplicitMock()) return this.mockClient!.revealFile();
    const result = await this.invokeCmd<{ launched: boolean }>('daemon_file_action', { id, action: 'reveal' });
    if (!result.launched) throw new Error('File Explorer did not launch');
  }

  async getSettings(): Promise<SettingsView> {
    if (await this.isExplicitMock()) return this.mockClient!.getSettings();
    return this.invokeCmd<SettingsView>('daemon_get_settings');
  }

  async patchSettings(patch: Partial<Settings>, rev: number): Promise<SettingsView> {
    if (await this.isExplicitMock()) return this.mockClient!.patchSettings(patch);
    return this.invokeCmd<SettingsView>('daemon_patch_settings', { patch, rev });
  }

  async getBrowserStatus(): Promise<BrowserIntegrationStatus | null> {
    if (await this.isExplicitMock()) return this.mockClient!.getBrowserStatus();
    return this.invokeCmd<BrowserIntegrationStatus>('daemon_browser_status').catch(() => null);
  }

  async repairBrowserIntegration(): Promise<BrowserIntegrationStatus | null> {
    if (await this.isExplicitMock()) return this.mockClient!.repairBrowserIntegration();
    return this.invokeCmd<BrowserIntegrationStatus>('daemon_browser_repair');
  }

  async updateTorrentFiles(id: string, rev: number, selected: boolean[], sequential?: boolean): Promise<TaskDetail | null> {
    if (await this.isExplicitMock()) return this.mockClient!.updateTorrentFiles(id, rev, selected, sequential);
    return this.invokeCmd<TaskDetail>('daemon_update_torrent_files', { id, rev, selected, sequential: sequential ?? null });
  }

  async shutdownDaemon(): Promise<void> {
    if (await this.isExplicitMock()) return this.mockClient!.shutdownDaemon();
    await this.invokeCmd('daemon_shutdown');
  }

  subscribe(onEvent: (ev: WsEvent) => void): () => void {
    let active = true;
    let mockUnsub: (() => void) | null = null;
    const disconnected = () => {
      if (active) onEvent({ type: 'transport.closed', payload: {} });
    };
    this.disconnected = disconnected;

    (async () => {
      if (await this.isExplicitMock()) {
        if (active) mockUnsub = this.mockClient!.subscribe(onEvent);
        return;
      }
      try {
        const { Channel, invoke } = await import('@tauri-apps/api/core');
        if (!active) return;
        const ch = new Channel<WsEvent>();
        ch.onmessage = (ev) => {
          if (active) onEvent(ev);
        };
        await invoke('daemon_subscribe', { onEvent: ch });
      } catch {
        disconnected();
      }
    })();

    return () => {
      active = false;
      if (this.disconnected === disconnected) this.disconnected = undefined;
      mockUnsub?.();
    };
  }

  updateSubscription(params: { rows: string[]; maps: string[]; inspect: string | null; hz: number }): void {
    if (this.mockClient) {
      this.mockClient.updateSubscription(params);
      return;
    }
    this.invokeCmd('daemon_update_subscription', { params }).catch(() => this.disconnected?.());
  }
}

export const daemonClient: DaemonClient = isTauriRuntime()
  ? new TauriDaemonClient()
  : new MockDaemonClient();
