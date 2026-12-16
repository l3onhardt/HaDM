# PDM Systems Architecture Specification

> **Status:** Phase 1 Architecture Freeze (Ready for Phase 2 Parallel Implementation)  
> **Target Host:** Windows 11 x64 (`rustc 1.96.0` / Edition 2024, `cargo 1.96.0`, `node v24.17.0`, `pnpm 10.15.0`, optional `ffmpeg 8.1.2`), cross-platform clean for Linux/macOS  
> **Co-Design Attribution:** Co-designed and critiqued with **Codex CLI (`default/gpt-6.3-astra`, high reasoning effort)**. Core Rust trait contracts were type-checked against local `rustc 1.96.0`, and Windows NTFS/Win32/WebView2/HTTP3 constraints were verified against Rust 1.96 stdlib and Microsoft/IETF specifications.  
> **Companion Specification:** [protocol-and-ipc.md](protocol-and-ipc.md) (Local IPC, REST/WebSocket API, Chrome Native Messaging, SQLite DDL) and [idm-analysis.md](idm-analysis.md) (IDM v6.43 baseline & browser-integration findings).

---

## 1. Executive Summary & Architectural Decisions (Co-Designed with GPT-6.3 Astra High)

PDM is a 100% userspace, zero-driver, zero-DLL-injection download manager engineered in Rust to beat legacy tools (e.g., IDM) on real-world bottlenecks: **0ms file merge**, **<12 MiB idle background RAM**, **adaptive work-stealing HTTP/1.1+2+3**, **lossless HLS/DASH media capture & muxing**, **Apple-grade desktop UX**, and **zero-refactor extensibility for BitTorrent/Magnet**.

### Key Decisions & Corrections from GPT-6.3 Astra High Review

During architecture co-design with GPT-6.3 Astra High, nine critical systems assumptions were stress-tested and refined into binding invariants for Phase 2:

| # | Naive Assumption | Final Co-Designed Architecture Decision |
|---|---|---|
| 1 | Single resident daemon process holding Tokio + TLS + HTTP + SQLite + Tray can stay `<12 MiB` after 100 GiB transfers | **Split Control Plane (`pdm-daemon`) from On-Demand Execution Plane (`pdm-transfer`).** `pdm-daemon` holds only Win32 tray, SQLite single-writer, Named Pipe IPC, and queue control (`<12 MiB` idle Private Working Set). `pdm-transfer` spawns on demand when tasks run and exits 15–30s after idle so the OS reclaims 100% of TLS/HTTP/allocator heap pages. |
| 2 | Hiding a Tauri v2 window keeps idle RAM low | **Independent GUI Process (`pdm-ui`) with Full Process Exit on Close.** Never merely `.hide()` WebView2. Closing the window destroys all WebView2 controllers and exits `pdm-ui.exe`, dropping GUI RAM to **0 bytes** while `pdm-daemon`'s native Win32 tray stays resident. |
| 3 | Shared `Arc<File>` + Windows `FileExt::seek_write` gives lock-free parallel disk I/O | **Explicit-Offset Coalesced Dedicated Disk Workers (Phase 2) → Optional IOCP (Phase 3).** Rust 1.96 `FileExt::seek_write` calls `NtWriteFile(..., ByteOffset)` on a synchronous handle: it is offset-safe for disjoint leases (never mix with `seek`/`write`/`append`), but the Windows kernel serializes synchronous I/O on one handle. Phase 2 batches writes (256 KiB–1 MiB) via bounded dedicated disk workers; Phase 3 adds `FILE_FLAG_OVERLAPPED` + IOCP only if benchmarks prove disk I/O is the bottleneck. |
| 4 | `file.set_len(size)` equals fast zero-cost preallocation | **Separate EOF, Allocation Size, VDL, and Completion Bitmap.** On NTFS, `FSCTL_SET_SPARSE` on an empty file *before* setting `FileEndOfFileInfo` avoids synchronous zero-fill stalls at high offsets without requiring admin `SE_MANAGE_VOLUME_NAME` (`SetFileValidData` is banned). On exFAT/FAT32/SMB, use `SequentialGrowth` with a bounded write-ahead frontier (16–64 MiB). |
| 5 | Sparse files reserve required disk space | **Application-Level Free-Space Budgeting + Runtime `ERROR_DISK_FULL` Handling.** Sparse files do not reserve physical clusters; `pdm-storage` tracks virtual remaining bytes across active tasks and pauses cleanly into `WaitingForSpace` if another process exhausts disk space. |
| 6 | Shrinking `AtomicU64 end_offset` on a live HTTP Range request gives zero-waste work stealing | **Split Unissued Planned Tail, Not In-Flight Requests.** Servers already accepted the original `Range` header; mutating a local atomic forces connection teardown or discarded wire bytes. Workers request adaptive 1–16 MiB windows (`issued_until`), and `RangeScheduler` steals exclusively from `[issued_until, planned.end)`. |
| 7 | Persisting a 64 KiB completion bitmap is sufficient for crash safety | **Strict Durability Barrier (`Accepted` vs `Durable`).** Data writes MUST complete and `FlushFileBuffers`/`sync_data` on `.pdm.part` MUST succeed *before* `.pdm.meta.tmp` is flushed and atomically installed via `ReplaceFileW` (preserving `.bak`), followed by SQLite `checkpoint_seq` commit. |
| 8 | `Accept-Ranges: bytes` is enough to start segmented downloading; HTTP/3 should be default | **Verify Actual `206` + Strong Validator; Opportunistic HTTP/3 via `Alt-Svc`.** Require actual `206 Partial Content` + strong `ETag` (or RFC 9110 strong `Last-Modified` / expected digest) before multi-range dispatch. Phase 2 uses `reqwest 0.13` (H1/H2, zero unstable cfgs); Phase 3 adds `quinn` + `h3` + `h3-quinn` behind `HttpTransport` via `Alt-Svc` with automatic H2 fallback. |
| 9 | A pure-Rust MP4 crate can handle all HLS/DASH lossless muxing in MVP | **Two-Tier Lossless Muxing.** Phase 2 ships rock-solid Rust segment download + AES-128-CBC decryption + managed `ffmpeg -c copy` (strict local `protocol_whitelist file`, no credentials passed, Job Object lifecycle) for TS/fMP4/DASH/MKV. Phase 3 adds a tightly scoped pure-Rust fMP4 fast-path muxer for zero-dependency common cases. |

---

## 2. System Process Model & Memory Architecture

```mermaid
flowchart TB
    subgraph Browser["Browser (Chrome / Edge / Brave MV3)"]
        EXT["extensions/pdm-browser\nShadow DOM Pill + MAIN-world Sniffer"]
    end

    CLI["pdm-cli.exe\n(Thin CLI Client)"]
    NH["pdm-native-host.exe\n(<500 KiB, sync stdio, zero Tokio)"]
    UI["pdm-ui.exe\n(Tauri v2 + React + Tailwind v4)\nExits completely on close -> 0 B idle"]

    subgraph Resident["Always-Resident Control Plane (<12 MiB idle Private Working Set)"]
        DAEMON["pdm-daemon.exe\nWin32 Native Tray | SQLite Single-Writer Actor\nNamed Pipe HTTP/WS Server | Queue & Rules\nProcess Supervisor"]
    end

    subgraph OnDemand["On-Demand Execution Plane (Exits 15-30s after idle)"]
        XFER["pdm-transfer.exe\nTokio Runtime | EngineRegistry\npdm-net (H1/H2/H3) | pdm-media | pdm-storage Part I/O"]
        FF["ffmpeg.exe (optional subprocess)\nLossless -c copy remux | Job Object"]
    end

    EXT <-->|"4B LE JSON stdio"| NH
    NH <-->|"Named Pipe (ACL + Token)"| DAEMON
    CLI <-->|"Named Pipe (ACL + Token)"| DAEMON
    UI <-->|"Named Pipe (HTTP/1.1 + WS)"| DAEMON
    DAEMON <-->|"Sibling Control Pipe"| XFER
    XFER -->|"Local file inputs only"| FF
```

