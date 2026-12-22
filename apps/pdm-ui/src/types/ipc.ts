// Canonical v1 IPC & UI TypeScript contracts matching docs/protocol-and-ipc.md §3, §4, §6

export type TaskKind = 'http' | 'media_hls' | 'media_dash' | 'bittorrent';

export type TaskCategory =
  | 'documents'
  | 'video'
  | 'audio'
  | 'archives'
  | 'software'
  | 'images'
  | 'other';

export type TaskStatus =
  | 'queued'
  | 'probing'
  | 'running'
  | 'pausing'
  | 'paused'
  | 'verifying'
  | 'muxing'
  | 'finalizing'
  | 'completed'
  | 'failed'
  | 'canceled'
  | 'deleting';

export type NetProtocol = 'h1' | 'h2' | 'h3';
export type InfoProtocol = 'h1' | 'h2' | 'h3' | 'bt';
export type MediaContainer = 'original' | 'mp4' | 'mkv' | 'webm' | 'm4a';

export interface ApiError {
  code: string;
  message: string;
  retryable: boolean;
  details: {
    field?: string;
    current_rev?: number;
    retry_after_ms?: number;
    upstream_status?: number;
    reason?: string;
  };
}

export interface HttpHeaders {
  cookie?: string;
  authorization?: string;
  'content-type'?: string;
  referer?: string;
  origin?: string;
  'user-agent'?: string;
  accept?: string;
  'accept-language'?: string;
}

export type TaskSource =
  | { type: 'http'; url: string; method?: 'GET' | 'POST'; headers?: HttpHeaders; post_body_base64?: string | null }
  | { type: 'magnet'; uri: string }
  | { type: 'torrent'; url?: string; torrent_base64?: string | null };

export interface Track {
  id: string;
  role: 'video' | 'audio' | 'muxed';
  codec: string | null;
  language: string | null;
  label?: string | null;
  hdr?: boolean;
  width: number | null;
  height: number | null;
  fps_milli: number | null;
  bitrate_bps: number | null;
  estimated_bytes: number | null;
  encryption: 'none' | 'aes128' | 'drm' | 'unknown';
  drm_scheme: 'widevine' | 'fairplay' | 'playready' | 'sample_aes' | 'unknown' | null;
  segment_count: number | null;
}

export interface Variant {
  id: string;
  primary_id: string;
  audio_ids: string[];
  containers: MediaContainer[];
  estimated_bytes: number | null;
}

export interface Manifest {
  protocol: 'hls' | 'dash' | 'progressive' | 'paired';
  is_live: boolean;
  duration_ms: number | null;
  fingerprint: string;
  tracks: Track[];
  variants: Variant[];
}

export interface MediaSelection {
  fingerprint: string;
  variant_id: string;
  primary_id: string;
  audio_id: string | null;
  container: MediaContainer;
}

export interface ProbeInfo {
  thumbnail_id?: string | null;
  kind: TaskKind;
  filename: string;
  total_bytes: number | null;
  resumable: boolean | null;
  mime: string | null;
  protocol: InfoProtocol | null;
  media: Manifest | null;
  suggested_category: TaskCategory;
  suggested_path: string;
}

export interface TorrentFileEntry {
  index: number;
  path: string;
  length: number;
  selected: boolean;
}

export interface TorrentStats {
  trackers_ok?: number;
  trackers_total?: number;
  dht_active?: boolean;
  discovered_peers?: number;
  handshaked_peers?: number;
  active_downloading_peers?: number;
  known_availability_pct?: number;
  is_private?: boolean;
  sequential?: boolean;
  info_hash: string;
  peers_connected: number;
  seeds_connected: number;
  upload_speed_Bps: number;
  uploaded_bytes: number;
  share_ratio: number;
  files: TorrentFileEntry[];
}

export type IntegrityState = 'hash_verified' | 'validator_matched' | 'sample_matched' | 'unverified';

