//! Comprehensive real local E2E tests for `pdm-torrent`:
//! (a) Multi-file `.torrent` download via local HTTP tracker + BEP-3 seeder -> SHA-256 match
//! (b) Pure `magnet:?` download -> BEP-9 `ut_metadata` fetch + SHA-1 verification + SHA-256 match
//! (c) Corrupt piece injection -> SHA-1 rejection, bad peer ban, clean redownload from good peer
//! (d) Selective multi-file download (`selected: false`) + Pause & Resume from persisted bitmap
//! (e) Path traversal & Windows reserved device name rejection in malicious `.torrent` files

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pdm_core::{
    Context, EngineControl, Exit, Host, Intent, Op, ProgressSnapshot, ProtocolEngine,
    SEGMENT_MAP_BASE64_LEN, Store, TaskDescriptor, TaskId, TaskSource, TaskStatus, TokenBucket,
    decode_segment_map,
};
use pdm_torrent::bencode::{BencodeValue, encode};
use pdm_torrent::metainfo::TorrentMeta;
use pdm_torrent::peer::{
    METADATA_PIECE_SIZE, MetadataMessage, PeerBitfield, PeerMessage, encode_extended_handshake,
    encode_metadata_message, parse_extended_handshake, parse_metadata_message,
    perform_inbound_handshake, read_message, write_message,
};
use pdm_torrent::{LocalFsStore, TorrentEngine, TorrentEngineConfig};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn deterministic_payload(seed: u8, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state: u32 = u32::from(seed).wrapping_mul(2654435761) ^ 0xA5A5_5A5A;
    for byte in &mut out {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *byte = (state & 0xFF) as u8;
    }
    out
}

fn temp_test_dir(label: &str) -> PathBuf {
    let uniq = format!(
        "pdm-torrent-e2e-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(uniq);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct TestHost {
    control_rx: watch::Receiver<EngineControl>,
    source: TaskSource,
    bucket: Mutex<TokenBucket>,
    snapshots: Arc<Mutex<Vec<ProgressSnapshot>>>,
}

impl TestHost {
    fn new(
        source: TaskSource,
        speed_limit_bps: Option<u64>,
    ) -> (
        Arc<Self>,
        watch::Sender<EngineControl>,
        Arc<Mutex<Vec<ProgressSnapshot>>>,
    ) {
        let initial = EngineControl {
            rev: 1,
            intent: Intent::Run,
            speed_limit_bps,
            source_rev: 1,
        };
        let (tx, rx) = watch::channel(initial);
        let snapshots = Arc::new(Mutex::new(Vec::new()));
        let host = Arc::new(Self {
            control_rx: rx,
            source,
            bucket: Mutex::new(TokenBucket::new(speed_limit_bps)),
            snapshots: Arc::clone(&snapshots),
        });
        (host, tx, snapshots)
    }
}

impl Host for TestHost {
    fn current(&self) -> EngineControl {
        *self.control_rx.borrow()
    }

    fn changed(&self, after: u64) -> Op<'_, EngineControl> {
        let mut rx = self.control_rx.clone();
        Box::pin(async move {
            loop {
                let cur = *rx.borrow_and_update();
                if cur.rev > after {
                    return Ok(cur);
                }
                if rx.changed().await.is_err() {
                    return Ok(EngineControl {
                        rev: cur.rev + 1,
                        intent: Intent::Cancel,
                        speed_limit_bps: cur.speed_limit_bps,
                        source_rev: cur.source_rev,
                    });
                }
            }
        })
    }

    fn source(&self, _rev: u64) -> Op<'_, (TaskSource, Option<TaskId>)> {
        let s = self.source.clone();
        Box::pin(async move { Ok((s, None)) })
    }

    fn acquire(&self, bytes: u32) -> Op<'_, ()> {
        Box::pin(async move {
            let mut rem = bytes;
            while rem > 0 {
                let rate = self.control_rx.borrow().speed_limit_bps;
                let step = {
                    let mut b = self.bucket.lock().unwrap();
                    if b.rate_bps() != rate {
                        b.set_rate(rate);
                    }
                    b.try_acquire(rem, Instant::now())
                };
                match step {
                    Ok(g) => rem = rem.saturating_sub(g),
                    Err(wait) => tokio::time::sleep(wait).await,
                }
            }
            Ok(())
        })
    }

    fn report(&self, progress: ProgressSnapshot) {
        self.snapshots.lock().unwrap().push(progress);
    }
}