### Process Lifecycle Contract

| Process | Lifetime | Instance Cap | Idle Resource Guarantee |
|---|---|---|---|
| `pdm-daemon.exe` | User login session | 1 per Windows user (`daemon.lock` exclusive handle) | **< 12 MiB Private Working Set** (target 5–10 MiB; no WebView2, no TLS pools, no active bitmaps in RAM when idle) |
| `pdm-transfer.exe` | Active downloads / probes / muxing | 1 shared across all active tasks | **0 bytes idle** — drains & exits 15–30s after last active task finishes/pauses; crashes cannot kill tray or DB |
| `pdm-ui.exe` | While user has main window open | 1 per user | **0 bytes idle** — closing window destroys WebView2 controllers and exits process |
| `pdm-native-host.exe` | While browser extension port is connected | 1 per browser profile | **< 2 MiB** — synchronous stdlib + `serde_json` only, zero Tokio/SQLite/TLS, `<5 ms` warm-start P50 |
| `ffmpeg.exe` | Single media mux job | 1 concurrent by default | **0 bytes idle** — bound to Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), exits immediately on finish/cancel |

### `<12 MiB` Idle RAM Budget for `pdm-daemon.exe`

| Component | Target Budget | Enforcement Rule |
|---|---:|---|
| Rust runtime & resident code pages | 2.0 MiB | System allocator (Windows Heap); `profile.release` with `lto = "thin"`, `strip = "symbols"` |
| Win32 hidden message window + `Shell_NotifyIconW` tray | 2.2 MiB | Pure `windows-sys` tray; handles `TaskbarCreated` for Explorer restarts |
| Tokio `current_thread` (or 1–2 worker) runtime + stacks | 0.8 MiB | No heavy blocking pool; zero idle background download timers |
| SQLite single-writer connection + page cache | 2.0 MiB | `cache_size = -2000` (~2 MiB cap), `mmap_size = 0`, `temp_store = FILE`, `PRAGMA shrink_memory` when idle |
| IPC listener, queue index, rules & settings | 0.8 MiB | Paginated DB history — 100k completed tasks are NEVER loaded into RAM |
| Allocator slack & headroom | 2.2 MiB | Verified in CI across Cold Idle, Post-100 GiB Download Idle, and Post-100× GUI Open/Close Idle |
| **Total Target** | **≤ 10.0 MiB** | **Hard Acceptance Gate: < 12,000,000 bytes Private Working Set across all alive PDM background processes** |

---

## 3. Cargo Workspace Layout & Dependency DAG

```text
e:\PDM\
├── Cargo.toml                        # Workspace root (resolver = "3", edition = "2024", rust-version = "1.96")
├── Cargo.lock                        # Frozen verified dependency lockfile
├── rust-toolchain.toml               # Pins rustc 1.96+
├── docs/
│   ├── architecture.md               # This document
│   ├── protocol-and-ipc.md           # Wire contracts, REST/WS, Native Messaging, SQLite DDL
│   ├── design-system.md              # Apple-grade Windows 11 UI tokens & layout
│   ├── media-extension-ux.md         # Browser sniffer pill & extension UX
│   └── idm-analysis.md               # IDM v6.43 baseline reference
├── crates/
│   ├── pdm-core/                     # Domain models, ProtocolEngine/Session/Store/Sink/Host traits, rate limiter
│   ├── pdm-ipc/                      # Wire DTOs (wire), Named Pipe + HTTP/WS transport (sync-client / async-client / server)
│   ├── pdm-storage/                  # Feature-gated: `part-io` (zero-merge NTFS/Unix writer, 64 KiB bitmap, .pdm.meta) & `db` (SQLite WAL + DPAPI)
│   ├── pdm-net/                      # HttpTransport, ReqwestTransport (H1/H2), QuinnTransport (H3 Phase 3), Probe, RangeScheduler, OriginGovernor
│   ├── pdm-media/                    # Unified Presentation model, HLS .m3u8 + AES-128, DASH .mpd + SIDX, segment store, FFmpeg/native muxer
│   ├── pdm-daemon/                   # Control plane binary: Win32 tray, SQLite actor, IPC router, rule engine, pdm-transfer supervisor
│   ├── pdm-transfer/                 # Execution plane binary: Tokio multi-thread runtime, EngineRegistry, active download/media sessions
│   ├── pdm-cli/                      # Thin CLI binary (`pdm add/list/pause/resume/probe/status`)
│   ├── pdm-native-host/              # Ultra-thin synchronous Chrome Native Messaging bridge (<500 KiB, zero Tokio)
│   └── pdm-bittorrent/               # [Phase 4] BitTorrent/Magnet ProtocolEngine plugin
├── apps/
│   └── pdm-ui/                       # Tauri v2 (`src-tauri/`) + React + TypeScript + Vite + Tailwind CSS v4 + Canvas 2D Visualizer
└── extensions/
    └── pdm-browser/                  # Chromium Manifest V3 extension (Chrome, Edge, Brave)
```

### Acyclic Crate Dependency DAG

```mermaid
flowchart TD
    CORE[pdm-core]
    IPC[pdm-ipc]
    STOR[pdm-storage]
    NET[pdm-net]
    MEDIA[pdm-media]
    BT[pdm-bittorrent - Phase 4]
    XFER[pdm-transfer]
    DAEMON[pdm-daemon]
    CLI[pdm-cli]
    NH[pdm-native-host]
    UI[apps/pdm-ui/src-tauri]

    STOR --> CORE
    NET --> CORE
    MEDIA --> CORE
    MEDIA --> NET
    BT -.-> CORE

    XFER --> CORE
    XFER --> STOR
    XFER --> NET
    XFER --> MEDIA
    XFER --> IPC
    XFER -.-> BT

    DAEMON --> CORE
    DAEMON -->|"features = ['db']"| STOR
    DAEMON -->|"features = ['wire', 'server']"| IPC

    CLI -->|"features = ['wire', 'async-client']"| IPC
    NH -->|"features = ['wire', 'sync-client']"| IPC
    UI -->|"features = ['wire', 'async-client']"| IPC
```

### Strict Dependency Discipline

1. **`pdm-core` has ZERO internal workspace dependencies** and avoids Tokio/Hyper/SQLite/Win32 — pure Rust domain contracts so any crate compiles cleanly against it.
2. **`pdm-ipc` has ZERO dependency on `pdm-core`** — it owns the versioned wire DTOs, JSON Schema invariants, Named Pipe ACL/framing, and transport features (`wire`, `sync-client`, `async-client`, `server`).
3. **`pdm-net` does NOT depend on `pdm-storage`** — engines write exclusively through `Arc<dyn Store>` / `Arc<dyn Sink>`, enabling fast in-memory and fault-injection unit tests.
4. **`pdm-storage` splits Cargo features cleanly**:
   - `db`: SQLite (`rusqlite`, bundled SQLite `≥3.51.3` with WAL-reset fix) + Windows DPAPI credential envelope. Linked by `pdm-daemon`.
   - `part-io`: Zero-merge offset writer, NTFS sparse/allocation probing, 64 KiB bitmap, atomic `.pdm.meta`, file publication. Linked by `pdm-transfer`.
5. **`pdm-native-host` links ONLY `pdm-ipc` (`wire`, `sync-client`) + `serde_json`**, built with `[profile.compact]` (`opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`) for `<500 KiB` binary size and `<5 ms` warm start.
6. **Build isolation in CI**: Each release binary (`pdm-daemon`, `pdm-transfer`, `pdm-cli`, `pdm-native-host`) is built independently so Cargo workspace feature unification never bloats `pdm-native-host` or `pdm-daemon`.

