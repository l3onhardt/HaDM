//! 13-table `STRICT` SQLite v1 DDL, PRAGMA profile, and `PRAGMA user_version` migration runner.

use std::path::Path;

use rusqlite::Connection;

use super::DbError;
use super::dpapi::{protect_envelope, purpose};

/// Highest SQLite schema version supported by this binary.
pub const MAX_SUPPORTED_SCHEMA_VERSION: u32 = 5;

/// Additive v1 -> v2 migration adding Phase 4 BitTorrent transfer/privacy/sequential columns
/// and Phase 3 typed settings columns (`http3_enabled`, `tls_profile`, `launch_at_startup`).
pub const MIGRATION_V1_TO_V2: &str = r#"
ALTER TABLE torrent_metadata ADD COLUMN uploaded_bytes INTEGER NOT NULL DEFAULT 0 CHECK (uploaded_bytes >= 0);
ALTER TABLE torrent_metadata ADD COLUMN downloaded_bytes INTEGER NOT NULL DEFAULT 0 CHECK (downloaded_bytes >= 0);
ALTER TABLE torrent_metadata ADD COLUMN is_private INTEGER NOT NULL DEFAULT 0 CHECK (is_private IN (0, 1));
ALTER TABLE torrent_metadata ADD COLUMN sequential INTEGER NOT NULL DEFAULT 0 CHECK (sequential IN (0, 1));
CREATE INDEX IF NOT EXISTS torrent_hash_v2 ON torrent_metadata(info_hash_v2) WHERE info_hash_v2 IS NOT NULL;

ALTER TABLE settings ADD COLUMN http3_enabled INTEGER NOT NULL DEFAULT 1 CHECK (http3_enabled IN (0, 1));
ALTER TABLE settings ADD COLUMN tls_profile TEXT NOT NULL DEFAULT 'native' CHECK (length(tls_profile) > 0);
ALTER TABLE settings ADD COLUMN launch_at_startup INTEGER NOT NULL DEFAULT 0 CHECK (launch_at_startup IN (0, 1));
"#;

/// Exact 13-table `STRICT` SQLite DDL v1 from `docs/protocol-and-ipc.md` §7.3.
pub const DDL_V1: &str = r#"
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
    source_json TEXT NOT NULL CHECK (json_valid(source_json)),
    source_dpapi BLOB,
    headers_dpapi BLOB,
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
    search_key TEXT NOT NULL,
    final_path TEXT NOT NULL,
    path_key TEXT NOT NULL UNIQUE,
    part_path TEXT NOT NULL UNIQUE,
    part_file_id BLOB,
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
    network_key BLOB NOT NULL,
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
"#;

/// Applies the binding `<12 MiB` RAM + crash-safety PRAGMA profile from `protocol-and-ipc.md` §7.2.
pub fn apply_pragmas(conn: &Connection, is_memory: bool) -> Result<(), DbError> {
    if !is_memory {
        conn.execute_batch(
            r#"
            PRAGMA page_size = 4096;
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = FULL;
            PRAGMA foreign_keys = ON;
            PRAGMA cache_size = -2000;
            PRAGMA temp_store = FILE;
            PRAGMA mmap_size = 0;
            PRAGMA busy_timeout = 5000;
            PRAGMA wal_autocheckpoint = 512;
            PRAGMA journal_size_limit = 8388608;
            PRAGMA trusted_schema = OFF;
            PRAGMA secure_delete = ON;
            "#,
        )?;
    } else {
        conn.execute_batch(
            r#"
            PRAGMA page_size = 4096;
            PRAGMA synchronous = FULL;
            PRAGMA foreign_keys = ON;
            PRAGMA cache_size = -2000;
            PRAGMA temp_store = FILE;
            PRAGMA mmap_size = 0;
            PRAGMA busy_timeout = 5000;
            PRAGMA trusted_schema = OFF;
            PRAGMA secure_delete = ON;
            "#,
        )?;
    }
    Ok(())
}

/// Generates a 32-byte CSPRNG master HMAC key using UUIDv4 (OS CSPRNG via `getrandom`).
fn generate_hmac_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    key[0..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key[16..32].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key
}