/// Builds a multi-file `.torrent` buffer and returns `(torrent_bytes, concatenated_payload, meta)`.
fn build_multi_file_torrent(
    root_name: &str,
    files: &[(&[&str], Vec<u8>)],
    piece_length: u64,
    tracker_url: &str,
) -> (Vec<u8>, Vec<u8>, TorrentMeta) {
    let mut concat = Vec::new();
    let mut bencode_files = Vec::new();
    for (path_parts, data) in files {
        concat.extend_from_slice(data);
        let mut fdict = BTreeMap::new();
        fdict.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
        fdict.insert(
            b"path".to_vec(),
            BencodeValue::List(
                path_parts
                    .iter()
                    .map(|p| BencodeValue::str_bytes(p))
                    .collect(),
            ),
        );
        bencode_files.push(BencodeValue::Dict(fdict));
    }

    let mut pieces = Vec::new();
    for chunk in concat.chunks(piece_length as usize) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }

    let mut info = BTreeMap::new();
    info.insert(b"files".to_vec(), BencodeValue::List(bencode_files));
    info.insert(b"name".to_vec(), BencodeValue::str_bytes(root_name));
    info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_length as i64));
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));

    let mut root = BTreeMap::new();
    root.insert(b"announce".to_vec(), BencodeValue::str_bytes(tracker_url));
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));

    let raw = encode(&BencodeValue::Dict(root));
    let meta = TorrentMeta::from_torrent_bytes(&raw).expect("valid torrent");
    (raw, concat, meta)
}

/// Builds a single-file `.torrent` buffer and returns `(torrent_bytes, meta)`.
fn build_single_file_torrent(
    name: &str,
    data: &[u8],
    piece_length: u64,
    tracker_url: &str,
) -> (Vec<u8>, TorrentMeta) {
    let mut pieces = Vec::new();
    for chunk in data.chunks(piece_length as usize) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }
    let mut info = BTreeMap::new();
    info.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
    info.insert(b"name".to_vec(), BencodeValue::str_bytes(name));
    info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_length as i64));
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));

    let mut root = BTreeMap::new();
    root.insert(b"announce".to_vec(), BencodeValue::str_bytes(tracker_url));
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));

    let raw = encode(&BencodeValue::Dict(root));
    let meta = TorrentMeta::from_torrent_bytes(&raw).expect("valid single torrent");
    (raw, meta)
}

/// Starts a real HTTP/1.1 BEP-3 compact tracker on `127.0.0.1:0`.
async fn start_mock_http_tracker(peers: Vec<SocketAddr>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/announce");

    let mut compact_peers = Vec::new();
    for p in peers {
        if let IpAddr::V4(ip) = p.ip() {
            compact_peers.extend_from_slice(&ip.octets());
            compact_peers.extend_from_slice(&p.port().to_be_bytes());
        }
    }

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let compact = compact_peers.clone();
            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 4096];
                let _ = stream.read(&mut req_buf).await;

                let mut dict = BTreeMap::new();
                dict.insert(b"complete".to_vec(), BencodeValue::Int(1));
                dict.insert(b"incomplete".to_vec(), BencodeValue::Int(0));
                dict.insert(b"interval".to_vec(), BencodeValue::Int(30));
                dict.insert(b"peers".to_vec(), BencodeValue::Bytes(compact));
                let body = encode(&BencodeValue::Dict(dict));

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (url, handle)
}

#[derive(Clone)]
struct MockSeederOpts {
    peer_id: [u8; 20],
    meta: Arc<TorrentMeta>,
    payload: Arc<Vec<u8>>,
    corrupt_pieces: HashSet<u32>,
    block_delay: Duration,
    served_pieces: Arc<Mutex<Vec<u32>>>,
}