---

## 4. Zero-Merge Storage Engine (`pdm-storage`, feature `part-io`)

The storage engine guarantees **0 extra merge bytes read, 0 extra merge bytes written, and 0 full-file copies** when a standard download reaches 100%, while surviving process kills and power loss without silent corruption.

### 4.1 Four Distinct File-State Concepts

On Windows NTFS, four distinct file properties MUST never be conflated:

1. **Allocation Size**: Physical disk clusters currently reserved.
2. **End of File (EOF)**: Logical file length reported by OS metadata.
3. **Valid Data Length (VDL)**: High-water mark of OS-initialized bytes; writing beyond VDL on a non-sparse NTFS file triggers synchronous zero-fill of `[VDL, write_offset)`.
4. **PDM Completion Bitmap**: The **sole source of truth** for which 64 KiB units hold verified, durably flushed downloaded bytes.

### 4.2 Filesystem Capability Probing & Pre-Allocation Strategy

Before opening a `.pdm.part` file, `pdm-storage` resolves the target volume via `GetVolumeInformationW` and queries free space/quotas (`GetDiskFreeSpaceExW`), exposing `StorageCapabilities` to the scheduler:

```rust
pub enum AllocationMode {
    /// NTFS (or ReFS) with FILE_SUPPORTS_SPARSE_FILES:
    /// CreateFileW -> FSCTL_SET_SPARSE -> FileEndOfFileInfo(target_size).
    /// Zero synchronous zero-fill stall at arbitrary high offsets.
    Sparse,
    /// Unix fallocate / pre-reserved allocation when explicitly requested.
    Reserved,
    /// exFAT, FAT32 (reject > 4 GiB - 1), SMB shares, OneDrive sync folders:
    /// Grow sequentially with bounded write-ahead frontier (16-64 MiB).
    SequentialGrowth,
}

pub struct StorageCapabilities {
    pub allocation: AllocationMode,
    pub supports_random_write: bool,
    pub max_file_size: u64,
    pub preferred_write_size: usize,
    pub max_write_ahead: Option<u64>,
}
```

#### Windows Pre-Allocation Rules
- **NTFS Default (`AllocationMode::Sparse`):**
  1. `CreateFileW` with `CREATE_NEW` (exclusive staging name `<filename>.<short_task_id>.pdm.part` on the final destination volume).
  2. Immediately issue `DeviceIoControl(FSCTL_SET_SPARSE)` while file length is 0.
  3. Set logical EOF via `SetFileInformationByHandle(FileEndOfFileInfo, target_size)`.
  4. Verify sparse flag and EOF.
  - **Why not `SetFileValidData`?** Requires elevated `SE_MANAGE_VOLUME_NAME`, fails on sparse/compressed/network files, and risks exposing uninitialized disk sectors. **Strictly excluded.**
  - **Why not `FSCTL_SET_ZERO_DATA` on creation?** Does not extend EOF and is unnecessary on a newly created empty sparse file (unwritten sparse regions already read as zero).
- **Space Budgeting for Sparse Files:** Because sparse files do not reserve physical clusters upfront, `pdm-storage` tracks `virtual_reserved = Σ(remaining_bytes of active tasks on volume)` and verifies `volume_free_bytes - virtual_reserved - safety_margin (256 MiB)` before starting new tasks. Runtime `ERROR_DISK_FULL` transitions the task cleanly to `paused` with `error.code = "DISK_FULL"` preserving all durable chunks.
- **FAT32 / exFAT / SMB / Cloud Sync Folders (`SequentialGrowth`):**
  - FAT32 rejects files `>= 4,294,967,295` bytes immediately at probe/create time.
  - Scheduler restricts highest issued offset to `contiguous_frontier + max_write_ahead` (16–64 MiB), shrinking the window if high-offset write latency spikes.

### 4.3 Offset Writes, Coalescing & Concurrency Model

