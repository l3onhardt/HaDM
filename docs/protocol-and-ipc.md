# PDM Local IPC, Browser Native Messaging & Persistence Specification (v1)

> **Status:** Phase 1 Contract Freeze (Ready for Phase 2 Parallel Rust / UI / Extension Implementation)  
> **Co-Design Attribution:** Co-designed and audited with **Codex CLI (`default/gpt-6.3-astra`, high reasoning effort)**. All JSON request/response/event schemas were validated against JSON Schema Draft 2020-12, the 13-table SQLite `STRICT` DDL was execution-tested in SQLite, and the 128-bin Segment Map wire size was verified (`≤ 291 bytes` including WebSocket frame header for a 50 GiB / 819,200-chunk file).  
> **Companion Specification:** [architecture.md](architecture.md) (Process model, crate DAG, zero-merge storage, adaptive networking, media engine) and [idm-analysis.md](idm-analysis.md) (MV3 sniffing & interception baseline).

---

## 1. Key Protocol & Persistence Decisions (Co-Designed with GPT-6.3 Astra High)

| Priority | Problem Audited | Binding v1 Design Decision |
|---|---|---|
| **P0** | Binding `127.0.0.1` by default exposes localhost CSRF, DNS rebinding, and cross-user probing from malicious browser pages | **Windows Named Pipe is the sole default production transport**, carrying standard **HTTP/1.1 REST (`/api/v1/...`) + WebSocket (`/api/v1/events`, `/api/v1/native`)** over a user-SID ACL-protected byte stream (`PIPE_REJECT_REMOTE_CLIENTS`). Loopback `127.0.0.1` is disabled by default (opt-in dev/3rd-party mode only). |
| **P0** | Cancelling a Chrome download before daemon durably persists it causes silent download loss on crash | **Two-Phase Browser Handoff (`prepare` → browser `cancel` → `commit`/`abort`)** backed by the `handoffs` SQLite table with idempotent `capture_id` reconciliation. |
| **P0** | Refreshing an expired CDN URL could silently splice bytes from a different file version | **Strict Resource Identity Verification (`refresh-source`)** requiring strong validator (`ETag` / trusted `SHA-256` / verified media init+timeline identity) and `generation` fencing. |
| **P0** | SQLite `done_bytes` advancing ahead of flushed disk bytes causes corrupt resumes after power loss | **Strict Commit Ordering:** `.pdm.part` `FlushFileBuffers` → `.pdm.meta.tmp` flush + `ReplaceFileW` → SQLite `checkpoint_seq` commit. |
| **P0** | SQLite `PRAGMA synchronous = NORMAL` in WAL mode can lose recently acknowledged browser handoffs on sudden power loss | **Single-Writer SQLite Actor + `PRAGMA journal_mode = WAL` + `PRAGMA synchronous = FULL` + `SQLite ≥ 3.51.3`** (fixes March 2026 WAL-reset bug) + `temp_store = FILE`. |
| **P1** | High-frequency progress & bitmap telemetry floods IPC, React re-renders, and CPU | **Scoped WebSocket Subscriptions** (`rows ≤ 64`, `maps ≤ 16`, single `inspect` task) + **Fixed 96-byte (128-char Base64URL) 128-bin Segment Map** (`≤ 291 B` on wire) sampled at 10–20 Hz and interpolated to 60 fps in Canvas 2D. |
| **P1** | Plaintext cookies, `Authorization` tokens, and signed CDN query strings leak via SQLite, WAL, logs, or UI state | **Windows Current-User DPAPI (`CryptProtectData` with `CRYPTPROTECT_UI_FORBIDDEN`)** bound to `(version, task_id, purpose)` for all sensitive URLs/headers/trackers, scrubbed transactionally on task `completed` / `canceled`. |

---

## 2. Local Transport, Discovery & Security Model (Windows 11)

### 2.1 Transport Architecture

```mermaid
flowchart LR
    UI["React UI (WebView2)"] -->|"Tauri invoke / Channel\n(no tokens in JS)"| TA["src-tauri Adapter"]
    CLI["pdm-cli"] --> IPC["pdm-ipc Client"]
    TA --> IPC
    EXT["Chrome / Edge / Brave MV3"] -->|"4B LE JSON stdio"| NH["pdm-native-host"]
    NH --> IPC
    IPC -->|"HTTP/1.1 + WebSocket over Named Pipe"| DAEMON["pdm-daemon\n(IPC Router + SQLite Actor)"]
    DAEMON <-->|"Sibling Control Pipe (.ctl)"| XFER["pdm-transfer\n(On-Demand Engine Worker)"]
```

- **Default Production Endpoint (Windows):**
  ```text
  \\.\pipe\PDM\v1\<sid_hash>\<instance_nonce>
  ```
  - `sid_hash = hex(SHA256(Windows User SID))[0..24]`
  - `instance_nonce = hex(CSPRNG(16 bytes))`
  - Sibling internal control pipe for `pdm-daemon ↔ pdm-transfer`: `\\.\pipe\PDM\v1\<sid_hash>\<instance_nonce>.ctl`
  - Unix equivalent: `$XDG_RUNTIME_DIR/pdm/pdm-v1.sock` (`0600`).
- **Why HTTP/1.1 + WebSocket over Named Pipe?** Reuses standard `hyper` / `axum` / `tokio-tungstenite` semantics (logical `Host: pdm.local`, custom connector — zero DNS lookup), while completely eliminating TCP port conflicts, firewall popups, and browser webpage CSRF/DNS-rebinding surfaces.

### 2.2 Runtime Discovery & Single-Instance Lock

