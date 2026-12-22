#![cfg(feature = "db")]

use std::fs;
use std::path::PathBuf;

use pdm_core::{TaskCategory, TaskKind, TaskStatus};
use pdm_storage::db::dpapi::{
    DpapiError, SecretBytes, SecretString, protect_envelope, purpose, unprotect_envelope,
};
use pdm_storage::db::{
    DDL_V1, DbError, DbRepository, FileOpKind, FileOpRecord, HandoffState, HostProfileRecord,
    IdempotencyCheck, IdempotencyRecord, MAX_SUPPORTED_SCHEMA_VERSION, MediaPartRecord,
    NewMediaStream, NewMediaTrack, NewTask, NewTorrentMetadata, PrepareHandoff,
    SegmentLeaseRecord, TaskPatch, TaskQuery, TaskSort, TorrentFileEntry,
};
use pdm_storage::path_util::{ensure_within_dir, sanitize_filename};
use pdm_storage::platform::file_identity_from_path;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pdm_storage_db_{name}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_new_task(dir: &std::path::Path, filename: &str, status: TaskStatus) -> NewTask {
    let id = uuid::Uuid::now_v7().hyphenated().to_string();
    let final_path = dir.join(filename).to_string_lossy().to_string();
    let part_path = dir
        .join(format!("{filename}.{}.pdm.part", &id[..8]))
        .to_string_lossy()
        .to_string();
    NewTask {
        id,
        kind: TaskKind::Http,
        is_media: false,
        source_json: r#"{"type":"http","display_url":"https://cdn.example.com/file.bin"}"#.into(),
        source_secret: Some(SecretBytes::new(
            b"https://cdn.example.com/file.bin?token=super-secret-sig".to_vec(),
        )),
        headers_secret: Some(SecretBytes::new(
            br#"{"cookie":"sid=very-secret-cookie","authorization":"Bearer tok123"}"#.to_vec(),
        )),
        status,
        category: TaskCategory::Archives,
        filename: filename.to_string(),
        host: Some("cdn.example.com".to_string()),
        mime: Some("application/octet-stream".to_string()),
        final_path,
        part_path,
        priority: 0,
        queue_pos: 1,
        max_connections: Some(8),
        speed_limit_bps: Some(10_000_000),
        total_bytes: Some(1_048_576),
        resumable: Some(true),
        etag: Some("\"etag-v1\"".to_string()),
        last_modified: Some("Wed, 21 Oct 2025 07:28:00 GMT".to_string()),
        identity_hmac: Some(vec![0xAB; 32]),
        expected_sha256: Some([0x11; 32]),
        created_ms: 1_797_283_200_000,
    }
}

#[test]
fn schema_pragmas_and_all_15_strict_tables_verified_on_disk() {
    let dir = temp_dir("schema");
    let db_path = dir.join("pdm.sqlite3");
    let repo = DbRepository::open(&db_path).expect("open db");

    let conn = repo.connection();
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let sync_mode: i64 = conn
        .query_row("PRAGMA synchronous;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sync_mode, 2, "synchronous=FULL must equal 2");

    let fk: i64 = conn
        .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fk, 1);

    let busy: i64 = conn
        .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(busy, 5000);

    let user_ver: u32 = conn
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_ver, MAX_SUPPORTED_SCHEMA_VERSION);

    let tables: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name ASC")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };

    assert_eq!(
        tables,
        vec![
            "download_drafts",
            "file_ops",
            "handoffs",
            "host_profiles",
            "idempotency",
            "media_parts",
            "media_streams",
            "media_tracks",
            "meta",
            "rules",
            "settings",
            "task_files",
            "task_segments",
            "tasks",
            "torrent_metadata",
        ]
    );

    let meta = repo.meta().unwrap();
    assert_eq!(meta.settings_rev, 1);
    assert_eq!(meta.rules_rev, 1);
    assert!(meta.has_hmac_key);
    assert_eq!(repo.hmac_key().unwrap().len(), 32);

    repo.wal_checkpoint_passive().unwrap();
    repo.shrink_memory().unwrap();
    drop(repo);

    // Verify DATABASE_VERSION_TOO_NEW rejection.
    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.pragma_update(None, "user_version", MAX_SUPPORTED_SCHEMA_VERSION + 1)
            .unwrap();
    }
    let err = DbRepository::open(&db_path).err().expect("must fail");
    assert!(matches!(err, DbError::DatabaseVersionTooNew { .. }));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dpapi_envelope_roundtrip_swap_protection_and_redacted_debug() {
    let task_a = uuid::Uuid::now_v7().hyphenated().to_string();
    let task_b = uuid::Uuid::now_v7().hyphenated().to_string();
    let secret = b"Authorization: Bearer top-secret-token-999";

    let protected = protect_envelope(&task_a, purpose::TASK_HEADERS, secret).unwrap();
    // Plaintext must never appear in ciphertext.
    assert!(!protected.windows(10).any(|w| w == b"top-secret"));

    // Valid decrypt succeeds.
    let decrypted = unprotect_envelope(&task_a, purpose::TASK_HEADERS, &protected).unwrap();
    assert_eq!(decrypted.as_slice(), secret);

    // Ciphertext swap to another task_id fails.
    let swap_task = unprotect_envelope(&task_b, purpose::TASK_HEADERS, &protected);
    assert!(matches!(
        swap_task,
        Err(DpapiError::UnprotectFailed(_) | DpapiError::BindingMismatch)
    ));

    // Ciphertext swap to another purpose fails.
    let swap_purpose = unprotect_envelope(&task_a, purpose::TASK_SOURCE, &protected);
    assert!(matches!(
        swap_purpose,
        Err(DpapiError::UnprotectFailed(_) | DpapiError::BindingMismatch)
    ));

    // Debug output is strictly redacted.
    let dbg_bytes = format!("{decrypted:?}");
    assert!(dbg_bytes.contains("REDACTED"));
    assert!(!dbg_bytes.contains("top-secret"));
    let sec_str = SecretString::new("cookie=supersecret".into());
    assert_eq!(format!("{sec_str:?}"), "[REDACTED]");
}