- **Rust 1.96 Windows Semantics:** `std::os::windows::fs::FileExt::seek_write` invokes `NtWriteFile` with an explicit `ByteOffset`, which is safe for disjoint leases on a shared handle **only if** no code ever calls sequential `write`/`seek` or opens with `append(true)` (because `NtWriteFile` updates the synchronous handle's current position). However, the Windows I/O Manager serializes synchronous I/O on a single file handle.
- **Phase 2 Architecture (Bounded Coalescing Disk Workers):**
  - HTTP workers never write directly to disk; they push owned buffers (`Bytes` / pooled `Vec<u8>`) tagged with `(task_id, execution_epoch, lease_id, logical_offset)` into a bounded write queue (4–8 MiB per task, 16–32 MiB global) to exert clean backpressure when network > disk.
  - Dedicated disk worker pool (default 2 threads) validates `(epoch, lease_id)`, coalesces adjacent writes (`prev_offset + prev_len == next_offset`, batch target **512 KiB**, range 256 KiB–1 MiB, flush deadline 10–25 ms), and calls `write_all_at` (`seek_write` on Windows, `write_at` on Unix) in a loop handling partial writes and `ErrorKind::Interrupted`.
  - Coalescing 64 KiB network chunks into 512 KiB–1 MiB contiguous writes dramatically reduces NTFS extent fragmentation (preventing `ERROR_FILE_SYSTEM_LIMITATION` on massive sparse files) and syscall overhead.
- **Phase 3 Optimization (Optional IOCP Backend):** Only if real NVMe benchmarks prove synchronous `seek_write` caps throughput, swap the internal disk worker to `CreateFileW(FILE_FLAG_OVERLAPPED)` + `WriteFile` with per-request `OVERLAPPED` + `GetQueuedCompletionStatusEx`. The `Store`/`Sink` trait stays untouched.

### 4.4 64 KiB Completion Bitmap, `.pdm.meta` v1 Format & Durability Protocol

#### Completion States & Invariants
Every completion unit (default **64 KiB = 65,536 bytes** for HTTP; variable `piece_length` for future BitTorrent) transitions strictly through:
1. **`Leased`**: Owned exclusively by one active worker lease in the current `execution_epoch`.
2. **`Accepted`**: Bytes written to OS page cache via valid lease & protocol checks passed (`Durable ⊆ Accepted`, `ActiveLease_i ∩ ActiveLease_j = ∅`).
3. **`Durable`**: `.pdm.part` flushed via `FlushFileBuffers`/`sync_data` AND `.pdm.meta` atomically updated with higher `checkpoint_seq`.

#### Canonical `.pdm.meta` v1 Binary Layout (Shared with `protocol-and-ipc.md`)
All multi-byte integers are explicit **little-endian**. Never `transmute` Rust structs. Fixed **192-byte header** followed by variable body:

| Offset | Bytes | Type | Field | Notes |
|---:|---:|---|---|---|
| 0 | 8 | `[u8; 8]` | `magic` | ASCII `b"PDMMETA\0"` |
| 8 | 2 | `u16` | `version` | `1` |
| 10 | 2 | `u16` | `header_len` | `192` |
| 12 | 4 | `u32` | `flags` | Bit 0: `known_length`, Bit 1: `strong_validator`, Bit 2: `eof_observed`, Bit 3: `sparse`, Bit 4: `finalizing`, Bit 5: `verified`, Bit 6: `sequential_only`, Bit 7: `variable_units` |
| 16 | 16 | `[u8; 16]` | `task_id` | Task UUID (RFC 4122 byte order) |
| 32 | 8 | `u64` | `generation` | Increments when source content resets (prevents mixing old/new files) |
| 40 | 8 | `u64` | `execution_epoch` | Increments every transfer session/restart |
| 48 | 8 | `u64` | `checkpoint_seq` | Strictly monotonic checkpoint sequence |
| 56 | 8 | `u64` | `total_bytes` | Expected file size (valid iff `flags & 1 != 0`) |
| 64 | 8 | `u64` | `known_logical_len` | Highest observed logical EOF (for `Growing` unknown-length streams) |
| 72 | 8 | `u64` | `unit_size` | `65536` for HTTP; `piece_length` for BitTorrent |
| 80 | 8 | `u64` | `unit_count` | `ceil(total_bytes / unit_size)` |
| 88 | 8 | `u64` | `durable_bytes` | Exact count of durable bytes (accounting for short final unit) |
| 96 | 8 | `u64` | `bitmap_len` | `ceil(unit_count / 8)` bytes |
| 104 | 4 | `u32` | `ext_len` | Optional versioned TLV extension block length (0 in v1 HTTP) |
| 108 | 4 | `u32` | `reserved0` | `0` |
| 112 | 32 | `[u8; 32]` | `identity_hmac` | HMAC-SHA256 binding bitmap to validated resource representation (no plaintext secrets/URLs) |
| 144 | 16 | `[u8; 16]` | `part_file_id` | Windows 128-bit `FILE_ID_INFO` / Unix inode |
| 160 | 8 | `u64` | `volume_id` | Windows volume serial number / Unix `st_dev` |
| 168 | 8 | `u64` | `body_len` | Exact byte length of body (`bitmap_len + ext_len`) |
| 176 | 4 | `u32` | `body_crc32c` | CRC32C over `[192 .. 192 + body_len)` |
| 180 | 4 | `u32` | `header_crc32c` | CRC32C over `[0 .. 192)` with bytes `[180..184)` zeroed |
| 184 | 8 | `[u8; 8]` | `reserved1` | Zeroes |

- **Bitmap Bit Order:** Unit `i` is bit `i % 8` of `bitmap[i / 8]` (`1u8 << (i % 8)`). Trailing padding bits beyond `unit_count` MUST be `0`.
- **Bitmap Size Footprint:** 1 GiB → 2 KiB; 10 GiB → 20 KiB; 50 GiB → 100 KiB; 100 GiB → 200 KiB. Loaded on demand in `pdm-transfer` only while a task is active.

#### Strict Checkpoint Commit Ordering (Crash-Safe Durability Barrier)
1. Freeze `accepted` bitmap snapshot at write sequence `S` and drain all disk writes `<= S`.
2. Flush `.pdm.part` (`FlushFileBuffers` on Windows / `sync_data` on Unix).
3. Write complete `.pdm.meta.tmp` (`checkpoint_seq + 1`, CRCs computed) and flush it (`sync_data`).
4. Atomically replace `.pdm.meta`:
   - First checkpoint: same-volume rename `.pdm.meta.tmp` → `.pdm.meta`.
   - Subsequent checkpoints on Windows: `ReplaceFileW(.pdm.meta, .pdm.meta.tmp, .pdm.meta.bak, ...)` (do **not** rely on unsupported `REPLACEFILE_WRITE_THROUGH`; retain `.bak` for partial-failure recovery). On Unix: `rename` + `fsync(parent_dir)`.
5. Commit updated `checkpoint_seq` and `done_bytes` to SQLite via `pdm-daemon`.

- **Cadence:** Trigger when `(dirty_bytes >= 32 MiB && elapsed >= 250 ms)` OR `(dirty_bytes > 0 && elapsed >= 2 s)` OR on `pause` / `cancel` / `finalizing` / `process exit`.
- **Recovery Reconciliation:** On restart, validate `.pdm.meta` (falling back to `.pdm.meta.bak` if primary CRC fails), verify `task_id`, `generation`, `identity_hmac`, `part_file_id`, `volume_id`, and actual `.pdm.part` coverage. Invalidate all prior-epoch active leases and rebuild missing work ranges from zero-bits in the durable bitmap.

### 4.5 Unknown-Length Streams & Atomic 0ms Finalization

- **Orthogonal Modes:** `LengthMode::{Known(u64), Growing}` × `AccessMode::{RandomAccess, SequentialOnly}`.
  - Unknown-length chunked/H2 streams write sequentially at increasing offsets, marking complete 64 KiB units and sealing the final partial unit **only** on clean protocol EOF (noting RFC 9112 close-delimited HTTP/1.1 streams carry weaker EOF certainty).
- **0ms Atomic Publication State Machine:**
  1. All units accepted → optional SHA-256 verification (`verifying`) + magic-byte file-type confirmation via Rust `infer` on first 4 KiB (when server returned `application/octet-stream` without extension).
  2. Durable checkpoint with `flags.finalizing = 1` + insert `file_ops(op='publish')` in SQLite.
  3. Close all open writer handles to `.pdm.part`.
  4. Same-volume **non-overwriting** rename `.pdm.part` → `<final_filename>` (resolving collisions atomically to `name (1).ext`, `name (2).ext` to prevent TOCTOU overwrites).
  5. Apply Windows Mark of the Web (`Zone.Identifier` ADS) for internet-origin files.
  6. **Windows Defender / AV Lock Resilience:** On `ERROR_SHARING_VIOLATION` or `ERROR_LOCK_VIOLATION` (and transient `ERROR_ACCESS_DENIED` verified not to be a permanent ACL error), retry with jittered exponential backoff (`50 ms → 100 ms → 200 ms → 400 ms → 800 ms → 1.6 s → 3.2 s → 5 s`, up to ~30 s). If still locked, pause with `error.code = "FILE_LOCKED"`, keeping complete `.pdm.part` + `.pdm.meta` so retrying only re-runs publication — **never re-downloads**.
  7. Commit `completed` + wipe sensitive credentials in SQLite transaction → delete `.pdm.meta` and `.pdm.meta.bak`.

---

## 5. Adaptive Work-Stealing HTTP/1.1+2+3 Engine (`pdm-net`)

### 5.1 Rust Network Stack Decision

| Layer | Phase 2 MVP | Phase 3 Enhancement | Rationale |
|---|---|---|---|
| **HTTP/1.1 & HTTP/2** | `reqwest 0.13` (`default-features = false`, `http2`, `rustls-tls-native-roots` / explicit CryptoProvider, `stream`, `socks`) | Optional direct `hyper 1.x` backend if deeper TCP socket RTT telemetry is needed | Rock-solid on `rustc 1.96`, zero `--cfg reqwest_unstable`, honors Windows enterprise root certs, fast Phase 2 delivery |
| **HTTP/3 (QUIC)** | Trait boundary ready (`HttpTransport`) | `quinn 0.11` + `h3 0.0.9` + `h3-quinn 0.0.12` as `QuinnTransport` | Avoids unstable reqwest H3 flag; clean `Alt-Svc` upgrade + automatic H2 fallback on UDP block/packet-loss/CPU overhead |

All upper layers (`HttpEngine`, `MediaEngine`) depend strictly on `Arc<dyn HttpTransport>`:
- `reqwest::ClientBuilder` disables built-in redirects (`Policy::none()`), retries (`retry::never()`), and auto-decompression (`no_gzip/no_brotli/no_deflate/no_zstd`) so `pdm-net` controls redirect security, `Accept-Encoding: identity` byte offsets, and unified retry budgets.

### 5.2 Probe & Resource Identity Verification

```mermaid
flowchart TD
    S[Start Probe] --> H{Browser headers or HEAD usable?}
    H -->|Try HEAD| HR[Send HEAD]
    H -->|Skip HEAD: known-bad origin / short-lived signed URL| R0[GET Range: bytes=0-0 / initial window]
    HR -->|200 with length & strong validator| SZ{Size >= 8 MiB?}
    HR -->|403/405/501 or missing length| R0
    SZ -->|No| SG[Single-Stream GET]
    SZ -->|Yes| R0
    R0 -->|206 Partial Content| V[Validate Content-Range, length, identity]
    R0 -->|200 OK| REUSE[Reuse response body as SequentialOnly stream]
    R0 -->|416| E416[Check empty file bytes */0 or size change]
    R0 -->|403 / 410| REF[Single-flight RefreshSource or fail AUTH_EXPIRED]
    V -->|Strong ETag or Strong Last-Modified or Expected SHA-256| SEG[Enable Dynamic Segmented Download]
    V -->|No strong validator| SG
```

- **Filename Resolution Priority:** Explicit user filename → RFC 5987 `Content-Disposition: filename*=` → `Content-Disposition: filename=` → `<a download>` hint → final URL path segment → `infer` magic-byte / `mime_guess` fallback.
- **Validator Priority:** Expected trusted SHA-256 → Strong `ETag` (reject weak `W/"..."` for `If-Range`) → RFC 9110 §8.8.2.2 strong `Last-Modified` (verified against `Date`) → `Unverified` (forces single-stream).
- Every Range request sends `If-Range: <strong_validator>` and `Accept-Encoding: identity`. If a mid-download Range request unexpectedly returns `200 OK` or mismatched `Content-Range`, abort the lease immediately so stale and fresh file versions never mix.

### 5.3 Three-Granularity Dynamic Segmentation & Work-Stealing State Machine

To eliminate wasted wire bytes and disk fragmentation, three granularities are strictly decoupled:

| Granularity | Size | Owner |
|---|---|---|
| **Completion Unit** | `64 KiB` | `.pdm.meta` bitmap & recovery boundary |
| **Disk Write Batch** | `256 KiB – 1 MiB` (default `512 KiB`) | `pdm-storage` coalescing writer |
| **HTTP Request Window** | `1 MiB – 16 MiB` (up to `32–64 MiB` on 10Gbps) | `pdm-net` adaptive per-request `Range` |

#### Separating Planned Tail from In-Flight Leases (Zero-Waste Work Stealing)

```text
Worker B Planned Span [0, 512 chunks)
┌──────────────┬────────────────────────┬─────────────────────────────────┐
│ Accepted     │ Issued / In-Flight     │ Unissued Planned Tail           │
│ [0, 64)      │ [64, 80)               │ [80, 512)  <-- ONLY steal here! │
└──────────────┴────────────────────────┴─────────────────────────────────┘
```

A single lightweight `RangeScheduler` actor (integer + bitmap arithmetic, never holding locks across `.await`) owns all `WorkerPlan` and `RequestLease` assignments:
- **Adaptive HTTP Window:** `T = clamp(8 * rtt, 0.5s, 2.0s)`, `window_bytes = align_up(clamp(v_ewma * T, 1 MiB, 16 MiB), 64 KiB)` (initial `2 MiB`).
- **EWMA Tracking (250 ms tick):**
  - `alpha = 1 - exp(-dt / 1.5)`
  - `v_ewma = alpha * (newly_accepted_unique_bytes / dt) + (1 - alpha) * v_ewma_prev`
  - `rtt_ewma = 0.125 * sample + 0.875 * rtt_prev` (distinguishing HTTP response latency from QUIC/TCP transport RTT).
- **Slow-Start Ramp-Up (`1 → 2 → 4 → 8 → cap`):**
  - Minimum segmented file size: `8 MiB`. Defaults: H1 cap `8` conns/origin, H2/H3 cap `16` streams/origin, global cap `24` active streams.
  - Evaluate every `max(1.5s, 6 * rtt)`: ramp up only if aggregate goodput `gain >= 12%`, `remaining_bytes >= 2 * next_n * min_window`, `disk_queue_util < 70%`, no recent origin throttling, and rate limiter not saturated.
  - Stop ramping if `gain < 5%`; step down one level if throughput drops `> 10%`; probe cautiously every 20–30s if plenty of file remains.
- **Work-Stealing Formula (when Worker A finishes and no unassigned chunks remain):**
  - Let `R` = donor B's unissued tail bytes (`[issued_until, planned.end)`), `vA`, `vB` = EWMA speeds, `L` = A's expected request startup latency.
  - `min_split = align_up(max(2 MiB, 4 * rtt * vB), 64 KiB)`
  - `steal_threshold = max(1.5s, 6 * rtt, 2 * L)`
  - Eligible if `R >= 2 * min_split` and `R / vB > steal_threshold`.
  - Equal-finish-time split accounting for startup latency `L`:
    $$x = \frac{v_A \cdot (R - L \cdot v_B)}{v_A + v_B}$$
    $$x_{\text{final}} = \text{clamp}\left(\lfloor x / 65536 \rfloor \cdot 65536,\; \text{min\_split},\; R - \text{min\_split}\right)$$
  - Expected time saved: `saving = R / vB - max((R - x_final) / vB, L + x_final / vA)`.
  - Execute steal on the donor maximizing `saving`, provided `saving >= max(300 ms, 2 * rtt)`.
  - **Tail-Stall Safety Valve:** Only if an *already in-flight* worker stalls (`0 bytes` for `> max(5s, 10 * rtt)`) is its request cancelled, its lease drained/invalidated, and its remaining chunks returned to the scheduler.

### 5.4 OriginGovernor (AIMD), Throttle Backoff & Single-Flight Source Refresh

- **`OriginGovernor`** enforces per-origin `(scheme, host, port, proxy_route)` concurrency across all tasks:
  - Stable window → `cap = min(cap + 1, hard_cap)`.
  - HTTP `429` / `503` → `cap = max(1, floor(cap * 0.5))`, honoring `Retry-After` (delta-seconds or HTTP-date) with jittered backoff ceiling `min(60s, 500ms * 2^attempt)`.
  - Burst TCP/stream resets (windowed error rate) → `cap = max(1, floor(cap * 0.7))`.
  - HTTP/2 `GOAWAY` → stop dispatching new streams on that connection and replay safe idempotent Range requests on a fresh connection.
- **Cookie/Header Security:** Client-supplied headers allowlist: `Cookie`, `Authorization`, `Referer`, `Origin`, `User-Agent`, `Accept`, `Accept-Language`, `Content-Type` (for `POST` download replay). Engine exclusively owns `Host`, `Range`, `If-Range`, `Accept-Encoding`, `Connection`, `Content-Length`. Cross-origin redirects strip `Authorization` and injected `Cookie` unless explicitly scoped.
- **Expiring Signed CDN URL Refresh (Single-Flight):** If 16 concurrent workers hit `403`/`410`, they coalesce into ONE `RefreshSource(task_id, expected_revision)` transition → task pauses cleanly with `error.code = "AUTH_EXPIRED"` preserving 100% of durable chunks. User or browser extension supplies a fresh URL/headers via `POST /api/v1/tasks/{id}/refresh-source`, which verifies strong resource identity before bumping `source_revision` and resuming missing chunks.
- **HTTP/3 `Alt-Svc` Policy (Phase 3):** Discover `Alt-Svc: h3=":443"` on initial H1/H2 response, race H3 connection within 1–2s budget (validating TLS against original origin per RFC 7838), route subsequent Range windows over H3 if goodput/CPU improves, and negative-cache failed UDP/QUIC origins for 5–30 minutes.

---

## 6. Streaming Media Engine (`pdm-media`)

`pdm-media` unifies **HLS (RFC 8216)** and **MPEG-DASH (ISO/IEC 23009-1)** behind a single normalized `Presentation → Period → Track → SegmentRef` timeline model using **integer rational timescales** (never accumulating floating-point seconds, preventing long-video A/V drift).

### 6.1 Manifest Parsing & DRM Transparency

- **Inline Manifest Passthrough (from `idm-analysis.md`):** Both `POST /api/v1/probe` and Native Messaging `media.probe` / `media.download` accept an optional bounded `manifest_body` (`≤ 384 KiB` / `393,216` chars, fitting cleanly inside the `1 MiB` ext→host Native Messaging frame cap) captured directly by the browser extension's MAIN-world observer, avoiding failures on one-time signed manifest URLs while still validating track URIs and origin security rules.
- **HLS (`.m3u8`):**
  - Master & Media playlists: `#EXT-X-STREAM-INF`, `#EXT-X-MEDIA` (separated `AUDIO` and `SUBTITLES` renditions), `#EXT-X-MAP` (CMAF/fMP4 init segments deduplicated by resolved URI + byte range + encryption context), `#EXT-X-BYTERANGE` (handling inherited offsets on consecutive segments), `#EXT-X-KEY`, `#EXT-X-DISCONTINUITY` (creating distinct timeline epochs), `#EXT-X-MEDIA-SEQUENCE`, `#EXT-X-ENDLIST`.
  - **AES-128-CBC Decryption (Pure Rust):** Using RustCrypto (`aes`, `cbc`, `cipher`, `zeroize`). Supports `METHOD=AES-128`, `KEYFORMAT=identity`, explicit 128-bit IV or big-endian media sequence IV derivation (`(media_sequence as u128).to_be_bytes()`), streaming CBC block decryption with PKCS#7 unpadding, per-segment key rotation, and zero plaintext key persistence in logs or `.pdm.meta`.
- **DASH (`.mpd`):**
  - Bounded `quick-xml` parser (strict depth/node/size cap ≤2 MiB, external entities disabled) + hierarchical `BaseURL` and attribute inheritance across `MPD → Period → AdaptationSet → Representation`.
  - Addressing modes: `SegmentTemplate` (`$RepresentationID$`, `$Number$`, `$Number%05d$`, `$Time$`, `$Bandwidth$`, `$$`), `SegmentTimeline` (`<S t d r/>` with bounded `r=-1` expansion against Period end), `SegmentList`, and `SegmentBase` (Phase 2D/3 ISO-BMFF `sidx` box parser for byte-range subsegments).
- **DRM Transparency:** Explicitly detect `ContentProtection` (Widevine/PlayReady/FairPlay) in DASH and `SAMPLE-AES`/`com.apple.streamingkeydelivery` in HLS, surfacing `encryption: "drm"` (`drm_scheme`) to the UI and extension pill so users see a clear DRM badge instead of cryptic errors or corrupt outputs.

### 6.2 Track-Aware Concurrent Segment Downloader & Store

- Reuses `pdm-net`'s `HttpTransport`, `OriginGovernor`, and global rate limiter.
- **Track-Aware Scheduling:** Prioritizes init segments and AES-128 keys first, then allocates balanced concurrency (default: `4` video + `2` audio workers, max `8`/task) so audio tracks never become a late tail bottleneck.
- **Staging Store:**
  - Phase 2: `<dest_dir>\.pdm\<task_uuid>\{video,audio,init}\<ordinal>.part` with atomic rename + SHA-256 recorded in SQLite `media_parts` so interrupted downloads or failed mux runs resume without re-downloading completed segments.
  - Phase 3: Optional `pack store` (`segments-0000.pack` + index) for 2,000+ segment streams to minimize NTFS MFT churn and Defender scan hits.

### 6.3 Two-Tier Lossless MP4 / MKV Muxing Strategy

- **Tier 1 (Phase 2 Primary — Managed `ffmpeg -c copy`):**
  - Discovery order: (1) User-configured verified absolute path → (2) Installed managed/bundled sidecar → (3) `PATH` discovery (host verified: `ffmpeg 8.1.2`), lazily probed & cached only when a media task requires muxing.
  - **Strict Subprocess Sandboxing:** Invoked via argument array (never `cmd.exe`), hidden window (`CREATE_NO_WINDOW`), bound to a Windows Job Object, `-nostdin -hide_banner -loglevel error -protocol_whitelist file`, local staging inputs only (zero URLs, zero cookies/tokens passed to FFmpeg), `-c copy` (strictly lossless — zero re-encoding), `-progress pipe:1` for live UI mux progress, and concurrent stdout/stderr draining to prevent pipe deadlocks.
  - **Container Selection:** Default `.mp4` for H.264/H.265/AV1 + AAC (with automatic `aac_adtstoasc` for TS sources); `.mkv` for mixed/non-MP4 codecs (e.g. VP9/AV1 + Opus, WebM + MP4 tracks, multi-language soft subtitles). Avoid `-movflags +faststart` by default on huge files (opt-in setting) to avoid a second full-file rewrite pass.
  - **Missing FFmpeg Graceful Degradation:** Standard HTTP/HTTPS downloads, direct progressive MP4/WebM downloads, and HLS/DASH segment downloads + AES-128 decryption remain 100% functional. Multi-track/TS streams pause cleanly in `failed`/`paused` with `error.code = "MUXER_UNAVAILABLE"`, preserving all downloaded segments so configuring FFmpeg later resumes straight at the `muxing` phase.
- **Tier 2 (Phase 3 Fast Path — Pure-Rust fMP4 Remuxer):** For single-epoch CMAF/fMP4 video+audio streams (H.264/H.265/AV1 + AAC) without discontinuities, add an in-process zero-dependency Rust ISOBMFF remuxer (`co64`-capable) to eliminate FFmpeg spawn overhead on the most common streams while keeping FFmpeg as universal fallback.

---

## 7. Extensible `ProtocolEngine` Trait & Future BitTorrent Readiness

`pdm-core` contains **zero protocol-specific `match` statements**. All transfer protocols register dynamically into `EngineRegistry` inside `pdm-transfer` and share the identical lifecycle, rate limiter, scheduler, storage layout, and `SegmentMap` visualizer.

### 7.1 Type-Checked Core Rust Traits (`crates/pdm-core`, verified on `rustc 1.96.0`)

```rust
use std::{future::Future, ops::Range, path::PathBuf, pin::Pin, sync::Arc};

pub type TaskId = [u8; 16];
pub type Op<'a, T> = Pin<Box<dyn Future<Output = Result<T, Fault>> + Send + 'a>>;

pub struct Fault {
    pub code: String,
    pub message: String,
    pub retry_ms: Option<u64>,
}

pub enum TaskSource {
    Uri(String),
    Local(PathBuf),
    Blob { mime: String, id: TaskId },
}

pub struct TaskDescriptor {
    pub id: TaskId,
    pub source: TaskSource,
    pub credential_ref: Option<TaskId>,
    pub destination: PathBuf,
    pub engine_hint: Option<String>,
    pub selection: Vec<String>,   // e.g. ["video:1080p", "audio:en"] or ["file:03", "file:07"]
    pub priority: i8,             // -10..=10
    pub bytes_per_sec: Option<u64>,
}

pub struct Choice {
    pub group: String,            // "video", "audio", "subtitle", "files"
    pub id: String,
    pub label: String,
}

pub struct ProbeResult {
    pub engine: String,           // "http", "media_hls", "media_dash", "bittorrent"
    pub identity: Vec<u8>,
    pub outputs: Vec<(PathBuf, Option<u64>)>,
    pub choices: Vec<Choice>,
    pub resumable: bool,
    pub unit_bytes: Option<u64>,  // 65536 for HTTP, piece_length for BT, None for variable media
    pub unit_count: Option<u64>,
}

/// Unified logical multi-file storage mapping (1 file for HTTP, N files + virtual padding for BT v1/v2).
pub struct Extent {
    pub logical: Range<u64>,
    pub target: Option<(u32, u64)>, // Some((file_idx, local_offset)) or None for BT v2 pad files
}

pub struct Layout {
    pub files: Vec<(PathBuf, Option<u64>)>,
    pub extents: Vec<Extent>,
    pub unit_bytes: Option<u64>,
}

pub struct Ledger {
    pub generation: u64,
    pub bits: Vec<u8>,
    pub eof: Option<u64>,
}

pub trait Store: Send + Sync {
    fn open(&self, key: Vec<u8>, layout: Layout) -> Op<'_, Arc<dyn Sink>>;
}

pub trait Sink: Send + Sync {
    fn resume(&self) -> Op<'_, Ledger>;
    fn claim(&self, span: Range<u64>) -> Op<'_, u64>;
    fn release(&self, lease: u64) -> Op<'_, ()>;
    fn write(&self, lease: u64, at: u64, data: Vec<u8>) -> Op<'_, Vec<u8>>;
    fn read(&self, span: Range<u64>) -> Op<'_, Vec<u8>>;
    fn accept(&self, lease: u64, units: Range<u64>) -> Op<'_, ()>;
    fn checkpoint(&self, eof: Option<u64>) -> Op<'_, u64>;
    fn external_target(&self) -> Op<'_, PathBuf>;
    fn seal_external(&self, size: u64) -> Op<'_, ()>;
    fn publish(&self) -> Op<'_, ()>;
}

pub enum Intent { Run, Pause, Cancel }

pub struct EngineControl {
    pub rev: u64,
    pub intent: Intent,
    pub bytes_per_sec: Option<u64>,
    pub source_rev: u64,
}

pub trait Host: Send + Sync {
    fn current(&self) -> EngineControl;
    fn changed(&self, after: u64) -> Op<'_, EngineControl>;
    fn source(&self, rev: u64) -> Op<'_, (TaskSource, Option<TaskId>)>;
    fn acquire(&self, bytes: u32) -> Op<'_, ()>; // Hierarchical token-bucket rate limiter
    fn report(&self, progress: ProgressSnapshot);
}

pub struct Context {
    pub epoch: u64,
    pub scratch: PathBuf,
    pub host: Arc<dyn Host>,
    pub store: Arc<dyn Store>,
}

pub enum Exit { Paused, Cancelled, Completed }

pub trait Session: Send {
    fn run(self: Box<Self>, selection: Vec<String>) -> Op<'static, Exit>;
}

pub struct Prepared {
    pub probe: ProbeResult,
    pub session: Box<dyn Session>,
}

pub trait ProtocolEngine: Send + Sync {
    fn id(&self) -> &'static str;
    fn score(&self, source: &TaskSource, mime: Option<&str>, prefix: &[u8]) -> u8;
    fn probe<'a>(&'a self, task: &'a TaskDescriptor, cx: Context) -> Op<'a, Prepared>;
}
```

### 7.2 URI & Content-Aware Routing Precedence

`EngineRegistry::resolve` scores every registered engine (`0` = unsupported, `1..=255` = confidence):

| Input / Signal | Winning Engine | Score |
|---|---|---:|
| `magnet:?` URI | `bittorrent` (Phase 4) | 255 |
| Valid bencoded `.torrent` bytes (`d8:announce` / `info`) | `bittorrent` (Phase 4) | 250 |
| Content prefix `#EXTM3U` (bounded ≤64 KiB probe) | `media_hls` | 245 |
| Content prefix `<MPD` XML | `media_dash` | 245 |
| MIME `application/vnd.apple.mpegurl` / `application/x-mpegurl` | `media_hls` | 230 |
| MIME `application/dash+xml` | `media_dash` | 230 |
| URL extension `.m3u8` / `.mpd` | `media_hls` / `media_dash` | 180 |
| URL extension `.torrent` | `bittorrent` (Phase 4) | 180 |
| Standard `http://` / `https://` | `http` | 50 |

*(Users can also pass `engine_hint = "http"` to force downloading a raw `.m3u8`/`.mpd`/`.torrent` as an ordinary file.)*

### 7.3 Why BitTorrent/Magnet Plugs In Cleanly Without Refactoring

- **Variable Completion Unit:** `Layout.unit_bytes` accepts any metadata-defined BitTorrent `piece_length` (16 KiB–16 MiB) instead of hardcoding 64 KiB.
- **Multi-File Extent Mapping:** BitTorrent v1 cross-file pieces and v2 file-aligned pad blocks map cleanly onto `Vec<Extent>` (`target: Some((file_idx, local_offset))` or `None` for virtual padding).
- **Hash-Before-Accept:** `Sink::read` + `Sink::accept` lets `BitTorrentEngine` verify SHA-1 (BEP 3) or SHA-256 Merkle trees (BEP 52) before flipping piece bits to `Accepted`/`Durable`.
- **Selective File Downloads:** `TaskDescriptor.selection` (`["file:01", "file:04"]`) and `ProbeResult.choices` already power both Media track selection and Torrent file selection.
- **SQLite & IPC Pre-Wired:** `tasks.kind` already includes `'bittorrent'`, `torrent_metadata` table exists in SQLite DDL v1, `POST /api/v1/tasks` accepts `source.type = "magnet" | "torrent"`, and the UI sidebar already includes the `Torrents` filter slot (`kind=bittorrent`).

---

## 8. Desktop GUI Runtime Evaluation & Recommendation (Windows 11)

### 8.1 Comparative Analysis

| Criterion | **Tauri v2 (Decoupled Process) + React + Tailwind v4** | **Slint** | **GPUI** | **Iced** |
|---|---|---|---|---|
| **Apple-Grade Visual Craft** (Mica/vibrancy, crisp hairlines, typography, spring curves) | **Best** — native Windows 11 Mica via `tauri::window::Effect::Mica`, CSS subpixel typography, spring motion, Canvas 2D Segment Visualizer | High (custom `.slint` DSL) | Very High (GPU shaders) | Moderate (manual polish required) |
| **Build Reliability (`rustc 1.96` Win11)** | **High** — mature v2 release + existing `node v24` / `pnpm 10` on host | High (evaluate commercial/GPL license) | Medium — pre-1.0, breaking API churn | Medium — marked experimental |
| **Parallel UI Engineering Velocity** | **Highest** — Frontend & Extension engineers share TypeScript/React/Tailwind v4 tokens & DTOs cleanly without blocking Rust core | Moderate (DSL learning curve) | Low–Moderate (custom widget ecosystem) | Low–Moderate |
| **Idle Background RAM (Window Closed)** | **0 bytes** — `pdm-ui.exe` exits completely; `pdm-daemon` stays `<12 MiB` | 0 bytes (if decoupled) | 0 bytes (if decoupled) | 0 bytes (if decoupled) |
| **Active Window RAM** | ~65–110 MiB (WebView2) — acceptable only when window is actively open | ~25–45 MiB | ~40–70 MiB | ~35–60 MiB |

### 8.2 Decision: Decoupled **Tauri v2 + React + TypeScript + Vite + Tailwind CSS v4**

**Selected stack:** `apps/pdm-ui` uses **Tauri v2** (`src-tauri/` thin Rust adapter talking to `pdm-daemon` over Named Pipe IPC) + **React + TypeScript + Vite + Tailwind CSS v4**, with **Canvas 2D** for the Live Dynamic Segment Visualizer and virtualized rows for 100k+ history items.

#### Mandatory Window & WebView2 Lifecycle Rules
1. **Tray Ownership & Ephemeral Tray Popover:** The system tray icon and native context menu belong exclusively to `pdm-daemon.exe` (pure Win32 `Shell_NotifyIconW`). Left-clicking the tray opens an ephemeral Acrylic mini-popover (`pdm-ui.exe --tray`, matching `design-system.md` §5.9) which subscribes at `2 Hz` (`maps: []`), destroys its WebView2 controller, and **exits immediately** on focus loss or dismiss. Opening the full app spawns `pdm-ui.exe` (or activates an existing main window via single-instance IPC).
2. **Destroy & Exit on Close (`close_to_tray` Semantics):** Closing the main window persists window bounds, unsubscribes WebSocket events, destroys all WebView windows (`WebviewWindow::destroy()`), releases WebView2 controllers, and **exits `pdm-ui.exe`** so Windows terminates the PDM-dedicated WebView2 process group (`%LOCALAPPDATA%\PDM\WebView2`). Calling `.hide()` on close is **prohibited**.
   - When `settings.close_to_tray == true` (default): `pdm-daemon.exe` stays resident (`<12 MiB`).
   - When `settings.close_to_tray == false`: `pdm-ui.exe` invokes `POST /api/v1/shutdown` before exiting, causing `pdm-daemon.exe` to flush active checkpoints, persist explicit quit intent, and terminate cleanly.
3. **Auth Isolation:** All Named Pipe authentication tokens and DPAPI secrets stay inside `src-tauri/` Rust code; the React WebView communicates via typed Tauri `invoke` commands and a high-frequency Tauri `Channel` for 10–20 Hz telemetry ticks (interpolated smoothly to 60 fps via `requestAnimationFrame`).

---

## 9. Windows 11 Hardening & Edge-Case Rules

1. **Long Paths (`> 260` chars):** Embed `<longPathAware>true</longPathAware>` in all binary manifests; normalize validated absolute paths to `\\?\C:\...` / `\\?\UNC\...` while reserving character budget for `.<short_id>.pdm.part` and `.pdm.meta.tmp`.
2. **Filename Sanitization & Path Traversal Defense:** Strip `< > : " / \ | ? *`, ASCII controls, BiDi overrides, trailing spaces/dots, NTFS Alternate Data Streams (`:`), and Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1–9`, `LPT1–9` with or without extensions). Enforce invariant: resolved canonical output path MUST remain inside the authorized destination directory, defending against symlink/junction swaps.
3. **System Events:**
   - **Sleep/Resume & Wi-Fi Switch:** Reset stale HTTP/QUIC sockets and re-evaluate `OriginGovernor` + URL expiry.
   - **USB Eject / Offline Volume:** Pause affected tasks cleanly preserving last durable checkpoint; resume when volume identity returns.
   - **Explorer Restart:** Listen for `TaskbarCreated` message in `pdm-daemon` and re-register the tray icon.
   - **OS Shutdown/Logoff (`WM_QUERYENDSESSION`/`WM_ENDSESSION`):** Stop issuing new ranges, flush bounded checkpoint for active tasks, and exit cleanly.

---

## 10. Phase 2–4 Roadmap & Parallel Worker Ownership

### 10.1 Milestone Roadmap

| Phase | Scope & Deliverables | Key Acceptance Gates |
|---|---|---|
| **Phase 2A — Contracts & Control Plane** | Cargo workspace + DAG, `pdm-core` traits, `pdm-ipc` v1 DTOs + Named Pipe server/client, `pdm-storage` SQLite DDL v1 + DPAPI, `pdm-daemon` tray + supervisor, `pdm-cli`, `pdm-native-host` minimal round-trip, `MockEngine` + `MemoryStore` | `CLI → Daemon → MockTransfer → GUI` live progress; `Chrome → NativeHost → Daemon` persisted task |
| **Phase 2B — Zero-Merge Storage & HTTP Core** | `pdm-storage` (`part-io`: NTFS sparse, coalesced offset writer, 64 KiB `.pdm.meta`, crash recovery, Defender retry publish), `pdm-net` (`ReqwestTransport` H1/H2, Probe, strong validator, single-stream + Range, unknown-length) | 100% SHA-256 match under random `TerminateProcess` fault injection; 0 merge bytes; Range fallback verified |
| **Phase 2C — Adaptive Net, GUI & Extension** | Dynamic segmentation + work-stealing `RangeScheduler`, `OriginGovernor` AIMD, hierarchical token-bucket rate limiter, `refresh-source`, Apple-grade Tauri v2 UI (virtualized rows, Canvas 2D 128-bin Segment Visualizer, Inspector sparkline, tray exit), MV3 extension (closed Shadow DOM pill, MAIN-world sniffer, 2-phase download handoff) | `<12 MiB` idle Private Working Set; `pdm-ui` full exit (0 WebView2 procs); fast/slow worker tail-latency improvement; 429 AIMD recovery |
| **Phase 2D — Streaming Media MVP** | `pdm-media`: HLS VOD (master/media, TS & fMP4, AES-128-CBC, `EXT-X-MAP`, `BYTERANGE`, discontinuity), DASH static (`SegmentTemplate`, `SegmentTimeline`, `SegmentList`, separated A/V), DRM badging, managed `ffmpeg -c copy` MP4/MKV muxing + `MUXER_UNAVAILABLE` recovery | Clean lossless MP4/MKV verified by `ffprobe` (zero re-encode, A/V sync, seekable); resume across mux interruption |
| **Phase 3 — H3, High-Throughput & Polish** | `QuinnTransport` (HTTP/3 + `Alt-Svc` cache/fallback), optional Windows IOCP disk backend (A/B benchmarked), DASH `SegmentBase` + `sidx`, HLS live / dynamic MPD, segment pack store, pure-Rust fMP4 fast-path muxer, signed MSI/MSIX installer + IDM head-to-head benchmark suite | Verified goodput advantage over IDM on single-conn-throttled, high-RTT, and lossy networks; native host P50 `<5 ms` |
| **Phase 4 — BitTorrent / Magnet** | `crates/pdm-bittorrent`: `.torrent` & `magnet:?` routing, BEP 3 / BEP 52 piece hashing, multi-file `Extent` layout, peer/tracker/DHT, selective file download, piece visualizer, seeding lifecycle | Plugs into `EngineRegistry` with zero refactors to `pdm-core`, `pdm-storage`, or `pdm-ipc` |

### 10.2 Strict Parallel Ownership Boundaries (Phase 2 — Zero Merge Conflicts)

| Worker Role | Exclusive Write Ownership | Consumes / Mocks |
|---|---|---|
| **Worker A — Lead / Control Plane** | `Cargo.toml`, `Cargo.lock`, `crates/pdm-core/**`, `crates/pdm-ipc/**`, `crates/pdm-daemon/**`, `crates/pdm-transfer/**`, `crates/pdm-cli/**` | Owns trait & wire contract freezes; tests via `MockEngine` & `MemoryStore` |
| **Worker B — Storage & DB** | `crates/pdm-storage/**` | Implements `pdm-core::Store`/`Sink` (`part-io`) and SQLite/DPAPI repo (`db`); tests via fault-injection harness |
| **Worker C — Networking** | `crates/pdm-net/**` | Implements `HttpTransport` (`HttpServices`) & `HttpEngine`; tests via local HTTP fixture server & `MemoryStore` |
| **Worker D — Streaming Media** | `crates/pdm-media/**` | Consumes `pdm-net::HttpServices`, implements `MediaEngine`; tests via `MockHttpTransport` & HLS/DASH fixtures |
| **Worker E — Desktop UI & Browser** | `apps/pdm-ui/**`, `extensions/pdm-browser/**`, `crates/pdm-native-host/**` | Consumes frozen `pdm-ipc` REST/WS/Native JSON schemas; tests via `MockDaemon` & recorded WS snapshots |

### 10.3 Pre-Parallel Contract Freeze Checklist (First 24h of Phase 2A)
Before Workers B–E branch into full implementation, Worker A commits a compiling skeleton freezing:
1. `TaskId`, `execution_epoch`, `generation`, and `rev` semantics.
2. `ProtocolEngine`, `Session`, `Host`, `Store`, `Sink`, and `Layout`/`Extent` traits in `pdm-core`.
3. `HttpTransport` / `HttpServices` in `pdm-net`.
4. The 12 canonical `TaskStatus` states and error code catalog.
5. `.pdm.meta` v1 192-byte header codec.
6. `pdm-ipc` v1 REST, WebSocket (including 96-byte 128-bin `SegmentMap`), and Native Messaging DTOs.
