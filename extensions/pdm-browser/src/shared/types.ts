/**
 * Canonical TypeScript contracts for pdm-browser.
 * Wire shapes match docs/protocol-and-ipc.md §5–6 and docs/media-extension-ux.md §7–8.
 */

import type { PillSlot } from '@/config/defaults';
import type { DirectStreamTrack } from '@/shared/media-extractors';

// ── Wire Protocol (protocol-and-ipc.md §6) ───────────────────────────────────

export type BrowserKind = 'chrome' | 'edge' | 'brave';
export type TaskKind = 'http' | 'media_hls' | 'media_dash' | 'bittorrent';
export type TaskCategory = 'documents' | 'video' | 'audio' | 'archives' | 'software' | 'images' | 'other';
export type TrackRole = 'video' | 'audio' | 'muxed';
export type ContainerFmt = 'original' | 'mp4' | 'mkv' | 'webm' | 'm4a';
export type EncryptionKind = 'none' | 'aes128' | 'drm' | 'unknown';
export type DrmScheme = 'widevine' | 'fairplay' | 'playready' | 'sample_aes' | 'unknown';
export type MediaProtocol = 'hls' | 'dash' | 'progressive';
export type WireManifestFormat = 'hls' | 'dash' | 'paired' | 'progressive';

export interface WireError {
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
  referer?: string;
  origin?: string;
  'user-agent'?: string;
  accept?: string;
  'accept-language'?: string;
  'content-type'?: string;
}

export interface HttpSource {
  type: 'http';
  url: string;
  method?: 'GET' | 'POST';
  headers?: HttpHeaders;
  post_body_base64?: string | null;
}

export interface MagnetSource {
  type: 'magnet';
  uri: string;
}

export type DownloadSource = HttpSource | MagnetSource;

export interface Track {
  id: string;
  role: TrackRole;
  label?: string | null;
  codec: string | null;
  language: string | null;
  width: number | null;
  height: number | null;
  fps_milli: number | null;
  hdr?: boolean;
  bitrate_bps: number | null;
  estimated_bytes: number | null;
  encryption: EncryptionKind;
  drm_scheme: DrmScheme | null;
  segment_count: number | null;
}

export interface Variant {
  id: string;
  primary_id: string;
  audio_ids: string[];
  containers: ContainerFmt[];
  estimated_bytes: number | null;
}

export interface Manifest {
  protocol: MediaProtocol;
  is_live: boolean;
  duration_ms: number | null;
  fingerprint: string; // 64-hex SHA-256
  tracks: Track[];
  variants: Variant[];
}

export interface Selection {
  fingerprint: string;
  variant_id: string;
  primary_id: string;
  audio_id: string | null;
  container: ContainerFmt;
}

export interface ProbeInfo {
  kind: TaskKind;
  filename: string;
  total_bytes: number | null;
  resumable: boolean | null;
  mime: string | null;
  protocol: 'h1' | 'h2' | 'h3' | 'bt' | null;
  media: Manifest | null;
  suggested_category: TaskCategory;
  suggested_path: string;
}

export interface MatchRule {
  site?: string;
  mime?: string;
  extension?: string;
}

export interface InterceptionRuleEntry {
  match: MatchRule;
  action: 'skip' | 'intercept';
}

export interface InterceptionRules {
  paused: boolean;
  paused_sites: string[];
  min_bytes: number;
  unknown_size: 'skip' | 'allow';
  default_action: 'skip' | 'intercept';
  rules: InterceptionRuleEntry[];
}

export interface RulesSync {
  rev: number;
  interception: InterceptionRules;
}

export interface HelloPayload {
  capabilities?: string[];
  profile_id: string;
  browser: BrowserKind;
  extension_version: string;
}

export interface WelcomePayload {
  capabilities?: string[];
  running: boolean;
  daemon_version: string | null;
  boot_id: string | null;
  rules: RulesSync | null;
}

export interface CapturePayload {
  incognito?: boolean;
  capture_id: string;
  browser_download_id: number;
  source: HttpSource;
  filename: string | null;
  size_bytes: number | null;
  mime: string | null;
  tab_id: number | null;
  page_origin: string | null;
  page_title?: string | null;
  rules_rev: number;
}

export type DecisionPayload =
  | { accepted: true; task_id: string; state: 'prepared' | 'committed' }
  | { accepted: false; fallback_to_browser: true; reason: string };