#[test]
fn full_13_table_crud_optimistic_rev_and_credential_wipe_on_completion() {
    let dir = temp_dir("crud");
    let mut repo = DbRepository::open_in_memory().unwrap();

    // 1. Create task + verify secrets round-trip.
    let new_task = sample_new_task(&dir, "Ubuntu-24.04-ISO.zip", TaskStatus::Queued);
    let task_id = new_task.id.clone();
    let created = repo.create_task(new_task).unwrap();
    assert_eq!(created.rev, 1);
    assert_eq!(created.speed_limit_bps, Some(10_000_000));
    assert!(created.has_source_secret);
    assert!(created.has_headers_secret);

    let secrets = repo.decrypt_task_secrets(&task_id).unwrap();
    assert!(
        std::str::from_utf8(secrets.source.unwrap().as_slice())
            .unwrap()
            .contains("super-secret-sig")
    );
    assert!(
        std::str::from_utf8(secrets.headers.unwrap().as_slice())
            .unwrap()
            .contains("very-secret-cookie")
    );

    // 2. Optimistic concurrency edit + stale rev rejection.
    let edited = repo
        .edit_task(
            &task_id,
            1,
            TaskPatch {
                priority: Some(5),
                category: Some(TaskCategory::Software),
                max_connections: Some(Some(16)),
                speed_limit_bps: Some(Some(25_000_000)),
            },
            1_797_283_201_000,
        )
        .unwrap();
    assert_eq!(edited.rev, 2);
    assert_eq!(edited.priority, 5);
    assert_eq!(edited.category, TaskCategory::Software);
    assert_eq!(edited.max_connections, Some(16));
    assert_eq!(edited.speed_limit_bps, Some(25_000_000));

    let conflict = repo.edit_task(
        &task_id,
        1, // stale rev!
        TaskPatch {
            priority: Some(-2),
            ..Default::default()
        },
        1_797_283_202_000,
    );
    assert!(matches!(
        conflict,
        Err(DbError::RevisionConflict { current_rev: 2 })
    ));

    // 3. List + NFKC search + stats.
    let page = repo
        .list_tasks(&TaskQuery {
            categories: vec![TaskCategory::Software],
            search: Some("UBUNTU".to_string()),
            sort: TaskSort::CreatedMs,
            descending: true,
            limit: 10,
            offset: 0,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].id, task_id);

    let stats = repo.get_stats().unwrap();
    assert_eq!(stats.total, 1);
    assert_eq!(stats.queued, 1);
    assert_eq!(stats.software, 1);

    // 4. Checkpoint commit does not bump catalog_rev.
    let cat_before = repo.meta().unwrap().catalog_rev;
    assert!(
        repo.commit_checkpoint(&task_id, 1, 1, 524_288, Some(1_048_576), 1_797_283_203_000)
            .unwrap()
    );
    assert!(
        !repo
            .commit_checkpoint(&task_id, 1, 1, 524_288, None, 1_797_283_204_000)
            .unwrap(),
        "stale/duplicate checkpoint_seq must not apply"
    );
    assert_eq!(repo.meta().unwrap().catalog_rev, cat_before);

    // 5. task_segments CRUD.
    repo.upsert_segment_lease(&SegmentLeaseRecord {
        task_id: task_id.clone(),
        generation: 1,
        slot: 0,
        lease_id: "lease-1".into(),
        boot_id: "boot-1".into(),
        start_byte: 0,
        end_excl: Some(524_288),
        cursor_byte: 131_072,
        expires_ms: 1_797_283_260_000,
    })
    .unwrap();
    assert_eq!(repo.list_segment_leases(&task_id, 1).unwrap().len(), 1);

    // 6. Media tables (media_streams, media_tracks, media_parts).
    repo.upsert_media_stream(&NewMediaStream {
        task_id: task_id.clone(),
        protocol: "hls".into(),
        manifest_display: "https://cdn.example.com/master.m3u8".into(),
        manifest_secret: Some(SecretBytes::new(b"#EXTM3U\nsecret-token".to_vec())),
        manifest_hmac: Some(vec![0x22; 32]),
        variant_id: Some("v1080".into()),
        container: "mp4".into(),
        duration_ms: Some(120_000),
        is_live: false,
        metadata_json: r#"{"title":"Demo"}"#.into(),
    })
    .unwrap();
    assert!(repo.get_media_stream(&task_id).unwrap().unwrap().has_manifest_secret);
    assert!(
        repo.decrypt_media_manifest(&task_id)
            .unwrap()
            .as_slice()
            .starts_with(b"#EXTM3U")
    );

    repo.upsert_media_track(&NewMediaTrack {
        task_id: task_id.clone(),
        track_id: "v0".into(),
        role: "video".into(),
        selected: true,
        codec: Some("avc1.640028".into()),
        lang: None,
        width: Some(1920),
        height: Some(1080),
        bitrate_bps: Some(5_000_000),
        init_hmac: None,
        encryption: "none".into(),
        descriptor_json: r#"{"label":"1080p"}"#.into(),
        locator_secret: Some(SecretBytes::new(b"https://cdn.example.com/v0.m3u8?sig=abc".to_vec())),
        segment_count: Some(2),
    })
    .unwrap();

    let part0 = MediaPartRecord {
        task_id: task_id.clone(),
        track_id: "v0".into(),
        ordinal: 0,
        identity_hmac: vec![0x33; 32],
        size_bytes: 100_000,
        sha256: [0x44; 32],
    };
    assert!(repo.record_media_part(&part0).unwrap());
    assert!(
        !repo.record_media_part(&part0).unwrap(),
        "duplicate ordinal must be idempotent"
    );
    let tracks = repo.list_media_tracks(&task_id).unwrap();
    assert_eq!(tracks[0].completed_count, 1);
    assert!(tracks[0].has_locator_secret);
    assert_eq!(repo.list_media_parts(&task_id, "v0").unwrap().len(), 1);

    // 7. torrent_metadata CRUD.
    repo.upsert_torrent_metadata(&NewTorrentMetadata {
        task_id: task_id.clone(),
        info_hash: vec![0x55; 20],
        info_hash_v2: Some([0x66; 32]),
        magnet_uri_secret: Some(SecretBytes::new(b"magnet:?xt=urn:btih:deadbeef".to_vec())),
        piece_length: Some(262_144),
        piece_count: Some(4),
        files_json: Some(r#"[{"index":0,"path":"file.bin","length":1048576,"selected":true}]"#.into()),
        trackers_json: Some(r#"["udp://tracker.example:1337"]"#.into()),
        trackers_secret: Some(SecretBytes::new(b"https://private.tracker/passkey=xyz".to_vec())),
        selected_files_mask: Some(vec![0x01]),
        metainfo_secret: Some(SecretBytes::new(b"d8:announce...".to_vec())),
        uploaded_bytes: 0,
        downloaded_bytes: 0,
        is_private: true,
        sequential: false,
    })
    .unwrap();
    let tm = repo.get_torrent_metadata(&task_id).unwrap().unwrap();
    assert!(tm.has_magnet_secret && tm.has_trackers_secret && tm.has_metainfo_secret);
    assert!(tm.is_private);
    assert!(!tm.sequential);

    // 8. settings & rules with optimistic revision checks + DPAPI proxy.
    let next_srev = repo
        .save_settings(
            1,
            r#"{"max_tasks":4,"theme":"system"}"#,
            Some(&SecretBytes::new(b"socks5://user:pass@127.0.0.1:1080".to_vec())),
        )
        .unwrap();
    assert_eq!(next_srev, 2);
    assert!(matches!(
        repo.save_settings(1, r#"{}"#, None),
        Err(DbError::RevisionConflict { current_rev: 2 })
    ));
    let proxy = repo.decrypt_settings_proxy().unwrap().unwrap();
    assert_eq!(proxy.as_slice(), b"socks5://user:pass@127.0.0.1:1080");

    let next_rrev = repo
        .save_rules(1, r#"{"interception":{"paused":false}}"#)
        .unwrap();
    assert_eq!(next_rrev, 2);
    assert_eq!(repo.get_rules().unwrap().unwrap().rev, 2);

    // 9. host_profiles CRUD & expiry purge.
    repo.upsert_host_profile(&HostProfileRecord {
        origin: "https://cdn.example.com".into(),
        network_key: vec![1, 2, 3, 4],
        safe_connections: 12,
        h2: Some(true),
        h3: Some(false),
        rtt_ms: Some(42),
        failures: 0,
        backoff_until_ms: None,
        updated_ms: 1000,
        expires_ms: 2000,
    })
    .unwrap();
    assert_eq!(
        repo.get_host_profile("https://cdn.example.com", &[1, 2, 3, 4])
            .unwrap()
            .unwrap()
            .safe_connections,
        12
    );
    assert_eq!(repo.purge_expired_host_profiles(2000).unwrap(), 1);

    // 10. idempotency check: Miss -> Hit -> Conflict.
    assert_eq!(
        repo.check_idempotency("ui", "key-1", &[9; 32], 1000).unwrap(),
        IdempotencyCheck::Miss
    );
    repo.record_idempotency(&IdempotencyRecord {
        principal: "ui".into(),
        key: "key-1".into(),
        request_hmac: vec![9; 32],
        http_status: 201,
        result_json: r#"{"ok":true}"#.into(),
        expires_ms: 5000,
    })
    .unwrap();
    assert_eq!(
        repo.check_idempotency("ui", "key-1", &[9; 32], 2000).unwrap(),
        IdempotencyCheck::Hit {
            http_status: 201,
            result_json: r#"{"ok":true}"#.into()
        }
    );
    assert_eq!(
        repo.check_idempotency("ui", "key-1", &[8; 32], 2000).unwrap(),
        IdempotencyCheck::Conflict
    );

    // 11. Transition to `completed` MUST atomically scrub ALL DPAPI secrets across all tables!
    let completed = repo
        .transition_task_status(
            &task_id,
            Some(2),
            TaskStatus::Completed,
            None,
            Some(1_048_576),
            Some(&[0x77; 24]),
            1_797_283_299_000,
        )
        .unwrap();
    assert_eq!(completed.status, TaskStatus::Completed);
    assert!(!completed.has_source_secret);
    assert!(!completed.has_headers_secret);
    assert!(completed.completed_ms.is_some());
    assert!(matches!(
        repo.decrypt_task_secrets(&task_id),
        Err(DbError::SecretExpired(_))
    ));
    assert!(!repo.get_media_stream(&task_id).unwrap().unwrap().has_manifest_secret);
    assert!(!repo.list_media_tracks(&task_id).unwrap()[0].has_locator_secret);
    let tm_after = repo.get_torrent_metadata(&task_id).unwrap().unwrap();
    assert!(!tm_after.has_magnet_secret);
    assert!(!tm_after.has_trackers_secret);
    assert!(!tm_after.has_metainfo_secret);
    assert!(repo.list_segment_leases(&task_id, 1).unwrap().is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn two_phase_browser_handoff_commit_and_abort_tombstone() {
    let dir = temp_dir("handoff");
    let mut repo = DbRepository::open_in_memory().unwrap();

    let task_id = uuid::Uuid::now_v7().hyphenated().to_string();
    let capture_id = uuid::Uuid::new_v4().hyphenated().to_string();

    // Phase 1: Prepare.
    let prep = repo
        .prepare_handoff(PrepareHandoff {
            profile_id: "chrome-profile-1".into(),
            capture_id: capture_id.clone(),
            browser_download_id: 42,
            task_id: task_id.clone(),
            request_hmac: vec![0xAA; 32],
            request_secret: SecretBytes::new(b"https://dl.example.com/app.exe?sig=1".to_vec()),
            now_ms: 1000,
        })
        .unwrap();
    assert_eq!(prep.state, HandoffState::Prepared);
    assert!(prep.has_request_secret);

    // Idempotent duplicate prepare with same HMAC returns identical record.
    let prep2 = repo
        .prepare_handoff(PrepareHandoff {
            profile_id: "chrome-profile-1".into(),
            capture_id: capture_id.clone(),
            browser_download_id: 42,
            task_id: task_id.clone(),
            request_hmac: vec![0xAA; 32],
            request_secret: SecretBytes::new(b"https://dl.example.com/app.exe?sig=1".to_vec()),
            now_ms: 1001,
        })
        .unwrap();
    assert_eq!(prep2.task_id, task_id);

    // Decrypt prepared request.
    let req_bytes = repo
        .decrypt_handoff_request("chrome-profile-1", &capture_id)
        .unwrap();
    assert_eq!(req_bytes.as_slice(), b"https://dl.example.com/app.exe?sig=1");

    // Phase 2: Commit atomically creates queued task and wipes request_dpapi.
    let mut new_task = sample_new_task(&dir, "app.exe", TaskStatus::Queued);
    new_task.id = task_id.clone();
    let (committed, task_row) = repo
        .commit_handoff("chrome-profile-1", &capture_id, new_task.clone(), 1005)
        .unwrap();
    assert_eq!(committed.state, HandoffState::Committed);
    assert!(!committed.has_request_secret);
    assert_eq!(task_row.id, task_id);
    assert_eq!(task_row.status, TaskStatus::Queued);

    // Re-committing is idempotent!
    let (committed2, task_row2) = repo
        .commit_handoff("chrome-profile-1", &capture_id, new_task, 1006)
        .unwrap();
    assert_eq!(committed2.state, HandoffState::Committed);
    assert_eq!(task_row2.id, task_id);

    // Abort tombstone prevents late prepare resurrection.
    let aborted_capture = uuid::Uuid::new_v4().hyphenated().to_string();
    let tomb = repo
        .abort_handoff("chrome-profile-1", &aborted_capture, 2000)
        .unwrap();
    assert_eq!(tomb.state, HandoffState::Aborted);
    assert!(!tomb.has_request_secret);

    let late_prepare = repo
        .prepare_handoff(PrepareHandoff {
            profile_id: "chrome-profile-1".into(),
            capture_id: aborted_capture.clone(),
            browser_download_id: 99,
            task_id: uuid::Uuid::now_v7().hyphenated().to_string(),
            request_hmac: vec![0xBB; 32],
            request_secret: SecretBytes::new(b"late".to_vec()),
            now_ms: 2005,
        })
        .unwrap();
    assert_eq!(
        late_prepare.state,
        HandoffState::Aborted,
        "aborted tombstone must block late prepare resurrection"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn startup_crash_recovery_and_file_identity_verified_delete_replay() {
    let dir = temp_dir("recovery");
    let mut repo = DbRepository::open_in_memory().unwrap();

    // Running task -> should requeue and clear stale segment leases.
    let t_running = repo
        .create_task(sample_new_task(&dir, "running.bin", TaskStatus::Running))
        .unwrap();
    repo.upsert_segment_lease(&SegmentLeaseRecord {
        task_id: t_running.id.clone(),
        generation: 1,
        slot: 0,
        lease_id: "stale-lease".into(),
        boot_id: "old-boot".into(),
        start_byte: 0,
        end_excl: Some(65536),
        cursor_byte: 0,
        expires_ms: 1000,
    })
    .unwrap();

    // Pausing task -> should become paused.
    let t_pausing = repo
        .create_task(sample_new_task(&dir, "pausing.bin", TaskStatus::Pausing))
        .unwrap();

    // Muxing task -> should report in mux_resume_task_ids.
    let t_muxing = repo
        .create_task(sample_new_task(&dir, "muxing.mp4", TaskStatus::Muxing))
        .unwrap();

    // Deleting task with a real file on disk -> verify Volume+File ID protection!
    let t_del = repo
        .create_task(sample_new_task(&dir, "to_delete.bin", TaskStatus::Deleting))
        .unwrap();
    fs::write(&t_del.final_path, b"original downloaded file").unwrap();
    let orig_fid = file_identity_from_path(std::path::Path::new(&t_del.final_path)).unwrap();
    repo.record_file_op(&FileOpRecord {
        task_id: t_del.id.clone(),
        op: FileOpKind::Delete,
        delete_file: true,
        expected_file_id: Some(orig_fid.to_bytes().to_vec()),
        created_ms: 1000,
        error_json: None,
    })
    .unwrap();

    // Deleting task where user replaced the file -> MUST refuse with FileIdentityChanged!
    let t_replaced = repo
        .create_task(sample_new_task(&dir, "user_replaced.bin", TaskStatus::Deleting))
        .unwrap();
    fs::write(&t_replaced.final_path, b"original").unwrap();
    let old_fid = file_identity_from_path(std::path::Path::new(&t_replaced.final_path)).unwrap();
    // Simulate user deleting and creating a completely new file at the same path.
    fs::remove_file(&t_replaced.final_path).unwrap();
    fs::write(&t_replaced.final_path, b"user's precious replacement file").unwrap();
    repo.record_file_op(&FileOpRecord {
        task_id: t_replaced.id.clone(),
        op: FileOpKind::Delete,
        delete_file: true,
        expected_file_id: Some(old_fid.to_bytes().to_vec()),
        created_ms: 1001,
        error_json: None,
    })
    .unwrap();

    // Prepared handoff left in-flight across crash.
    repo.prepare_handoff(PrepareHandoff {
        profile_id: "edge-1".into(),
        capture_id: uuid::Uuid::new_v4().hyphenated().to_string(),
        browser_download_id: 7,
        task_id: uuid::Uuid::now_v7().hyphenated().to_string(),
        request_hmac: vec![1; 32],
        request_secret: SecretBytes::new(b"https://edge.example/dl".to_vec()),
        now_ms: 1002,
    })
    .unwrap();

    let report = repo.recover_on_startup(5000).unwrap();
    assert_eq!(report.requeued_task_ids, vec![t_running.id.clone()]);
    assert_eq!(report.paused_task_ids, vec![t_pausing.id.clone()]);
    assert_eq!(report.mux_resume_task_ids, vec![t_muxing.id.clone()]);
    assert_eq!(report.cleared_segment_leases, 1);
    assert_eq!(report.prepared_handoffs.len(), 1);
    assert_eq!(report.pending_file_ops.len(), 2);

    assert_eq!(
        repo.get_task(&t_running.id).unwrap().unwrap().status,
        TaskStatus::Queued
    );
    assert_eq!(
        repo.get_task(&t_pausing.id).unwrap().unwrap().status,
        TaskStatus::Paused
    );

    // Replay delete on unmodified file -> deletes file and DB row cleanly.
    let op_ok = report
        .pending_file_ops
        .iter()
        .find(|p| p.op.task_id == t_del.id)
        .unwrap();
    repo.replay_delete_file_op(op_ok).unwrap();
    assert!(!std::path::Path::new(&t_del.final_path).exists());
    assert!(repo.get_task(&t_del.id).unwrap().is_none());

    // Replay delete on user-replaced file -> refuses with FileIdentityChanged (or on rare FS inode reuse check)!
    let op_rep = report
        .pending_file_ops
        .iter()
        .find(|p| p.op.task_id == t_replaced.id)
        .unwrap();
    let actual_new_fid =
        file_identity_from_path(std::path::Path::new(&t_replaced.final_path)).unwrap();
    if actual_new_fid != old_fid {
        let err = repo.replay_delete_file_op(op_rep).unwrap_err();
        assert!(matches!(err, DbError::FileIdentityChanged(_)));
        assert!(
            std::path::Path::new(&t_replaced.final_path).exists(),
            "user's replaced file must NEVER be deleted"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn filename_sanitization_and_traversal_defense() {
    assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
    assert_eq!(sanitize_filename("nul"), "_nul");
    assert_eq!(sanitize_filename("bad:stream.exe"), "bad_stream.exe");
    assert_eq!(sanitize_filename("trailing. ."), "trailing");
    assert_eq!(sanitize_filename("a\u{202E}gpj.exe"), "a_gpj.exe");
    assert_eq!(sanitize_filename(".."), "download");

    let base = PathBuf::from(r"C:\Downloads");
    let safe = ensure_within_dir(&base, r"..\..\Windows\System32\evil.dll").unwrap();
    assert!(safe.starts_with(&base));
}

#[test]
fn sqlite_strict_and_check_constraints_enforce_invariants() {
    let dir = temp_dir("checks");
    let mut repo = DbRepository::open_in_memory().unwrap();
    let task = repo
        .create_task(sample_new_task(&dir, "strict.bin", TaskStatus::Running))
        .unwrap();

    // Direct SQL trying to set status='completed' without wiping source_dpapi MUST fail CHECK!
    let bad_complete = repo.connection().execute(
        "UPDATE tasks SET status = 'completed', completed_ms = 12345 WHERE id = ?1",
        [&task.id],
    );
    assert!(
        bad_complete.is_err(),
        "SQLite CHECK constraint must reject completed task with non-NULL DPAPI secrets"
    );

    // Invalid segment slot > 31 MUST fail CHECK!
    let bad_slot = repo.upsert_segment_lease(&SegmentLeaseRecord {
        task_id: task.id.clone(),
        generation: 1,
        slot: 32,
        lease_id: "l".into(),
        boot_id: "b".into(),
        start_byte: 0,
        end_excl: Some(100),
        cursor_byte: 0,
        expires_ms: 999,
    });
    assert!(bad_slot.is_err(), "slot=32 must fail CHECK(slot BETWEEN 0 AND 31)");

    // Second selected video track for same task MUST fail UNIQUE partial index `media_selection`!
    repo.upsert_media_stream(&NewMediaStream {
        task_id: task.id.clone(),
        protocol: "dash".into(),
        manifest_display: "https://example.com/a.mpd".into(),
        manifest_secret: None,
        manifest_hmac: None,
        variant_id: None,
        container: "mp4".into(),
        duration_ms: Some(1000),
        is_live: false,
        metadata_json: "{}".into(),
    })
    .unwrap();
    repo.upsert_media_track(&NewMediaTrack {
        task_id: task.id.clone(),
        track_id: "v1".into(),
        role: "video".into(),
        selected: true,
        codec: None,
        lang: None,
        width: Some(1920),
        height: Some(1080),
        bitrate_bps: None,
        init_hmac: None,
        encryption: "none".into(),
        descriptor_json: "{}".into(),
        locator_secret: None,
        segment_count: Some(10),
    })
    .unwrap();
    let dup_selected = repo.upsert_media_track(&NewMediaTrack {
        task_id: task.id.clone(),
        track_id: "v2".into(),
        role: "video".into(),
        selected: true,
        codec: None,
        lang: None,
        width: Some(1280),
        height: Some(720),
        bitrate_bps: None,
        init_hmac: None,
        encryption: "none".into(),
        descriptor_json: "{}".into(),
        locator_secret: None,
        segment_count: Some(10),
    });
    assert!(
        dup_selected.is_err(),
        "UNIQUE index media_selection must prevent two selected video tracks"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn torrent_metadata_phase4_crud_selection_totals_and_infohash_dedup() {
    let dir = temp_dir("torrent_p4");
    let mut repo = DbRepository::open_in_memory().unwrap();

    let mut new_t1 = sample_new_task(&dir, "debian.iso.torrent", TaskStatus::Queued);
    new_t1.kind = TaskKind::Bittorrent;
    let t1 = repo.create_task(new_t1).unwrap();

    let files = vec![
        TorrentFileEntry {
            index: 0,
            path: "README.txt".into(),
            length: 4096,
            selected: true,
        },
        TorrentFileEntry {
            index: 1,
            path: "debian-12.iso".into(),
            length: 650_000_000,
            selected: true,
        },
        TorrentFileEntry {
            index: 2,
            path: "SHA256SUMS".into(),
            length: 512,
            selected: false,
        },
    ];
    let info_hash_v1 = vec![0xAA; 20];
    let info_hash_v2 = [0xBB; 32];

    repo.upsert_torrent_metadata(&NewTorrentMetadata {
        task_id: t1.id.clone(),
        info_hash: info_hash_v1.clone(),
        info_hash_v2: Some(info_hash_v2),
        magnet_uri_secret: Some(SecretBytes::new(
            b"magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=debian".to_vec(),
        )),
        piece_length: Some(524_288),
        piece_count: Some(1240),
        files_json: Some(serde_json::to_string(&files).unwrap()),
        trackers_json: Some(r#"["http://127.0.0.1:6969/announce"]"#.into()),
        trackers_secret: Some(SecretBytes::new(b"http://private.test/passkey=secret".to_vec())),
        selected_files_mask: None, // auto-derived from files_json
        metainfo_secret: Some(SecretBytes::new(b"d8:announce10:http://a/ee".to_vec())),
        uploaded_bytes: 1024,
        downloaded_bytes: 8192,
        is_private: false,
        sequential: false,
    })
    .unwrap();

    let rec = repo.get_torrent_metadata(&t1.id).unwrap().unwrap();
    assert_eq!(rec.info_hash, info_hash_v1);
    assert_eq!(rec.info_hash_v2, Some(info_hash_v2));
    assert_eq!(rec.piece_length, Some(524_288));
    assert_eq!(rec.piece_count, Some(1240));
    assert_eq!(rec.uploaded_bytes, 1024);
    assert_eq!(rec.downloaded_bytes, 8192);
    assert!(!rec.is_private);
    assert!(!rec.sequential);
    assert_eq!(rec.selected_files_mask, Some(vec![0b0000_0011]));
    assert_eq!(rec.parsed_files(), files);
    assert_eq!(rec.parsed_trackers(), vec!["http://127.0.0.1:6969/announce"]);

    // Decrypt DPAPI torrent secrets.
    let sec = repo.decrypt_torrent_secrets(&t1.id).unwrap();
    assert!(
        sec.magnet_uri
            .unwrap()
            .as_str()
            .starts_with("magnet:?xt=urn:btih:")
    );
    assert_eq!(
        sec.torrent_bytes.unwrap().as_slice(),
        b"d8:announce10:http://a/ee"
    );

    // Update file selection + toggle sequential mode.
    let updated = repo
        .update_torrent_file_selection(&t1.id, &[false, true, true], Some(true))
        .unwrap();
    assert!(updated.sequential);
    assert_eq!(updated.selected_files_mask, Some(vec![0b0000_0110]));
    let parsed_after = updated.parsed_files();
    assert!(!parsed_after[0].selected);
    assert!(parsed_after[1].selected);
    assert!(parsed_after[2].selected);

    // Update transfer totals.
    repo.update_torrent_transfer_totals(&t1.id, 123_456_789, 98_765_432)
        .unwrap();
    let after_totals = repo.get_torrent_metadata(&t1.id).unwrap().unwrap();
    assert_eq!(after_totals.downloaded_bytes, 123_456_789);
    assert_eq!(after_totals.uploaded_bytes, 98_765_432);

    // Infohash dedup works on both v1 20-byte hash and v2 32-byte hash.
    assert_eq!(
        repo.find_task_by_info_hash(&info_hash_v1).unwrap().unwrap().id,
        t1.id
    );
    assert_eq!(
        repo.find_task_by_info_hash(&info_hash_v2).unwrap().unwrap().id,
        t1.id
    );
    assert!(repo.find_task_by_info_hash(&[0xCC; 20]).unwrap().is_none());

    // If t1 is canceled and a new active task t2 shares the same info_hash, dedup returns t2!
    repo.transition_task_status(&t1.id, Some(1), TaskStatus::Canceled, None, None, None, 2000)
        .unwrap();
    let mut new_t2 = sample_new_task(&dir, "debian-2.iso.torrent", TaskStatus::Running);
    new_t2.kind = TaskKind::Bittorrent;
    let t2 = repo.create_task(new_t2).unwrap();
    repo.upsert_torrent_metadata(&NewTorrentMetadata {
        task_id: t2.id.clone(),
        info_hash: info_hash_v1.clone(),
        info_hash_v2: None,
        magnet_uri_secret: None,
        piece_length: Some(524_288),
        piece_count: Some(1240),
        files_json: None,
        trackers_json: None,
        trackers_secret: None,
        selected_files_mask: None,
        metainfo_secret: None,
        uploaded_bytes: 0,
        downloaded_bytes: 0,
        is_private: false,
        sequential: true,
    })
    .unwrap();
    assert_eq!(
        repo.find_task_by_info_hash(&info_hash_v1).unwrap().unwrap().id,
        t2.id
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v1_to_v2_schema_migration_backup_and_phase3_settings_persistence() {
    let dir = temp_dir("mig_v1_v2");
    let db_path = dir.join("pdm.sqlite3");

    // 1. Seed a genuine v1 database directly using DDL_V1 + user_version = 1.
    let v1_task_id = uuid::Uuid::now_v7().hyphenated().to_string();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;",
        )
        .unwrap();
        conn.execute_batch(DDL_V1).unwrap();
        let hmac_blob = protect_envelope("global", purpose::META_HMAC_KEY, &[0x42; 32]).unwrap();
        conn.execute(
            "UPDATE meta SET hmac_key_dpapi = ?1 WHERE singleton = 1",
            [hmac_blob.as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (
                id, rev, generation, kind, is_media, source_json, status, category,
                filename, search_key, final_path, path_key, part_path, priority, queue_pos,
                done_bytes, checkpoint_seq, created_ms, updated_ms
             ) VALUES (
                ?1, 1, 1, 'bittorrent', 0, '{}', 'paused', 'other',
                'legacy.iso', 'legacy.iso', 'C:\\legacy.iso', 'c:\\legacy.iso', 'C:\\legacy.part',
                0, 1, 0, 0, 1000, 1000
             )",
            [&v1_task_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO torrent_metadata (task_id, info_hash, piece_length, piece_count)
             VALUES (?1, ?2, 262144, 10)",
            rusqlite::params![&v1_task_id, [0x77u8; 20].as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings (singleton, value_json, proxy_dpapi)
             VALUES (1, '{\"max_tasks\":4,\"theme\":\"dark\",\"http3_enabled\":false,\"tls_profile\":\"chrome131\"}', NULL)",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 1u32).unwrap();
    }

    // 2. Open with DbRepository::open -> triggers automatic backup + v1 -> v2 migration!
    let mut repo = DbRepository::open(&db_path).expect("v1 -> v2 migration must succeed");
    let ver: u32 = repo
        .connection()
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, MAX_SUPPORTED_SCHEMA_VERSION);
    assert!(
        dir.join("pdm.sqlite3.bak.v1").exists(),
        "v1 backup snapshot must be created prior to upgrading"
    );

    // Existing torrent_metadata row preserved with v2 defaults.
    let tm = repo.get_torrent_metadata(&v1_task_id).unwrap().unwrap();
    assert_eq!(tm.info_hash, vec![0x77u8; 20]);
    assert_eq!(tm.uploaded_bytes, 0);
    assert_eq!(tm.downloaded_bytes, 0);
    assert!(!tm.is_private);
    assert!(!tm.sequential);
    assert_eq!(
        repo.find_task_by_info_hash(&[0x77u8; 20]).unwrap().unwrap().id,
        v1_task_id
    );

    // Existing settings backfilled Phase 3 columns from value_json accurately!
    let s1 = repo.get_settings().unwrap().unwrap();
    assert!(!s1.http3_enabled);
    assert_eq!(s1.tls_profile, "chrome131");
    assert!(!s1.launch_at_startup);

    // Update Phase 3 settings via save_settings JSON sync AND update_settings_phase3.
    let rev2 = repo
        .save_settings(
            s1.rev,
            r#"{"max_tasks":6,"theme":"dark","http3_enabled":true,"tls_profile":"edge131","launch_at_startup":true}"#,
            None,
        )
        .unwrap();
    let s2 = repo.get_settings().unwrap().unwrap();
    assert_eq!(s2.rev, rev2);
    assert!(s2.http3_enabled);
    assert_eq!(s2.tls_profile, "edge131");
    assert!(s2.launch_at_startup);

    let s3 = repo
        .update_settings_phase3(rev2, Some(false), Some("native"), Some(true))
        .unwrap();
    assert_eq!(s3.rev, rev2 + 1);
    assert!(!s3.http3_enabled);
    assert_eq!(s3.tls_profile, "native");
    assert!(s3.launch_at_startup);
    assert!(s3.value_json.contains("\"http3_enabled\":false"));
    assert!(s3.value_json.contains("\"tls_profile\":\"native\""));
    assert!(s3.value_json.contains("\"launch_at_startup\":true"));

    // Verify persistence across close & reopen.
    drop(repo);
    let reopened = DbRepository::open(&db_path).unwrap();
    let s_reopen = reopened.get_settings().unwrap().unwrap();
    assert_eq!(s_reopen, s3);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unowned_directory_and_files_survive_delete_replay() {
    let dir = temp_dir("protected");
    let mut repo = DbRepository::open_in_memory().unwrap();
    for name in ["directory", "foreign.bin"] {
        let task = repo.create_task(sample_new_task(&dir, name, TaskStatus::Paused)).unwrap();
        let mut path = PathBuf::from(&task.final_path);
        if name == "directory" {
            fs::create_dir(&path).unwrap();
            path.push("user.txt");
        }
        fs::write(&path, b"external").unwrap();
        fs::write(&task.part_path, b"also external").unwrap();
        let op = FileOpRecord {task_id: task.id.clone(), op: FileOpKind::Delete, delete_file: true,
            expected_file_id: None, created_ms: 10, error_json: None};
        repo.record_file_op(&op).unwrap();
        repo.replay_delete_file_op(&pdm_storage::db::PendingFileOp {op, task_status: task.status,
            final_path: task.final_path, part_path: task.part_path.clone()}).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"external");
        assert_eq!(fs::read(task.part_path).unwrap(), b"also external");
        assert!(repo.get_task(&task.id).unwrap().is_none());
    }
    fs::remove_dir_all(dir).unwrap();
}