/// Starts a real local BEP-3 + BEP-10 + BEP-9 seeder peer on `127.0.0.1:0`.
async fn start_mock_seeder(opts: MockSeederOpts) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let opts = opts.clone();
            tokio::spawn(async move {
                let Ok(remote_hs) =
                    perform_inbound_handshake(&mut stream, opts.meta.info_hash, opts.peer_id).await
                else {
                    return;
                };

                if remote_hs.supports_extensions() {
                    let ext_hs = PeerMessage::Extended {
                        ext_id: 0,
                        payload: encode_extended_handshake(Some(opts.meta.raw_info.len()), false),
                    };
                    if write_message(&mut stream, &ext_hs).await.is_err() {
                        return;
                    }
                }

                let full_bf = PeerBitfield::new_full(opts.meta.piece_count());
                if write_message(&mut stream, &PeerMessage::Bitfield(full_bf.as_wire_bytes().to_vec()))
                    .await
                    .is_err()
                {
                    return;
                }

                let mut remote_ut_metadata: Option<u8> = None;

                while let Ok(msg) = read_message(&mut stream).await {
                    match msg {
                        PeerMessage::Interested => {
                            if write_message(&mut stream, &PeerMessage::Unchoke).await.is_err() {
                                break;
                            }
                        }
                        PeerMessage::Request {
                            index,
                            begin,
                            length,
                        } => {
                            if !opts.block_delay.is_zero() {
                                tokio::time::sleep(opts.block_delay).await;
                            }
                            let range = opts.meta.piece_byte_range(index);
                            let start = (range.start + u64::from(begin)) as usize;
                            let end = (start + length as usize).min(opts.payload.len());
                            if start >= end {
                                continue;
                            }
                            let mut block = opts.payload[start..end].to_vec();
                            if opts.corrupt_pieces.contains(&index) && !block.is_empty() {
                                block[0] ^= 0xFF;
                                let last = block.len() - 1;
                                block[last] ^= 0xAA;
                            }
                            opts.served_pieces.lock().unwrap().push(index);
                            if write_message(
                                &mut stream,
                                &PeerMessage::Piece {
                                    index,
                                    begin,
                                    block,
                                },
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                        }
                        PeerMessage::Extended { ext_id, payload } => {
                            if ext_id == 0 {
                                if let Ok(parsed) = parse_extended_handshake(&payload) {
                                    remote_ut_metadata = parsed.ut_metadata;
                                }
                            } else if let Some(remote_id) = remote_ut_metadata
                                && let Ok(MetadataMessage::Request { piece }) =
                                    parse_metadata_message(&payload)
                            {
                                let start = (piece as usize) * METADATA_PIECE_SIZE;
                                let reply = if start < opts.meta.raw_info.len() {
                                    let end = (start + METADATA_PIECE_SIZE)
                                        .min(opts.meta.raw_info.len());
                                    MetadataMessage::Data {
                                        piece,
                                        total_size: opts.meta.raw_info.len(),
                                        data: opts.meta.raw_info[start..end].to_vec(),
                                    }
                                } else {
                                    MetadataMessage::Reject { piece }
                                };
                                if write_message(
                                    &mut stream,
                                    &PeerMessage::Extended {
                                        ext_id: remote_id,
                                        payload: encode_metadata_message(&reply),
                                    },
                                )
                                .await
                                .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            });
        }
    });

    (addr, handle)
}

fn test_engine_config() -> TorrentEngineConfig {
    TorrentEngineConfig {
        enable_dht: false, // keep local tests 100% isolated to 127.0.0.1
        metadata_timeout: Duration::from_secs(10),
        tracker_timeout: Duration::from_secs(5),
        peer_connect_timeout: Duration::from_secs(3),
        ..TorrentEngineConfig::default()
    }
}

#[tokio::test]
async fn e2e_torrent_multi_file_download_sha256_match() {
    let dir = temp_test_dir("multi-file");
    let dest = dir.join("out");
    let scratch = dir.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();

    let f0 = deterministic_payload(11, 20_000);
    let f1 = deterministic_payload(22, 50_000); // spans multiple 32 KiB pieces
    let f2 = deterministic_payload(33, 25_000);
    let files_spec: Vec<(&[&str], Vec<u8>)> = vec![
        (&["docs", "readme.txt"], f0.clone()),
        (&["assets", "alpha.bin"], f1.clone()),
        (&["assets", "beta.bin"], f2.clone()),
    ];

    // Spin up seeder first with placeholder tracker, then create real torrent pointing to tracker.
    let (_, concat_pre, meta_pre) =
        build_multi_file_torrent("bundle", &files_spec, 32 * 1024, "http://127.0.0.1:1/announce");
    let served = Arc::new(Mutex::new(Vec::new()));
    let (seeder_addr, seeder_handle) = start_mock_seeder(MockSeederOpts {
        peer_id: *b"-TS0001-SEEDER000001",
        meta: Arc::new(meta_pre),
        payload: Arc::new(concat_pre),
        corrupt_pieces: HashSet::new(),
        block_delay: Duration::ZERO,
        served_pieces: served,
    })
    .await;

    let (tracker_url, tracker_handle) = start_mock_http_tracker(vec![seeder_addr]).await;
    let (torrent_bytes, _, meta) =
        build_multi_file_torrent("bundle", &files_spec, 32 * 1024, &tracker_url);
    let torrent_path = dir.join("bundle.torrent");
    std::fs::write(&torrent_path, &torrent_bytes).unwrap();

    let engine = TorrentEngine::new(test_engine_config());
    let task_id: TaskId = [0x10; 16];
    let source = TaskSource::Local(torrent_path);
    assert_eq!(engine.score(&source, None, &[]), 240);

    let (host, _tx, snapshots) = TestHost::new(source.clone(), None);
    let store: Arc<dyn Store> = Arc::new(LocalFsStore::new());
    let task = TaskDescriptor {
        id: task_id,
        source,
        credential_ref: None,
        destination: dest.clone(),
        engine_hint: None,
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(8),
        speed_limit_bps: None,
    };

    let prepared = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch,
                host,
                store,
            },
        )
        .await
        .expect("probe multi-file torrent");
    assert_eq!(prepared.probe.engine, "bittorrent");
    assert_eq!(prepared.probe.identity, meta.info_hash.to_vec());
    assert_eq!(prepared.probe.outputs.len(), 3);
    assert_eq!(prepared.probe.choices.len(), 3);

    let exit = prepared.session.run(Vec::new()).await.expect("run");
    assert_eq!(exit, Exit::Completed);

    // Byte-for-byte SHA-256 verification on EVERY extracted file!
    assert_eq!(
        sha256_bytes(&std::fs::read(dest.join("docs/readme.txt")).unwrap()),
        sha256_bytes(&f0)
    );
    assert_eq!(
        sha256_bytes(&std::fs::read(dest.join("assets/alpha.bin")).unwrap()),
        sha256_bytes(&f1)
    );
    assert_eq!(
        sha256_bytes(&std::fs::read(dest.join("assets/beta.bin")).unwrap()),
        sha256_bytes(&f2)
    );

    // Verify ProgressSnapshot & TorrentStats telemetry.
    let snaps = snapshots.lock().unwrap();
    let final_snap = snaps.last().expect("final progress snapshot");
    assert_eq!(final_snap.status, TaskStatus::Completed);
    assert_eq!(final_snap.protocol.as_deref(), Some("bt"));
    let seg_b64 = final_snap.segment_map_b64.as_ref().expect("segment map");
    assert_eq!(seg_b64.len(), SEGMENT_MAP_BASE64_LEN);
    let (bins, _) = decode_segment_map(seg_b64).expect("decode segment map");
    assert!(bins.iter().all(|&b| b == 15), "expected all 128 bins complete");

    let stats = engine.latest_stats(task_id).expect("torrent stats");
    assert_eq!(stats.info_hash, meta.info_hash_hex());
    assert_eq!(stats.files.len(), 3);
    assert!(stats.files.iter().all(|f| f.selected));

    seeder_handle.abort();
    tracker_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_magnet_bep9_metadata_fetch_and_download_sha256_match() {
    let dir = temp_test_dir("magnet-bep9");
    let dest = dir.join("downloaded.bin");
    let scratch = dir.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();

    // 100 KiB payload across 7 pieces of 16 KiB.
    let payload = deterministic_payload(77, 100_000);
    let (_, meta) =
        build_single_file_torrent("downloaded.bin", &payload, 16 * 1024, "http://127.0.0.1:1/a");
    let info_hash_hex = meta.info_hash_hex();

    let served = Arc::new(Mutex::new(Vec::new()));
    let (seeder_addr, seeder_handle) = start_mock_seeder(MockSeederOpts {
        peer_id: *b"-TS0002-MAGNETSEED01",
        meta: Arc::new(meta.clone()),
        payload: Arc::new(payload.clone()),
        corrupt_pieces: HashSet::new(),
        block_delay: Duration::ZERO,
        served_pieces: served,
    })
    .await;

    let (tracker_url, tracker_handle) = start_mock_http_tracker(vec![seeder_addr]).await;
    let encoded_tracker = pdm_torrent::tracker::percent_encode_bytes(tracker_url.as_bytes());
    let magnet_uri = format!(
        "magnet:?xt=urn:btih:{info_hash_hex}&dn=MagnetDemo&tr={encoded_tracker}"
    );

    let engine = TorrentEngine::new(test_engine_config());
    let task_id: TaskId = [0x20; 16];
    let source = TaskSource::Uri(magnet_uri);
    assert_eq!(engine.score(&source, None, &[]), 255);

    let (host, _tx, _snaps) = TestHost::new(source.clone(), None);
    let store: Arc<dyn Store> = Arc::new(LocalFsStore::new());
    let task = TaskDescriptor {
        id: task_id,
        source,
        credential_ref: None,
        destination: dest.clone(),
        engine_hint: None,
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(8),
        speed_limit_bps: None,
    };

    let prepared = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch,
                host,
                store,
            },
        )
        .await
        .expect("probe magnet");
    assert_eq!(prepared.probe.identity, meta.info_hash.to_vec());

    let exit = prepared.session.run(Vec::new()).await.expect("run magnet");
    assert_eq!(exit, Exit::Completed);

    let on_disk = std::fs::read(&dest).expect("read magnet output file");
    assert_eq!(on_disk.len(), payload.len());
    assert_eq!(sha256_bytes(&on_disk), sha256_bytes(&payload));

    seeder_handle.abort();
    tracker_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_corrupt_piece_rejected_and_redownloaded_from_good_peer() {
    let dir = temp_test_dir("corrupt-peer");
    let dest = dir.join("verified.bin");
    let scratch = dir.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();

    // 4 pieces of 32 KiB = 128 KiB.
    let payload = deterministic_payload(99, 128 * 1024);
    let (_, meta_pre) =
        build_single_file_torrent("verified.bin", &payload, 32 * 1024, "http://127.0.0.1:1/a");

    // Bad peer responds fast (0ms delay) but corrupts pieces 0 and 1!
    let mut bad_pieces = HashSet::new();
    bad_pieces.insert(0);
    bad_pieces.insert(1);
    let bad_served = Arc::new(Mutex::new(Vec::new()));
    let (bad_addr, bad_handle) = start_mock_seeder(MockSeederOpts {
        peer_id: *b"-TS0003-BADPEER00001",
        meta: Arc::new(meta_pre.clone()),
        payload: Arc::new(payload.clone()),
        corrupt_pieces: bad_pieces,
        block_delay: Duration::ZERO,
        served_pieces: Arc::clone(&bad_served),
    })
    .await;

    // Good peer serves 100% clean data with slight delay so bad peer gets to inject corruption first.
    let good_served = Arc::new(Mutex::new(Vec::new()));
    let (good_addr, good_handle) = start_mock_seeder(MockSeederOpts {
        peer_id: *b"-TS0004-GOODPEER0001",
        meta: Arc::new(meta_pre),
        payload: Arc::new(payload.clone()),
        corrupt_pieces: HashSet::new(),
        block_delay: Duration::from_millis(35),
        served_pieces: Arc::clone(&good_served),
    })
    .await;

    let (tracker_url, tracker_handle) = start_mock_http_tracker(vec![bad_addr, good_addr]).await;
    let (torrent_bytes, _) =
        build_single_file_torrent("verified.bin", &payload, 32 * 1024, &tracker_url);
    let torrent_path = dir.join("verified.torrent");
    std::fs::write(&torrent_path, &torrent_bytes).unwrap();

    let engine = TorrentEngine::new(TorrentEngineConfig {
        sequential: true,
        ..test_engine_config()
    });
    let task_id: TaskId = [0x30; 16];
    let source = TaskSource::Local(torrent_path);
    let (host, _tx, _snaps) = TestHost::new(source.clone(), None);
    let store: Arc<dyn Store> = Arc::new(LocalFsStore::new());
    let task = TaskDescriptor {
        id: task_id,
        source,
        credential_ref: None,
        destination: dest.clone(),
        engine_hint: None,
        selection: Vec::new(),
        priority: 0,
        max_connections: Some(8),
        speed_limit_bps: None,
    };

    let prepared = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch,
                host,
                store,
            },
        )
        .await
        .expect("probe");
    let exit = prepared.session.run(Vec::new()).await.expect("run");
    assert_eq!(exit, Exit::Completed);

    // Ensure bad peer actually served at least one corrupt piece, and good peer recovered it!
    assert!(
        !bad_served.lock().unwrap().is_empty(),
        "expected bad peer to participate before being banned"
    );
    assert!(
        !good_served.lock().unwrap().is_empty(),
        "expected good peer to supply verified pieces"
    );

    let on_disk = std::fs::read(&dest).expect("read verified output");
    assert_eq!(sha256_bytes(&on_disk), sha256_bytes(&payload));

    bad_handle.abort();
    good_handle.abort();
    tracker_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_selective_files_and_pause_resume_skips_verified_pieces() {
    let dir = temp_test_dir("selective-resume");
    let dest = dir.join("out");
    let scratch = dir.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();

    // Piece size = 32 KiB:
    // File 0 (selected):   64 KiB -> pieces 0, 1
    // File 1 (UNSELECTED): 96 KiB -> pieces 2, 3, 4 (entirely unselected!)
    // File 2 (selected):   64 KiB -> pieces 5, 6
    let f0 = deterministic_payload(1, 64 * 1024);
    let f1_unselected = deterministic_payload(2, 96 * 1024);
    let f2 = deterministic_payload(3, 64 * 1024);
    let files_spec: Vec<(&[&str], Vec<u8>)> = vec![
        (&["keep", "part0.bin"], f0.clone()),
        (&["skip", "huge_unselected.bin"], f1_unselected),
        (&["keep", "part2.bin"], f2.clone()),
    ];

    let (_, concat_pre, meta_pre) =
        build_multi_file_torrent("selective", &files_spec, 32 * 1024, "http://127.0.0.1:1/a");
    let served = Arc::new(Mutex::new(Vec::new()));
    let (seeder_addr, seeder_handle) = start_mock_seeder(MockSeederOpts {
        peer_id: *b"-TS0005-SELECTIVE001",
        meta: Arc::new(meta_pre),
        payload: Arc::new(concat_pre),
        corrupt_pieces: HashSet::new(),
        block_delay: Duration::from_millis(45), // allows deterministic mid-download pause
        served_pieces: Arc::clone(&served),
    })
    .await;

    let (tracker_url, tracker_handle) = start_mock_http_tracker(vec![seeder_addr]).await;
    let (torrent_bytes, _, _) =
        build_multi_file_torrent("selective", &files_spec, 32 * 1024, &tracker_url);
    let torrent_path = dir.join("selective.torrent");
    std::fs::write(&torrent_path, &torrent_bytes).unwrap();

    let selection = vec!["file:0".to_string(), "file:2".to_string()];
    let task_id: TaskId = [0x40; 16];
    let source = TaskSource::Local(torrent_path);

    // --- Phase 1: Download until >= 1 piece verified, then Pause ---
    let engine1 = TorrentEngine::new(TorrentEngineConfig {
        sequential: true,
        pipeline_depth: 2,
        ..test_engine_config()
    });
    let (host1, tx1, snaps1) = TestHost::new(source.clone(), None);
    let store1: Arc<dyn Store> = Arc::new(LocalFsStore::new());
    let task1 = TaskDescriptor {
        id: task_id,
        source: source.clone(),
        credential_ref: None,
        destination: dest.clone(),
        engine_hint: None,
        selection: selection.clone(),
        priority: 0,
        max_connections: Some(4),
        speed_limit_bps: None,
    };

    let prepared1 = engine1
        .probe(
            &task1,
            Context {
                epoch: 1,
                scratch: scratch.clone(),
                host: host1,
                store: store1,
            },
        )
        .await
        .expect("probe phase 1");

    // Watch progress and issue Intent::Pause as soon as at least 1 piece is verified.
    let snaps_watcher = Arc::clone(&snaps1);
    let pause_trigger = tokio::spawn(async move {
        for _ in 0..200 {
            let done = snaps_watcher
                .lock()
                .unwrap()
                .last()
                .map(|s| s.accepted_bytes)
                .unwrap_or(0);
            if done >= 32 * 1024 {
                let _ = tx1.send(EngineControl {
                    rev: 2,
                    intent: Intent::Pause,
                    speed_limit_bps: None,
                    source_rev: 1,
                });
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let exit1 = prepared1
        .session
        .run(selection.clone())
        .await
        .expect("run phase 1");
    let _ = pause_trigger.await;
    assert_eq!(exit1, Exit::Paused);

    // Record pieces verified in Phase 1 (at least piece 0) and clear seeder log before Phase 2.
    let phase1_verified_bytes = snaps1
        .lock()
        .unwrap()
        .last()
        .map(|s| s.accepted_bytes)
        .unwrap_or(0);
    assert!(
        phase1_verified_bytes >= 32 * 1024,
        "expected >= 1 verified piece before pause, got {phase1_verified_bytes}"
    );
    let phase1_served = served.lock().unwrap().clone();
    assert!(
        phase1_served.contains(&0),
        "expected piece 0 downloaded in phase 1"
    );
    served.lock().unwrap().clear();

    // --- Phase 2: Fresh TorrentEngine + fresh LocalFsStore -> Resume & Complete ---
    let engine2 = TorrentEngine::new(TorrentEngineConfig {
        sequential: true,
        pipeline_depth: 8,
        ..test_engine_config()
    });
    let (host2, _tx2, _snaps2) = TestHost::new(source.clone(), None);
    let store2: Arc<dyn Store> = Arc::new(LocalFsStore::new());
    let task2 = TaskDescriptor {
        id: task_id,
        source,
        credential_ref: None,
        destination: dest.clone(),
        engine_hint: None,
        selection: selection.clone(),
        priority: 0,
        max_connections: Some(4),
        speed_limit_bps: None,
    };

    let prepared2 = engine2
        .probe(
            &task2,
            Context {
                epoch: 2,
                scratch,
                host: host2,
                store: store2,
            },
        )
        .await
        .expect("probe phase 2");
    let exit2 = prepared2
        .session
        .run(selection)
        .await
        .expect("run phase 2");
    assert_eq!(exit2, Exit::Completed);

    let phase2_served = served.lock().unwrap().clone();
    // Piece 0 was durable before pause -> MUST NOT be re-downloaded in Phase 2!
    assert!(
        !phase2_served.contains(&0),
        "piece 0 should have been skipped on resume, but phase2 served: {phase2_served:?}"
    );
    // Unselected File 1 pieces (2, 3, 4) MUST NEVER have been requested in Phase 1 OR Phase 2!
    for &skipped_piece in &[2u32, 3, 4] {
        assert!(
            !phase1_served.contains(&skipped_piece) && !phase2_served.contains(&skipped_piece),
            "unselected piece {skipped_piece} must never be downloaded"
        );
    }

    // Selected files match SHA-256; unselected file was NEVER created on disk!
    assert_eq!(
        sha256_bytes(&std::fs::read(dest.join("keep/part0.bin")).unwrap()),
        sha256_bytes(&f0)
    );
    assert_eq!(
        sha256_bytes(&std::fs::read(dest.join("keep/part2.bin")).unwrap()),
        sha256_bytes(&f2)
    );
    assert!(
        !dest.join("skip/huge_unselected.bin").exists(),
        "unselected file must not exist on disk"
    );

    let stats = engine2.latest_stats(task_id).expect("stats");
    assert_eq!(stats.files.len(), 3);
    assert!(stats.files[0].selected);
    assert!(!stats.files[1].selected);
    assert!(stats.files[2].selected);

    seeder_handle.abort();
    tracker_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_path_traversal_malicious_torrent_rejected() {
    let dir = temp_test_dir("path-traversal");
    let malicious_cases: &[(&str, &[&str])] = &[
        ("okroot", &["..", "evil.exe"]),
        ("okroot", &["sub", "..", "..", "escape.dll"]),
        ("okroot", &["C:", "Windows", "System32", "pwn.dll"]),
        ("okroot", &["CON"]),
        ("okroot", &["sub", "nul.txt"]),
        ("okroot", &["sub", "bad\0null.bin"]),
        ("okroot", &["sub", "file.txt:Zone.Identifier"]),
        ("../evilroot", &["file.txt"]),
    ];

    let engine = TorrentEngine::new(test_engine_config());

    for (idx, (root_name, path_parts)) in malicious_cases.iter().enumerate() {
        let data = b"malicious payload".to_vec();
        let pieces = Sha1::digest(&data).to_vec();

        let mut fdict = BTreeMap::new();
        fdict.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
        fdict.insert(
            b"path".to_vec(),
            BencodeValue::List(
                path_parts
                    .iter()
                    .map(|p| BencodeValue::str_bytes(p))
                    .collect(),
            ),
        );

        let mut info = BTreeMap::new();
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![BencodeValue::Dict(fdict)]),
        );
        info.insert(b"name".to_vec(), BencodeValue::str_bytes(root_name));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::str_bytes("http://127.0.0.1:6969/announce"),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = encode(&BencodeValue::Dict(root));

        // 1. Direct metainfo parser MUST reject.
        assert!(
            TorrentMeta::from_torrent_bytes(&raw).is_err(),
            "case {idx} ({root_name:?}, {path_parts:?}) must be rejected"
        );

        // 2. TorrentEngine::probe MUST fail with TORRENT_UNSAFE_PATH.
        let bad_path = dir.join(format!("bad_{idx}.torrent"));
        std::fs::write(&bad_path, &raw).unwrap();
        let source = TaskSource::Local(bad_path);
        let (host, _tx, _snaps) = TestHost::new(source.clone(), None);
        let task = TaskDescriptor {
            id: [idx as u8; 16],
            source,
            credential_ref: None,
            destination: dir.join(format!("out_{idx}")),
            engine_hint: None,
            selection: Vec::new(),
            priority: 0,
            max_connections: None,
            speed_limit_bps: None,
        };
        let err = engine
            .probe(
                &task,
                Context {
                    epoch: 1,
                    scratch: dir.join("scratch"),
                    host,
                    store: Arc::new(LocalFsStore::new()),
                },
            )
            .await
            .err()
            .expect("probe must reject unsafe path");
        assert_eq!(err.code, "TORRENT_UNSAFE_PATH", "case {idx} error: {err}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_magnet_multi_chunk_bep9_and_rate_limit() {
    let dir = temp_test_dir("magnet-multichunk");
    let dest = dir.join("big_meta.bin");
    let scratch = dir.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();

    // 900 pieces of 16 KiB would be huge; instead build a multi-file torrent with 600 small files
    // so `raw_info` exceeds 16 KiB (`METADATA_PIECE_SIZE`) and spans 2+ BEP-9 metadata pieces!
    let mut files_spec: Vec<(Vec<String>, Vec<u8>)> = Vec::new();
    for i in 0..450 {
        let name = format!("file_{i:04}_with_longer_padding_name_for_metadata.dat");
        files_spec.push((vec!["dir".to_string(), name], vec![(i % 251) as u8; 128]));
    }
    let mut concat = Vec::new();
    let mut bencode_files = Vec::new();
    for (parts, data) in &files_spec {
        concat.extend_from_slice(data);
        let mut fdict = BTreeMap::new();
        fdict.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
        fdict.insert(
            b"path".to_vec(),
            BencodeValue::List(parts.iter().map(|p| BencodeValue::str_bytes(p)).collect()),
        );
        bencode_files.push(BencodeValue::Dict(fdict));
    }
    let piece_len = 16 * 1024u64;
    let mut pieces = Vec::new();
    for chunk in concat.chunks(piece_len as usize) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }
    let mut info = BTreeMap::new();
    info.insert(b"files".to_vec(), BencodeValue::List(bencode_files));
    info.insert(b"name".to_vec(), BencodeValue::str_bytes("many_files"));
    info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_len as i64));
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::str_bytes("http://127.0.0.1:1/announce"),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    let meta = TorrentMeta::from_torrent_bytes(&encode(&BencodeValue::Dict(root))).unwrap();
    assert!(
        meta.raw_info.len() > METADATA_PIECE_SIZE,
        "expected raw_info ({}) > 16 KiB to exercise multi-piece BEP-9",
        meta.raw_info.len()
    );

    let (seeder_addr, seeder_handle) = start_mock_seeder(MockSeederOpts {
        peer_id: *b"-TS0006-MULTIMETA001",
        meta: Arc::new(meta.clone()),
        payload: Arc::new(concat),
        corrupt_pieces: HashSet::new(),
        block_delay: Duration::ZERO,
        served_pieces: Arc::new(Mutex::new(Vec::new())),
    })
    .await;

    let (tracker_url, tracker_handle) = start_mock_http_tracker(vec![seeder_addr]).await;
    let encoded_tracker = pdm_torrent::tracker::percent_encode_bytes(tracker_url.as_bytes());
    let magnet_uri = format!(
        "magnet:?xt=urn:btih:{}&dn=ManyFiles&tr={encoded_tracker}",
        meta.info_hash_hex()
    );

    // Select just files 0 and 449 with a 2 MiB/s token bucket rate limit.
    let selection = vec!["file:0".to_string(), "file:449".to_string()];
    let engine = TorrentEngine::new(test_engine_config());
    let source = TaskSource::Uri(magnet_uri);
    let (host, _tx, _snaps) = TestHost::new(source.clone(), Some(2 * 1024 * 1024));
    let task = TaskDescriptor {
        id: [0x50; 16],
        source,
        credential_ref: None,
        destination: dest.clone(),
        engine_hint: None,
        selection: selection.clone(),
        priority: 0,
        max_connections: Some(4),
        speed_limit_bps: Some(2 * 1024 * 1024),
    };

    let prepared = engine
        .probe(
            &task,
            Context {
                epoch: 1,
                scratch,
                host,
                store: Arc::new(LocalFsStore::new()),
            },
        )
        .await
        .expect("probe multi-chunk magnet");
    let exit = prepared.session.run(selection).await.expect("run");
    assert_eq!(exit, Exit::Completed);

    let f0_path = dest.join("dir").join(&files_spec[0].0[1]);
    let f449_path = dest.join("dir").join(&files_spec[449].0[1]);
    assert_eq!(std::fs::read(&f0_path).unwrap(), files_spec[0].1);
    assert_eq!(std::fs::read(&f449_path).unwrap(), files_spec[449].1);
    assert!(
        !dest.join("dir").join(&files_spec[200].0[1]).exists(),
        "unselected interior file must not be created"
    );

    seeder_handle.abort();
    tracker_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn eight_dead_peers_then_ninth_seeder_and_collision_safe_publish() {
    let dir = temp_test_dir("rotation");
    let target = dir.join("data.bin");
    std::fs::write(&target, b"user file").unwrap();
    let data = deterministic_payload(8, 49152);
    let (_, meta) = build_single_file_torrent("data.bin", &data, 16384, "http://127.0.0.1:1");
    let (seeder, job) = start_mock_seeder(MockSeederOpts {
        peer_id: [42; 20], meta: Arc::new(meta), payload: Arc::new(data.clone()),
        corrupt_pieces: HashSet::new(), block_delay: Duration::ZERO, served_pieces: Default::default(),
    }).await;
    let mut peers = Vec::new();
    let mut dead = Vec::new();
    for _ in 0..8 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        peers.push(listener.local_addr().unwrap());
        dead.push(tokio::spawn(async move { drop(listener.accept().await.unwrap()); }));
    }
    peers.push(seeder);
    let (url, tracker) = start_mock_http_tracker(peers).await;
    let (raw, _) = build_single_file_torrent("data.bin", &data, 16384, &url);
    let path = dir.join("data.torrent");
    std::fs::write(&path, raw).unwrap();
    let source = TaskSource::Local(path);
    let (host, _tx, _) = TestHost::new(source.clone(), None);
    let engine = TorrentEngine::new(TorrentEngineConfig {max_peers_per_torrent: 8, ..test_engine_config()});
    let task = TaskDescriptor {id: [51;16], source, destination: target.clone(), priority: 0,
        credential_ref: None, engine_hint: None, selection: vec![], max_connections: Some(1), speed_limit_bps: None};
    let store = Arc::new(LocalFsStore::new());
    let prep = engine.probe(&task, Context {epoch: 11, scratch: dir.clone(), host, store: store.clone()}).await.unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(3), prep.session.run(vec![])).await.unwrap().unwrap();
    assert_eq!(exit, Exit::Completed);
    for j in dead { j.await.unwrap(); }
    assert_eq!(std::fs::read(target).unwrap(), b"user file");
    assert_eq!(std::fs::read(dir.join("data (1).bin")).unwrap(), data);
    assert_eq!(store.owned_paths(true)[0].path, dir.join("data (1).bin"));
    let stats = engine.progress_stats(task.id, false).unwrap();
    assert_eq!(stats.discovered_peers, 9);
    assert_eq!(stats.handshaked_peers, 1);
    assert_eq!(stats.known_availability_pct, 100);
    assert!(stats.files.is_empty());
    assert_eq!(stats.trackers_ok, 1);
    job.abort(); tracker.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn tracker_results_stream_past_sixteen_without_waiting_for_udp() {
    use pdm_torrent::{TrackerClient, TrackerEvent, AnnounceRequest};
    let stalled = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut trackers = vec![format!("udp://{}/announce", stalled.local_addr().unwrap())];
    trackers.extend((0..15).map(|i| format!("invalid://tracker-{i}")));
    let (good, job) = start_mock_http_tracker(vec!["127.0.0.1:9001".parse().unwrap()]).await;
    trackers.push(good);
    let req = AnnounceRequest { info_hash: [1;20], peer_id: [2;20], port: 6881, uploaded:0,
        downloaded: 0, left: 1, event:TrackerEvent::Started, numwant:60 };
    let mut batch = TrackerClient::default().announce_all(&trackers, &req);
    let first = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Ok(resp) = batch.next().await.unwrap().1 { break resp; }
        }
    }).await.unwrap();
    assert_eq!(first.peers[0].port(), 9001);
    job.abort();
}