export interface Progress {
  integrity_state?: IntegrityState | null;
  diagnostic_code?: string | null;
  diagnostic_hint?: string | null;
  id: string;
  rev: number;
  done_bytes: number;
  total_bytes: number | null;
  speed_Bps: number;
  eta_ms: number | null;
  fraction_ppm: number | null;
  protocol: InfoProtocol | null;
  active_connections: number;
  torrent?: TorrentStats | null;
}

export interface Row extends Progress {
  thumbnail_id: string | null;
  quality_label: string | null;
  kind: TaskKind;
  is_media: boolean;
  status: TaskStatus;
  category: TaskCategory;
  filename: string;
  host: string | null;
  priority: number;
  created_ms: number;
  updated_ms: number;
  completed_ms: number | null;
  error: ApiError | null;
}

export interface WorkerInfo {
  slot: number;
  host: string;
  protocol: NetProtocol;
  rtt_ms: number | null;
  ewma_Bps: number;
  start_byte: number;
  end_excl: number | null;
  cursor_byte: number;
  track_id: string | null;
  ordinal: number | null;
}

export interface MediaDetail {
  manifest: Manifest;
  selection: MediaSelection;
  counts: Array<{ track_id: string; completed: number; total: number | null }>;
}

export interface SpeedPoint {
  at_ms: number;
  speed_Bps: number;
}

export interface TaskDetail {
  task: Row;
  display_url: string | null;
  header_names: string[];
  mime: string | null;
  final_path: string;
  output_bytes: number | null;
  resumable: boolean | null;
  max_connections: number | null;
  speed_limit_Bps: number | null;
  workers: WorkerInfo[];
  media: MediaDetail | null;
  torrent?: TorrentStats | null;
  muxer?: string | null;
  history: SpeedPoint[];
  has_secrets: boolean;
}

export interface SecretPayload {
  url?: string;
  headers?: HttpHeaders;
}

export interface Health {
  api: 1;
  version: string;
  boot_id: string;
  state: 'starting' | 'ready' | 'draining';
  capabilities: string[];
  daemon_rss_bytes: number | null;
}

export interface CategoryCounts {
  documents: number;
  video: number;
  audio: number;
  archives: number;
  software: number;
  images: number;
  other: number;
}

export interface Stats {
  at_ms: number;
  total: number;
  active: number;
  queued: number;
  paused: number;
  completed: number;
  failed: number;
  media: number;
  torrents: number;
  by_category: CategoryCounts;
  down_Bps: number;
  up_Bps: number;
  effective_limit_Bps: number | null;
  session_rx_bytes: number;
}

export type TlsProfile = 'native' | 'chrome131' | 'edge131' | 'safari18';

