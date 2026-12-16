#![cfg(feature = "part-io")]

use std::fs::{self, OpenOptions};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pdm_core::task::new_task_id;
use pdm_core::{
    AllocationMode, CHUNK_BYTES, Extent, Layout, MetaFlags, MetaHeaderV1, PDM_META_HEADER_LEN,
    PDM_META_MAGIC, PDM_META_VERSION, Sink, Store,
};
use pdm_storage::part_io::{
    ConflictPolicy, MetaError, OpenTaskOptions, PartStore, PartStoreConfig, SpaceBudget,
    bitmap_get, bitmap_set, decode_meta_v1, encode_meta_v1,
};
use sha2::{Digest, Sha256};

fn block_on<F: Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio current_thread runtime")
        .block_on(f)
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pdm_storage_partio_{name}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15 ^ u64::from(seed);
    for chunk in out.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&bytes[..n]);
    }
    out
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

#[test]
fn meta_v1_header_192_byte_codec_and_corruption_detection() {
    let task_id = new_task_id();
    let unit_count = 10u64; // requires 2 bitmap bytes; top 6 bits of byte 1 are padding.
    let mut bitmap = vec![0u8; 2];
    bitmap_set(&mut bitmap, 0);
    bitmap_set(&mut bitmap, 3);
    bitmap_set(&mut bitmap, 9);

    let header = MetaHeaderV1 {
        version: PDM_META_VERSION,
        header_len: PDM_META_HEADER_LEN,
        flags: MetaFlags(MetaFlags::KNOWN_LENGTH | MetaFlags::STRONG_VALIDATOR | MetaFlags::SPARSE),
        task_id,
        generation: 2,
        execution_epoch: 5,
        checkpoint_seq: 17,
        total_bytes: 9 * CHUNK_BYTES + 1234,
        known_logical_len: 9 * CHUNK_BYTES + 1234,
        unit_size: CHUNK_BYTES,
        unit_count,
        durable_bytes: 2 * CHUNK_BYTES + 1234,
        bitmap_len: 2,
        ext_len: 0,
        identity_hmac: [0xAB; 32],
        part_file_id: [0xCD; 16],
        volume_id: 0x1122_3344_5566_7788,
        body_len: 2,
        body_crc32c: 0,
        header_crc32c: 0,
    };

    let encoded = encode_meta_v1(&header, &bitmap, &[]).unwrap();
    assert_eq!(encoded.len(), 192 + 2);
    assert_eq!(&encoded[0..8], &PDM_META_MAGIC);
    assert_eq!(u16::from_le_bytes([encoded[8], encoded[9]]), 1);
    assert_eq!(u16::from_le_bytes([encoded[10], encoded[11]]), 192);

    let decoded = decode_meta_v1(&encoded).unwrap();
    assert_eq!(decoded.header.task_id, task_id);
    assert_eq!(decoded.header.generation, 2);
    assert_eq!(decoded.header.execution_epoch, 5);
    assert_eq!(decoded.header.checkpoint_seq, 17);
    assert_eq!(decoded.header.volume_id, 0x1122_3344_5566_7788);
    assert_eq!(decoded.bitmap, bitmap);
    assert!(bitmap_get(&decoded.bitmap, 0));
    assert!(bitmap_get(&decoded.bitmap, 3));
    assert!(bitmap_get(&decoded.bitmap, 9));
    assert!(!bitmap_get(&decoded.bitmap, 1));

    // Corrupt header byte -> HeaderCrcMismatch.
    let mut bad_hdr = encoded.clone();
    bad_hdr[32] ^= 0x01;
    assert!(matches!(
        decode_meta_v1(&bad_hdr),
        Err(MetaError::HeaderCrcMismatch)
    ));

    // Corrupt body byte -> BodyCrcMismatch.
    let mut bad_body = encoded.clone();
    bad_body[192] ^= 0x80;
    assert!(matches!(
        decode_meta_v1(&bad_body),
        Err(MetaError::BodyCrcMismatch)
    ));

    // Non-zero trailing bitmap padding bit -> rejected at encode.
    let mut bad_pad = bitmap.clone();
    bad_pad[1] |= 0x80; // bit 15 beyond unit_count=10
    assert!(matches!(
        encode_meta_v1(&header, &bad_pad, &[]),
        Err(MetaError::NonZeroTrailingBits)
    ));
}