export interface HandoffPayload {
  capture_id: string;
}

export interface HandoffStatePayload {
  draft_id?: string; filename?: string;
  state: 'unknown' | 'prepared' | 'committed' | 'aborted';
  task_id: string | null;
}

export interface BrowserProbePayload {
  source: HttpSource;
  manifest_body?: string | null;
  page_title?: string | null;
  hint?: Manifest;
}

export interface BrowserMediaPayload {
  confirm?: boolean;
  hint?: Manifest;
  tracks?: Record<string, {url: string; backup_urls: string[]; container: string}>;
  source: HttpSource;
  selection: Selection;
  manifest_body?: string | null;
  manifest_format?: WireManifestFormat;
  audio_url?: string | null;
  video_size?: number | null;
  audio_size?: number | null;
  filename?: string | null;
  page_title?: string;
}

export interface DownloadCreateItem {
  incognito?: boolean;
  source: DownloadSource;
  filename?: string | null;
  page_title?: string | null;
  page_origin?: string | null;
}

export interface DownloadCreatePayload {
  confirm?: boolean;
  items: DownloadCreateItem[];
  mode?: 'start' | 'configure';
}

export interface UiOpenPayload {
  view?: 'tasks' | 'settings' | 'confirm' | 'engines';
  task_id?: string | null;
}

export interface NativeRequest<TType extends string = string, TPayload = unknown> {
  id: string;
  type: TType;
  version: 1;
  payload: TPayload;
}

export interface NativeResponse<TType extends string = string, TPayload = unknown> {
  id: string;
  type: `${TType}.result` | 'error';
  version: 1;
  payload: TPayload;
}