/// Runs schema initialization or incremental versioned migrations with backup snapshot and
/// post-migration `foreign_key_check` + `quick_check`.
pub fn migrate(conn: &mut Connection, db_path: Option<&Path>) -> Result<u32, DbError> {
    let mut current: u32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    if current > MAX_SUPPORTED_SCHEMA_VERSION {
        return Err(DbError::DatabaseVersionTooNew {
            found: current,
            max_supported: MAX_SUPPORTED_SCHEMA_VERSION,
        });
    }

    if current > 0
        && current < MAX_SUPPORTED_SCHEMA_VERSION
        && let Some(path) = db_path
    {
        let backup_path = path.with_extension(format!("sqlite3.bak.v{current}"));
        if backup_path.exists() {
            let _ = std::fs::remove_file(&backup_path);
        }
        conn.execute("VACUUM INTO ?1", [backup_path.to_string_lossy().as_ref()])?;
    }

    if current == 0 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(DDL_V1)?;
        let hmac_key = generate_hmac_key();
        let protected_key = protect_envelope("global", purpose::META_HMAC_KEY, &hmac_key)?;
        tx.execute(
            "UPDATE meta SET hmac_key_dpapi = ?1 WHERE singleton = 1",
            [protected_key.as_slice()],
        )?;
        tx.pragma_update(None, "user_version", 1u32)?;
        tx.commit()?;
        current = 1;
    }

    if current == 1 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(MIGRATION_V1_TO_V2)?;

        // If a v1 `settings` row already carries Phase 3 keys inside `value_json`, backfill columns.
        let existing_json: Option<String> = tx
            .query_row(
                "SELECT value_json FROM settings WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .ok();
        if let Some(raw) = existing_json
            && let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            let http3 = map
                .get("http3_enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            let tls_profile = map
                .get("tls_profile")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("native");
            let launch_at_startup = map
                .get("launch_at_startup")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            tx.execute(
                "UPDATE settings
                 SET http3_enabled = ?1, tls_profile = ?2, launch_at_startup = ?3
                 WHERE singleton = 1",
                rusqlite::params![i64::from(http3), tls_profile, i64::from(launch_at_startup)],
            )?;
        }

        tx.pragma_update(None, "user_version", 2u32)?;
        tx.commit()?;
    }

    if current < 3 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE TABLE task_files (
            task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            path TEXT NOT NULL,
            file_id BLOB NOT NULL CHECK(length(file_id)=24),
            directory INTEGER NOT NULL,
            published INTEGER NOT NULL,
            PRIMARY KEY(task_id, path)
        ) STRICT;")?;
        tx.pragma_update(None, "user_version", 3u32)?;
        tx.commit()?;
    }
    if current < 4 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch("ALTER TABLE tasks ADD COLUMN integrity_state TEXT;
            ALTER TABLE tasks ADD COLUMN diagnostic_code TEXT;
            ALTER TABLE tasks ADD COLUMN diagnostic_hint TEXT;
            ALTER TABLE tasks ADD COLUMN staging_path TEXT;
            DROP INDEX IF EXISTS task_queue;
            CREATE INDEX task_queue ON tasks(priority DESC, queue_pos, created_ms, id) WHERE status='queued';")?;
        tx.pragma_update(None, "user_version", 4u32)?;
        tx.commit()?;
    }
    if current < 5 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE download_drafts (
          id TEXT PRIMARY KEY, rev INTEGER NOT NULL, origin TEXT NOT NULL,
          state TEXT NOT NULL CHECK(state='pending'), profile_id TEXT NOT NULL,
          source_dpapi BLOB NOT NULL, headers_dpapi BLOB, metadata_json TEXT NOT NULL,
          created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL, expires_ms INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX drafts_expiry ON download_drafts(expires_ms);",
        )?;
        tx.pragma_update(None, "user_version", 5u32)?;
        tx.commit()?;
    }
    verify_integrity(conn)?;
    Ok(MAX_SUPPORTED_SCHEMA_VERSION)
}

/// Runs `PRAGMA foreign_key_check` and `PRAGMA quick_check`.
pub fn verify_integrity(conn: &Connection) -> Result<(), DbError> {
    {
        let mut stmt = conn.prepare("PRAGMA foreign_key_check;")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let table: String = row.get(0)?;
            return Err(DbError::IntegrityCheckFailed(format!(
                "foreign_key_check failed on table {table}"
            )));
        }
    }
    let quick: String = conn.query_row("PRAGMA quick_check;", [], |row| row.get(0))?;
    if quick != "ok" {
        return Err(DbError::IntegrityCheckFailed(format!(
            "quick_check returned: {quick}"
        )));
    }
    Ok(())
}