#[test]
fn out_of_order_sparse_writes_sha256_verified_and_zero_merge_publish() {
    block_on(async {
        let dir = temp_dir("ooo_sha256");
        let final_path = dir.join("ubuntu.iso");
        // Non-aligned size: 2 MiB + 13,579 bytes (33 chunks, final short chunk = 13,579 bytes).
        let total_len: usize = 2 * 1024 * 1024 + 13_579;
        let expected_data = deterministic_bytes(total_len, 42);
        let expected_hash = sha256_bytes(&expected_data);

        let store = PartStore::new(PartStoreConfig {
            space_safety_margin_bytes: 0,
            ..Default::default()
        });
        let task_id = new_task_id();
        let sink = store
            .open_task(OpenTaskOptions {
                task_id,
                identity_key: b"https://cdn.example.com/ubuntu.iso|etag=v1".to_vec(),
                layout: Layout::single_file(final_path.clone(), Some(total_len as u64), None),
                execution_epoch: 1,
                strong_validator: true,
                expected_sha256: Some(expected_hash),
                conflict_policy: Some(ConflictPolicy::Rename),
                mark_of_the_web: Some(true),
                infer_missing_extension: Some(false),
            })
            .unwrap();

        // On Windows NTFS, verify sparse mode + logical EOF configured without SetFileValidData.
        #[cfg(windows)]
        {
            if sink.capabilities().allocation == AllocationMode::Sparse {
                assert!(sink.flags().contains(MetaFlags::SPARSE));
                let part_file = OpenOptions::new()
                    .read(true)
                    .open(&sink.primary_staging().part)
                    .unwrap();
                assert!(pdm_storage::platform::is_file_sparse(&part_file).unwrap());
                assert_eq!(
                    pdm_storage::platform::file_logical_len(&part_file).unwrap(),
                    total_len as u64
                );
            }
        }

        // Split 33 chunks into 4 disjoint leases and write in reverse / shuffled order using
        // 16 KiB sub-writes to exercise coalescing across disjoint workers.
        let total_chunks = (total_len as u64).div_ceil(CHUNK_BYTES);
        let spans = [0..8, 8..16, 16..24, 24..total_chunks];
        let mut leases = Vec::new();
        for span in &spans {
            let byte_start = span.start * CHUNK_BYTES;
            let byte_end = (span.end * CHUNK_BYTES).min(total_len as u64);
            let lease = sink.claim(byte_start..byte_end).await.unwrap();
            leases.push((lease, span.clone()));
        }

        // Write in reverse lease order (tail first -> head last) in 16 KiB pieces.
        for (lease, unit_span) in leases.iter().rev() {
            for unit in unit_span.clone().rev() {
                let unit_start = (unit * CHUNK_BYTES) as usize;
                let unit_end = (unit_start + CHUNK_BYTES as usize).min(total_len);
                let mut pos = unit_start;
                while pos < unit_end {
                    let next = (pos + 16 * 1024).min(unit_end);
                    let _ = sink
                        .write(*lease, pos as u64, expected_data[pos..next].to_vec())
                        .await
                        .unwrap();
                    pos = next;
                }
            }
            sink.accept(*lease, unit_span.clone()).await.unwrap();
            sink.release(*lease).await.unwrap();
        }

        // Verify `read()` drains coalesced writes and returns exact bytes prior to publish.
        let sample = sink.read(100_000..110_000).await.unwrap();
        assert_eq!(sample, &expected_data[100_000..110_000]);

        let seq = sink.checkpoint(None).await.unwrap();
        assert_eq!(seq, 1);

        // Publish atomically (0ms rename, verifies SHA-256, cleans up sidecars).
        sink.publish().await.unwrap();
        assert_eq!(sink.published_paths(), vec![final_path.clone()]);
        assert!(!sink.primary_staging().part.exists());
        assert!(!sink.primary_staging().meta.exists());
        assert!(!sink.primary_staging().meta_bak.exists());
        assert_eq!(sink.reserved_bytes(), 0);

        let actual = fs::read(&final_path).unwrap();
        assert_eq!(actual.len(), total_len);
        assert_eq!(sha256_bytes(&actual), expected_hash);

        // Verify Windows Mark of the Web ADS was written cleanly (on NTFS).
        #[cfg(windows)]
        {
            if sink.capabilities().allocation == AllocationMode::Sparse {
                let mut ads = final_path.as_os_str().to_os_string();
                ads.push(":Zone.Identifier");
                let motw = fs::read_to_string(ads).unwrap();
                assert!(motw.contains("ZoneId=3"));
            }
        }

        let _ = fs::remove_dir_all(&dir);
    });
}