export interface MediaPreferences {
  quality_preset: string;
  max_height: number | null;
  prefer_fps60: boolean;
  prefer_hdr: boolean;
  default_container: ContainerFmt;
  auto_download_preferred: boolean;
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
export interface MediaResolution {
  expires_ms?: number; recommended_variant_id?: string;
  resolution_id: string;
  revision: number;
  status: 'resolving' | 'ready' | 'failed' | 'canceled';
  plan: {
    identity: { provider: string; id: string; part: string | null };
    metadata: {
      title: string; uploader: string | null; duration_ms: number | null;
      thumbnail_url?: string; thumbnail_id: string | null; site_name: string;
    };
    variants: MediaVariant[];
    audio_tracks: Array<{
      id: string; codec: string; language: string | null; bitrate_bps: number | null;
      estimated_bytes: number | null; container: string;
    }>;
    subtitles: Array<{ id: string; language: string; format: string; automatic: boolean }>;
  } | null;
  error: WireError | null;
}
export interface ResolvedDownload {
  confirm?: boolean;
  resolution_id: string;
  revision: number;
  variant_id: string;
  audio_id?: string;
  container?: ContainerFmt;
  directory?: string;
  filename?: string;
  start?: boolean;
  request_id?: string;
}
export interface TaskRow {
  id: string;
  rev: number;
  done_bytes: number;
  total_bytes: number | null;
  speed_Bps: number;
  eta_ms: number | null;
  fraction_ppm: number | null;
  status: 'queued' | 'probing' | 'running' | 'pausing' | 'paused' | 'verifying' | 'muxing' |
    'finalizing' | 'completed' | 'failed' | 'canceled' | 'deleting';
  filename: string;
  updated_ms: number;
  error: WireError | null;
  thumbnail_id: string | null;
  quality_label: string | null;
  protocol: 'h1' | 'h2' | 'h3' | 'bt' | null;
  active_connections: number;
  kind: TaskKind;
  is_media: boolean;
  category: TaskCategory;
  host: string | null;
  priority: number;
  created_ms: number;
  completed_ms: number | null;
}
export interface SettingsUpdate {
  rev: number;
  locale: 'zh-CN' | 'en-US';
  media_preferences: MediaPreferences;
}
export type NativeEvent = { id: null; version: 1 } & (
  | { type: 'rules.sync'; payload: RulesSync }
  | { type: 'media.resolve.updated'; payload: MediaResolution }
  | { type: 'draft.retry'; payload: { id: string; url: string } }
  | { type: 'draft.removed'; payload: { id: string; confirmed: boolean } }
  | { type: 'media.task.updated'; payload: TaskRow }
  | { type: 'settings.updated'; payload: SettingsUpdate }
);
export interface SessionView {
  tabId: number;
  frameId: number;
  url: string;
  generation: number;
  cid?: string;
  result?: MediaResolution;
  error?: string;
}

// ── Extension Domain Models ──────────────────────────────────────────────────

export type DaemonConnectionStatus =
  | 'connected'
  | 'daemon_offline'
  | 'host_not_found'
  | 'host_forbidden'
  | 'host_exited'
  | 'connecting';

export interface ConnectionState {
  status: DaemonConnectionStatus;
  daemonVersion: string | null;
  bootId: string | null;
  rulesRev: number;
  lastErrorCode: string | null;
  explicitlyQuit: boolean;
}

export interface ExtensionSettings {
  locale: SettingsUpdate['locale'];
  lowInterference: boolean;
  allowSiteCookies: boolean;
  qualityHeight: number;
  preferFps60: boolean;
  container: ContainerFmt;
  mediaPreferences?: MediaPreferences;
  backendLocale?: SettingsUpdate['locale'];
  pillMode: 'smart' | 'toolbar-only';
  interceptIncognito: boolean;
  forceShiftAlt: boolean;
  interceptMagnet: boolean;
  toast: {
    pillSends: boolean;
    otherSends: boolean;
  };
  codecPreference: 'compatibility' | 'efficiency';
  preferHdr: boolean;
}

export interface SiteOverride {
  cookies?: boolean;
  pill?: 'on' | 'off';
  intercept?: boolean;
  updatedAt?: number;
}

export interface LocalPauseState {
  until_ms: number | null;
  scope: 'global' | string | null; // 'global' or etld1
}

export interface SentTaskRecord {
  waiting?: boolean;
  task_id: string;
  filename: string;
  sent_at_ms: number;
  url?: string;
}

export interface MediaItem {
  mediaKey: string;
  tabId: number;
  frameId: number;
  frameOrigin: string;
  pageUrl: string;
  pageTitle: string;
  url: string;
  protocol: MediaProtocol;
  mime: string | null;
  sizeBytes: number | null;
  manifestBody: string | null;
  manifest: Manifest | null;
  /** Whether authoritative media.probe has already succeeded. */
  probed: boolean;
  /** Captured auth headers (kept in SW memory only; NEVER persisted to storage). */
  headers?: HttpHeaders;
  drmScheme: DrmScheme | null;
  adScore: number;
  firstSeenMs: number;
  updatedMs: number;
  /** Associated progressive/variant active URLs. */
  activeVariantUrl?: string | null;
  /** Direct adaptive/MSE track map (kept in SW memory only; NEVER persisted to storage). */
  directTracks?: Record<string, DirectStreamTrack>;
  /** Site-scoped grouping key (e.g. "yt:dQw4w9WgXcQ", "bili:BV1xx"). */
  siteGroupKey?: string | null;
  /** Client-sent status per variant/track ID in this page lifecycle. */
  sentVariants: string[];
}

/** Public view of MediaItem safe for content script / popup / session snapshot (no cookies/auth). */
export type SafeMediaItem = Omit<MediaItem, 'headers' | 'manifestBody' | 'directTracks'> & {
  hasInlineManifest: boolean;
};

export interface PendingHandoffJournalEntry {
  browser_download_id: number;
  created_ms: number;
  phase: 'prepare_sent' | 'abort_pending' | 'prepared' | 'canceling' | 'canceled';
  method?: 'GET' | 'POST';
}

export interface GestureEvent {
  t: number;
  alt: boolean;
  shift: boolean;
  ctrl: boolean;
  href: string;
  kind: 'pointer' | 'click';
  frameUrl: string;
}

export interface BatchLinkItem {
  url: string;
  filename: string;
  text: string;
  category: TaskCategory;
  extension: string;
  selected: boolean;
}

// ── Internal Extension Messaging ─────────────────────────────────────────────

export type ContentToSwMessage =
  | { type: 'resolve.start'; cookies?: boolean; tabId?: number; frameId?: number; retry?: boolean }
  | { type: 'resolve.download'; tabId?: number; request: ResolvedDownload }
  | { type: 'task.reveal'; task_id: string }
  | {
      type: 'main.manifest';
      url: string;
      protocol: 'hls' | 'dash';
      manifestBody: string | null;
      pageTitle: string;
      frameOrigin: string;
      isVast?: boolean;
    }
  | {
      type: 'main.eme';
      keySystem: string;
      drmScheme: DrmScheme;
      frameOrigin: string;
    }
  | {
      type: 'main.yt_player';
      data: unknown;
      pageUrl: string;
      pageTitle: string;
      frameOrigin: string;
      visitorData?: string | null;
      authUser?: string | null;
    }
  | {
      type: 'main.bili_playinfo';
      data: unknown;
      pageUrl: string;
      pageTitle: string;
      frameOrigin: string;
    }
  | {
      type: 'main.perf_urls';
      urls: string[];
      pageUrl: string;
      pageTitle: string;
      frameOrigin: string;
    }
  | {
      type: 'content.spa_navigate';
      generation: number;
      cidChanged?: boolean;
      url: string;
      pageTitle: string;
    }
  | {
      type: 'content.video_hint';
      src: string | null;
      durationSec: number | null;
      pageTitle: string;
      frameOrigin: string;
    }
  | {
      type: 'gesture';
      t: number;
      alt: boolean;
      shift: boolean;
      ctrl: boolean;
      href: string;
      kind: 'pointer' | 'click';
      frameUrl: string;
    }
  | {
      type: 'force.download';
      url: string;
      filename?: string | null;
      pageTitle: string;
      pageOrigin: string;
    }
  | {
      type: 'force.magnet';
      uri: string;
      pageTitle: string;
      pageOrigin: string;
    }
  | {
      type: 'media.request_tab_items';
      generation: number;
    }
  | {
      type: 'media.probe_item';
      tabId?: number;
      mediaKey: string;
    }
  | {
      type: 'media.download_item';
      tabId?: number;
      requestId?: string;
      mediaKey: string;
      selection: Selection;
      configure?: boolean;
    }
  | {
      type: 'media.dismiss';
      scope: 'video' | 'site' | 'global';
      mediaKey: string;
      etld1: string;
    }
  | {
      type: 'media.undo_dismiss';
      scope: 'video' | 'site' | 'global';
      mediaKey: string;
      etld1: string;
      previousOverride?: SiteOverride;
    }
  | {
      type: 'ui.open_pdm';
      view?: 'tasks' | 'settings' | 'confirm' | 'engines';
      task_id?: string | null;
    }
  | {
      type: 'intercept.use_chrome';
      url: string;
    }
  | {
      type: 'pill.save_slot';
      etld1: string;
      slot: PillSlot;
    }
  | {
      type: 'popup.get_state';
      tabId: number;
    }
  | {
      type: 'popup.set_pause';
      durationMs: number | null; // null = indefinite, 0 = resume
      scope: 'global' | string;
    }
  | {
      type: 'popup.toggle_site';
      etld1: string;
      field: 'pill' | 'intercept';
      value: boolean;
    }
  | {
      type: 'popup.update_settings';
      patch: Partial<ExtensionSettings>;
    }
  | {
      type: 'popup.probe_connection';
    }
  | {
      type: 'batch.get_links';
    }
  | {
      type: 'batch.submit';
      items: Array<{ url: string; filename: string }>;
      pageTitle: string;
      pageOrigin: string;
    };

export type SwToContentMessage =
  | { type: 'sw.task'; task: TaskRow }
  | { type: 'sw.started'; waiting?: boolean; media?: boolean; id: string; filename: string }
  | { type: 'sw.draft_canceled'; id: string }
  | {
      type: 'sw.media_updated';
      session?: SessionView;
      generation: number;
      items: SafeMediaItem[];
      connection: ConnectionState;
      settings: ExtensionSettings;
      siteOverride: SiteOverride | null;
      dismissedKeys: string[];
      savedSlot: PillSlot | null;
    }
  | {
      type: 'sw.toast';
      text: string;
      filename?: string;
      taskId?: string | null;
      fallbackUrl?: string | null;
      undo?: { label: string; scope: 'video' | 'site' | 'global'; mediaKey: string; etld1: string };
      durationMs?: number;
    }
  | {
      type: 'sw.command';
      command: 'open-media-picker' | 'send-best-quality' | 'toggle-site-interception';
    }
  | {
      type: 'sw.collect_links';
      selectionOnly: boolean;
    };