- **Runtime Directory:** `%LOCALAPPDATA%\PDM\` (non-inheriting DACL: Current User SID `Full Control`, `SYSTEM` `Full Control`, zero access to other users / Anonymous / Network).
- **Single-Instance Mutex:** `%LOCALAPPDATA%\PDM\daemon.lock` opened via `CreateFileW` with `dwShareMode = 0`, held for the lifetime of `pdm-daemon.exe`.
- **Runtime Discovery File (`%LOCALAPPDATA%\PDM\runtime.json`, atomically written after DB recovery & pipe bind):**
  ```json
  {
    "version": 1,
    "transport": "named_pipe",
    "endpoint": "\\\\.\\pipe\\PDM\\v1\\8f314ce22c830dc8f01915ef\\95d047686d879562db181590a47fb30e",
    "pid": 14832,
    "process_start_filetime": "134128379001234567",
    "boot_id": "12345678-1234-4234-8234-123456789abc",
    "token": "BASE64URL_NO_PAD_32_RANDOM_BYTES_43_CHARS",
    "created_ms": 1797283200000
  }
  ```
  - `boot_id` and `token` (256-bit CSPRNG, Base64URL no-pad) rotate on every daemon startup.
  - On shutdown, daemon deletes `runtime.json` only if its `boot_id` matches (prevents stale instance clobbering a newer one).

### 2.3 Named Pipe ACLs, Mutual Verification & Principal Permissions

- **Pipe Creation Flags:** `PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE` (first instance), `PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS`.
- **Win32 Pipe Access Caveat:** Never grant broad `GENERIC_WRITE` to pipe clients (`FILE_APPEND_DATA` aliases `FILE_CREATE_PIPE_INSTANCE` on Windows pipes). Grant explicit `FILE_READ_DATA | FILE_WRITE_DATA | SYNCHRONIZE` + necessary attributes to Current User SID.
- **Mutual Peer Verification:**
  1. **Client checks Server:** Call `GetNamedPipeServerProcessId`, verify PID, process creation time (`process_start_filetime`), Current User SID, and expected install path (plus Authenticode publisher signature in signed releases) *before* sending `Authorization: Bearer <token>`.
  2. **Server checks Client:** Inspect client PID, User SID, integrity level, executable identity (in signed releases), and constant-time compare Bearer token. `X-PDM-Client` is diagnostic only — never trusted for authorization.
- **Principal Permission Matrix:**
  - `pdm-ui` & `pdm-cli`: Full task/settings/rules/file-action access; explicit `POST /tasks/{id}/sensitive` required for decrypted URLs/headers.
  - `pdm-native-host`: Strictly scoped to `/api/v1/native` (interception handoff, rules sync, media probe/download); **cannot** modify settings/rules, list all tasks, open local files, or supply arbitrary filesystem paths.

### 2.4 Auto-Spawn & Single-Winner Race Protocol

1. Client reads `runtime.json`, verifies server PID/pipe, and calls `GET /api/v1/health`.
2. If missing/stale: client spawns trusted absolute install path of `pdm-daemon.exe` (never via `PATH`, `CREATE_NO_WINDOW`, **never inheriting** Native Messaging `stdin/stdout/stderr` handles).
3. Multiple simultaneous clients racing to spawn are serialized by `daemon.lock`; losing daemon processes exit cleanly while clients retry with jittered backoff (`25, 50, 100, 200, 400, 500 ms`, ±20%, default 5s timeout; 1.5s budget for browser auto-interception fallback).
4. **Explicit Quit Respect:** If the user explicitly quits PDM from the tray, or closes `pdm-ui` with `settings.close_to_tray == false` (which calls `POST /api/v1/shutdown`), daemon drains active checkpoints, persists quit intent, and exits so passive background pings/rule syncs do not respawn it; explicit user-initiated downloads or opening `pdm-ui` clear the flag and wake the daemon.

### 2.5 Optional Explicit Loopback Mode (Disabled by Default)

If explicitly enabled by user config for local third-party scripts:
- Bind strictly `127.0.0.1:<OS-ephemeral-port>` (no `0.0.0.0`, no IPv6).
- Require exact `Host: 127.0.0.1:<actual_port>`; reject any request containing an `Origin` header (including `Origin: null`), reject CORS preflights, require `Authorization: Bearer <loopback-token>` on every endpoint including `/health` and WS Upgrade (separate token & scope from Named Pipe), and forbid tokens in query strings or cookies.

---

## 3. Local HTTP REST API (`/api/v1`)

### 3.1 Wire Conventions, Idempotency & Optimistic Concurrency

- **Base URL (over Named Pipe):** `http://pdm.local/api/v1`
- **Headers:** `Authorization: Bearer <token>`, `X-Request-ID: <uuidv4>`, `Content-Type: application/json`, response includes `Cache-Control: no-store`.
- **Data Units:** Lowercase UUIDs (UUIDv7 for tasks, UUIDv4 for requests); UTC epoch milliseconds (`*_ms`); bytes (`*_bytes`); transfer speed in bytes/sec (`*_Bps`); media bitrate in bits/sec (`*_bps`); half-open byte ranges `[start_byte, end_excl)`; progress `fraction_ppm` (`0..=1_000_000`); JSON integers bounded to IEEE-754 safe range `0..=9007199254740991`. Limits: request body `≤ 1 MiB`, response body `≤ 4 MiB`, max JSON depth `24`, reject duplicate JSON keys (`#[serde(deny_unknown_fields)]`).
- **Idempotency (`Idempotency-Key: <uuidv4>`):** Mandatory on all state-mutating `POST`/`PUT`/`PATCH`/`DELETE`. Daemon stores `(principal, key, HMAC-SHA256(canonical_request), http_status, result_json)` in the same SQLite transaction (7-day TTL). Replaying the same key with the same payload returns the original response; replaying with a different payload returns `409 IDEMPOTENCY_CONFLICT`.
- **Optimistic Concurrency (`If-Match: "<rev>"`):** Mandatory on `PATCH /tasks/{id}`, lifecycle mutations, `refresh-source`, `DELETE /tasks/{id}`, `PUT /rules`, and `PATCH /settings`. Telemetry ticks do **not** increment `rev`; persisted business/state changes increment `rev`. Missing header → `428 PRECONDITION_REQUIRED`; stale `rev` → `412 REVISION_CONFLICT` with `details.current_rev`.

### 3.2 Unified Error Envelope

```json
{
  "request_id": "12345678-1234-4234-8234-123456789abc",
  "error": {
    "code": "REVISION_CONFLICT",
    "message": "The task changed after it was loaded.",
    "retryable": false,
    "details": { "current_rev": 18 }
  }
}
```

- **HTTP Error Codes:** `400` (`INVALID_JSON`, `INVALID_QUERY`), `401` (`AUTH_REQUIRED`, `AUTH_INVALID`), `403` (`CLIENT_FORBIDDEN`, `ORIGIN_REJECTED`, `PATH_FORBIDDEN`), `404` (`TASK_NOT_FOUND`), `409` (`INVALID_STATE`, `IDEMPOTENCY_CONFLICT`, `PATH_CONFLICT`, `SOURCE_CHANGED`, `SOURCE_IDENTITY_UNVERIFIED`, `MANIFEST_CHANGED`, `CURSOR_EXPIRED`), `410` (`SECRET_EXPIRED`), `412` (`REVISION_CONFLICT`), `413` (`PAYLOAD_TOO_LARGE`), `415` (`UNSUPPORTED_MEDIA_TYPE`), `422` (`VALIDATION_ERROR`, `UNSUPPORTED_SOURCE`, `UNSUPPORTED_ENCRYPTION`, `UNSUPPORTED_LIVE`, `INVALID_TRACK_SELECTION`, `MUXER_UNAVAILABLE`), `428` (`PRECONDITION_REQUIRED`), `429` (`RATE_LIMITED`), `500` (`STORAGE_ERROR`), `502` (`UPSTREAM_ERROR`), `503` (`DAEMON_STARTING`, `DAEMON_DRAINING`, `STORAGE_BUSY`), `504` (`PROBE_TIMEOUT`), `507` (`DISK_FULL`).
- **Task Execution Error Codes (persisted in `task.error.code`):** `AUTH_EXPIRED`, `HTTP_FORBIDDEN`, `RANGE_UNSUPPORTED`, `NETWORK_TIMEOUT`, `DNS_FAILED`, `TLS_FAILED`, `CHECKSUM_MISMATCH`, `MEDIA_SEGMENT_MISSING`, `MUX_FAILED`, `MUXER_UNAVAILABLE`, `DISK_FULL`, `FILE_LOCKED`, `FILE_IDENTITY_CHANGED`, `CHECKPOINT_INVALID`, `RECOVERY_REQUIRED`.
- **Redaction Rule:** Never interpolate signed URLs, cookies, tokens, or raw upstream bodies into `error.message` or `details`.

### 3.3 Endpoint Catalog

| Method | Path | Headers | Request | Response (Status) |
|---|---|---|---|---|
| `GET` | `/health` | Auth | — | `Health` (`200`) |
| `GET` | `/stats` | Auth | — | `Stats` (`200`) |
| `POST` | `/probe` | Auth | `Probe` | `Info` (`200`) |
| `GET` | `/tasks` | Auth | Query params | `Page` (`200`) |
| `GET` | `/tasks/{id}` | Auth | — | `Detail` (`200`) |
| `POST` | `/tasks` | Auth, `Idempotency-Key` | `Create` | `Row` (`201`) |
| `POST` | `/tasks/media` | Auth, `Idempotency-Key` | `CreateMedia` | `Row` (`201`) |
| `PATCH` | `/tasks/{id}` | Auth, `Idempotency-Key`, `If-Match` | `Edit` | `Row` (`200`) |
| `POST` | `/tasks/{id}/pause` | Auth, `Idempotency-Key`, `If-Match` | `{}` | `Row` (`200`/`202`) |
| `POST` | `/tasks/{id}/resume` | Auth, `Idempotency-Key`, `If-Match` | `{}` | `Row` (`200`) |
| `POST` | `/tasks/{id}/cancel` | Auth, `Idempotency-Key`, `If-Match` | `{}` | `Row` (`200`) |
| `POST` | `/tasks/{id}/retry` | Auth, `Idempotency-Key`, `If-Match` | `{}` | `Row` (`200`) |
| `POST` | `/tasks/{id}/refresh-source` | Auth, `Idempotency-Key`, `If-Match` | `Refresh` | `Row` (`200`) |
| `DELETE` | `/tasks/{id}?delete_file=false` | Auth, `Idempotency-Key`, `If-Match` | — | `Removal` (`200`/`202`) |
| `POST` | `/tasks/batch` | Auth, `Idempotency-Key` | `Batch` | `BatchResult` (`200`) |
| `POST` | `/tasks/{id}/open` | Auth | `{}` | `Action` (`200`) |
| `POST` | `/tasks/{id}/reveal` | Auth | `{}` | `Action` (`200`) |
| `POST` | `/tasks/{id}/sensitive` | Auth (UI/CLI only) | `Sensitive` | `Secret` (`200`) |
| `GET` | `/rules` | Auth | — | `RulesView` (`200`) |
| `PUT` | `/rules` | Auth, `Idempotency-Key`, `If-Match` | `Rules` | `RulesView` (`200`) |
| `GET` | `/settings` | Auth | — | `SettingsView` (`200`) |
| `PATCH` | `/settings` | Auth, `Idempotency-Key`, `If-Match` | `Patch` | `SettingsView` (`200`) |
| `POST` | `/shutdown` | Auth (UI/CLI only), `Idempotency-Key` | `{}` | `Shutdown` (`202`) |
| `GET` | `/events` | Auth, WS Upgrade (`pdm.events.v1`) | `Subscribe` | `Event` (`101`) |
| `GET` | `/native` | Auth (Native Host), WS Upgrade (`pdm.native.v1`) | Native JSON | Native JSON (`101`) |