#[test]
fn crash_recovery_from_meta_and_corrupt_meta_bak_fallback() {
    block_on(async {
        let dir = temp_dir("crash_bak");
        let final_path = dir.join("archive.tar.zst");
        let total_len: usize = 16 * CHUNK_BYTES as usize + 500;
        let expected_data = deterministic_bytes(total_len, 77);
        let expected_hash = sha256_bytes(&expected_data);
        let task_id = new_task_id();
        let identity_key = b"https://cdn.example.com/archive.tar.zst|etag=strong".to_vec();

        let store = PartStore::new(PartStoreConfig {
            space_safety_margin_bytes: 0,
            ..Default::default()
        });

        let staging;
        // Session 1: write chunks 0..6 -> checkpoint #1 -> write chunks 6..10 -> checkpoint #2 (creates .bak) -> simulate crash!
        {
            let sink = store
                .open_task(OpenTaskOptions {
                    task_id,
                    identity_key: identity_key.clone(),
                    layout: Layout::single_file(final_path.clone(), Some(total_len as u64), None),
                    execution_epoch: 1,
                    strong_validator: true,
                    expected_sha256: Some(expected_hash),
                    conflict_policy: None,
                    mark_of_the_web: Some(false),
                    infer_missing_extension: None,
                })
                .unwrap();
            staging = sink.primary_staging().clone();

            let l1 = sink.claim(0..6 * CHUNK_BYTES).await.unwrap();
            sink.write(l1, 0, expected_data[..6 * CHUNK_BYTES as usize].to_vec())
                .await
                .unwrap();
            sink.accept(l1, 0..6).await.unwrap();
            sink.release(l1).await.unwrap();
            assert_eq!(sink.checkpoint(None).await.unwrap(), 1);

            let l2 = sink.claim(6 * CHUNK_BYTES..10 * CHUNK_BYTES).await.unwrap();
            sink.write(
                l2,
                6 * CHUNK_BYTES,
                expected_data[6 * CHUNK_BYTES as usize..10 * CHUNK_BYTES as usize].to_vec(),
            )
            .await
            .unwrap();
            sink.accept(l2, 6..10).await.unwrap();
            sink.release(l2).await.unwrap();
            assert_eq!(sink.checkpoint(None).await.unwrap(), 2);

            assert!(staging.meta.exists());
            assert!(staging.meta_bak.exists());
        }

        // Fault injection: corrupt primary `.pdm.meta` completely!
        fs::write(&staging.meta, b"CORRUPTED_MID_POWER_LOSS_GARBAGE").unwrap();

        // Session 2: reopen -> must recover cleanly from `.pdm.meta.bak` (chunks 0..6 durable).
        let sink2 = store
            .open_task(OpenTaskOptions {
                task_id,
                identity_key: identity_key.clone(),
                layout: Layout::single_file(final_path.clone(), Some(total_len as u64), None),
                execution_epoch: 2,
                strong_validator: true,
                expected_sha256: Some(expected_hash),
                conflict_policy: None,
                mark_of_the_web: Some(false),
                infer_missing_extension: None,
            })
            .unwrap();
        assert!(
            sink2.recovered_from_backup(),
            "must recover from .pdm.meta.bak when primary .pdm.meta is corrupt"
        );
        let ledger = sink2.resume().await.unwrap();
        assert_eq!(ledger.generation, 1);
        for u in 0..6 {
            assert!(bitmap_get(&ledger.bits, u), "unit {u} must be durable from .bak");
        }
        assert!(!bitmap_get(&ledger.bits, 6));

        // Finish remaining units 6..17 and publish!
        let total_units = (total_len as u64).div_ceil(CHUNK_BYTES);
        let rem_start = 6 * CHUNK_BYTES;
        let l_rem = sink2.claim(rem_start..total_len as u64).await.unwrap();
        sink2
            .write(l_rem, rem_start, expected_data[rem_start as usize..].to_vec())
            .await
            .unwrap();
        sink2.accept(l_rem, 6..total_units).await.unwrap();
        sink2.release(l_rem).await.unwrap();
        sink2.publish().await.unwrap();

        let published = fs::read(&final_path).unwrap();
        assert_eq!(sha256_bytes(&published), expected_hash);

        let _ = fs::remove_dir_all(&dir);
    });
}