export type Locale = 'zh-CN' | 'en-US';
export type Tool = 'yt-dlp' | 'ffmpeg' | 'ffprobe' | 'node' | 'deno';
export interface ToolPaths {
  yt_dlp_path: string | null;
  ffmpeg_path: string | null;
  ffprobe_path: string | null;
  node_path: string | null;
  deno_path: string | null;
}
export interface MediaPreferences {
  quality_preset: string;
  max_height: number | null;
  prefer_fps60: boolean;
  prefer_hdr: boolean;
  default_container: MediaContainer;
  auto_download_preferred: boolean;
}
export interface ToolStatus {
  name: string;
  available: boolean;
  version: string | null;
  path: string | null;
}
export interface ToolsStatus {
  yt_dlp: ToolStatus;
  ffmpeg: ToolStatus;
  ffprobe: ToolStatus;
  js_runtime: ToolStatus;
  youtube_ready: boolean;
  ejs_available: boolean;
}
export interface MediaVariant {
  id: string;
  quality_label: string;
  width: number | null;
  height: number | null;
  fps: number | null;
  hdr: boolean;
  codec: string;
  container: string;
  estimated_bytes: number | null;
  is_exact_size: boolean;
  has_audio: boolean;
  audio_only: boolean;
  audio_ids: string[];
  delivery_plan: 'progressive' | 'paired' | 'hls' | 'dash' | 'ordered_fragments' | 'external_downloader';
  format_selector: string;
}
export interface AudioTrack {
  id: string;
  codec: string;
  language: string | null;
  bitrate_bps: number | null;
  estimated_bytes: number | null;
  container: string;
}
export interface MediaPlanSummary {
  identity: { provider: string; id: string; part: string | null };
  metadata: {
    title: string;
    uploader: string | null;
    duration_ms: number | null;
    thumbnail_url?: string;
    thumbnail_id: string | null;
    site_name: string;
  };
  variants: MediaVariant[];
  audio_tracks: AudioTrack[];
  subtitles: { id: string; language: string; format: string; automatic: boolean }[];
}
export interface MediaResolution {
  recommended_variant_id?: string; expires_ms?: number;
  resolution_id: string;
  revision: number;
  status: 'resolving' | 'ready' | 'failed' | 'canceled';
  plan: MediaPlanSummary | null;
  error: ApiError | null;
}
export interface StartMediaResolutionRequest {
  force_refresh?: boolean;
  url: string;
  headers?: HttpHeaders;
  captured?: unknown;
}
export interface CreateResolvedDownloadRequest {
  category?: TaskCategory;
  resolution_id: string;
  revision: number;
  variant_id: string;
  audio_id?: string;
  container?: MediaContainer;
  directory?: string;
  filename?: string;
  start?: boolean;
  request_id?: string;
}
export type ExtensionStatus = Record<string, unknown>;

export interface BrowserEntry {
  profiles?: ExtensionStatus[];
  id: string;
  name: string;
  installed: boolean;
  native_host_registered: boolean;
  extension_registered: boolean;
  live_connected?: boolean;
  extension_present?: boolean;
  live_count?: number;
  extension_version?: string | null;
  last_seen_ms?: number | null;
  detected_extension_ids?: string[];
}

export interface BrowserIntegrationStatus {
  live_connected?: boolean;
  live_count?: number;
  profiles?: ExtensionStatus[];
  extension_present?: boolean;
  native_host_registered?: boolean;
  fixed_extension_id: string;
  crx_present: boolean;
  native_host_present: boolean;
  protocol_registered: boolean;
  launch_at_startup: boolean;
  discovered_extension_ids?: string[];
  browsers: BrowserEntry[];
}

export type UpdateState = 'idle' | 'checking' | 'up_to_date' | 'available' | 'downloading' | 'ready' | 'installing' | 'error';
export type UpdateInstallMode = 'installer' | 'portable';
export interface AppUpdateStatus {
  state: UpdateState;
  current_version: string;
  latest_version?: string;
  release_name?: string;
  release_notes?: string;
  release_url?: string;
  published_at?: string;
  asset_name?: string;
  asset_size?: number;
  downloaded_bytes: number;
  total_bytes?: number;
  sha256?: string;
  install_mode: UpdateInstallMode;
  auto_check: boolean;
  checked_at_ms?: number;
  error?: ApiError;
}