### 3.4 Representative Endpoint Payloads & Semantics

#### `GET /api/v1/health` & `GET /api/v1/stats`
```json
// GET /api/v1/health
{
  "api": 1,
  "version": "0.1.0",
  "boot_id": "12345678-1234-4234-8234-123456789abc",
  "state": "ready",
  "daemon_rss_bytes": 9856614,
  "capabilities": [
    "http", "https", "http2",
    "media.hls.vod", "media.dash.vod", "media.progressive",
    "media.mux.mp4", "media.mux.mkv",
    "source.refresh", "telemetry.map128", "native.handoff.v1"
  ]
}
```
*(Capabilities dynamically omit `media.mux.*` if FFmpeg is unavailable, and add `http3` / `bittorrent` in Phase 3/4 so UI toggles cleanly without version sniffing. `daemon_rss_bytes` reports `pdm-daemon` Private Working Set in bytes, or `null` if unavailable.)*

```json
// GET /api/v1/stats
{
  "at_ms": 1797283200000,
  "total": 133,
  "active": 3, "queued": 2, "paused": 4, "completed": 123, "failed": 1,
  "media": 19, "torrents": 0,
  "by_category": {
    "documents": 14, "video": 28, "audio": 9, "archives": 31,
    "software": 22, "images": 29, "other": 0
  },
  "down_Bps": 27394048, "up_Bps": 0,
  "effective_limit_Bps": null,
  "session_rx_bytes": 5872025600
}
```

#### `POST /api/v1/probe` (HTTP, Media Stream, or Magnet)
- Accepts discriminated `source`:
  - `{"type": "http", "url": "https://...", "method": "GET", "headers": {...}, "post_body_base64": null}`
  - `{"type": "magnet", "uri": "magnet:?xt=urn:btih:..."}` (returns `422 UNSUPPORTED_SOURCE` until Phase 4)
  - `{"type": "torrent", "url": "https://.../file.torrent"}`
- Optional `"mode": "auto" | "media"` and optional `"manifest_body"` (UTF-8 string `≤ 384 KiB` / `393,216` chars, used when browser MAIN-world sniffer already captured a one-time signed `.m3u8`/`.mpd`).
- Budgets: 2s connect timeout, 5s HTTP probe / 10s media probe total, max 5 redirects, max 2 MiB single manifest, max 256 tracks/variants.
- Response (`Info`):
```json
{
  "kind": "media_hls",
  "filename": "Example Film.mp4",
  "total_bytes": null,
  "resumable": true,
  "mime": "application/vnd.apple.mpegurl",
  "protocol": "h2",
  "suggested_category": "video",
  "suggested_path": "D:\\Downloads\\Video\\Example Film.mp4",
  "media": {
    "protocol": "hls",
    "is_live": false,
    "duration_ms": 3600000,
    "fingerprint": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "tracks": [
      {
        "id": "v1080", "role": "video", "label": "1080p", "codec": "avc1.640028", "language": null,
        "width": 1920, "height": 1080, "fps_milli": 29970, "hdr": false, "bitrate_bps": 5000000,
        "estimated_bytes": 2250000000, "encryption": "none", "drm_scheme": null, "segment_count": 600
      },
      {
        "id": "a1", "role": "audio", "label": "English", "codec": "mp4a.40.2", "language": "en",
        "width": null, "height": null, "fps_milli": null, "hdr": false, "bitrate_bps": 128000,
        "estimated_bytes": 57600000, "encryption": "none", "drm_scheme": null, "segment_count": 600
      }
    ],
    "variants": [
      { "id": "v1", "primary_id": "v1080", "audio_ids": ["a1"], "containers": ["mp4", "mkv"], "estimated_bytes": 2307600000 }
    ]
  }
}
```
*(Exact `total_bytes` is populated only when byte length is authoritative; bitrate-derived stream estimates `sum(bitrate_bps * duration_ms / 8000)` populate `estimated_bytes`.)*

#### `GET /api/v1/tasks` & Sidebar Filter Mapping
- Repeated query params OR within a field and AND across fields: `?status=running&status=queued&category=video&is_media=true&q=ubuntu&sort=created_ms&order=desc&limit=50&cursor=<opaque>`.
- **Sidebar Mapping:**
  - `All`: no filter · `Active`: `status` in `{queued, probing, running, pausing, verifying, muxing, finalizing}` · `Completed`: `status=completed` · `Media Streams`: `is_media=true` (captures HLS, DASH, AND browser-sniffed progressive MP4/WebM!) · `Torrents`: `kind=bittorrent` · Smart Categories: `category` in `{documents, video, audio, archives, software, images, other}`.
- **Keyset Pagination:** Cursor encodes `(version, boot_id, catalog_rev, query_hash, last_sort_value, last_id, expires_ms, HMAC)` in Base64URL (5 min TTL). Telemetry updates do not bump `catalog_rev`; membership/sort changes bump `catalog_rev`. Search matches Unicode NFKC + case-folded `search_key` (`filename + host + category`).

#### `GET /api/v1/tasks/{id}` (Inspector Drawer) & `POST /api/v1/tasks/{id}/sensitive`
- `Detail` returns `task` (`Row`, including `protocol` and `active_connections` from `Progress`), redacted `display_url` (`https://cdn.example.com/…/archive.zip`), `header_names` (names only — no values!), `mime`, `final_path`, `output_bytes`, `resumable`, `max_connections`, `speed_limit_Bps`, `has_secrets`, live `workers[]` (`slot`, `host`, `protocol`, `rtt_ms`, `ewma_Bps`, `start_byte`, `end_excl`, `cursor_byte`, `track_id`, `ordinal`), `media` (`manifest`, `selection`, per-track `counts`), and in-memory 60-point 1s `history[]` (`{at_ms, speed_Bps}`) for the speed sparkline.
- `POST /api/v1/tasks/{id}/sensitive` with `{"fields": ["url", "headers"]}` decrypts DPAPI fields on explicit user click ("Reveal/Copy URL"). Returns `410 SECRET_EXPIRED` on completed/canceled tasks where credentials were scrubbed.

#### `POST /api/v1/tasks` & `POST /api/v1/tasks/media`
- `POST /api/v1/tasks`: `{ source, filename?, directory?, category?, is_media?, priority? (-10..10), max_connections? (1..32), speed_limit_Bps? (null or >= 1), start? (default true), conflict? ("rename"|"fail"), sha256? }` → `201 Row`.
- `POST /api/v1/tasks/media`: `{ source (Http), selection: { fingerprint, variant_id, primary_id, audio_id, container }, manifest_body?, filename?, directory?, category?, priority?, max_connections?, speed_limit_Bps?, start?, conflict? }` → `201 Row`. Validates `fingerprint` (`409 MANIFEST_CHANGED` if stale) and rejects DRM (`422 UNSUPPORTED_ENCRYPTION`).

#### Lifecycle State Machine & `POST /api/v1/tasks/{id}/refresh-source`
Canonical 12 `TaskStatus` values (identical in Rust, REST/WS, and SQLite):
`queued`, `probing`, `running`, `pausing`, `paused`, `verifying`, `muxing`, `finalizing`, `completed`, `failed`, `canceled`, `deleting`.
- **Transient Backoff Telemetry:** While a task remains in `status === "running"`, transient origin throttling (`429`/`503`) populates `Row.error` (`code: "RATE_LIMITED"`, `retryable: true`, `details: { upstream_status, retry_after_ms }`) and clears `Row.error` back to `null` immediately upon normal transfer recovery.
- `pause`/`cancel`/`delete` enforce an execution-epoch barrier so stopped workers can never commit stale disk writes.
- `verifying`, `muxing`, and `finalizing` reject pause/cancel mutations with `409 INVALID_STATE` in v1 to preserve atomic invariants.
- **`refresh-source`** (allowed in `paused` or `failed`): probes new URL/headers outside DB transaction, verifies strong resource identity (same origin scope + strong `ETag` + same length + valid `206` Range, or trusted `SHA-256`, or verified media init+timeline mapping; rejects filename-only or length-only matches with `409 SOURCE_IDENTITY_UNVERIFIED` / `SOURCE_CHANGED`), atomically replaces DPAPI credentials, retains 100% of verified chunks, increments `rev`, and sets status `paused`.