#[test]
fn lease_exclusivity_checksum_mismatch_and_identity_reset() {
    block_on(async {
        let dir = temp_dir("invariants");
        let final_path = dir.join("file.bin");
        let total_len: usize = 2 * CHUNK_BYTES as usize;
        let data = deterministic_bytes(total_len, 9);

        let store = PartStore::new(PartStoreConfig {
            space_safety_margin_bytes: 0,
            ..Default::default()
        });
        let task_id = new_task_id();
        let sink = store
            .open_task(OpenTaskOptions {
                task_id,
                identity_key: b"key-v1".to_vec(),
                layout: Layout::single_file(final_path.clone(), Some(total_len as u64), None),
                execution_epoch: 1,
                strong_validator: true,
                expected_sha256: Some([0xFF; 32]), // intentionally wrong digest
                conflict_policy: None,
                mark_of_the_web: Some(false),
                infer_missing_extension: None,
            })
            .unwrap();

        let l1 = sink.claim(0..CHUNK_BYTES).await.unwrap();
        // Overlapping claim rejected.
        assert!(sink.claim(CHUNK_BYTES / 2..CHUNK_BYTES * 2).await.is_err());
        // Write outside lease rejected.
        assert!(sink.write(l1, CHUNK_BYTES, vec![1, 2, 3]).await.is_err());

        let l2 = sink.claim(CHUNK_BYTES..total_len as u64).await.unwrap();
        sink.write(l1, 0, data[..CHUNK_BYTES as usize].to_vec())
            .await
            .unwrap();
        sink.write(l2, CHUNK_BYTES, data[CHUNK_BYTES as usize..].to_vec())
            .await
            .unwrap();
        sink.accept(l1, 0..1).await.unwrap();
        sink.accept(l2, 1..2).await.unwrap();
        sink.release(l1).await.unwrap();
        sink.release(l2).await.unwrap();

        // Writing with released lease fails.
        assert!(sink.write(l1, 0, vec![0]).await.is_err());

        sink.checkpoint(None).await.unwrap();

        // Publish must fail with CHECKSUM_MISMATCH and leave `.pdm.part` intact.
        let err = sink.publish().await.unwrap_err();
        assert_eq!(err.code, "CHECKSUM_MISMATCH");
        assert!(!final_path.exists());
        assert!(sink.primary_staging().part.exists());
        drop(sink);

        // Reopen with DIFFERENT identity_key -> must reset & increment generation (never mix files!).
        let sink_new = store
            .open_task(OpenTaskOptions {
                task_id,
                identity_key: b"key-v2-different-etag".to_vec(),
                layout: Layout::single_file(final_path.clone(), Some(total_len as u64), None),
                execution_epoch: 2,
                strong_validator: true,
                expected_sha256: None,
                conflict_policy: None,
                mark_of_the_web: Some(false),
                infer_missing_extension: None,
            })
            .unwrap();
        let ledger = sink_new.resume().await.unwrap();
        assert_eq!(ledger.generation, 2);
        assert!(!bitmap_get(&ledger.bits, 0));
        assert!(!bitmap_get(&ledger.bits, 1));

        let _ = fs::remove_dir_all(&dir);
    });
}

