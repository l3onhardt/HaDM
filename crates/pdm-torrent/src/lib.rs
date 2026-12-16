//! Phase 4 Pure-Rust BitTorrent & Magnet (`magnet:?` + `.torrent`) protocol engine for PDM.
//!
//! Implements BEP-3 (Bencode, HTTP/HTTPS trackers, Peer Wire), BEP-5 (Lightweight UDP DHT
//! `get_peers` honoring BEP-27 `private`), BEP-9 (`ut_metadata` magnet info resolution),
//! BEP-10 (Extension Protocol), BEP-11 (`ut_pex` peer exchange), and BEP-15 (UDP Trackers),
//! exposing `TorrentEngine` implementing `pdm_core::ProtocolEngine`.

pub mod bencode;
pub mod dht;
pub mod engine;
pub mod error;
pub mod magnet;
pub mod metainfo;
pub mod peer;
pub mod storage;
pub mod tracker;

pub use bencode::{BencodeValue, decode as bencode_decode, encode as bencode_encode};
pub use dht::{DEFAULT_DHT_BOOTSTRAP_NODES, DhtConfig, PexUpdate, dht_get_peers, parse_ut_pex};
pub use engine::{TorrentEngine, TorrentEngineConfig, TorrentProbeInfo};
pub use error::TorrentError;
pub use magnet::{MagnetLink, is_magnet_uri, parse_magnet};
pub use metainfo::{MetaFile, TorrentMeta, sanitize_path_component};
pub use peer::{
    BLOCK_SIZE, ExtendedHandshake, Handshake, MetadataMessage, PeerBitfield, PeerMessage,
    fetch_metadata_from_peer, generate_peer_id,
};
pub use storage::{LocalFsSink, LocalFsStore};
pub use tracker::{
    AnnounceRequest, AnnounceResponse, TrackerClient, TrackerEvent, parse_compact_peers_v4,
    parse_compact_peers_v6,
};