#### `DELETE`, `POST /api/v1/tasks/batch`, `open`/`reveal`, `Rules` & `Settings`
- `DELETE /api/v1/tasks/{id}?delete_file=false`: verifies Windows `FILE_ID_INFO` + Volume ID before deleting a published file when `delete_file=true` (returns `FILE_IDENTITY_CHANGED` instead of deleting a user-replaced file).
- `POST /api/v1/tasks/batch`: global ops (`pause_all`, `resume_all`, `clear_completed`) or targeted ops (`pause`, `resume`, `retry`, `cancel`, `remove` with `targets: [{id, rev}]`, max 500).
- `POST /api/v1/tasks/{id}/open` & `/reveal`: operates strictly on DB-verified `final_path` via Windows Shell / `SHOpenFolderAndSelectItems`, never accepting client-supplied paths.
- `GET/PUT /api/v1/rules`: manages `interception` (`paused`, `paused_sites`, `min_bytes`, `unknown_size`, `default_action`, ordered `rules[]` matching IDNA-lowercased `site`/`mime`/`extension` — zero arbitrary regex/JS), `categories[]`, `hosts[]` (`max_connections` overrides), and `schedules[]` (ISO weekdays `1..=7`, `[start_min, end_min)`, `limit_Bps`).
- `GET/PATCH /api/v1/settings`: `default_dir` (Windows Known Folder Downloads), `max_tasks` (`1..=64`, default `4`), `max_connections` (`1..=32`, default `8`), `speed_limit_Bps`, `limit_enabled`, `proxy` (`{scheme: "http"|"socks5", host, port}` or `null`), `theme` (`system|light|dark`), `tray`, `close_to_tray`, `ffmpeg_path`.

---

## 4. WebSocket Real-Time Telemetry & 128-Bin Segment Visualizer (`/api/v1/events`)

### 4.1 Handshake, Scoped Subscriptions & Sequence Rules

- Upgrade with `Sec-WebSocket-Protocol: pdm.events.v1` and `Authorization: Bearer <token>` (compression disabled to avoid per-connection zlib memory overhead).
- Client sends initial `subscribe` within 5 seconds:
  ```json
  {
    "v": 1, "type": "subscribe", "sub": 1,
    "payload": {
      "global": true, "lifecycle": true,
      "rows": ["12345678-1234-4234-8234-123456789abc"],
      "maps": ["12345678-1234-4234-8234-123456789abc"],
      "inspect": "12345678-1234-4234-8234-123456789abc",
      "hz": 10
    }
  }
  ```
  - Caps: `rows ≤ 64` (visible virtualized rows), `maps ≤ 16` (subset of `rows ∪ {inspect}`), `inspect`: single task UUID or `null`, `hz ∈ {1, 2, 5, 10, 20}` (UI list: 10 Hz; Inspector open: 20 Hz; Tray mini-popover: 2 Hz, `maps: []`).
  - **Three Distinct Sequences:** `rev` (per-task persisted version), `seq` (global committed DB mutation sequence), `n` (strictly contiguous per-WS-connection frame counter assigned at send time).
  - **Snapshot Barrier:** On every `subscribe`, daemon captures current committed `seq` and enqueues `snapshot` first before any post-barrier delta events. Clients discard events with stale `sub` or stale `rev`.

### 4.2 Event Catalog & Backpressure

| Event Type | Queue | Cadence | Payload |
|---|---|---|---|
| `snapshot` | Control (reliable) | On subscribe | `{boot_id, seq, catalog_rev, settings_rev, rules_rev, stats, rows, missing, extensions}` |
| `task.created` / `task.updated` / `task.completed` / `task.failed` | Control | On DB commit | `Row` (+ `seq`, `catalog_rev`) |
| `task.state_changed` | Control | Non-terminal transition | `{from, row}` (+ `seq`, `catalog_rev`) |
| `task.removed` | Control | On delete | `{id, rev}` (+ `seq`, `catalog_rev`) |
| `settings.updated` / `rules.updated` / `catalog.invalidated` | Control | On commit | `{rev}` / `{catalog_rev}` (+ `seq`) |
| `extension.status` | Control (coalesce latest) | On connect/disconnect | `{profile_id, browser, version, connected, rules_rev}` |
| `task.progress_batch` | Telemetry (latest-wins) | `1..20 Hz` | `{at_ms, items: Progress[]}` (changed subscribed rows only) |
| `task.segment_map` | Telemetry (latest-wins) | `≤ 10 Hz` | `{id, rev, map}` (128-char Base64URL, dirty tasks only) |
| `task.inspector_tick` | Telemetry (latest-wins) | `≤ 20 Hz` | `{at_ms, progress, workers: Worker[]}` (inspected task only) |
| `global.stats` | Telemetry (latest-wins) | `≤ 10 Hz` | `Stats` |

- **Backpressure:** Each WS connection maintains a bounded Control queue (`128 events / 256 KiB` — close `1013` on overflow so client resyncs cleanly) and a bounded latest-wins Telemetry map (`128 KiB`). Max 8 concurrent WS clients, 5s write timeout, 20s ping / 10s pong. Telemetry encoding halts completely when zero subscribers exist (`0%` idle CPU).

### 4.3 Live Dynamic Segment Visualizer Wire Encoding (`≤ 291 bytes`)

Every subscribed task's segment map is encoded as a **fixed 96-byte binary buffer**, completely independent of file size (10 MiB or 50 GiB / 819,200 chunks):

```text
Bytes [0..64)  : 128 × 4-bit completion bins packed 2 per byte: byte[i] = bin[2i] | (bin[2i+1] << 4)
                 0 = empty, 1..14 = clamp(floor(15 * completed / bin_len), 1, 14), 15 = 100% complete
Bytes [64..96) : 32 × 8-bit active worker cursors indexed by Worker.slot
                 0..254 = floor(254 * cursor_byte / total_bytes), 255 = inactive slot
```

- **Wire Size (Verified):** `96 bytes` → **128 Base64URL chars** (no `=`) → **≤ 287 bytes** compact JSON envelope + **4-byte** server WS header = **≤ 291 bytes total**.
- **`O(1)` Incremental Maintenance:** `pdm-transfer` maintains `SegmentOverview { completed_bytes: [u64; 128], cursors: [u8; 32], dirty: bool }`, updating only the 1–2 intersecting bins on each 64 KiB chunk completion (zero full-bitmap scans).
- **Multi-Track Media & Future BitTorrent:** Media VOD normalizes across presentation timeline (a bin reaches `15` only when all selected audio+video tracks cover that time slice); BitTorrent normalizes across logical pieces.
- **60 fps UI Rendering:** UI decodes the 128-char map into a reused `Uint8Array(96)` per row and interpolates worker cursors smoothly in Canvas 2D via `requestAnimationFrame` (clamped to `≤ 2` telemetry intervals; halted immediately on pause/fail).

---

## 5. Chrome Native Messaging Protocol (`extensions/pdm-browser` ↔ `pdm-native-host` ↔ `pdm-daemon`)

### 5.1 Framing & Windows Registration

- **Framing (stdio):** 4-byte little-endian `u32` length prefix + UTF-8 JSON (no BOM). While Chrome allows 64 MiB ext→host and 1 MB host→ext, **PDM v1 locks asymmetric caps**:
  - `extension → host`: **`1 MiB` (`1,048,576` bytes)** max frame.
  - `host → extension`: **`512 KiB` (`524,288` bytes)** max frame.
  - `manifest_body`: **`384 KiB` (`393,216` chars)** max payload (ensuring JSON envelope + escaping never overflows the `1 MiB` frame cap; if raw manifest exceeds `384 KiB` or serialized frame exceeds `1 MiB`, extension sets `manifest_body: null` so daemon fetches by URL).
  - Lengths are validated *before* buffer allocation. `stdout` carries frames exclusively; `stderr` carries redacted diagnostics only.
- **Host Manifest Path:** `%LOCALAPPDATA%\PDM\NativeMessaging\com.pdm.native_host.json`
  ```json
  {
    "name": "com.pdm.native_host",
    "description": "PDM Download Manager Native Messaging Host",
    "path": "C:\\Program Files\\PDM\\pdm-native-host.exe",
    "type": "stdio",
    "allowed_origins": [
      "chrome-extension://<CHROME_STORE_PROD_ID>/",
      "chrome-extension://<EDGE_ADDONS_PROD_ID>/"
    ]
  }
  ```
- **Windows Registry Keys (`REG_SZ` default value = manifest absolute path):**
  - `HKCU\Software\Google\Chrome\NativeMessagingHosts\com.pdm.native_host` (used by Chrome and as Chromium fallback for Brave)
  - `HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.pdm.native_host`
  - `HKCU\Software\Chromium\NativeMessagingHosts\com.pdm.native_host`