#[test]
fn growing_unknown_length_stream_external_mux_and_multifile_extents() {
    block_on(async {
        let dir = temp_dir("modes");
        let store = PartStore::new(PartStoreConfig {
            space_safety_margin_bytes: 0,
            mark_of_the_web: false,
            infer_missing_extension: true,
            ..Default::default()
        });

        // 1. Growing unknown-length stream with PNG magic header -> auto-infers `.png`.
        let raw_png_header: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut png_data = vec![0u8; 90_000];
        png_data[..raw_png_header.len()].copy_from_slice(raw_png_header);
        let no_ext_target = dir.join("sniffed_image");

        let sink_grow = store
            .open_task(OpenTaskOptions {
                task_id: new_task_id(),
                identity_key: b"growing-png".to_vec(),
                layout: Layout::single_file(no_ext_target.clone(), None, None),
                execution_epoch: 1,
                strong_validator: false,
                expected_sha256: None,
                conflict_policy: None,
                mark_of_the_web: Some(false),
                infer_missing_extension: Some(true),
            })
            .unwrap();
        let l = sink_grow.claim(0..u64::MAX).await.unwrap();
        sink_grow.write(l, 0, png_data.clone()).await.unwrap();
        sink_grow.accept(l, 0..2).await.unwrap();
        sink_grow.release(l).await.unwrap();
        sink_grow.checkpoint(Some(png_data.len() as u64)).await.unwrap();
        sink_grow.publish().await.unwrap();
        let expected_png_path = dir.join("sniffed_image.png");
        assert_eq!(sink_grow.published_paths(), vec![expected_png_path.clone()]);
        assert_eq!(fs::read(&expected_png_path).unwrap(), png_data);

        // 2. External target handoff (`ffmpeg -c copy` flow).
        let mux_target = dir.join("muxed.mp4");
        let sink_ext = store
            .open(
                b"media-mux-key".to_vec(),
                Layout::single_file(mux_target.clone(), None, None),
            )
            .await
            .unwrap();
        let part_path = sink_ext.external_target().await.unwrap();
        let mux_payload = deterministic_bytes(150_000, 3);
        fs::write(&part_path, &mux_payload).unwrap();
        sink_ext.seal_external(mux_payload.len() as u64).await.unwrap();
        sink_ext.publish().await.unwrap();
        assert_eq!(fs::read(&mux_target).unwrap(), mux_payload);

        // 3. Multi-file Layout with virtual BitTorrent v2 pad block (`target: None`).
        let f1 = dir.join("multi_a.bin");
        let f2 = dir.join("multi_b.bin");
        let layout = Layout {
            files: vec![(f1.clone(), Some(40_000)), (f2.clone(), Some(50_000))],
            extents: vec![
                Extent {
                    logical: 0..40_000,
                    target: Some((0, 0)),
                },
                Extent {
                    logical: 40_000..65_536,
                    target: None, // virtual pad
                },
                Extent {
                    logical: 65_536..115_536,
                    target: Some((1, 0)),
                },
            ],
            unit_bytes: Some(CHUNK_BYTES),
        };
        let multi_sink = store.open(b"bt-multifile".to_vec(), layout).await.unwrap();
        let l = multi_sink.claim(0..115_536).await.unwrap();
        let logical_buf = deterministic_bytes(115_536, 55);
        multi_sink.write(l, 0, logical_buf.clone()).await.unwrap();
        multi_sink.accept(l, 0..2).await.unwrap();
        multi_sink.release(l).await.unwrap();
        multi_sink.publish().await.unwrap();

        assert_eq!(fs::read(&f1).unwrap(), &logical_buf[0..40_000]);
        assert_eq!(fs::read(&f2).unwrap(), &logical_buf[65_536..115_536]);

        let _ = fs::remove_dir_all(&dir);
    });
}