export type CategoryDirectory = { mode: 'inherit' } | { mode: 'subdirectory'; name: string } | { mode: 'absolute'; path: string };
export type Routing = { enabled: boolean; directories: Partial<Record<TaskCategory, CategoryDirectory>> };
export interface Rules {
  categories: { match: { site?: string; mime?: string; extension?: string }; category: TaskCategory }[];
  hosts: { site: string; max_connections: number }[];
  interception: unknown;
  schedules: unknown[];
}
export interface DestinationInput {
  url?: string; filename: string; category?: TaskCategory; directory?: string; mime?: string | null; is_media?: boolean;
  rules?: Rules; routing?: Routing; root?: string;
}
export interface Preview {
  destination: { category: TaskCategory; directory: string; filename: string; max_connections?: number | null };
  extensions: [TaskCategory, string][]; free_bytes: number | null;
}
export interface DownloadDraft {
  id: string; rev: number; filename: string; host: string; mime: string | null; size_bytes: number | null;
  resumable: boolean | null; category: TaskCategory; directory: string; free_bytes: number | null;
  max_connections: number; is_media: boolean; browser_retry: boolean; plan: MediaPlanSummary | null;
  variant_id?: string; audio_id?: string; container?: MediaContainer;
}
export interface Settings {
  category_routing?: Routing;
  confirm_downloads?: boolean;
  notify_on_complete?: boolean;
  auto_check_updates?: boolean;
  locale: Locale;
  clipboard_mode: 'off' | 'smart' | 'background';
  media_preferences: MediaPreferences;
  tool_paths: ToolPaths;
  default_dir: string;
  max_tasks: number;
  max_connections: number;
  speed_limit_Bps: number | null;
  limit_enabled: boolean;
  proxy: { scheme: 'http' | 'socks5'; host: string; port: number } | null;
  theme: 'system' | 'light' | 'dark';
  tray: boolean;
  close_to_tray: boolean;
  ffmpeg_path: string | null;
  strict_http_resume?: boolean;
  max_peers_per_torrent?: number;
  http3_enabled?: boolean;
  tls_profile?: TlsProfile;
  launch_at_startup?: boolean;
}

export interface SettingsView {
  rev: number;
  value: Settings;
}

export interface CreateTaskPayload {
  source: TaskSource;
  filename?: string;
  directory?: string;
  category?: TaskCategory;
  is_media?: boolean;
  priority?: number;
  max_connections?: number;
  speed_limit_Bps?: number | null;
  start?: boolean;
  conflict?: 'rename' | 'fail';
}

export interface CreateMediaPayload {
  source: Extract<TaskSource, { type: 'http' }>;
  selection: MediaSelection;
  manifest_body?: string | null;
  filename?: string;
  directory?: string;
  category?: TaskCategory;
  priority?: number;
  max_connections?: number;
  speed_limit_Bps?: number | null;
  start?: boolean;
  conflict?: 'rename' | 'fail';
}

export type WsEvent =
  | { type: 'draft.created' | 'draft.updated'; payload: DownloadDraft }
  | { type: 'draft.removed'; payload: { id: string; confirmed: boolean } }
  | { type: 'update.status'; payload: AppUpdateStatus }
  | { type: 'media.resolve.updated'; payload: MediaResolution }
  | { type: 'tools.updated'; payload: ToolsStatus }
  | { type: 'extension.status'; payload: ExtensionStatus }
  | { type: 'snapshot'; payload: { boot_id: string; stats: Stats | null; rows: Row[] } }
  | { type: 'task.created' | 'task.updated' | 'task.completed' | 'task.failed'; payload: Row }
  | { type: 'task.state_changed'; payload: { from: TaskStatus; row: Row } }
  | { type: 'task.removed'; payload: { id: string; rev: number } }
  | { type: 'task.progress_batch'; payload: { at_ms: number; items: Progress[] } }
  | { type: 'task.segment_map'; payload: { id: string; rev: number; map: string } }
  | { type: 'task.inspector_tick'; payload: { at_ms: number; progress: Progress; workers: WorkerInfo[] } }
  | { type: 'global.stats'; payload: Stats }
  | { type: 'settings.updated'; payload: { rev: number } }
  | { type: 'catalog.invalidated'; payload: { catalog_rev: number } }
  | { type: 'transport.closed'; payload: Record<string, never> };

export function needsSourceRefresh(row: Row) {
  return row.status === 'failed' && [row.error?.code, row.diagnostic_code].some(code =>
    code === 'AUTH_EXPIRED' || code === 'MEDIA_URL_EXPIRED' || code === 'SOURCE_IDENTITY_UNVERIFIED');
}

export const ACTIVE_STATUSES: ReadonlySet<TaskStatus> = new Set([
  'queued',
  'probing',
  'running',
  'pausing',
  'verifying',
  'muxing',
  'finalizing',
]);