- **Host Startup Validation:** Verify `argv[1]` matches an exact allowlisted `chrome-extension://` origin; reject unknown CLI args; bridge via `pdm.native.v1` WebSocket over Named Pipe (`/api/v1/native`).

### 5.2 Envelope, Message Catalog & `<1 ms` Local Rule Evaluation

```json
// Request (Ext -> Host -> Daemon)
{ "id": "<uuidv4>", "type": "hello", "version": 1, "payload": { "profile_id": "<uuidv4>", "browser": "chrome", "extension_version": "0.1.0" } }

// Response (Daemon -> Host -> Ext)
{ "id": "<uuidv4>", "type": "hello.result", "version": 1, "payload": { "running": true, "daemon_version": "0.1.0", "boot_id": "<uuidv4>", "rules": { "rev": 12, "interception": { ... } } } }

// Unsolicited Push Event (id MUST be null)
{ "id": null, "type": "rules.sync", "version": 1, "payload": { "rev": 13, "interception": { ... } } }
```

| Type | Request → Response | Timeout | Purpose |
|---|---|---:|---|
| `hello` | `Hello` → `Welcome` | 3s | First message on `connectNative`; binds `profile_id` and returns compiled interception rules snapshot |
| `ping` | `{}` → `Welcome` | 1s | Liveness check (does NOT respawn daemon if user explicitly quit) |
| `intercept.download` | `Capture` → `Decision` | 1.5s | Phase 1 (`prepare`) of two-phase download handoff |
| `intercept.commit` | `{capture_id}` → `HandoffState` | 3s | Phase 2 (`commit`) after browser cancels its paused download |
| `intercept.abort` | `{capture_id}` → `HandoffState` | 3s | Abort & tombstone if browser cancel failed or timed out |
| `intercept.status` | `{capture_id}` → `HandoffState` | 3s | Reconcile pending handoff after MV3 Service Worker restart |
| `media.probe` | `BrowserProbe` → `Info` (path redacted to filename) | 12s | Authoritative HLS/DASH/progressive manifest parsing (supports inline `manifest_body` ≤ 384 KiB) |
| `media.download` | `BrowserMedia` → `{task_id}` | 10s | One-click download of sniffed stream (`id` acts as idempotency key) |
| `download.create` | `BrowserCreate` → `{task_ids}` | 10s | Direct/batch non-`DownloadItem` creation (`Shift+Alt` force-capture, context menu single/batch links, `Configure in PDM…`); enforces SSRF & no-arbitrary-path rules |
| `ui.open` | `BrowserOpenUi` → `{launched}` | 3s | Open/focus `pdm-ui` (`view`: `"tasks"|"settings"`, optional `task_id`) without triggering Chrome external-protocol prompts (`pdm://launch` & `pdm://repair-browser-integration` reserved strictly for offline/broken-host recovery) |
| `rules.ack` | `{rev}` → `{}` | 2s | Confirm extension compiled new `rules.sync` revision |
| `rules.sync` | Server push (`id: null`) | — | Live push of updated interception rules / pause toggles |

- **`<1 ms` Synchronous Local Interception Decision:** Extension caches `interception` rules in `chrome.storage.local` and compiles exact-host `Set`, suffix table, MIME/extension tables, and ordered compound rules in Service Worker memory (max 256 KiB). Evaluation priority: ineligible URL (`blob:`/`data:`/`file:`/browser-internal) → `Alt`-key gesture bypass (1500 ms single-use window from content script) → global `paused` → `paused_sites` → `min_bytes`/`unknown_size` → ordered `rules[]` → `default_action`. Built-in modern exclusions suppress OS/browser component updates and `<256 KiB` UI notification chimes (`Sec-Fetch-Dest`-aware per `idm-analysis.md`).

### 5.3 Crash-Safe Two-Phase Download Handoff (`intercept.download` → `intercept.commit`)

```mermaid
sequenceDiagram
    participant B as Chrome/Edge
    participant E as MV3 Extension
    participant H as pdm-native-host
    participant D as pdm-daemon

    B->>E: downloads.onCreated + onDeterminingFilename
    E->>E: Local <1ms rule eval (+ Alt bypass check)
    E->>B: downloads.pause(browser_download_id)
    E->>E: Persist capture_id in chrome.storage.local (no cookies!)
    E->>H: intercept.download (Capture: url, method, headers, post_body_base64?, filename, size, mime, rules_rev)
    H->>D: Prepare handoff (encrypt request via DPAPI, commit handoffs row state='prepared')
    D-->>E: { accepted: true, task_id, state: "prepared" }
    E->>B: downloads.cancel(browser_download_id)
    E->>H: intercept.commit ({ capture_id })
    H->>D: Atomic TX: handoffs='committed', insert queued task, wipe handoff request_dpapi
    D-->>E: { state: "committed", task_id }
    E->>E: Clear local handoff journal
```

- **Fallback Guarantee:** If daemon is unreachable within 1.5s, returns `accepted: false`, or `prepare` times out while browser download is still paused → extension calls `intercept.abort` (writing an `aborted` tombstone so late prepares cannot resurrect) and resumes the browser download seamlessly. If Chrome already canceled and `commit` times out → extension queries `intercept.status` and retries idempotent `intercept.commit` on Service Worker wake.
- **Browser URL & SSRF Boundary:** Browser-originated sources allow `http://` and `https://` only; block `file:`, `data:`, `blob:`, UNC paths, loopback, link-local, and private RFC 1918 targets (including after DNS resolution and HTTP redirects) unless explicitly allowlisted by user LAN rules.

---

## 6. Canonical JSON Schema Definitions (Draft 2020-12)

The compact generator below defines every REST, WebSocket, and Native Messaging payload (`additionalProperties: false` everywhere; trailing `?` = optional; `N(t)` = nullable). Calling `schema("<RootName>")` produces a valid Draft 2020-12 JSON Schema for CI cross-checking against Rust `serde` structs and TypeScript interfaces.

