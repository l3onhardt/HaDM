//! Single-writer SQLite repository (`DbRepository`) for `pdm-daemon`.

use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use pdm_core::{TaskCategory, TaskKind, TaskStatus};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, params_from_iter};
use sha2::Sha256;

use crate::path_util::{make_search_key, normalize_path_key, normalize_search_query};
use crate::platform::{FileIdentity, OwnedPath};

use super::DbError;
use super::dpapi::{
    SecretBytes, protect_envelope, purpose, unprotect_envelope, unprotect_string,
};
use super::models::*;
use super::schema::{apply_pragmas, migrate};

type HmacSha256 = Hmac<Sha256>;

/// SQLite repository handle owned exclusively by `pdm-daemon`'s single-writer actor.
pub struct DbRepository {
    path: PathBuf,
    conn: Connection,
}

impl DbRepository {
    /// Opens (or creates) the SQLite database at `path`, applies the `<12 MiB` WAL + `synchronous=FULL`
    /// PRAGMA profile, and runs versioned migrations + integrity verification.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(&path)?;
        apply_pragmas(&conn, false)?;
        migrate(&mut conn, Some(&path))?;
        Ok(Self { path, conn })
    }

    /// Opens an in-memory SQLite database initialized with the full 13-table `STRICT` schema.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let mut conn = Connection::open_in_memory()?;
        apply_pragmas(&conn, true)?;
        migrate(&mut conn, None)?;
        Ok(Self {
            path: PathBuf::from(":memory:"),
            conn,
        })
    }

    /// Returns the database path.
    pub fn path_reserved(&self, path: &Path) -> Result<bool, DbError> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM tasks WHERE path_key=?1)",
            [normalize_path_key(path)], |r| r.get(0))?)
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// Exposes the underlying `rusqlite::Connection` for diagnostics/custom pragma checks.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Shrinks SQLite heap caches when `pdm-daemon` enters idle state (`<12 MiB` RAM target).
    pub fn shrink_memory(&self) -> Result<(), DbError> {
        self.conn.execute_batch("PRAGMA shrink_memory;")?;
        Ok(())
    }

    /// Runs a passive WAL checkpoint.
    pub fn wal_checkpoint_passive(&self) -> Result<(), DbError> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
        Ok(())
    }

    // --------------------------------------------------------------------------------------------
    // Meta & HMAC key
    // --------------------------------------------------------------------------------------------

    /// Reads the `meta` singleton row.
    pub fn meta(&self) -> Result<MetaState, DbError> {
        let state = self.conn.query_row(
            "SELECT change_seq, catalog_rev, settings_rev, rules_rev, hmac_key_dpapi IS NOT NULL
             FROM meta WHERE singleton = 1",
            [],
            |row| {
                Ok(MetaState {
                    change_seq: row.get(0)?,
                    catalog_rev: row.get(1)?,
                    settings_rev: row.get(2)?,
                    rules_rev: row.get(3)?,
                    has_hmac_key: row.get::<_, i64>(4)? != 0,
                })
            },
        )?;
        Ok(state)
    }

    /// Decrypts the database master HMAC key from `meta.hmac_key_dpapi`.
    pub fn hmac_key(&self) -> Result<SecretBytes, DbError> {
        let blob: Option<Vec<u8>> = self.conn.query_row(
            "SELECT hmac_key_dpapi FROM meta WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        let blob = blob.ok_or_else(|| DbError::InvalidState("meta.hmac_key_dpapi is NULL".into()))?;
        Ok(unprotect_envelope("global", purpose::META_HMAC_KEY, &blob)?)
    }

    /// Computes an HMAC-SHA256 tag using the persisted DPAPI-protected master HMAC key.
    pub fn compute_hmac(&self, domain: &[u8], payload: &[u8]) -> Result<[u8; 32], DbError> {
        let key = self.hmac_key()?;
        let mut mac = HmacSha256::new_from_slice(key.as_slice())
            .map_err(|e| DbError::InvalidState(e.to_string()))?;
        mac.update(domain);
        mac.update(&[0u8]);
        mac.update(payload);
        Ok(mac.finalize().into_bytes().into())
    }

    // --------------------------------------------------------------------------------------------
    // Tasks CRUD, Listing, Stats, Lifecycle, Checkpoints, Refresh & Secrets
    // --------------------------------------------------------------------------------------------

    /// Inserts a new task, DPAPI-encrypting `source_secret` and `headers_secret`, computing
    /// NFKC `search_key` and normalized `path_key`, and incrementing `change_seq` & `catalog_rev`.
    pub fn create_task(&mut self, task: NewTask) -> Result<TaskRecord, DbError> {
        self.create_task_with_receipt(task, None)
    }

    pub fn create_task_with_receipt(
        &mut self,
        task: NewTask,
        receipt: Option<&IdempotencyRecord>,
    ) -> Result<TaskRecord, DbError> {
        self.create_task_confirmed(task, receipt, None)
    }
    pub fn create_task_confirmed(
        &mut self,
        task: NewTask,
        receipt: Option<&IdempotencyRecord>,
        confirmation: Option<(i64, bool)>,
    ) -> Result<TaskRecord, DbError> {
        let source_dpapi = match &task.source_secret {
            Some(sec) => Some(protect_envelope(
                &task.id,
                purpose::TASK_SOURCE,
                sec.as_slice(),
            )?),
            None => None,
        };
        let headers_dpapi = match &task.headers_secret {
            Some(sec) => Some(protect_envelope(
                &task.id,
                purpose::TASK_HEADERS,
                sec.as_slice(),
            )?),
            None => None,
        };

        let search_key = make_search_key(
            &task.filename,
            task.host.as_deref(),
            task.category.as_str(),
        );
        let path_key = normalize_path_key(Path::new(&task.final_path));
        let expected_sha256_slice = task.expected_sha256.as_ref().map(|b| b.as_slice());

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((rev, skip)) = confirmation {
            if tx.execute(
                "DELETE FROM download_drafts WHERE id=?1 AND rev=?2 AND expires_ms>?3",
                params![task.id, rev, task.created_ms],
            )? != 1
            {
                return Err(DbError::InvalidState("Draft expired or changed".into()));
            }
            if skip {
                tx.execute("UPDATE settings SET value_json=json_set(value_json,'$.confirm_downloads',json('false')) WHERE singleton=1",[])?;
                tx.execute(
                    "UPDATE meta SET settings_rev=settings_rev+1 WHERE singleton=1",
                    [],
                )?;
            }
        }
        let insert_res = tx.execute(
            "INSERT INTO tasks (
                id, rev, generation, kind, is_media, source_json, source_dpapi, headers_dpapi,
                status, category, filename, host, mime, search_key, final_path, path_key, part_path,
                priority, queue_pos, max_connections, speed_limit_Bps, total_bytes, done_bytes,
                resumable, etag, last_modified, identity_hmac, expected_sha256,
                checkpoint_seq, created_ms, updated_ms
             ) VALUES (
                ?1, 1, 1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19, ?20, 0,
                ?21, ?22, ?23, ?24, ?25,
                0, ?26, ?26
             )",
            params![
                task.id,
                task.kind.as_str(),
                i64::from(task.is_media),
                task.source_json,
                source_dpapi,
                headers_dpapi,
                task.status.as_str(),
                task.category.as_str(),
                task.filename,
                task.host,
                task.mime,
                search_key,
                task.final_path,
                path_key,
                task.part_path,
                i64::from(task.priority),
                task.queue_pos,
                task.max_connections.map(i64::from),
                task.speed_limit_bps.map(|v| v as i64),
                task.total_bytes.map(|v| v as i64),
                task.resumable.map(i64::from),
                task.etag,
                task.last_modified,
                task.identity_hmac,
                expected_sha256_slice,
                task.created_ms,
            ],
        );

        if let Err(err) = insert_res {
            if is_unique_violation(&err) {
                return Err(DbError::PathConflict(task.final_path));
            }
            return Err(err.into());
        }

        tx.execute(
            "UPDATE meta SET change_seq = change_seq + 1, catalog_rev = catalog_rev + 1 WHERE singleton = 1",
            [],
        )?;

        if task.is_media {
            register_staging(&tx, &task.id, &task.final_path)?;
        }
        if let Some(rec) = receipt {
            Self::write_receipt(&tx, rec)?;
        }
        let created =
            fetch_task_row(&tx, &task.id)?.ok_or_else(|| DbError::TaskNotFound(task.id.clone()))?;
        tx.commit()?;
        Ok(created)
    }

    /// Save redacted media descriptors before the terminal lifecycle event advances the revision.
    pub fn update_media_detail(
        &mut self,
        id: &str,
        rev: i64,
        source_json: &str,
    ) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE tasks SET source_json=?1 WHERE id=?2 AND rev=?3 AND is_media=1",
            params![source_json, id, rev],
        )?;
        Ok(())
    }

    /// Fetches a single task by UUID string.
    pub fn get_task(&self, id: &str) -> Result<Option<TaskRecord>, DbError> {
        fetch_task_row(&self.conn, id)
    }

    /// Queries tasks with multi-filter support (OR within each filter field, AND across fields),
    /// NFKC substring search on `search_key`, sorting, and limit/offset pagination.
    pub fn list_tasks(&self, query: &TaskQuery) -> Result<TaskPage, DbError> {
        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();

        if !query.statuses.is_empty() {
            let placeholders = vec!["?"; query.statuses.len()].join(", ");
            clauses.push(format!("status IN ({placeholders})"));
            for s in &query.statuses {
                values.push(rusqlite::types::Value::Text(s.as_str().to_string()));
            }
        }

        if !query.categories.is_empty() {
            let placeholders = vec!["?"; query.categories.len()].join(", ");
            clauses.push(format!("category IN ({placeholders})"));
            for c in &query.categories {
                values.push(rusqlite::types::Value::Text(c.as_str().to_string()));
            }
        }

        if !query.kinds.is_empty() {
            let placeholders = vec!["?"; query.kinds.len()].join(", ");
            clauses.push(format!("kind IN ({placeholders})"));
            for k in &query.kinds {
                values.push(rusqlite::types::Value::Text(k.as_str().to_string()));
            }
        }

        if let Some(is_media) = query.is_media {
            clauses.push("is_media = ?".to_string());
            values.push(rusqlite::types::Value::Integer(i64::from(is_media)));
        }

        if let Some(ref q) = query.search {
            let norm = normalize_search_query(q);
            if !norm.is_empty() {
                clauses.push("instr(search_key, ?) > 0".to_string());
                values.push(rusqlite::types::Value::Text(norm));
            }
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };

        let count_sql = format!("SELECT COUNT(*) FROM tasks{where_sql}");
        let total: i64 = self
            .conn
            .query_row(&count_sql, params_from_iter(values.iter()), |row| row.get(0))?;

        let sort_col = match query.sort {
            TaskSort::CreatedMs => "created_ms",
            TaskSort::UpdatedMs => "updated_ms",
            TaskSort::Priority => "priority",
            TaskSort::Filename => "filename",
            TaskSort::TotalBytes => "COALESCE(total_bytes, -1)",
        };
        let dir = if query.descending { "DESC" } else { "ASC" };
        let limit = if query.limit == 0 { 50 } else { query.limit.min(500) };

        let mut list_values = values;
        list_values.push(rusqlite::types::Value::Integer(i64::from(limit)));
        list_values.push(rusqlite::types::Value::Integer(query.offset as i64));

        let ordering = if matches!(query.sort, TaskSort::Priority) && query.descending {
            "priority DESC, queue_pos ASC, created_ms ASC, id ASC".to_string()
        } else {
            format!("{sort_col} {dir}, id {dir}")
        };
        let select_sql = format!(
            "SELECT {TASK_SELECT_COLS} FROM tasks{where_sql} ORDER BY {ordering} LIMIT ? OFFSET ?"
        );
        let mut stmt = self.conn.prepare(&select_sql)?;
        let rows = stmt.query_map(params_from_iter(list_values.iter()), map_task_row)?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }

        let catalog_rev: i64 = self.conn.query_row(
            "SELECT catalog_rev FROM meta WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;

        Ok(TaskPage {
            catalog_rev,
            total: total.max(0) as u64,
            items,
        })
    }

    /// Computes aggregate sidebar/dashboard counters in a single SQLite pass (constant RAM).
    pub fn get_stats(&self) -> Result<TaskStats, DbError> {
        let stats = self.conn.query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN status IN ('probing','running','pausing','verifying','muxing','finalizing') THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'queued' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'paused' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_media = 1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN kind = 'bittorrent' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN category = 'documents' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN category = 'video' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN category = 'audio' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN category = 'archives' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN category = 'software' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN category = 'images' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN category = 'other' THEN 1 ELSE 0 END), 0)
             FROM tasks",
            [],
            |row| {
                Ok(TaskStats {
                    total: row.get::<_, i64>(0)? as u64,
                    active: row.get::<_, i64>(1)? as u64,
                    queued: row.get::<_, i64>(2)? as u64,
                    paused: row.get::<_, i64>(3)? as u64,
                    completed: row.get::<_, i64>(4)? as u64,
                    failed: row.get::<_, i64>(5)? as u64,
                    media: row.get::<_, i64>(6)? as u64,
                    torrents: row.get::<_, i64>(7)? as u64,
                    documents: row.get::<_, i64>(8)? as u64,
                    video: row.get::<_, i64>(9)? as u64,
                    audio: row.get::<_, i64>(10)? as u64,
                    archives: row.get::<_, i64>(11)? as u64,
                    software: row.get::<_, i64>(12)? as u64,
                    images: row.get::<_, i64>(13)? as u64,
                    other: row.get::<_, i64>(14)? as u64,
                })
            },
        )?;
        Ok(stats)
    }

    /// Applies an optimistic-concurrency `TaskPatch` (`If-Match: "<rev>"`).
    pub fn edit_task(
        &mut self,
        id: &str,
        expected_rev: i64,
        patch: TaskPatch,
        now_ms: i64,
    ) -> Result<TaskRecord, DbError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = fetch_task_row(&tx, id)?
            .ok_or_else(|| DbError::TaskNotFound(id.to_string()))?;
        if current.rev != expected_rev {
            return Err(DbError::RevisionConflict {
                current_rev: current.rev,
            });
        }

        let priority = patch.priority.unwrap_or(current.priority);
        let category = patch.category.unwrap_or(current.category);
        let max_connections = patch.max_connections.unwrap_or(current.max_connections);
        let speed_limit_bps = patch.speed_limit_bps.unwrap_or(current.speed_limit_bps);
        let search_key = make_search_key(&current.filename, current.host.as_deref(), category.as_str());

        tx.execute(
            "UPDATE tasks
             SET priority = ?1, category = ?2, max_connections = ?3, speed_limit_Bps = ?4,
                 search_key = ?5, rev = rev + 1, updated_ms = ?6
             WHERE id = ?7",
            params![
                i64::from(priority),
                category.as_str(),
                max_connections.map(i64::from),
                speed_limit_bps.map(|v| v as i64),
                search_key,
                now_ms,
                id,
            ],
        )?;
        tx.execute(
            "UPDATE meta SET change_seq = change_seq + 1, catalog_rev = catalog_rev + 1 WHERE singleton = 1",
            [],
        )?;

        let updated = fetch_task_row(&tx, id)?
            .ok_or_else(|| DbError::TaskNotFound(id.to_string()))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Transitions a task's status, checking optional `expected_rev`.
    /// When transitioning to `Completed` or `Canceled`, atomically scrubs ALL DPAPI credentials
    /// (`tasks.source_dpapi`, `tasks.headers_dpapi`, `media_streams.manifest_dpapi`,
    /// `media_tracks.locator_dpapi`, and `torrent_metadata.*_dpapi`) in the same transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn transition_task_status(
        &mut self,
        id: &str,
        expected_rev: Option<i64>,
        new_status: TaskStatus,
        error_json: Option<String>,
        output_bytes: Option<u64>,
        final_file_id: Option<&[u8]>,
        now_ms: i64,
    ) -> Result<TaskRecord, DbError> {
        self.transition_with_path(
            id,
            expected_rev,
            new_status,
            error_json,
            output_bytes,
            final_file_id,
            None,
            &[],
            now_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn transition_with_path(
        &mut self,
        id: &str,
        expected_rev: Option<i64>,
        new_status: TaskStatus,
        error_json: Option<String>,
        output_bytes: Option<u64>,
        final_file_id: Option<&[u8]>,
        published_path: Option<&str>,
        owned: &[OwnedPath],
        now_ms: i64,
    ) -> Result<TaskRecord, DbError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current =
            fetch_task_row(&tx, id)?.ok_or_else(|| DbError::TaskNotFound(id.to_string()))?;
        if let Some(exp) = expected_rev
            && current.rev != exp
        {
            return Err(DbError::RevisionConflict {
                current_rev: current.rev,
            });
        }

        if current.is_media && new_status == TaskStatus::Running && current.staging_path.is_none() {
            register_staging(&tx, id, &current.final_path)?;
        }
        if !owned.is_empty() {
            let mut insert = tx.prepare("INSERT OR REPLACE INTO task_files(task_id,path,file_id,directory,published) VALUES (?1,?2,?3,?4,?5)")?;
            for entry in owned {
                insert.execute(params![
                    id,
                    entry.path.to_string_lossy(),
                    entry.identity.to_bytes(),
                    entry.directory,
                    new_status == TaskStatus::Completed
                ])?;
            }
        }
        if new_status == TaskStatus::Failed {
            tx.execute(
                "UPDATE tasks SET diagnostic_code=json_extract(?2,'$.code'),
                diagnostic_hint=json_extract(?2,'$.message') WHERE id=?1 AND json_valid(?2)",
                params![id, error_json],
            )?;
        } else if new_status == TaskStatus::Queued {
            tx.execute(
                "UPDATE tasks SET diagnostic_code=NULL, diagnostic_hint=NULL WHERE id=?1",
                [id],
            )?;
        }
        let scrub_secrets = matches!(new_status, TaskStatus::Completed | TaskStatus::Canceled);
        let completed_ms = if new_status == TaskStatus::Completed {
            Some(now_ms)
        } else {
            current.completed_ms
        };

        if new_status == TaskStatus::Completed
            && let Some(path) = published_path
        {
            let filename = Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| DbError::InvalidState("Missing published filename".into()))?;
            let search =
                make_search_key(filename, current.host.as_deref(), current.category.as_str());
            tx.execute("UPDATE tasks SET final_path=?1, path_key=?2, filename=?3, search_key=?4,
                done_bytes=COALESCE(?5, done_bytes), total_bytes=COALESCE(?5, total_bytes) WHERE id=?6",
                params![path, normalize_path_key(Path::new(path)), filename, search, output_bytes.map(|n| n as i64), id])?;
        }
        if scrub_secrets {
            tx.execute(
                "UPDATE tasks
                 SET status = ?1,
                     error_json = ?2,
                     source_dpapi = NULL,
                     headers_dpapi = NULL,
                     output_bytes = COALESCE(?3, output_bytes),
                     final_file_id = COALESCE(?4, final_file_id),
                     completed_ms = ?5,
                     rev = rev + 1,
                     updated_ms = ?6
                 WHERE id = ?7",
                params![
                    new_status.as_str(),
                    error_json,
                    output_bytes.map(|v| v as i64),
                    final_file_id,
                    completed_ms,
                    now_ms,
                    id,
                ],
            )?;
            tx.execute(
                "UPDATE media_streams SET manifest_dpapi = NULL WHERE task_id = ?1",
                [id],
            )?;
            tx.execute(
                "UPDATE media_tracks SET locator_dpapi = NULL WHERE task_id = ?1",
                [id],
            )?;
            tx.execute(
                "UPDATE torrent_metadata
                 SET magnet_uri_dpapi = NULL, trackers_dpapi = NULL, metainfo_dpapi = NULL
                 WHERE task_id = ?1",
                [id],
            )?;
            tx.execute("DELETE FROM task_segments WHERE task_id = ?1", [id])?;
        } else {
            tx.execute(
                "UPDATE tasks
                 SET status = ?1,
                     error_json = ?2,
                     output_bytes = COALESCE(?3, output_bytes),
                     final_file_id = COALESCE(?4, final_file_id),
                     rev = rev + 1,
                     updated_ms = ?5
                 WHERE id = ?6",
                params![
                    new_status.as_str(),
                    error_json,
                    output_bytes.map(|v| v as i64),
                    final_file_id,
                    now_ms,
                    id,
                ],
            )?;
        }

        tx.execute(
            "UPDATE meta SET change_seq = change_seq + 1, catalog_rev = catalog_rev + 1 WHERE singleton = 1",
            [],
        )?;

        let updated = fetch_task_row(&tx, id)?
            .ok_or_else(|| DbError::TaskNotFound(id.to_string()))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Records the OS `FileIdentity` (`volume_id || file_id`, 24 bytes) for `.pdm.part`.
    pub fn set_task_part_file_id(&mut self, id: &str, file_id: FileIdentity) -> Result<(), DbError> {
        let bytes = file_id.to_bytes();
        let affected = self.conn.execute(
            "UPDATE tasks SET part_file_id = ?1 WHERE id = ?2",
            params![bytes.as_slice(), id],
        )?;
        if affected == 0 {
            return Err(DbError::TaskNotFound(id.to_string()));
        }
        Ok(())
    }

    /// Commits a durable checkpoint sequence & `done_bytes` after `.pdm.part` flush and
    /// `.pdm.meta` `ReplaceFileW` have succeeded. Does NOT bump `catalog_rev` or `rev`.
    pub fn commit_checkpoint(
        &mut self,
        id: &str,
        generation: i64,
        checkpoint_seq: i64,
        done_bytes: u64,
        total_bytes: Option<u64>,
        now_ms: i64,
    ) -> Result<bool, DbError> {
        let affected = self.conn.execute(
            "UPDATE tasks
             SET checkpoint_seq = ?1,
                 done_bytes = ?2,
                 total_bytes = COALESCE(?3, total_bytes),
                 updated_ms = ?4
             WHERE id = ?5 AND generation = ?6 AND checkpoint_seq < ?1",
            params![
                checkpoint_seq,
                done_bytes as i64,
                total_bytes.map(|v| v as i64),
                now_ms,
                id,
                generation,
            ],
        )?;
        Ok(affected > 0)
    }

    /// Atomically replaces DPAPI-protected source/headers after strong resource identity verification
    /// (`POST /api/v1/tasks/{id}/refresh-source`), retaining 100% of verified chunks and setting `paused`.
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_task_source(
        &mut self,
        id: &str,
        expected_rev: i64,
        source_json: &str,
        source_secret: &SecretBytes,
        headers_secret: Option<&SecretBytes>,
        etag: Option<&str>,
        last_modified: Option<&str>,
        identity_hmac: Option<&[u8]>,
        now_ms: i64,
    ) -> Result<TaskRecord, DbError> {
        self.refresh_task_source_and_resume(
            id,
            expected_rev,
            source_json,
            source_secret,
            headers_secret,
            etag,
            last_modified,
            identity_hmac,
            now_ms,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn refresh_task_source_and_resume(
        &mut self,
        id: &str,
        expected_rev: i64,
        source_json: &str,
        source_secret: &SecretBytes,
        headers_secret: Option<&SecretBytes>,
        etag: Option<&str>,
        last_modified: Option<&str>,
        identity_hmac: Option<&[u8]>,
        now_ms: i64,
        resume: bool,
    ) -> Result<TaskRecord, DbError> {
        let source_dpapi = protect_envelope(id, purpose::TASK_SOURCE, source_secret.as_slice())?;
        let headers_dpapi = match headers_secret {
            Some(sec) => Some(protect_envelope(id, purpose::TASK_HEADERS, sec.as_slice())?),
            None => None,
        };

        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = fetch_task_row(&tx, id)?
            .ok_or_else(|| DbError::TaskNotFound(id.to_string()))?;
        if current.rev != expected_rev {
            return Err(DbError::RevisionConflict {
                current_rev: current.rev,
            });
        }
        if !matches!(current.status, TaskStatus::Paused | TaskStatus::Failed) {
            return Err(DbError::InvalidState(format!(
                "refresh-source only allowed in paused/failed, found {}",
                current.status.as_str()
            )));
        }

        tx.execute(
            "UPDATE tasks
             SET source_json = ?1,
                 source_dpapi = ?2,
                 headers_dpapi = ?3,
                 etag = COALESCE(?4, etag),
                 last_modified = COALESCE(?5, last_modified),
                 identity_hmac = COALESCE(?6, identity_hmac),
                 status = ?9,
                 error_json = NULL,
                 rev = rev + 1,
                 updated_ms = ?7
             WHERE id = ?8",
            params![
                source_json,
                source_dpapi,
                headers_dpapi,
                etag,
                last_modified,
                identity_hmac,
                now_ms,
                id,
                if resume { "queued" } else { "paused" },
            ],
        )?;
        tx.execute(
            "UPDATE meta SET change_seq = change_seq + 1, catalog_rev = catalog_rev + 1 WHERE singleton = 1",
            [],
        )?;

        let updated = fetch_task_row(&tx, id)?
            .ok_or_else(|| DbError::TaskNotFound(id.to_string()))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Decrypts a task's DPAPI-protected source and headers on explicit user action.
    /// Returns `DbError::SecretExpired` when credentials have been scrubbed (e.g. completed/canceled).
    pub fn decrypt_task_secrets(&self, id: &str) -> Result<TaskSecrets, DbError> {
        type SecretBlobPair = (Option<Vec<u8>>, Option<Vec<u8>>);
        let row: Option<SecretBlobPair> = self
            .conn
            .query_row(
                "SELECT source_dpapi, headers_dpapi FROM tasks WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (src_blob, hdr_blob) = row.ok_or_else(|| DbError::TaskNotFound(id.to_string()))?;
        if src_blob.is_none() && hdr_blob.is_none() {
            return Err(DbError::SecretExpired(id.to_string()));
        }

        let source = match src_blob {
            Some(b) => Some(unprotect_envelope(id, purpose::TASK_SOURCE, &b)?),
            None => None,
        };
        let headers = match hdr_blob {
            Some(b) => Some(unprotect_envelope(id, purpose::TASK_HEADERS, &b)?),
            None => None,
        };
        Ok(TaskSecrets { source, headers })
    }

    /// Deletes a task row (cascading `task_segments`, `media_streams`, `media_tracks`, `media_parts`,
    /// `torrent_metadata`, and `file_ops`) with optimistic concurrency check.
    pub fn delete_task(&mut self, id: &str, expected_rev: i64) -> Result<(), DbError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rev: Option<i64> = tx
            .query_row("SELECT rev FROM tasks WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        let current_rev = rev.ok_or_else(|| DbError::TaskNotFound(id.to_string()))?;
        if current_rev != expected_rev {
            return Err(DbError::RevisionConflict { current_rev });
        }
        tx.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
        tx.execute(
            "UPDATE meta SET change_seq = change_seq + 1, catalog_rev = catalog_rev + 1 WHERE singleton = 1",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    // --------------------------------------------------------------------------------------------
    // Active Segment Leases (`task_segments`)
    // --------------------------------------------------------------------------------------------

    pub fn upsert_segment_lease(&mut self, seg: &SegmentLeaseRecord) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO task_segments (
                task_id, generation, slot, lease_id, boot_id, start_byte, end_excl, cursor_byte, expires_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(task_id, generation, slot) DO UPDATE SET
                lease_id = excluded.lease_id,
                boot_id = excluded.boot_id,
                start_byte = excluded.start_byte,
                end_excl = excluded.end_excl,
                cursor_byte = excluded.cursor_byte,
                expires_ms = excluded.expires_ms",
            params![
                seg.task_id,
                seg.generation,
                i64::from(seg.slot),
                seg.lease_id,
                seg.boot_id,
                seg.start_byte as i64,
                seg.end_excl.map(|v| v as i64),
                seg.cursor_byte as i64,
                seg.expires_ms,
            ],
        )?;
        Ok(())
    }

    pub fn list_segment_leases(
        &self,
        task_id: &str,
        generation: i64,
    ) -> Result<Vec<SegmentLeaseRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT task_id, generation, slot, lease_id, boot_id, start_byte, end_excl, cursor_byte, expires_ms
             FROM task_segments WHERE task_id = ?1 AND generation = ?2 ORDER BY slot ASC",
        )?;
        let rows = stmt.query_map(params![task_id, generation], |row| {
            Ok(SegmentLeaseRecord {
                task_id: row.get(0)?,
                generation: row.get(1)?,
                slot: row.get::<_, i64>(2)? as u8,
                lease_id: row.get(3)?,
                boot_id: row.get(4)?,
                start_byte: row.get::<_, i64>(5)? as u64,
                end_excl: row.get::<_, Option<i64>>(6)?.map(|v| v as u64),
                cursor_byte: row.get::<_, i64>(7)? as u64,
                expires_ms: row.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn clear_segment_leases(&mut self, task_id: &str) -> Result<usize, DbError> {
        Ok(self
            .conn
            .execute("DELETE FROM task_segments WHERE task_id = ?1", [task_id])?)
    }

    // --------------------------------------------------------------------------------------------
    // Media Tables (`media_streams`, `media_tracks`, `media_parts`)
    // --------------------------------------------------------------------------------------------

    pub fn upsert_media_stream(&mut self, stream: &NewMediaStream) -> Result<(), DbError> {
        let manifest_dpapi = match &stream.manifest_secret {
            Some(sec) => Some(protect_envelope(
                &stream.task_id,
                purpose::MEDIA_MANIFEST,
                sec.as_slice(),
            )?),
            None => None,
        };
        self.conn.execute(
            "INSERT INTO media_streams (
                task_id, protocol, manifest_display, manifest_dpapi, manifest_hmac,
                variant_id, container, duration_ms, is_live, metadata_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(task_id) DO UPDATE SET
                protocol = excluded.protocol,
                manifest_display = excluded.manifest_display,
                manifest_dpapi = excluded.manifest_dpapi,
                manifest_hmac = excluded.manifest_hmac,
                variant_id = excluded.variant_id,
                container = excluded.container,
                duration_ms = excluded.duration_ms,
                is_live = excluded.is_live,
                metadata_json = excluded.metadata_json",
            params![
                stream.task_id,
                stream.protocol,
                stream.manifest_display,
                manifest_dpapi,
                stream.manifest_hmac,
                stream.variant_id,
                stream.container,
                stream.duration_ms.map(|v| v as i64),
                i64::from(stream.is_live),
                stream.metadata_json,
            ],
        )?;
        Ok(())
    }

    pub fn get_media_stream(&self, task_id: &str) -> Result<Option<MediaStreamRecord>, DbError> {
        let rec = self
            .conn
            .query_row(
                "SELECT task_id, protocol, manifest_display, manifest_dpapi IS NOT NULL,
                        manifest_hmac, variant_id, container, duration_ms, is_live, metadata_json
                 FROM media_streams WHERE task_id = ?1",
                [task_id],
                |row| {
                    Ok(MediaStreamRecord {
                        task_id: row.get(0)?,
                        protocol: row.get(1)?,
                        manifest_display: row.get(2)?,
                        has_manifest_secret: row.get::<_, i64>(3)? != 0,
                        manifest_hmac: row.get(4)?,
                        variant_id: row.get(5)?,
                        container: row.get(6)?,
                        duration_ms: row.get::<_, Option<i64>>(7)?.map(|v| v as u64),
                        is_live: row.get::<_, i64>(8)? != 0,
                        metadata_json: row.get(9)?,
                    })
                },
            )
            .optional()?;
        Ok(rec)
    }

    pub fn decrypt_media_manifest(&self, task_id: &str) -> Result<SecretBytes, DbError> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT manifest_dpapi FROM media_streams WHERE task_id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let blob = blob.ok_or_else(|| DbError::SecretExpired(task_id.to_string()))?;
        Ok(unprotect_envelope(task_id, purpose::MEDIA_MANIFEST, &blob)?)
    }

    pub fn upsert_media_track(&mut self, track: &NewMediaTrack) -> Result<(), DbError> {
        let locator_dpapi = match &track.locator_secret {
            Some(sec) => Some(protect_envelope(
                &track.task_id,
                purpose::MEDIA_LOCATOR,
                sec.as_slice(),
            )?),
            None => None,
        };
        self.conn.execute(
            "INSERT INTO media_tracks (
                task_id, track_id, role, selected, codec, lang, width, height,
                bitrate_bps, init_hmac, encryption, descriptor_json, locator_dpapi, segment_count
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(task_id, track_id) DO UPDATE SET
                role = excluded.role,
                selected = excluded.selected,
                codec = excluded.codec,
                lang = excluded.lang,
                width = excluded.width,
                height = excluded.height,
                bitrate_bps = excluded.bitrate_bps,
                init_hmac = excluded.init_hmac,
                encryption = excluded.encryption,
                descriptor_json = excluded.descriptor_json,
                locator_dpapi = excluded.locator_dpapi,
                segment_count = excluded.segment_count",
            params![
                track.task_id,
                track.track_id,
                track.role,
                i64::from(track.selected),
                track.codec,
                track.lang,
                track.width.map(i64::from),
                track.height.map(i64::from),
                track.bitrate_bps.map(|v| v as i64),
                track.init_hmac,
                track.encryption,
                track.descriptor_json,
                locator_dpapi,
                track.segment_count.map(|v| v as i64),
            ],
        )?;
        Ok(())
    }

    pub fn list_media_tracks(&self, task_id: &str) -> Result<Vec<MediaTrackRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT task_id, track_id, role, selected, codec, lang, width, height,
                    bitrate_bps, init_hmac, encryption, descriptor_json,
                    locator_dpapi IS NOT NULL, segment_count, completed_count
             FROM media_tracks WHERE task_id = ?1 ORDER BY track_id ASC",
        )?;
        let rows = stmt.query_map([task_id], |row| {
            Ok(MediaTrackRecord {
                task_id: row.get(0)?,
                track_id: row.get(1)?,
                role: row.get(2)?,
                selected: row.get::<_, i64>(3)? != 0,
                codec: row.get(4)?,
                lang: row.get(5)?,
                width: row.get::<_, Option<i64>>(6)?.map(|v| v as u32),
                height: row.get::<_, Option<i64>>(7)?.map(|v| v as u32),
                bitrate_bps: row.get::<_, Option<i64>>(8)?.map(|v| v as u64),
                init_hmac: row.get(9)?,
                encryption: row.get(10)?,
                descriptor_json: row.get(11)?,
                has_locator_secret: row.get::<_, i64>(12)? != 0,
                segment_count: row.get::<_, Option<i64>>(13)?.map(|v| v as u64),
                completed_count: row.get::<_, i64>(14)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Idempotently records a completed media segment in `media_parts` and increments
    /// `media_tracks.completed_count` iff the ordinal was not already recorded.
    pub fn record_media_part(&mut self, part: &MediaPartRecord) -> Result<bool, DbError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO media_parts (task_id, track_id, ordinal, identity_hmac, size_bytes, sha256)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                part.task_id,
                part.track_id,
                part.ordinal as i64,
                part.identity_hmac,
                part.size_bytes as i64,
                part.sha256.as_slice(),
            ],
        )?;
        if inserted > 0 {
            tx.execute(
                "UPDATE media_tracks SET completed_count = completed_count + 1
                 WHERE task_id = ?1 AND track_id = ?2",
                params![part.task_id, part.track_id],
            )?;
        }
        tx.commit()?;
        Ok(inserted > 0)
    }

    pub fn list_media_parts(
        &self,
        task_id: &str,
        track_id: &str,
    ) -> Result<Vec<MediaPartRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT task_id, track_id, ordinal, identity_hmac, size_bytes, sha256
             FROM media_parts WHERE task_id = ?1 AND track_id = ?2 ORDER BY ordinal ASC",
        )?;
        let rows = stmt.query_map(params![task_id, track_id], |row| {
            let hash_vec: Vec<u8> = row.get(5)?;
            let mut sha256 = [0u8; 32];
            if hash_vec.len() == 32 {
                sha256.copy_from_slice(&hash_vec);
            }
            Ok(MediaPartRecord {
                task_id: row.get(0)?,
                track_id: row.get(1)?,
                ordinal: row.get::<_, i64>(2)? as u64,
                identity_hmac: row.get(3)?,
                size_bytes: row.get::<_, i64>(4)? as u64,
                sha256,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // --------------------------------------------------------------------------------------------
    // Torrent Metadata (`torrent_metadata`)
    // --------------------------------------------------------------------------------------------

    pub fn upsert_torrent_metadata(&mut self, tm: &NewTorrentMetadata) -> Result<(), DbError> {
        let magnet_dpapi = match &tm.magnet_uri_secret {
            Some(sec) => Some(protect_envelope(
                &tm.task_id,
                purpose::TORRENT_MAGNET,
                sec.as_slice(),
            )?),
            None => None,
        };
        let trackers_dpapi = match &tm.trackers_secret {
            Some(sec) => Some(protect_envelope(
                &tm.task_id,
                purpose::TORRENT_TRACKERS,
                sec.as_slice(),
            )?),
            None => None,
        };
        let metainfo_dpapi = match &tm.metainfo_secret {
            Some(sec) => Some(protect_envelope(
                &tm.task_id,
                purpose::TORRENT_METAINFO,
                sec.as_slice(),
            )?),
            None => None,
        };
        let derived_mask = match (&tm.selected_files_mask, &tm.files_json) {
            (Some(mask), _) => Some(mask.clone()),
            (None, Some(files_json)) => serde_json::from_str::<Vec<TorrentFileEntry>>(files_json)
                .ok()
                .map(|entries| TorrentFileEntry::pack_selection_mask(&entries)),
            (None, None) => None,
        };

        self.conn.execute(
            "INSERT INTO torrent_metadata (
                task_id, info_hash, info_hash_v2, magnet_uri_dpapi, piece_length, piece_count,
                files_json, trackers_json, trackers_dpapi, selected_files_mask, metainfo_dpapi,
                uploaded_bytes, downloaded_bytes, is_private, sequential
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(task_id) DO UPDATE SET
                info_hash = excluded.info_hash,
                info_hash_v2 = excluded.info_hash_v2,
                magnet_uri_dpapi = excluded.magnet_uri_dpapi,
                piece_length = excluded.piece_length,
                piece_count = excluded.piece_count,
                files_json = excluded.files_json,
                trackers_json = excluded.trackers_json,
                trackers_dpapi = excluded.trackers_dpapi,
                selected_files_mask = excluded.selected_files_mask,
                metainfo_dpapi = excluded.metainfo_dpapi,
                uploaded_bytes = excluded.uploaded_bytes,
                downloaded_bytes = excluded.downloaded_bytes,
                is_private = excluded.is_private,
                sequential = excluded.sequential",
            params![
                tm.task_id,
                tm.info_hash,
                tm.info_hash_v2.as_ref().map(|b| b.as_slice()),
                magnet_dpapi,
                tm.piece_length.map(|v| v as i64),
                tm.piece_count.map(|v| v as i64),
                tm.files_json,
                tm.trackers_json,
                trackers_dpapi,
                derived_mask,
                metainfo_dpapi,
                tm.uploaded_bytes as i64,
                tm.downloaded_bytes as i64,
                i64::from(tm.is_private),
                i64::from(tm.sequential),
            ],
        )?;
        Ok(())
    }

    pub fn get_torrent_metadata(
        &self,
        task_id: &str,
    ) -> Result<Option<TorrentMetadataRecord>, DbError> {
        fetch_torrent_metadata(&self.conn, task_id)
    }

    /// Decrypts the DPAPI-protected magnet URI, private trackers, and `.torrent` metainfo bytes.
    pub fn decrypt_torrent_secrets(&self, task_id: &str) -> Result<TorrentSecrets, DbError> {
        type TorrentSecretBlobs = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);
        let row: Option<TorrentSecretBlobs> = self
            .conn
            .query_row(
                "SELECT magnet_uri_dpapi, trackers_dpapi, metainfo_dpapi
                 FROM torrent_metadata WHERE task_id = ?1",
                [task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (mag, trk, meta) = row.ok_or_else(|| DbError::TaskNotFound(task_id.to_string()))?;

        let magnet_uri = match mag {
            Some(b) => Some(unprotect_string(task_id, purpose::TORRENT_MAGNET, &b)?),
            None => None,
        };
        let trackers = match trk {
            Some(b) => Some(unprotect_envelope(task_id, purpose::TORRENT_TRACKERS, &b)?),
            None => None,
        };
        let torrent_bytes = match meta {
            Some(b) => Some(unprotect_envelope(task_id, purpose::TORRENT_METAINFO, &b)?),
            None => None,
        };
        Ok(TorrentSecrets {
            magnet_uri,
            trackers,
            torrent_bytes,
        })
    }

    /// A URL or embedded torrent may be queued before its info hash is known. Keep
    /// selection on the task until the first verified metadata arrives from transfer.
    pub fn save_pending_selection(&self, id: &str, selected: &[bool], sequential: Option<bool>) -> Result<(), DbError> {
        let mask = serde_json::json!(pack_bool_mask(selected)).to_string();
        let changed = self.conn.execute("UPDATE tasks SET source_json=json_set(source_json,
            '$.selected_files_mask', json(?2), '$.sequential', COALESCE(?3,json_extract(source_json,'$.sequential'),0))
            WHERE id=?1 AND kind='bittorrent'", params![id, mask, sequential])?;
        if changed != 1 { return Err(DbError::TaskNotFound(id.into())); }
        Ok(())
    }

    pub fn torrent_options(&self, id: &str) -> Result<(Option<Vec<u8>>, bool, bool), DbError> {
        if let Some(row) = self.get_torrent_metadata(id)? {
            return Ok((row.selected_files_mask.filter(|m| !m.is_empty()), row.sequential, row.is_private));
        }
        let (raw, sequential): (Option<String>, bool) = self.conn.query_row(
            "SELECT json_extract(source_json,'$.selected_files_mask'), COALESCE(json_extract(source_json,'$.sequential'),0) FROM tasks WHERE id=?1",
            [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mask = raw.map(|s| serde_json::from_str(&s)).transpose().map_err(|e| DbError::InvalidState(e.to_string()))?;
        Ok((mask, sequential, false))
    }

    pub fn record_torrent_files(&mut self, id: &str, hash: &[u8], files: &str, private: bool) -> Result<(), DbError> {
        let (mask, sequential, _) = self.torrent_options(id)?;
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO torrent_metadata(task_id, info_hash, files_json, is_private,selected_files_mask,sequential)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(task_id) DO UPDATE SET
            files_json = excluded.files_json, is_private = excluded.is_private
            WHERE torrent_metadata.info_hash=excluded.info_hash",
            params![id, hash, files, private, mask, sequential])?;
        tx.execute("UPDATE tasks SET source_json=json_remove(source_json,'$.selected_files_mask','$.sequential') WHERE id=?1",[id])?;
        tx.commit()?;
        Ok(())
    }

    /// Updates per-file selection (`files_json` + packed `selected_files_mask`) and optional
    /// `sequential` download mode for a BitTorrent task.
    pub fn update_torrent_file_selection(
        &mut self,
        task_id: &str,
        selected: &[bool],
        sequential: Option<bool>,
    ) -> Result<TorrentMetadataRecord, DbError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = fetch_torrent_metadata(&tx, task_id)?
            .ok_or_else(|| DbError::TaskNotFound(task_id.to_string()))?;

        let updated_files_json = match &current.files_json {
            Some(raw) => match serde_json::from_str::<Vec<TorrentFileEntry>>(raw) {
                Ok(mut entries) => {
                    for (idx, entry) in entries.iter_mut().enumerate() {
                        entry.selected = selected.get(idx).copied().unwrap_or(false);
                    }
                    Some(
                        serde_json::to_string(&entries)
                            .map_err(|e| DbError::InvalidState(e.to_string()))?,
                    )
                }
                Err(_) => Some(raw.clone()),
            },
            None => None,
        };
        let mask = pack_bool_mask(selected);
        let next_sequential = sequential.unwrap_or(current.sequential);

        tx.execute(
            "UPDATE torrent_metadata
             SET files_json = ?1, selected_files_mask = ?2, sequential = ?3
             WHERE task_id = ?4",
            params![
                updated_files_json,
                mask,
                i64::from(next_sequential),
                task_id,
            ],
        )?;
        tx.execute(
            "UPDATE meta SET change_seq = change_seq + 1 WHERE singleton = 1",
            [],
        )?;

        let updated = fetch_torrent_metadata(&tx, task_id)?
            .ok_or_else(|| DbError::TaskNotFound(task_id.to_string()))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Persists cumulative BitTorrent `downloaded_bytes` and `uploaded_bytes` counters.
    pub fn update_torrent_transfer_totals(
        &mut self,
        task_id: &str,
        downloaded_bytes: u64,
        uploaded_bytes: u64,
    ) -> Result<(), DbError> {
        let affected = self.conn.execute(
            "UPDATE torrent_metadata
             SET downloaded_bytes = ?1, uploaded_bytes = ?2
             WHERE task_id = ?3",
            params![downloaded_bytes as i64, uploaded_bytes as i64, task_id],
        )?;
        if affected == 0 {
            return Err(DbError::TaskNotFound(task_id.to_string()));
        }
        Ok(())
    }

    /// Looks up an existing task by BitTorrent v1 (20-byte) or v2 (32-byte) `info_hash`
    /// for deduplicating duplicate magnet / `.torrent` additions.
    /// Prefers non-canceled tasks if multiple historical entries share the same `info_hash`.
    pub fn find_task_by_info_hash(&self, info_hash: &[u8]) -> Result<Option<TaskRecord>, DbError> {
        let task_id: Option<String> = self
            .conn
            .query_row(
                "SELECT t.id
                 FROM torrent_metadata tm
                 JOIN tasks t ON t.id = tm.task_id
                 WHERE tm.info_hash = ?1 OR tm.info_hash_v2 = ?1
                 ORDER BY CASE WHEN t.status = 'canceled' THEN 1 ELSE 0 END ASC,
                          t.created_ms DESC, t.id DESC
                 LIMIT 1",
                [info_hash],
                |r| r.get(0),
            )
            .optional()?;
        match task_id {
            Some(id) => fetch_task_row(&self.conn, &id),
            None => Ok(None),
        }
    }

    // --------------------------------------------------------------------------------------------
    // Settings & Rules (`settings`, `rules`)
    // --------------------------------------------------------------------------------------------

    pub fn get_settings(&self) -> Result<Option<SettingsRecord>, DbError> {
        fetch_settings(&self.conn)
    }

    /// Saves `settings` enforcing optimistic `expected_rev` against `meta.settings_rev`.
    /// Automatically syncs `http3_enabled`, `tls_profile`, and `launch_at_startup` columns
    /// whenever those keys are present in `value_json` (preserving prior values/defaults otherwise).
    pub fn save_settings(
        &mut self,
        expected_rev: i64,
        value_json: &str,
        proxy_secret: Option<&SecretBytes>,
    ) -> Result<i64, DbError> {
        let proxy_dpapi = match proxy_secret {
            Some(sec) => Some(protect_envelope(
                "global",
                purpose::SETTINGS_PROXY,
                sec.as_slice(),
            )?),
            None => None,
        };
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_rev: i64 = tx.query_row(
            "SELECT settings_rev FROM meta WHERE singleton = 1",
            [],
            |r| r.get(0),
        )?;
        if current_rev != expected_rev {
            return Err(DbError::RevisionConflict { current_rev });
        }

        let existing = fetch_settings(&tx)?;
        let (mut http3_enabled, mut tls_profile, mut launch_at_startup) = match existing {
            Some(prev) => (prev.http3_enabled, prev.tls_profile, prev.launch_at_startup),
            None => (true, "native".to_string(), false),
        };

        if let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(value_json)
        {
            if let Some(v) = map.get("http3_enabled").and_then(serde_json::Value::as_bool) {
                http3_enabled = v;
            }
            if let Some(v) = map
                .get("tls_profile")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
            {
                tls_profile = v.to_string();
            }
            if let Some(v) = map
                .get("launch_at_startup")
                .and_then(serde_json::Value::as_bool)
            {
                launch_at_startup = v;
            }
        }

        tx.execute(
            "INSERT INTO settings (
                singleton, value_json, proxy_dpapi, http3_enabled, tls_profile, launch_at_startup
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(singleton) DO UPDATE SET
                value_json = excluded.value_json,
                proxy_dpapi = excluded.proxy_dpapi,
                http3_enabled = excluded.http3_enabled,
                tls_profile = excluded.tls_profile,
                launch_at_startup = excluded.launch_at_startup",
            params![
                value_json,
                proxy_dpapi,
                i64::from(http3_enabled),
                tls_profile,
                i64::from(launch_at_startup),
            ],
        )?;
        let next_rev = current_rev + 1;
        tx.execute(
            "UPDATE meta SET settings_rev = ?1, change_seq = change_seq + 1 WHERE singleton = 1",
            [next_rev],
        )?;
        tx.commit()?;
        Ok(next_rev)
    }

    /// Updates Phase 3 settings (`http3_enabled`, `tls_profile`, `launch_at_startup`) atomically
    /// with optimistic `expected_rev`, syncing any matching keys inside `value_json` when present.
    pub fn update_settings_phase3(
        &mut self,
        expected_rev: i64,
        http3_enabled: Option<bool>,
        tls_profile: Option<&str>,
        launch_at_startup: Option<bool>,
    ) -> Result<SettingsRecord, DbError> {
        if let Some(p) = tls_profile
            && p.trim().is_empty()
        {
            return Err(DbError::InvalidState("tls_profile must not be empty".into()));
        }

        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_rev: i64 = tx.query_row(
            "SELECT settings_rev FROM meta WHERE singleton = 1",
            [],
            |r| r.get(0),
        )?;
        if current_rev != expected_rev {
            return Err(DbError::RevisionConflict { current_rev });
        }

        let existing = fetch_settings(&tx)?;
        let (mut value_json, mut cur_h3, mut cur_tls, mut cur_startup) = match existing {
            Some(prev) => (
                prev.value_json,
                prev.http3_enabled,
                prev.tls_profile,
                prev.launch_at_startup,
            ),
            None => ("{}".to_string(), true, "native".to_string(), false),
        };

        if let Some(v) = http3_enabled {
            cur_h3 = v;
        }
        if let Some(v) = tls_profile {
            cur_tls = v.to_string();
        }
        if let Some(v) = launch_at_startup {
            cur_startup = v;
        }

        if let Ok(serde_json::Value::Object(mut map)) =
            serde_json::from_str::<serde_json::Value>(&value_json)
        {
            if map.contains_key("http3_enabled") {
                map.insert("http3_enabled".into(), serde_json::Value::Bool(cur_h3));
            }
            if map.contains_key("tls_profile") {
                map.insert(
                    "tls_profile".into(),
                    serde_json::Value::String(cur_tls.clone()),
                );
            }
            if map.contains_key("launch_at_startup") {
                map.insert(
                    "launch_at_startup".into(),
                    serde_json::Value::Bool(cur_startup),
                );
            }
            if let Ok(serialized) = serde_json::to_string(&serde_json::Value::Object(map)) {
                value_json = serialized;
            }
        }

        tx.execute(
            "INSERT INTO settings (
                singleton, value_json, proxy_dpapi, http3_enabled, tls_profile, launch_at_startup
             ) VALUES (1, ?1, NULL, ?2, ?3, ?4)
             ON CONFLICT(singleton) DO UPDATE SET
                value_json = excluded.value_json,
                http3_enabled = excluded.http3_enabled,
                tls_profile = excluded.tls_profile,
                launch_at_startup = excluded.launch_at_startup",
            params![
                value_json,
                i64::from(cur_h3),
                cur_tls,
                i64::from(cur_startup),
            ],
        )?;
        let next_rev = current_rev + 1;
        tx.execute(
            "UPDATE meta SET settings_rev = ?1, change_seq = change_seq + 1 WHERE singleton = 1",
            [next_rev],
        )?;

        let updated = fetch_settings(&tx)?
            .ok_or_else(|| DbError::InvalidState("settings row missing after upsert".into()))?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn decrypt_settings_proxy(&self) -> Result<Option<SecretBytes>, DbError> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT proxy_dpapi FROM settings WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        match blob {
            Some(b) => Ok(Some(unprotect_envelope("global", purpose::SETTINGS_PROXY, &b)?)),
            None => Ok(None),
        }
    }

    pub fn get_rules(&self) -> Result<Option<RulesRecord>, DbError> {
        let rev: i64 = self.conn.query_row(
            "SELECT rules_rev FROM meta WHERE singleton = 1",
            [],
            |r| r.get(0),
        )?;
        let value_json: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM rules WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(value_json.map(|v| RulesRecord { rev, value_json: v }))
    }

    /// Saves `rules` enforcing optimistic `expected_rev` against `meta.rules_rev`.
    pub fn save_rules(&mut self, expected_rev: i64, value_json: &str) -> Result<i64, DbError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_rev: i64 = tx.query_row(
            "SELECT rules_rev FROM meta WHERE singleton = 1",
            [],
            |r| r.get(0),
        )?;
        if current_rev != expected_rev {
            return Err(DbError::RevisionConflict { current_rev });
        }
        tx.execute(
            "INSERT INTO rules (singleton, value_json) VALUES (1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET value_json = excluded.value_json",
            [value_json],
        )?;
        let next_rev = current_rev + 1;
        tx.execute(
            "UPDATE meta SET rules_rev = ?1, change_seq = change_seq + 1 WHERE singleton = 1",
            [next_rev],
        )?;
        tx.commit()?;
        Ok(next_rev)
    }

    // --------------------------------------------------------------------------------------------
    // Host Profiles (`host_profiles`)
    // --------------------------------------------------------------------------------------------

    pub fn record_integrity(
        &self,
        id: &str,
        state: &str,
        code: Option<&str>,
        hint: Option<&str>,
    ) -> Result<(), DbError> {
        self.conn.execute("UPDATE tasks SET integrity_state=?2, diagnostic_code=?3, diagnostic_hint=?4
            WHERE id=?1 AND status IN ('running','pausing','verifying','finalizing')
            AND (integrity_state IS NOT ?2 OR diagnostic_code IS NOT ?3 OR diagnostic_hint IS NOT ?4)",
            params![id, state, code, hint])?;
        Ok(())
    }

    pub fn upsert_host_profile(&mut self, profile: &HostProfileRecord) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO host_profiles (
                origin, network_key, safe_connections, h2, h3, rtt_ms, failures,
                backoff_until_ms, updated_ms, expires_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(origin, network_key) DO UPDATE SET
                safe_connections = excluded.safe_connections,
                h2 = excluded.h2,
                h3 = excluded.h3,
                rtt_ms = excluded.rtt_ms,
                failures = excluded.failures,
                backoff_until_ms = excluded.backoff_until_ms,
                updated_ms = excluded.updated_ms,
                expires_ms = excluded.expires_ms",
            params![
                profile.origin,
                profile.network_key,
                i64::from(profile.safe_connections),
                profile.h2.map(i64::from),
                profile.h3.map(i64::from),
                profile.rtt_ms.map(|v| v as i64),
                i64::from(profile.failures),
                profile.backoff_until_ms,
                profile.updated_ms,
                profile.expires_ms,
            ],
        )?;
        Ok(())
    }

    pub fn get_host_profile(
        &self,
        origin: &str,
        network_key: &[u8],
    ) -> Result<Option<HostProfileRecord>, DbError> {
        let rec = self
            .conn
            .query_row(
                "SELECT origin, network_key, safe_connections, h2, h3, rtt_ms, failures,
                        backoff_until_ms, updated_ms, expires_ms
                 FROM host_profiles WHERE origin = ?1 AND network_key = ?2",
                params![origin, network_key],
                |row| {
                    Ok(HostProfileRecord {
                        origin: row.get(0)?,
                        network_key: row.get(1)?,
                        safe_connections: row.get::<_, i64>(2)? as u8,
                        h2: row.get::<_, Option<i64>>(3)?.map(|v| v != 0),
                        h3: row.get::<_, Option<i64>>(4)?.map(|v| v != 0),
                        rtt_ms: row.get::<_, Option<i64>>(5)?.map(|v| v as u64),
                        failures: row.get::<_, i64>(6)? as u32,
                        backoff_until_ms: row.get(7)?,
                        updated_ms: row.get(8)?,
                        expires_ms: row.get(9)?,
                    })
                },
            )
            .optional()?;
        Ok(rec)
    }

    pub fn purge_expired_host_profiles(&mut self, now_ms: i64) -> Result<usize, DbError> {
        Ok(self
            .conn
            .execute("DELETE FROM host_profiles WHERE expires_ms <= ?1", [now_ms])?)
    }

    // --------------------------------------------------------------------------------------------
    // Idempotency (`idempotency`)
    // --------------------------------------------------------------------------------------------

    pub fn check_idempotency(
        &self,
        principal: &str,
        key: &str,
        request_hmac: &[u8],
        now_ms: i64,
    ) -> Result<IdempotencyCheck, DbError> {
        let row: Option<(Vec<u8>, i64, String, i64)> = self
            .conn
            .query_row(
                "SELECT request_hmac, http_status, result_json, expires_ms
                 FROM idempotency WHERE principal = ?1 AND key = ?2",
                params![principal, key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        match row {
            None => Ok(IdempotencyCheck::Miss),
            Some((_, _, _, expires_ms)) if expires_ms <= now_ms => Ok(IdempotencyCheck::Miss),
            Some((stored_hmac, http_status, result_json, _)) => {
                if constant_time_eq(&stored_hmac, request_hmac) {
                    Ok(IdempotencyCheck::Hit {
                        http_status: http_status as u16,
                        result_json,
                    })
                } else {
                    Ok(IdempotencyCheck::Conflict)
                }
            }
        }
    }

    pub fn record_idempotency(&mut self, rec: &IdempotencyRecord) -> Result<(), DbError> {
        Self::write_receipt(&self.conn, rec)
    }

    fn write_receipt(conn: &Connection, rec: &IdempotencyRecord) -> Result<(), DbError> {
        conn.execute(
            "INSERT INTO idempotency (principal, key, request_hmac, http_status, result_json, expires_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(principal, key) DO UPDATE SET
                request_hmac = excluded.request_hmac,
                http_status = excluded.http_status,
                result_json = excluded.result_json,
                expires_ms = excluded.expires_ms",
            params![
                rec.principal,
                rec.key,
                rec.request_hmac,
                i64::from(rec.http_status),
                rec.result_json,
                rec.expires_ms,
            ],
        )?;
        Ok(())
    }

    pub fn purge_expired_idempotency(&mut self, now_ms: i64) -> Result<usize, DbError> {
        Ok(self
            .conn
            .execute("DELETE FROM idempotency WHERE expires_ms <= ?1", [now_ms])?)
    }

    // --------------------------------------------------------------------------------------------
    // Two-Phase Browser Handoffs (`handoffs`)
    // --------------------------------------------------------------------------------------------

    /// Phase 1 (`prepare`) of two-phase Chrome interception handoff:
    /// - Idempotent on `(profile_id, capture_id)`:
    ///   - Existing `prepared`/`committed` with matching `request_hmac` returns existing record.
    ///   - Existing `prepared`/`committed` with differing `request_hmac` returns `IdempotencyConflict`.
    ///   - Existing `aborted` tombstone blocks resurrection and returns the `aborted` record.
    /// - New capture encrypts `request_secret` via DPAPI bound to `(task_id, "handoffs.request")`.
    pub fn prepare_handoff(&mut self, req: PrepareHandoff) -> Result<HandoffRecord, DbError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = fetch_handoff(&tx, &req.profile_id, &req.capture_id)? {
            if existing.state == HandoffState::Aborted {
                tx.commit()?;
                return Ok(existing);
            }
            if !constant_time_eq(&existing.request_hmac, &req.request_hmac) {
                return Err(DbError::IdempotencyConflict);
            }
            tx.commit()?;
            return Ok(existing);
        }

        let request_dpapi = protect_envelope(
            &req.task_id,
            purpose::HANDOFF_REQUEST,
            req.request_secret.as_slice(),
        )?;

        tx.execute(
            "INSERT INTO handoffs (
                profile_id, capture_id, browser_download_id, task_id,
                request_hmac, request_dpapi, state, created_ms, updated_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'prepared', ?7, ?7)",
            params![
                req.profile_id,
                req.capture_id,
                req.browser_download_id,
                req.task_id,
                req.request_hmac,
                request_dpapi,
                req.now_ms,
            ],
        )?;
        let created = fetch_handoff(&tx, &req.profile_id, &req.capture_id)?
            .ok_or_else(|| DbError::InvalidState("inserted handoff disappeared".into()))?;
        tx.commit()?;
        Ok(created)
    }

    /// Decrypts a `prepared` handoff's DPAPI request blob (used during `commit` or recovery).
    pub fn decrypt_handoff_request(
        &self,
        profile_id: &str,
        capture_id: &str,
    ) -> Result<SecretBytes, DbError> {
        let row: Option<(String, Option<Vec<u8>>)> = self
            .conn
            .query_row(
                "SELECT task_id, request_dpapi FROM handoffs WHERE profile_id = ?1 AND capture_id = ?2",
                params![profile_id, capture_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (task_id, blob) = row
            .ok_or_else(|| DbError::InvalidState(format!("handoff not found: {capture_id}")))?;
        let blob = blob.ok_or_else(|| DbError::SecretExpired(task_id.clone()))?;
        Ok(unprotect_envelope(&task_id, purpose::HANDOFF_REQUEST, &blob)?)
    }

    /// Phase 2 (`commit`) of two-phase handoff:
    /// Atomically marks `handoffs.state = 'committed'`, wipes `request_dpapi = NULL`, and inserts
    /// the durable queued task in a single transaction. Idempotent if already `committed`.
    pub fn commit_handoff(
        &mut self,
        profile_id: &str,
        capture_id: &str,
        task: NewTask,
        now_ms: i64,
    ) -> Result<(HandoffRecord, TaskRecord), DbError> {
        let source_dpapi = match &task.source_secret {
            Some(sec) => Some(protect_envelope(
                &task.id,
                purpose::TASK_SOURCE,
                sec.as_slice(),
            )?),
            None => None,
        };
        let headers_dpapi = match &task.headers_secret {
            Some(sec) => Some(protect_envelope(
                &task.id,
                purpose::TASK_HEADERS,
                sec.as_slice(),
            )?),
            None => None,
        };

        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = fetch_handoff(&tx, profile_id, capture_id)?
            .ok_or_else(|| DbError::InvalidState(format!("handoff unknown: {capture_id}")))?;

        match existing.state {
            HandoffState::Committed => {
                let task_row = fetch_task_row(&tx, &existing.task_id)?
                    .ok_or_else(|| DbError::TaskNotFound(existing.task_id.clone()))?;
                tx.commit()?;
                return Ok((existing, task_row));
            }
            HandoffState::Aborted => {
                return Err(DbError::InvalidState(format!(
                    "handoff {capture_id} was already aborted"
                )));
            }
            HandoffState::Prepared => {}
        }

        if task.id != existing.task_id {
            return Err(DbError::InvalidState(format!(
                "handoff task_id mismatch: expected {}, got {}",
                existing.task_id, task.id
            )));
        }

        let search_key = make_search_key(
            &task.filename,
            task.host.as_deref(),
            task.category.as_str(),
        );
        let path_key = normalize_path_key(Path::new(&task.final_path));
        let expected_sha256_slice = task.expected_sha256.as_ref().map(|b| b.as_slice());

        tx.execute(
            "UPDATE handoffs
             SET state = 'committed', request_dpapi = NULL, updated_ms = ?1
             WHERE profile_id = ?2 AND capture_id = ?3",
            params![now_ms, profile_id, capture_id],
        )?;

        tx.execute(
            "INSERT INTO tasks (
                id, rev, generation, kind, is_media, source_json, source_dpapi, headers_dpapi,
                status, category, filename, host, mime, search_key, final_path, path_key, part_path,
                priority, queue_pos, max_connections, speed_limit_Bps, total_bytes, done_bytes,
                resumable, etag, last_modified, identity_hmac, expected_sha256,
                checkpoint_seq, created_ms, updated_ms
             ) VALUES (
                ?1, 1, 1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19, ?20, 0,
                ?21, ?22, ?23, ?24, ?25,
                0, ?26, ?26
             )",
            params![
                task.id,
                task.kind.as_str(),
                i64::from(task.is_media),
                task.source_json,
                source_dpapi,
                headers_dpapi,
                task.status.as_str(),
                task.category.as_str(),
                task.filename,
                task.host,
                task.mime,
                search_key,
                task.final_path,
                path_key,
                task.part_path,
                i64::from(task.priority),
                task.queue_pos,
                task.max_connections.map(i64::from),
                task.speed_limit_bps.map(|v| v as i64),
                task.total_bytes.map(|v| v as i64),
                task.resumable.map(i64::from),
                task.etag,
                task.last_modified,
                task.identity_hmac,
                expected_sha256_slice,
                task.created_ms,
            ],
        )?;

        tx.execute(
            "UPDATE meta SET change_seq = change_seq + 1, catalog_rev = catalog_rev + 1 WHERE singleton = 1",
            [],
        )?;

        let updated_handoff = fetch_handoff(&tx, profile_id, capture_id)?
            .ok_or_else(|| DbError::InvalidState("committed handoff disappeared".into()))?;
        let task_row = fetch_task_row(&tx, &task.id)?
            .ok_or_else(|| DbError::TaskNotFound(task.id.clone()))?;
        tx.commit()?;
        Ok((updated_handoff, task_row))
    }

    /// Aborts a handoff and writes/updates an `aborted` tombstone (wiping `request_dpapi = NULL`)
    /// so late `prepare` retries cannot resurrect a cancelled interception.
    pub fn abort_handoff(
        &mut self,
        profile_id: &str,
        capture_id: &str,
        now_ms: i64,
    ) -> Result<HandoffRecord, DbError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = fetch_handoff(&tx, profile_id, capture_id)? {
            if existing.state == HandoffState::Committed {
                tx.commit()?;
                return Ok(existing);
            }
            tx.execute(
                "UPDATE handoffs
                 SET state = 'aborted', request_dpapi = NULL, updated_ms = ?1
                 WHERE profile_id = ?2 AND capture_id = ?3",
                params![now_ms, profile_id, capture_id],
            )?;
        } else {
            let tombstone_task_id = uuid::Uuid::now_v7().hyphenated().to_string();
            tx.execute(
                "INSERT INTO handoffs (
                    profile_id, capture_id, browser_download_id, task_id,
                    request_hmac, request_dpapi, state, created_ms, updated_ms
                 ) VALUES (?1, ?2, 0, ?3, X'00', NULL, 'aborted', ?4, ?4)",
                params![profile_id, capture_id, tombstone_task_id, now_ms],
            )?;
        }
        let rec = fetch_handoff(&tx, profile_id, capture_id)?
            .ok_or_else(|| DbError::InvalidState("aborted handoff disappeared".into()))?;
        tx.commit()?;
        Ok(rec)
    }

    pub fn save_draft(
        &mut self,
        d: &DraftRecord,
        capture: Option<&str>,
        receipt: Option<&IdempotencyRecord>,
    ) -> Result<(), DbError> {
        let source = protect_envelope(&d.id, "draft.source", d.source.as_slice())?;
        let headers = d
            .headers
            .as_ref()
            .map(|h| protect_envelope(&d.id, "draft.headers", h.as_slice()))
            .transpose()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(key)=capture && tx.execute("UPDATE handoffs SET state='committed',request_dpapi=NULL,updated_ms=?1 WHERE profile_id=?2 AND capture_id=?3 AND task_id=?4 AND state='prepared'",params![d.now,d.profile,key,d.id])?!=1 {return Err(DbError::InvalidState("Handoff changed".into()));}
        if let Some(rec) = receipt {
            Self::write_receipt(&tx, rec)?;
        }
        tx.execute(
            "INSERT INTO download_drafts VALUES(?1,1,?2,'pending',?3,?4,?5,?6,?7,?7,?8)",
            params![
                d.id, d.origin, d.profile, source, headers, d.metadata, d.now, d.expires
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn owns_draft(&self, profile: &str, id: &str, now: i64) -> Result<bool, DbError> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM download_drafts WHERE profile_id=?1 AND id=?2 AND expires_ms>?3)",rusqlite::params![profile,id,now],|row|row.get(0))?)
    }
    pub fn draft_metadata(&self, id: Option<&str>, now: i64) -> Result<Vec<String>, DbError> {
        let mut stmt=self.conn.prepare("SELECT metadata_json FROM download_drafts WHERE (?1 IS NULL OR id=?1) AND expires_ms>?2 ORDER BY created_ms,id")?;
        Ok(stmt
            .query_map(params![id, now], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }
    pub fn draft_secrets(
        &self,
        id: &str,
        now: i64,
    ) -> Result<(String, SecretBytes, Option<SecretBytes>), DbError> {
        let (profile,source,headers):(String,Vec<u8>,Option<Vec<u8>>)=self.conn.query_row("SELECT profile_id,source_dpapi,headers_dpapi FROM download_drafts WHERE id=?1 AND expires_ms>?2",params![id,now],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
        Ok((
            profile,
            unprotect_envelope(id, "draft.source", &source)?,
            headers
                .map(|b| unprotect_envelope(id, "draft.headers", &b))
                .transpose()?,
        ))
    }
    pub fn update_draft(
        &self,
        id: &str,
        rev: i64,
        metadata: &str,
        now: i64,
    ) -> Result<bool, DbError> {
        Ok(self.conn.execute("UPDATE download_drafts SET metadata_json=?1,rev=rev+1,updated_ms=?2 WHERE id=?3 AND rev=?4 AND expires_ms>?2",params![metadata,now,id,rev])?==1)
    }
    pub fn cancel_draft(&self, id: &str) -> Result<bool, DbError> {
        Ok(self
            .conn
            .execute("DELETE FROM download_drafts WHERE id=?1", [id])?
            == 1)
    }

    pub fn get_handoff(
        &self,
        profile_id: &str,
        capture_id: &str,
    ) -> Result<Option<HandoffRecord>, DbError> {
        fetch_handoff(&self.conn, profile_id, capture_id)
    }

    // --------------------------------------------------------------------------------------------
    // Crash-Safe File Ops (`file_ops`) & Startup Crash Recovery
    // --------------------------------------------------------------------------------------------

    pub fn record_file_op(&mut self, op: &FileOpRecord) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO file_ops (task_id, op, delete_file, expected_file_id, created_ms, error_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(task_id) DO UPDATE SET
                op = excluded.op,
                delete_file = excluded.delete_file,
                expected_file_id = excluded.expected_file_id,
                error_json = excluded.error_json",
            params![
                op.task_id,
                op.op.as_str(),
                i64::from(op.delete_file),
                op.expected_file_id,
                op.created_ms,
                op.error_json,
            ],
        )?;
        Ok(())
    }

    pub fn list_file_ops(&self) -> Result<Vec<FileOpRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT task_id, op, delete_file, expected_file_id, created_ms, error_json
             FROM file_ops ORDER BY created_ms ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let op_str: String = row.get(1)?;
            let op = FileOpKind::from_db_str(&op_str).unwrap_or(FileOpKind::Publish);
            Ok(FileOpRecord {
                task_id: row.get(0)?,
                op,
                delete_file: row.get::<_, i64>(2)? != 0,
                expected_file_id: row.get(3)?,
                created_ms: row.get(4)?,
                error_json: row.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn complete_file_op(&mut self, task_id: &str) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM file_ops WHERE task_id = ?1", [task_id])?;
        Ok(())
    }

    pub fn fail_file_op(&mut self, task_id: &str, error_json: &str) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE file_ops SET error_json = ?1 WHERE task_id = ?2",
            params![error_json, task_id],
        )?;
        Ok(())
    }

    /// Executes startup crash recovery strictly following `docs/protocol-and-ipc.md` §7.4:
    /// - Queries ONLY non-terminal active tasks (NEVER loads completed history into RAM).
    /// - `probing` / `running` / `verifying` -> transitions to `queued` and clears stale leases.
    /// - `pausing` -> transitions to `paused` and clears stale leases.
    /// - `muxing` -> transitions to `queued` and reports in `mux_resume_task_ids` so daemon
    ///   cleans partial mux output and re-runs mux reusing durable `media_parts`.
    /// - `finalizing` / `deleting` -> surfaces pending `file_ops` for Volume+File ID replay.
    /// - Collects any in-flight `prepared` browser handoffs for extension reconciliation.
    pub fn recover_on_startup(&mut self, now_ms: i64) -> Result<RecoveryReport, DbError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut report = RecoveryReport::default();

        // Collect only active/in-flight task IDs and states (never touch completed/failed/canceled).
        let active_rows: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, status FROM tasks
                 WHERE status IN ('probing', 'running', 'pausing', 'verifying', 'muxing', 'finalizing', 'deleting')",
            )?;
            let mapped = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut v = Vec::new();
            for row in mapped {
                v.push(row?);
            }
            v
        };

        let mut mutated_catalog = false;
        for (task_id, status_str) in active_rows {
            match status_str.as_str() {
                "probing" | "running" | "verifying" => {
                    tx.execute(
                        "UPDATE tasks SET status = 'queued', rev = rev + 1, updated_ms = ?1 WHERE id = ?2",
                        params![now_ms, task_id],
                    )?;
                    report.cleared_segment_leases +=
                        tx.execute("DELETE FROM task_segments WHERE task_id = ?1", [&task_id])?;
                    report.requeued_task_ids.push(task_id);
                    mutated_catalog = true;
                }
                "pausing" => {
                    tx.execute(
                        "UPDATE tasks SET status = 'paused', rev = rev + 1, updated_ms = ?1 WHERE id = ?2",
                        params![now_ms, task_id],
                    )?;
                    report.cleared_segment_leases +=
                        tx.execute("DELETE FROM task_segments WHERE task_id = ?1", [&task_id])?;
                    report.paused_task_ids.push(task_id);
                    mutated_catalog = true;
                }
                "muxing" => {
                    tx.execute(
                        "UPDATE tasks SET status = 'queued', rev = rev + 1, updated_ms = ?1 WHERE id = ?2",
                        params![now_ms, task_id],
                    )?;
                    report.cleared_segment_leases +=
                        tx.execute("DELETE FROM task_segments WHERE task_id = ?1", [&task_id])?;
                    report.mux_resume_task_ids.push(task_id);
                    mutated_catalog = true;
                }
                "finalizing" | "deleting" => {
                    report.cleared_segment_leases +=
                        tx.execute("DELETE FROM task_segments WHERE task_id = ?1", [&task_id])?;
                }
                _ => {}
            }
        }

        if mutated_catalog {
            tx.execute(
                "UPDATE meta SET change_seq = change_seq + 1, catalog_rev = catalog_rev + 1 WHERE singleton = 1",
                [],
            )?;
        }

        // Collect pending `file_ops` joined with task path metadata.
        {
            let mut stmt = tx.prepare(
                "SELECT f.task_id, f.op, f.delete_file, f.expected_file_id, f.created_ms, f.error_json,
                        t.status, t.part_path, t.final_path
                 FROM file_ops f
                 JOIN tasks t ON t.id = f.task_id
                 ORDER BY f.created_ms ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                let op_str: String = row.get(1)?;
                let status_str: String = row.get(6)?;
                Ok(PendingFileOp {
                    op: FileOpRecord {
                        task_id: row.get(0)?,
                        op: FileOpKind::from_db_str(&op_str).unwrap_or(FileOpKind::Publish),
                        delete_file: row.get::<_, i64>(2)? != 0,
                        expected_file_id: row.get(3)?,
                        created_ms: row.get(4)?,
                        error_json: row.get(5)?,
                    },
                    task_status: parse_task_status(&status_str).unwrap_or(TaskStatus::Finalizing),
                    part_path: row.get(7)?,
                    final_path: row.get(8)?,
                })
            })?;
            for r in rows {
                report.pending_file_ops.push(r?);
            }
        }

        tx.execute("UPDATE handoffs SET state='aborted',request_dpapi=NULL,updated_ms=?1 WHERE state='prepared' AND updated_ms<?2",params![now_ms,now_ms-86_400_000])?;
        tx.execute("DELETE FROM download_drafts WHERE expires_ms<=?1", [now_ms])?;
        // Collect all `prepared` handoffs awaiting browser commit/abort reconciliation.
        {
            let mut stmt = tx.prepare(
                "SELECT profile_id, capture_id, browser_download_id, task_id,
                        request_hmac, request_dpapi IS NOT NULL, state, created_ms, updated_ms
                 FROM handoffs WHERE state = 'prepared' ORDER BY created_ms ASC",
            )?;
            let rows = stmt.query_map([], map_handoff_row)?;
            for r in rows {
                report.prepared_handoffs.push(r?);
            }
        }

        tx.commit()?;
        Ok(report)
    }

    /// Replay is idempotent. Only explicit directory entries may be removed, deepest first.
    pub fn replay_delete_file_op(&mut self, pending: &PendingFileOp) -> Result<(), DbError> {
        if pending.op.op != FileOpKind::Delete {
            return Err(DbError::InvalidState(
                "replay_delete_file_op called for non-delete op".into(),
            ));
        }

        self.cleanup_owned_files(
            &pending.op.task_id,
            pending.op.delete_file,
            &pending.final_path,
            &pending.part_path,
            pending.op.expected_file_id.as_deref(),
        )?;
        self.finish_delete(pending)
    }
    pub fn cleanup_canceled(&self, id: &str) -> Result<(), DbError> {
        if let Some(task) = self.get_task(id)?
            && task.status == TaskStatus::Canceled
        {
            self.cleanup_owned_files(id, false, &task.final_path, &task.part_path, None)?;
        }
        Ok(())
    }
    fn cleanup_owned_files(
        &self,
        id: &str,
        delete_file: bool,
        final_path: &str,
        part_path: &str,
        expected: Option<&[u8]>,
    ) -> Result<(), DbError> {
        let mut entries = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT path,file_id,directory FROM task_files
                WHERE task_id=?1 AND (published=0 OR ?2) ORDER BY directory, length(path) DESC",
            )?;
            let mut rows = stmt.query(params![id, delete_file])?;
            while let Some(row) = rows.next()? {
                let path = PathBuf::from(row.get::<_, String>(0)?);
                let bytes: Vec<u8> = row.get(1)?;
                if let Some(identity) = FileIdentity::from_bytes(&bytes) {
                    entries.push(OwnedPath { path, identity, directory: row.get(2)? });
                }
            }
        }
        let task = self.get_task(id)?;
        for (path, expected, enabled) in [
            (final_path, expected, delete_file),
            (
                part_path,
                task.as_ref().and_then(|t| t.part_file_id.as_deref()),
                true,
            ),
        ] {
            let path = Path::new(path);
            if !enabled || entries.iter().any(|e| e.path == path) || !path.try_exists()? { continue; }
            if !path.is_file() || expected.is_none() {
                tracing::warn!(task_id = %id, path = %path.display(), "protected unverified path during delete");
                continue;
            }
            let identity = expected.and_then(FileIdentity::from_bytes).ok_or_else(||
                DbError::FileIdentityChanged(path.display().to_string()))?;
            entries.push(OwnedPath {path: path.to_owned(), identity, directory: false});
        }
        for entry in entries {
            if let Err(e) = entry.remove() {
                use std::io::ErrorKind;
                if e.kind() == ErrorKind::NotFound { continue; }
                tracing::warn!(task_id = %id, path = %entry.path.display(), error = %e, "protected path during delete");
                if entry.directory && e.kind() == ErrorKind::DirectoryNotEmpty { continue; }
                if e.kind() == ErrorKind::InvalidData {
                    return Err(DbError::FileIdentityChanged(entry.path.display().to_string()));
                }
                return Err(e.into());
            }
        }

        if let Some(record) = task.filter(|t| t.is_media) {
            cleanup_media_staging(&record)?;
        }
        Ok(())
    }
    fn finish_delete(&mut self, pending: &PendingFileOp) -> Result<(), DbError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM file_ops WHERE task_id = ?1",
            [&pending.op.task_id],
        )?;
        tx.execute("DELETE FROM tasks WHERE id = ?1", [&pending.op.task_id])?;
        tx.execute(
            "UPDATE meta SET change_seq = change_seq + 1, catalog_rev = catalog_rev + 1 WHERE singleton = 1",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }
}

// ================================================================================================
// Internal SQL Helpers & Row Mappers
// ================================================================================================

fn media_dir(final_path: &str, task: pdm_core::TaskId) -> PathBuf {
    let parent = Path::new(final_path)
        .parent()
        .unwrap_or_else(|| Path::new("."));
    pdm_core::storage::media_staging_dir(&parent.join(".pdm-staging"), task)
}

fn register_staging(conn: &Connection, id: &str, final_path: &str) -> Result<(), DbError> {
    if let Ok(task) = pdm_core::task::task_id_from_str(id) {
        let path = media_dir(final_path, task);
        conn.execute(
            "UPDATE tasks SET staging_path=?2 WHERE id=?1",
            params![id, path.to_string_lossy()],
        )?;
    }
    Ok(())
}

fn cleanup_media_staging(record: &TaskRecord) -> Result<(), DbError> {
    use pdm_core::storage::{owns_media_staging, plain_directory};
    let Ok(id) = pdm_core::task::task_id_from_str(&record.id) else {
        return Ok(());
    };
    let dir = media_dir(&record.final_path, id);
    if record.staging_path.as_deref().map(Path::new) == Some(dir.as_path())
        && owns_media_staging(&dir, id)
    {
        std::fs::remove_dir_all(dir)?;
    }
    // Legacy caches have no owner marker. Require both the exact task name
    // and the original downloader layout, and never follow reparse points.
    let temp = std::env::temp_dir();
    let name = format!("pdm-media-{}", uuid::Uuid::from_bytes(id).simple());
    for root in [temp.join("pdm-scratch"), temp] {
        let legacy = root.join(&name);
        if !plain_directory(&root).unwrap_or(false) || !plain_directory(&legacy).unwrap_or(false) {
            continue;
        }
        let mut recognized = false;
        let mut safe = true;
        for entry in std::fs::read_dir(&legacy)? {
            let path = entry?.path();
            let item = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let version = item.len() == 64 && item.bytes().all(|b| b.is_ascii_hexdigit());
            if !plain_directory(&path)?
                || !(version || matches!(item, "staged" | "paired" | "tracks" | "init"))
            {
                safe = false;
                break;
            }
            recognized |= version || matches!(item, "tracks" | "paired");
        }
        if safe && recognized {
            std::fs::remove_dir_all(legacy)?;
        }
    }
    Ok(())
}

const TASK_SELECT_COLS: &str = "
    id, rev, generation, kind, is_media, source_json,
    source_dpapi IS NOT NULL, headers_dpapi IS NOT NULL,
    status, category, filename, host, mime, search_key,
    final_path, path_key, part_path, part_file_id, final_file_id,
    priority, queue_pos, max_connections, speed_limit_Bps,
    total_bytes, done_bytes, output_bytes, resumable,
    etag, last_modified, identity_hmac, expected_sha256,
    checkpoint_seq, error_json, created_ms, updated_ms, completed_ms,
    integrity_state, diagnostic_code, diagnostic_hint, staging_path
";

fn fetch_task_row(conn: &Connection, id: &str) -> Result<Option<TaskRecord>, DbError> {
    let sql = format!("SELECT {TASK_SELECT_COLS} FROM tasks WHERE id = ?1");
    Ok(conn.query_row(&sql, [id], map_task_row).optional()?)
}

fn map_task_row(row: &Row<'_>) -> rusqlite::Result<TaskRecord> {
    let kind_str: String = row.get(3)?;
    let status_str: String = row.get(8)?;
    let cat_str: String = row.get(9)?;
    let sha_vec: Option<Vec<u8>> = row.get(30)?;
    let expected_sha256 = sha_vec.and_then(|v| v.try_into().ok());

    Ok(TaskRecord {
        id: row.get(0)?,
        rev: row.get(1)?,
        generation: row.get(2)?,
        kind: parse_task_kind(&kind_str).unwrap_or(TaskKind::Http),
        is_media: row.get::<_, i64>(4)? != 0,
        source_json: row.get(5)?,
        has_source_secret: row.get::<_, i64>(6)? != 0,
        has_headers_secret: row.get::<_, i64>(7)? != 0,
        status: parse_task_status(&status_str).unwrap_or(TaskStatus::Queued),
        category: parse_task_category(&cat_str).unwrap_or(TaskCategory::Other),
        filename: row.get(10)?,
        host: row.get(11)?,
        mime: row.get(12)?,
        search_key: row.get(13)?,
        final_path: row.get(14)?,
        path_key: row.get(15)?,
        part_path: row.get(16)?,
        part_file_id: row.get(17)?,
        final_file_id: row.get(18)?,
        priority: row.get::<_, i64>(19)? as i8,
        queue_pos: row.get(20)?,
        max_connections: row.get::<_, Option<i64>>(21)?.map(|v| v as u8),
        speed_limit_bps: row.get::<_, Option<i64>>(22)?.map(|v| v as u64),
        total_bytes: row.get::<_, Option<i64>>(23)?.map(|v| v as u64),
        done_bytes: row.get::<_, i64>(24)? as u64,
        output_bytes: row.get::<_, Option<i64>>(25)?.map(|v| v as u64),
        resumable: row.get::<_, Option<i64>>(26)?.map(|v| v != 0),
        etag: row.get(27)?,
        last_modified: row.get(28)?,
        identity_hmac: row.get(29)?,
        expected_sha256,
        checkpoint_seq: row.get(31)?,
        error_json: row.get(32)?,
        created_ms: row.get(33)?,
        updated_ms: row.get(34)?,
        completed_ms: row.get(35)?,
        integrity_state: row.get(36)?,
        diagnostic_code: row.get(37)?,
        diagnostic_hint: row.get(38)?,
        staging_path: row.get(39)?,
    })
}

fn fetch_torrent_metadata(
    conn: &Connection,
    task_id: &str,
) -> Result<Option<TorrentMetadataRecord>, DbError> {
    let rec = conn
        .query_row(
            "SELECT task_id, info_hash, info_hash_v2, magnet_uri_dpapi IS NOT NULL,
                    piece_length, piece_count, files_json, trackers_json,
                    trackers_dpapi IS NOT NULL, selected_files_mask, metainfo_dpapi IS NOT NULL,
                    uploaded_bytes, downloaded_bytes, is_private, sequential
             FROM torrent_metadata WHERE task_id = ?1",
            [task_id],
            |row| {
                let v2: Option<Vec<u8>> = row.get(2)?;
                let info_hash_v2 = v2.and_then(|v| v.try_into().ok());
                Ok(TorrentMetadataRecord {
                    task_id: row.get(0)?,
                    info_hash: row.get(1)?,
                    info_hash_v2,
                    has_magnet_secret: row.get::<_, i64>(3)? != 0,
                    piece_length: row.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                    piece_count: row.get::<_, Option<i64>>(5)?.map(|v| v as u64),
                    files_json: row.get(6)?,
                    trackers_json: row.get(7)?,
                    has_trackers_secret: row.get::<_, i64>(8)? != 0,
                    selected_files_mask: row.get(9)?,
                    has_metainfo_secret: row.get::<_, i64>(10)? != 0,
                    uploaded_bytes: row.get::<_, i64>(11)?.max(0) as u64,
                    downloaded_bytes: row.get::<_, i64>(12)?.max(0) as u64,
                    is_private: row.get::<_, i64>(13)? != 0,
                    sequential: row.get::<_, i64>(14)? != 0,
                })
            },
        )
        .optional()?;
    Ok(rec)
}

fn fetch_settings(conn: &Connection) -> Result<Option<SettingsRecord>, DbError> {
    let rev: i64 = conn.query_row(
        "SELECT settings_rev FROM meta WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?;
    type SettingsRowTuple = (String, bool, bool, String, bool);
    let row: Option<SettingsRowTuple> = conn
        .query_row(
            "SELECT value_json, proxy_dpapi IS NOT NULL, http3_enabled, tls_profile, launch_at_startup
             FROM settings WHERE singleton = 1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, i64>(2)? != 0,
                    r.get(3)?,
                    r.get::<_, i64>(4)? != 0,
                ))
            },
        )
        .optional()?;
    Ok(row.map(
        |(value_json, has_proxy_secret, http3_enabled, tls_profile, launch_at_startup)| {
            SettingsRecord {
                rev,
                value_json,
                has_proxy_secret,
                http3_enabled,
                tls_profile,
                launch_at_startup,
            }
        },
    ))
}

fn fetch_handoff(
    conn: &Connection,
    profile_id: &str,
    capture_id: &str,
) -> Result<Option<HandoffRecord>, DbError> {
    Ok(conn
        .query_row(
            "SELECT profile_id, capture_id, browser_download_id, task_id,
                    request_hmac, request_dpapi IS NOT NULL, state, created_ms, updated_ms
             FROM handoffs WHERE profile_id = ?1 AND capture_id = ?2",
            params![profile_id, capture_id],
            map_handoff_row,
        )
        .optional()?)
}

fn map_handoff_row(row: &Row<'_>) -> rusqlite::Result<HandoffRecord> {
    let state_str: String = row.get(6)?;
    Ok(HandoffRecord {
        profile_id: row.get(0)?,
        capture_id: row.get(1)?,
        browser_download_id: row.get(2)?,
        task_id: row.get(3)?,
        request_hmac: row.get(4)?,
        has_request_secret: row.get::<_, i64>(5)? != 0,
        state: HandoffState::from_db_str(&state_str).unwrap_or(HandoffState::Prepared),
        created_ms: row.get(7)?,
        updated_ms: row.get(8)?,
    })
}

fn parse_task_kind(s: &str) -> Option<TaskKind> {
    match s {
        "http" => Some(TaskKind::Http),
        "media_hls" => Some(TaskKind::MediaHls),
        "media_dash" => Some(TaskKind::MediaDash),
        "bittorrent" => Some(TaskKind::Bittorrent),
        _ => None,
    }
}

fn parse_task_status(s: &str) -> Option<TaskStatus> {
    match s {
        "queued" => Some(TaskStatus::Queued),
        "probing" => Some(TaskStatus::Probing),
        "running" => Some(TaskStatus::Running),
        "pausing" => Some(TaskStatus::Pausing),
        "paused" => Some(TaskStatus::Paused),
        "verifying" => Some(TaskStatus::Verifying),
        "muxing" => Some(TaskStatus::Muxing),
        "finalizing" => Some(TaskStatus::Finalizing),
        "completed" => Some(TaskStatus::Completed),
        "failed" => Some(TaskStatus::Failed),
        "canceled" => Some(TaskStatus::Canceled),
        "deleting" => Some(TaskStatus::Deleting),
        _ => None,
    }
}

fn parse_task_category(s: &str) -> Option<TaskCategory> {
    match s {
        "documents" => Some(TaskCategory::Documents),
        "video" => Some(TaskCategory::Video),
        "audio" => Some(TaskCategory::Audio),
        "archives" => Some(TaskCategory::Archives),
        "software" => Some(TaskCategory::Software),
        "images" => Some(TaskCategory::Images),
        "other" => Some(TaskCategory::Other),
        _ => None,
    }
}

fn is_unique_violation(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::ConstraintViolation,
                extended_code: 2067 | 1555,
            },
            _,
        )
    )
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