#[test]
fn collision_policy_and_defender_sharing_violation_backoff_retry() {
    block_on(async {
        let dir = temp_dir("publish_retry");
        let target = dir.join("report.pdf");
        fs::write(&target, b"existing user document - DO NOT OVERWRITE").unwrap();

        // 1. ConflictPolicy::Fail rejects without overwriting.
        let store_fail = PartStore::new(PartStoreConfig {
            space_safety_margin_bytes: 0,
            conflict_policy: ConflictPolicy::Fail,
            mark_of_the_web: false,
            publish_retry_delays_ms: vec![20, 40, 80],
            ..Default::default()
        });
        let s_fail = store_fail
            .open(
                b"conflict-fail".to_vec(),
                Layout::single_file(target.clone(), Some(1024), None),
            )
            .await
            .unwrap();
        let l = s_fail.claim(0..1024).await.unwrap();
        s_fail.write(l, 0, vec![0x42; 1024]).await.unwrap();
        s_fail.accept(l, 0..1).await.unwrap();
        s_fail.release(l).await.unwrap();
        assert_eq!(s_fail.publish().await.unwrap_err().code, "PATH_CONFLICT");
        assert_eq!(
            fs::read(&target).unwrap(),
            b"existing user document - DO NOT OVERWRITE"
        );

        // 2. ConflictPolicy::Rename atomically publishes to `report (1).pdf`.
        let store_ren = PartStore::new(PartStoreConfig {
            space_safety_margin_bytes: 0,
            conflict_policy: ConflictPolicy::Rename,
            mark_of_the_web: false,
            publish_retry_delays_ms: vec![25, 50, 100, 150],
            ..Default::default()
        });
        let s_ren = store_ren
            .open_task(OpenTaskOptions {
                task_id: new_task_id(),
                identity_key: b"conflict-rename".to_vec(),
                layout: Layout::single_file(target.clone(), Some(2048), None),
                execution_epoch: 1,
                strong_validator: true,
                expected_sha256: None,
                conflict_policy: Some(ConflictPolicy::Rename),
                mark_of_the_web: Some(false),
                infer_missing_extension: None,
            })
            .unwrap();
        let l = s_ren.claim(0..2048).await.unwrap();
        s_ren.write(l, 0, vec![0x77; 2048]).await.unwrap();
        s_ren.accept(l, 0..1).await.unwrap();
        s_ren.release(l).await.unwrap();
        s_ren.publish().await.unwrap();
        let renamed = dir.join("report (1).pdf");
        assert_eq!(s_ren.published_paths(), vec![renamed.clone()]);
        assert_eq!(fs::read(&renamed).unwrap(), vec![0x77; 2048]);
        assert_eq!(
            fs::read(&target).unwrap(),
            b"existing user document - DO NOT OVERWRITE"
        );

        // 3. Windows Defender / AV sharing violation backoff test:
        //    Hold a read handle WITHOUT `FILE_SHARE_DELETE` (simulating AV scanner) for ~90ms
        //    while `publish()` retries with backoff and succeeds without re-downloading!
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 0x0000_0001;
            const FILE_SHARE_WRITE: u32 = 0x0000_0002;

            let av_target = dir.join("installer.exe");
            let av_sink = Arc::clone(
                &store_ren
                    .open_task(OpenTaskOptions {
                        task_id: new_task_id(),
                        identity_key: b"av-lock-test".to_vec(),
                        layout: Layout::single_file(av_target.clone(), Some(4096), None),
                        execution_epoch: 1,
                        strong_validator: true,
                        expected_sha256: None,
                        conflict_policy: Some(ConflictPolicy::Rename),
                        mark_of_the_web: Some(false),
                        infer_missing_extension: None,
                    })
                    .unwrap(),
            );
            let l = av_sink.claim(0..4096).await.unwrap();
            av_sink.write(l, 0, vec![0x5A; 4096]).await.unwrap();
            av_sink.accept(l, 0..1).await.unwrap();
            av_sink.release(l).await.unwrap();
            av_sink.checkpoint(None).await.unwrap();

            // Acquire AV-style lock (allows read/write, blocks rename/delete).
            let lock_path = av_sink.primary_staging().part.clone();
            let lock_handle = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&lock_path)
                .unwrap();

            let releaser = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(90));
                drop(lock_handle);
            });

            av_sink.publish().await.expect("must recover after AV lock clears");
            releaser.join().unwrap();
            assert_eq!(fs::read(&av_target).unwrap(), vec![0x5A; 4096]);

            // 4. Persistent lock exceeding retry budget returns FILE_LOCKED (retryable=true)
            //    preserving .pdm.part + .pdm.meta so retrying publish() succeeds without re-downloading!
            let locked_target = dir.join("still_locked.exe");
            let locked_store = PartStore::new(PartStoreConfig {
                space_safety_margin_bytes: 0,
                conflict_policy: ConflictPolicy::Rename,
                mark_of_the_web: false,
                publish_retry_delays_ms: vec![10, 15],
                ..Default::default()
            });
            let locked_sink = locked_store
                .open_task(OpenTaskOptions {
                    task_id: new_task_id(),
                    identity_key: b"av-lock-exhaust".to_vec(),
                    layout: Layout::single_file(locked_target.clone(), Some(4096), None),
                    execution_epoch: 1,
                    strong_validator: true,
                    expected_sha256: None,
                    conflict_policy: Some(ConflictPolicy::Rename),
                    mark_of_the_web: Some(false),
                    infer_missing_extension: None,
                })
                .unwrap();
            let l = locked_sink.claim(0..4096).await.unwrap();
            locked_sink.write(l, 0, vec![0x33; 4096]).await.unwrap();
            locked_sink.accept(l, 0..1).await.unwrap();
            locked_sink.release(l).await.unwrap();
            locked_sink.checkpoint(None).await.unwrap();

            let lock_path2 = locked_sink.primary_staging().part.clone();
            let persistent_lock = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&lock_path2)
                .unwrap();

            let lock_err = locked_sink.publish().await.unwrap_err();
            assert_eq!(lock_err.code, "FILE_LOCKED");
            assert!(lock_err.retryable);
            assert!(locked_sink.primary_staging().part.exists());
            assert!(locked_sink.primary_staging().meta.exists());

            // Release lock and retry publish() directly — zero bytes re-downloaded!
            drop(persistent_lock);
            locked_sink.publish().await.expect("retry publish after unlock must succeed");
            assert_eq!(fs::read(&locked_target).unwrap(), vec![0x33; 4096]);
            assert!(!locked_sink.primary_staging().meta.exists());
        }

        let _ = fs::remove_dir_all(&dir);
    });
}