```javascript
const D = {};
const MAX = Number.MAX_SAFE_INTEGER;
const R = x => (typeof x === "string" ? { $ref: "#/$defs/" + x } : x);
const C = x => ({ const: x });
const E = v => ({ enum: v.split(" ") });
const I = (minimum = 0, maximum = MAX) => ({ type: "integer", minimum, maximum });
const S = (maxLength, pattern) => ({ type: "string", minLength: 1, maxLength, ...(pattern ? { pattern } : {}) });
const A = (item, maxItems, minItems = 0) => ({ type: "array", items: R(item), minItems, maxItems });
const U = (...types) => ({ oneOf: types.map(R) });
const N = type => U(type, C(null));
const B = { type: "boolean" };
const n = I(), p = I(1);

function O(fields, partial = false) {
  const properties = {}, required = [];
  for (const [k, v] of Object.entries(fields)) {
    const name = k.replace(/\?$/, "");
    properties[name] = R(v);
    if (!partial && name === k) required.push(name);
  }
  return { type: "object", properties, required, additionalProperties: false, ...(partial ? { minProperties: 1 } : {}) };
}

const id = S(36, "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$");
const url = S(16384, "^https?://");
const name = S(255), path = S(32760), host = S(253), token = S(128), hash = S(64, "^[0-9a-f]{64}$");
const kind = E("http media_hls media_dash bittorrent");
const cat = E("documents video audio archives software images other");
const state = E("queued probing running pausing paused verifying muxing finalizing completed failed canceled deleting");
const proto = E("h1 h2 h3"), role = E("video audio muxed"), fmt = E("original mp4 mkv webm m4a");

D.Error = O({
  code: S(64, "^[A-Z][A-Z0-9_]*$"), message: S(512), retryable: B,
  details: O({ "field?": S(256), "current_rev?": p, "retry_after_ms?": n, "upstream_status?": I(100, 599), "reason?": token })
});
D.Failure = O({ request_id: id, error: "Error" });
D.Empty = O({});
D.Headers = O({
  "cookie?": S(16384), "authorization?": S(8192), "referer?": url, "origin?": url,
  "user-agent?": S(1024), "accept?": S(1024), "accept-language?": S(256),
  "content-type?": S(256)
});
D.Http = O({
  type: C("http"), url, "method?": E("GET POST"), "headers?": "Headers",
  "post_body_base64?": N(S(350000)) // <= ~256 KiB decoded
});
D.Magnet = O({ type: C("magnet"), uri: S(16384, "^magnet:[?]") });
D.Torrent = O({ type: C("torrent"), url });
D.Source = U("Http", "Magnet", "Torrent");

D.Track = O({
  id: token, role, "label?": N(S(128)), codec: N(token), language: N(S(35)),
  width: N(p), height: N(p), fps_milli: N(p), "hdr?": B, bitrate_bps: N(p), estimated_bytes: N(n),
  encryption: E("none aes128 drm unknown"),
  drm_scheme: N(E("widevine fairplay playready sample_aes unknown")),
  segment_count: N(n)
});
D.Variant = O({ id: token, primary_id: token, audio_ids: A(token, 32), containers: A(fmt, 5), estimated_bytes: N(n) });
D.Manifest = O({ protocol: E("hls dash progressive"), is_live: B, duration_ms: N(n), fingerprint: hash, tracks: A("Track", 256), variants: A("Variant", 256) });
D.Selection = O({ fingerprint: hash, variant_id: token, primary_id: token, audio_id: N(token), container: fmt });

D.Probe = O({ source: "Source", "mode?": E("auto media"), "manifest_body?": N(S(393216)) });
D.Info = O({
  kind, filename: name, total_bytes: N(n), resumable: N(B), mime: N(name),
  protocol: N(E("h1 h2 h3 bt")), media: N("Manifest"), suggested_category: cat, suggested_path: path
});

const opts = {
  "filename?": name, "directory?": path, "category?": cat, "is_media?": B,
  "priority?": I(-10, 10), "max_connections?": I(1, 32), "speed_limit_Bps?": N(p),
  "start?": B, "conflict?": E("rename fail"), "sha256?": hash
};
D.Create = O({ source: "Source", ...opts });
D.CreateMedia = O({ source: "Http", selection: "Selection", "manifest_body?": N(S(393216)), ...opts });
D.Edit = O({ priority: I(-10, 10), category: cat, max_connections: N(I(1, 32)), speed_limit_Bps: N(p) }, true);
D.Refresh = O({ source: "Http", "selection?": "Selection" });

D.Progress = O({
  id, rev: p, done_bytes: n, total_bytes: N(n), speed_Bps: n, eta_ms: N(n),
  fraction_ppm: N(I(0, 1000000)), protocol: N(E("h1 h2 h3 bt")), active_connections: I(0, 32)
});
D.Row = O({
  ...D.Progress.properties, kind, is_media: B, status: state, category: cat, filename: name,
  host: N(host), priority: I(-10, 10), created_ms: n, updated_ms: n, completed_ms: N(n), error: N("Error")
});
D.Worker = O({
  slot: I(0, 31), host, protocol: proto, rtt_ms: N(n), ewma_Bps: n,
  start_byte: n, end_excl: N(n), cursor_byte: n, track_id: N(token), ordinal: N(n)
});
D.Media = O({ manifest: "Manifest", selection: "Selection", counts: A(O({ track_id: token, completed: n, total: N(n) }), 2) });
D.Detail = O({
  task: "Row", display_url: N(S(1024)), header_names: A(token, 8), mime: N(name),
  final_path: path, output_bytes: N(n), resumable: N(B), max_connections: N(I(1, 32)),
  speed_limit_Bps: N(p), workers: A("Worker", 32), media: N("Media"),
  history: A(O({ at_ms: n, speed_Bps: n }), 60), has_secrets: B
});
D.Sensitive = O({ fields: A(E("url headers"), 2, 1) });
D.Secret = O({ "url?": url, "headers?": "Headers" });
D.Page = O({ catalog_rev: n, items: A("Row", 100), next_cursor: N(S(2048)), total: n });
D.Batch = U(
  O({ op: E("pause_all resume_all clear_completed") }),
  O({ op: E("pause resume retry cancel remove"), targets: A(O({ id, rev: p }), 500, 1) })
);
D.BatchResult = O({ matched: n, applied: n, skipped: n, failures: A(O({ id, error: "Error" }), 500) });
D.Removal = O({ id, rev: p, status: E("deleting removed") });
D.Action = O({ id, launched: B });
D.Shutdown = O({ draining: B });
D.Health = O({ api: C(1), version: token, boot_id: id, state: E("starting ready draining"), daemon_rss_bytes: N(n), capabilities: A(token, 64) });
D.Stats = O({
  at_ms: n, total: n, active: n, queued: n, paused: n, completed: n, failed: n,
  media: n, torrents: n,
  by_category: O({ documents: n, video: n, audio: n, archives: n, software: n, images: n, other: n }),
  down_Bps: n, up_Bps: n, effective_limit_Bps: N(p), session_rx_bytes: n
});

D.Match = O({ "site?": host, "mime?": name, "extension?": S(32) });
D.Interception = O({
  paused: B, paused_sites: A(host, 256), min_bytes: n, unknown_size: E("skip allow"),
  default_action: E("skip intercept"), rules: A(O({ match: "Match", action: E("skip intercept") }), 256)
});
D.Rules = O({
  interception: "Interception",
  categories: A(O({ match: "Match", category: cat }), 256),
  hosts: A(O({ site: host, max_connections: I(1, 32) }), 256),
  schedules: A(O({ days: A(I(1, 7), 7, 1), start_min: I(0, 1439), end_min: I(1, 1440), limit_Bps: p }), 64)
});
const settings = {
  default_dir: path, max_tasks: I(1, 64), max_connections: I(1, 32), speed_limit_Bps: N(p), limit_enabled: B,
  proxy: N(O({ scheme: E("http socks5"), host, port: I(1, 65535) })),
  theme: E("system light dark"), tray: B, close_to_tray: B, ffmpeg_path: N(path)
};
D.Settings = O(settings); D.Patch = O(settings, true);
D.SettingsView = O({ rev: p, value: "Settings" }); D.RulesView = O({ rev: p, value: "Rules" });

// WebSocket Schemas
const sub = I(1, 2147483647), hz = { enum: [1, 2, 5, 10, 20] };
D.Subscribe = O({ v: C(1), type: C("subscribe"), sub, payload: O({ global: B, lifecycle: B, rows: A(id, 64), maps: A(id, 16), inspect: N(id), hz }) });
D.Extension = O({ profile_id: id, browser: E("chrome edge brave"), version: token, connected: B, rules_rev: n });
const wsEvents = {
  snapshot: O({ boot_id: id, seq: n, catalog_rev: n, settings_rev: p, rules_rev: p, stats: N("Stats"), rows: A("Row", 64), missing: A(id, 64), extensions: A("Extension", 32) }),
  "task.created": "Row", "task.state_changed": O({ from: state, row: "Row" }),
  "task.updated": "Row", "task.completed": "Row", "task.failed": "Row",
  "task.removed": O({ id, rev: p }),
  "task.progress_batch": O({ at_ms: n, items: A("Progress", 64, 1) }),
  "task.inspector_tick": O({ at_ms: n, progress: "Progress", workers: A("Worker", 32) }),
  "task.segment_map": O({ id, rev: p, map: S(128, "^[A-Za-z0-9_-]{128}$") }),
  "global.stats": "Stats", "settings.updated": O({ rev: p }), "rules.updated": O({ rev: p }),
  "extension.status": "Extension", "catalog.invalidated": O({ catalog_rev: n })
};
const durable = new Set(["task.created","task.state_changed","task.updated","task.completed","task.failed","task.removed","settings.updated","rules.updated","catalog.invalidated"]);
D.Event = U(...Object.entries(wsEvents).map(([type, payload]) =>
  O({ v: C(1), type: C(type), sub, n: p, payload, ...(durable.has(type) ? { seq: p, catalog_rev: n } : {}) })
));

// Native Messaging Schemas
D.Sync = O({ rev: p, interception: "Interception" });
D.Hello = O({ profile_id: id, browser: E("chrome edge brave"), extension_version: token });
D.Welcome = O({ running: B, daemon_version: N(token), boot_id: N(id), rules: N("Sync") });
D.Capture = O({
  capture_id: id, browser_download_id: n, source: "Http", filename: N(name),
  size_bytes: N(n), mime: N(name), tab_id: N(n), page_origin: N(url),
  "page_title?": N(S(512)), rules_rev: p
});
D.Decision = U(O({ accepted: C(true), task_id: id, state: E("prepared committed") }), O({ accepted: C(false), fallback_to_browser: C(true), reason: token }));
D.Handoff = O({ capture_id: id });
D.HandoffState = O({ state: E("unknown prepared committed aborted"), task_id: N(id) });
D.BrowserProbe = O({ source: "Http", "manifest_body?": N(S(393216)), "page_title?": N(S(512)), "hint?": "Manifest" });
D.BrowserMedia = O({ source: "Http", selection: "Selection", "manifest_body?": N(S(393216)), "page_title?": S(512) });
D.BrowserCreate = O({
  items: A(O({ source: "Http", "filename?": N(name), "page_title?": N(S(512)), "page_origin?": N(url) }), 100, 1),
  "mode?": E("start configure")
});
D.BrowserOpenUi = O({ "view?": E("tasks settings"), "task_id?": N(id) });
const nmCalls = {
  hello: ["Hello", "Welcome"], ping: ["Empty", "Welcome"],
  "intercept.download": ["Capture", "Decision"], "intercept.commit": ["Handoff", "HandoffState"],
  "intercept.abort": ["Handoff", "HandoffState"], "intercept.status": ["Handoff", "HandoffState"],
  "media.probe": ["BrowserProbe", "Info"], "media.download": ["BrowserMedia", O({ task_id: id })],
  "download.create": ["BrowserCreate", O({ task_ids: A(id, 100) })],
  "ui.open": ["BrowserOpenUi", O({ launched: B })],
  "rules.ack": [O({ rev: p }), "Empty"]
};
const nm = (type, payload, key = id) => O({ id: key, type: C(type), version: C(1), payload });
D.NativeRequest = U(...Object.entries(nmCalls).map(([t, [req]]) => nm(t, req)));
D.NativeResponse = U(...Object.entries(nmCalls).map(([t, [, res]]) => nm(t + ".result", res)), nm("error", "Error"));
D.NativeEvent = nm("rules.sync", "Sync", C(null));
const schema = root => ({ $schema: "https://json-schema.org/draft/2020-12/schema", $defs: D, ...R(root) });
```

---

## 7. SQLite & State Persistence Schema (`pdm-storage`, feature `db`)

### 7.1 Separation of Concerns: SQLite vs `.pdm.meta` vs RAM

- **SQLite (`%LOCALAPPDATA%\PDM\data\pdm.sqlite3`):** Owned exclusively by `pdm-daemon`'s single-writer actor. Stores durable task catalog, sparse active worker lease snapshots (`≤ 32` rows/task), media track/part completion ledgers, future BitTorrent metadata, rules, settings, host profiles, idempotency records, browser handoffs, and crash-safe `file_ops`. **Never** write per-64 KiB chunk rows or 10 Hz telemetry into SQLite.
- **`.pdm.meta` (192-byte header + 64 KiB chunk bitmap, defined in [architecture.md §4.4](architecture.md)):** Owned by `pdm-transfer` alongside `.pdm.part` on the destination volume. Sole source of truth for per-chunk completion & crash recovery.
- **In-Memory Only:** 10–20 Hz speed/ETA ticks, 128-bin `SegmentOverview`, and 60s Inspector speed sparkline ring buffers.

### 7.2 SQLite Version & PRAGMA Profile (`<12 MiB` RAM + Crash Safety)

Pin bundled SQLite to **≥ 3.51.3** (includes the March 2026 WAL-reset corruption fix). Apply on connection open:

```sql
PRAGMA page_size = 4096;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;        -- Protects committed Chrome handoffs on power loss
PRAGMA foreign_keys = ON;
PRAGMA cache_size = -2000;        -- ~2 MiB page cache budget
PRAGMA temp_store = FILE;         -- Prevents large sorts blowing <12 MiB daemon RAM
PRAGMA mmap_size = 0;             -- Deterministic RSS budget
PRAGMA busy_timeout = 5000;
PRAGMA wal_autocheckpoint = 512;  -- ~2 MiB WAL auto-checkpoint
PRAGMA journal_size_limit = 8388608;
PRAGMA trusted_schema = OFF;
PRAGMA secure_delete = ON;
```

### 7.3 SQLite DDL v1 (13 `STRICT` Tables — Execution Verified)

```sql
BEGIN IMMEDIATE;

CREATE TABLE meta (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    change_seq INTEGER NOT NULL CHECK (change_seq >= 0),
    catalog_rev INTEGER NOT NULL CHECK (catalog_rev >= 0),
    settings_rev INTEGER NOT NULL CHECK (settings_rev >= 1),
    rules_rev INTEGER NOT NULL CHECK (rules_rev >= 1),
    hmac_key_dpapi BLOB
) STRICT;
INSERT INTO meta VALUES (1, 0, 0, 1, 1, NULL);

CREATE TABLE tasks (
    id TEXT PRIMARY KEY CHECK (length(id) = 36),
    rev INTEGER NOT NULL DEFAULT 1 CHECK (rev > 0),
    generation INTEGER NOT NULL DEFAULT 1 CHECK (generation > 0),
    kind TEXT NOT NULL CHECK (kind IN ('http', 'media_hls', 'media_dash', 'bittorrent')),
    is_media INTEGER NOT NULL CHECK (is_media IN (0, 1)),
    source_json TEXT NOT NULL CHECK (json_valid(source_json)), -- Redacted display metadata only
    source_dpapi BLOB,                                          -- DPAPI-encrypted full URL/POST/magnet
    headers_dpapi BLOB,                                         -- DPAPI-encrypted Cookie/Auth/Referer
    status TEXT NOT NULL CHECK (status IN (
        'queued', 'probing', 'running', 'pausing', 'paused',
        'verifying', 'muxing', 'finalizing', 'completed',
        'failed', 'canceled', 'deleting'
    )),
    category TEXT NOT NULL CHECK (category IN (
        'documents', 'video', 'audio', 'archives', 'software', 'images', 'other'
    )),
    filename TEXT NOT NULL,
    host TEXT,
    mime TEXT,
    search_key TEXT NOT NULL,                                   -- NFKC + case-folded search string
    final_path TEXT NOT NULL,
    path_key TEXT NOT NULL UNIQUE,                              -- Normalized Windows unique path key
    part_path TEXT NOT NULL UNIQUE,
    part_file_id BLOB,                                          -- Windows Volume ID + 128-bit File ID
    final_file_id BLOB,
    priority INTEGER NOT NULL DEFAULT 0 CHECK (priority BETWEEN -10 AND 10),
    queue_pos INTEGER NOT NULL,
    max_connections INTEGER CHECK (max_connections BETWEEN 1 AND 32),
    speed_limit_Bps INTEGER CHECK (speed_limit_Bps > 0),
    total_bytes INTEGER CHECK (total_bytes >= 0),
    done_bytes INTEGER NOT NULL DEFAULT 0 CHECK (done_bytes >= 0),
    output_bytes INTEGER CHECK (output_bytes >= 0),
    resumable INTEGER CHECK (resumable IN (0, 1)),
    etag TEXT,
    last_modified TEXT,
    identity_hmac BLOB,
    expected_sha256 BLOB CHECK (length(expected_sha256) = 32),
    checkpoint_seq INTEGER NOT NULL DEFAULT 0,
    error_json TEXT CHECK (json_valid(error_json)),
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    completed_ms INTEGER,
    CHECK (total_bytes IS NULL OR done_bytes <= total_bytes),
    CHECK (status <> 'completed' OR (completed_ms IS NOT NULL AND headers_dpapi IS NULL AND source_dpapi IS NULL))
) STRICT;

CREATE INDEX task_time     ON tasks(created_ms DESC, id DESC);
CREATE INDEX task_status   ON tasks(status, created_ms DESC, id DESC);
CREATE INDEX task_kind     ON tasks(kind, created_ms DESC, id DESC);
CREATE INDEX task_category ON tasks(category, created_ms DESC, id DESC);
CREATE INDEX task_media    ON tasks(is_media, created_ms DESC, id DESC);
CREATE INDEX task_queue    ON tasks(priority DESC, queue_pos, id) WHERE status = 'queued';

CREATE TABLE task_segments (
    task_id TEXT NOT NULL REFERENCES tasks ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    slot INTEGER NOT NULL CHECK (slot BETWEEN 0 AND 31),
    lease_id TEXT NOT NULL,
    boot_id TEXT NOT NULL,
    start_byte INTEGER NOT NULL CHECK (start_byte >= 0),
    end_excl INTEGER,
    cursor_byte INTEGER NOT NULL,
    expires_ms INTEGER NOT NULL,
    PRIMARY KEY (task_id, generation, slot),
    CHECK (cursor_byte >= start_byte AND (end_excl IS NULL OR (end_excl > start_byte AND cursor_byte <= end_excl)))
) STRICT, WITHOUT ROWID;

CREATE TABLE media_streams (
    task_id TEXT PRIMARY KEY REFERENCES tasks ON DELETE CASCADE,
    protocol TEXT NOT NULL CHECK (protocol IN ('hls', 'dash', 'progressive')),
    manifest_display TEXT NOT NULL,
    manifest_dpapi BLOB,
    manifest_hmac BLOB,
    variant_id TEXT,
    container TEXT NOT NULL CHECK (container IN ('original', 'mp4', 'mkv', 'webm', 'm4a')),
    duration_ms INTEGER CHECK (duration_ms >= 0),
    is_live INTEGER NOT NULL CHECK (is_live IN (0, 1)),
    metadata_json TEXT NOT NULL CHECK (json_valid(metadata_json))
) STRICT;

CREATE TABLE media_tracks (
    task_id TEXT NOT NULL REFERENCES media_streams ON DELETE CASCADE,
    track_id TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('video', 'audio', 'muxed')),
    selected INTEGER NOT NULL CHECK (selected IN (0, 1)),
    codec TEXT,
    lang TEXT,
    width INTEGER,
    height INTEGER,
    bitrate_bps INTEGER,
    init_hmac BLOB,
    encryption TEXT NOT NULL CHECK (encryption IN ('none', 'aes128', 'drm', 'unknown')),
    descriptor_json TEXT NOT NULL CHECK (json_valid(descriptor_json)),
    locator_dpapi BLOB,
    segment_count INTEGER CHECK (segment_count >= 0),
    completed_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (task_id, track_id),
    CHECK (completed_count >= 0 AND (segment_count IS NULL OR completed_count <= segment_count))
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX media_selection ON media_tracks(task_id, role) WHERE selected = 1;

CREATE TABLE media_parts (
    task_id TEXT NOT NULL,
    track_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    identity_hmac BLOB NOT NULL,
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    PRIMARY KEY (task_id, track_id, ordinal),
    FOREIGN KEY (task_id, track_id) REFERENCES media_tracks ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- Phase 4 BitTorrent / Magnet readiness (zero breaking migrations to `tasks`)
CREATE TABLE torrent_metadata (
    task_id TEXT PRIMARY KEY REFERENCES tasks ON DELETE CASCADE,
    info_hash BLOB NOT NULL CHECK (length(info_hash) IN (20, 32)),
    info_hash_v2 BLOB CHECK (length(info_hash_v2) = 32),
    magnet_uri_dpapi BLOB,
    piece_length INTEGER CHECK (piece_length > 0),
    piece_count INTEGER CHECK (piece_count >= 0),
    files_json TEXT CHECK (json_valid(files_json)),
    trackers_json TEXT CHECK (json_valid(trackers_json)),
    trackers_dpapi BLOB,
    selected_files_mask BLOB,
    metainfo_dpapi BLOB
) STRICT;
CREATE INDEX torrent_hash ON torrent_metadata(info_hash);

CREATE TABLE settings (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    value_json TEXT NOT NULL CHECK (json_valid(value_json)),
    proxy_dpapi BLOB
) STRICT;

CREATE TABLE rules (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    value_json TEXT NOT NULL CHECK (json_valid(value_json))
) STRICT;

CREATE TABLE host_profiles (
    origin TEXT NOT NULL,
    network_key BLOB NOT NULL, -- HMAC of active network + proxy profile
    safe_connections INTEGER NOT NULL CHECK (safe_connections BETWEEN 1 AND 32),
    h2 INTEGER CHECK (h2 IN (0, 1)),
    h3 INTEGER CHECK (h3 IN (0, 1)),
    rtt_ms INTEGER CHECK (rtt_ms >= 0),
    failures INTEGER NOT NULL DEFAULT 0,
    backoff_until_ms INTEGER,
    updated_ms INTEGER NOT NULL,
    expires_ms INTEGER NOT NULL,
    PRIMARY KEY (origin, network_key)
) STRICT, WITHOUT ROWID;
CREATE INDEX host_expiry ON host_profiles(expires_ms);

CREATE TABLE idempotency (
    principal TEXT NOT NULL,
    key TEXT NOT NULL,
    request_hmac BLOB NOT NULL,
    http_status INTEGER NOT NULL,
    result_json TEXT NOT NULL CHECK (json_valid(result_json)),
    expires_ms INTEGER NOT NULL,
    PRIMARY KEY (principal, key)
) STRICT, WITHOUT ROWID;
CREATE INDEX idem_expiry ON idempotency(expires_ms);

CREATE TABLE handoffs (
    profile_id TEXT NOT NULL,
    capture_id TEXT NOT NULL,
    browser_download_id INTEGER NOT NULL,
    task_id TEXT NOT NULL UNIQUE,
    request_hmac BLOB NOT NULL,
    request_dpapi BLOB,
    state TEXT NOT NULL CHECK (state IN ('prepared', 'committed', 'aborted')),
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (profile_id, capture_id),
    CHECK ((state = 'prepared') = (request_dpapi IS NOT NULL))
) STRICT, WITHOUT ROWID;

CREATE TABLE file_ops (
    task_id TEXT PRIMARY KEY REFERENCES tasks ON DELETE CASCADE,
    op TEXT NOT NULL CHECK (op IN ('publish', 'delete')),
    delete_file INTEGER NOT NULL CHECK (delete_file IN (0, 1)),
    expected_file_id BLOB,
    created_ms INTEGER NOT NULL,
    error_json TEXT CHECK (json_valid(error_json))
) STRICT;

PRAGMA user_version = 1;
COMMIT;
```