#[test]
fn space_budget_virtual_reservation_and_disk_full_guard() {
    let budget = SpaceBudget::new(256 * 1024 * 1024); // 256 MiB margin
    let vol = PathBuf::from(r"C:\");

    // 1 GiB free: reserve 500 MiB succeeds, second 400 MiB exceeds (500+400+256 = 1156 > 1024).
    let r1 = budget
        .reserve_with_free(vol.clone(), 1024 * 1024 * 1024, 500 * 1024 * 1024)
        .unwrap();
    assert_eq!(budget.reserved_for(&vol), 500 * 1024 * 1024);

    let err = budget
        .reserve_with_free(vol.clone(), 1024 * 1024 * 1024, 400 * 1024 * 1024)
        .err()
        .expect("must reject over-budget sparse reservation");
    assert_eq!(err.code, "DISK_FULL");
    assert!(err.retryable);

    // As task 1 downloads 300 MiB, remaining drops to 200 MiB -> task 2 (400 MiB) now fits!
    r1.update_remaining(200 * 1024 * 1024);
    assert_eq!(budget.reserved_for(&vol), 200 * 1024 * 1024);

    let r2 = budget
        .reserve_with_free(vol.clone(), 1024 * 1024 * 1024, 400 * 1024 * 1024)
        .unwrap();
    assert_eq!(budget.reserved_for(&vol), 600 * 1024 * 1024);

    drop(r1);
    drop(r2);
    assert_eq!(budget.reserved_for(&vol), 0);
}

#[test]
fn old_resource_hash_part_migrates_to_real_task_and_epoch() {
    use pdm_storage::path_util::{staging_paths_for, task_staging_paths};
    block_on(async {
        let store = PartStore::default();
        let dir = temp_dir("legacy");
        let target = dir.join("bytes.dat");
        let layout = Layout::single_file(target.clone(), Some(4), None);
        let identity = b"https://example.org/file|strong-etag".to_vec();
        let legacy = blake3::hash(&identity);
        let old_id = legacy.as_bytes()[..16].try_into().unwrap();
        let sink = store.open_task(OpenTaskOptions { task_id: old_id, execution_epoch: 2,
            identity_key: identity.clone(), layout: layout.clone(), strong_validator: true,
            expected_sha256: None, conflict_policy: None, mark_of_the_web: None, infer_missing_extension: None }).unwrap();
        let lease = sink.claim(0..4).await.unwrap();
        sink.write(lease, 0, b"data".to_vec()).await.unwrap();
        sink.accept(lease, 0..1).await.unwrap();
        sink.release(lease).await.unwrap();
        sink.checkpoint(None).await.unwrap();
        let paths = sink.primary_staging().clone();
        drop(sink);
        let old = staging_paths_for(&target, &legacy.to_hex()[..8]);
        fs::rename(paths.part, &old.part).unwrap();
        fs::rename(paths.meta, old.meta).unwrap();
        let task_id = new_task_id();
        let sink = store.open_for_task(pdm_core::storage::StoreRequest { resume_policy: None, task_id, execution_epoch: 17,
            resource_identity: identity, expected_sha256: Some(sha256_bytes(b"data")), directory_root: None }, layout).await.unwrap();
        assert!(bitmap_get(&sink.resume().await.unwrap().bits, 0));
        let paths = task_staging_paths(&target, &task_id);
        assert!(paths.part.exists() && !old.part.exists());
        let header = decode_meta_v1(&fs::read(&paths.meta).unwrap()).unwrap().header;
        assert_eq!(header.task_id, task_id);
        assert_eq!(header.execution_epoch, 17);
        sink.publish().await.unwrap();
        assert_eq!(fs::read(target).unwrap(), b"data");
        fs::remove_dir_all(dir).unwrap();
    });
}