### 7.4 DPAPI Credential Protection, Migrations & Startup Recovery

- **DPAPI Envelope:** Encrypt sensitive fields (`source_dpapi`, `headers_dpapi`, `manifest_dpapi`, `locator_dpapi`, `magnet_uri_dpapi`, `trackers_dpapi`, `request_dpapi`) via `CryptProtectData` with `CRYPTPROTECT_UI_FORBIDDEN` (current-user scope only, never `CRYPTPROTECT_LOCAL_MACHINE`). Wrap plaintext in `{version: 1, task_id, purpose, data}` and verify `(task_id, purpose)` on decrypt to prevent ciphertext-swap attacks. Wrap decrypted secrets in zeroizing Rust types with redacted `Debug`.
- **Credential Scrubbing:** The transaction marking a task `completed` or `canceled` atomically sets `source_dpapi = NULL`, `headers_dpapi = NULL`, `manifest_dpapi = NULL`, and `locator_dpapi = NULL` (enforced by SQLite `CHECK` constraint on `tasks`).
- **Migrations (`PRAGMA user_version`):** Hold `daemon.lock` → verify `user_version <= MAX_SUPPORTED` (else refuse with `DATABASE_VERSION_TOO_NEW`) → create consistent SQLite Backup API snapshot before upgrading → apply each version in its own transaction → run `PRAGMA foreign_key_check` & `PRAGMA quick_check`.
- **Startup Task Recovery:** `probing`/`running` → verify `.pdm.meta` & re-queue (`queued`); `pausing` → recover checkpoint & mark `paused`; `muxing` → clean partial output & re-run mux reusing `media_parts`; `finalizing`/`deleting` → replay `file_ops` using Volume+File ID verification; never load completed history rows into RAM at startup.

---

## 8. Phase 2 Protocol & Persistence Acceptance Criteria

| ID | Verification Scenario | Pass Criterion |
|---|---|---|
| **IPC-01** | Untrusted webpage probes localhost ports | Zero TCP listeners open in default Named Pipe mode |
| **IPC-02** | Second Windows user connects to Named Pipe | Denied by Win32 DACL + peer SID check |
| **IPC-03** | 20 clients launch simultaneously with daemon stopped | Exactly 1 daemon acquires `daemon.lock`; all 20 connect cleanly |
| **API-01** | Replay identical `POST /tasks` 100× with same `Idempotency-Key` | Exactly 1 task created; identical `201 Row` returned |
| **API-02** | Concurrent `PATCH`/`pause` with same `If-Match` | 1 succeeds, 1 receives `412 REVISION_CONFLICT` with `current_rev` |
| **WS-01** | 50 GiB file (819,200 chunks) segment map update | `≤ 291 bytes` on wire including WS header |
| **WS-02** | Slow WS consumer stalls reading | Bounded daemon queue; downloads & other clients unaffected |
| **NM-01** | Unauthorized extension ID or oversized frame (`>1 MiB` ext→host, `>512 KiB` host→ext) | Rejected immediately before payload allocation |
| **NM-02** | Host crash between `prepare` and `commit` | Reconciled via `intercept.status` with zero lost/duplicate downloads |
| **DB-01** | `TerminateProcess` at every checkpoint & publish step | Zero corrupt chunks; single valid final file; zero plaintext secrets in DB/WAL/logs |
| **SRC-01** | `refresh-source` with different file of identical size | Rejected (`SOURCE_CHANGED` / `SOURCE_IDENTITY_UNVERIFIED`); valid re-signed URL keeps 100% chunks |
| **PERF-01** | Release `pdm-daemon` idle 120s with 100k historical tasks | Private Working Set `< 12 MiB`; paginated queries stay constant-memory |
