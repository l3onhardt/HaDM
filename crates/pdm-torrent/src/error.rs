use pdm_core::Fault;
use thiserror::Error;

/// Structured errors produced by `pdm-torrent`.
#[derive(Debug, Error)]
pub enum TorrentError {
    #[error("invalid bencode: {0}")]
    InvalidBencode(String),

    #[error("invalid magnet URI: {0}")]
    InvalidMagnet(String),

    #[error("invalid torrent metainfo: {0}")]
    InvalidMetainfo(String),

    #[error("unsafe torrent path rejected: {0}")]
    UnsafePath(String),

    #[error("tracker request failed: {0}")]
    Tracker(String),

    #[error("peer protocol error: {0}")]
    PeerProtocol(String),

    #[error("metadata resolution failed: {0}")]
    Metadata(String),

    #[error("piece hash verification failed for piece {0}")]
    PieceHashMismatch(u32),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<TorrentError> for Fault {
    fn from(err: TorrentError) -> Self {
        match err {
            TorrentError::InvalidBencode(msg) => {
                Fault::new("TORRENT_INVALID_BENCODE", msg, false)
            }
            TorrentError::InvalidMagnet(msg) => {
                Fault::new("TORRENT_INVALID_MAGNET", msg, false)
            }
            TorrentError::InvalidMetainfo(msg) => {
                Fault::new("TORRENT_INVALID_METAINFO", msg, false)
            }
            TorrentError::UnsafePath(msg) => Fault::new("TORRENT_UNSAFE_PATH", msg, false),
            TorrentError::Tracker(msg) => Fault::new("TORRENT_TRACKER_ERROR", msg, true),
            TorrentError::PeerProtocol(msg) => Fault::new("TORRENT_PEER_ERROR", msg, true),
            TorrentError::Metadata(msg) => Fault::new("TORRENT_METADATA_ERROR", msg, true),
            TorrentError::PieceHashMismatch(idx) => Fault::new(
                "TORRENT_HASH_MISMATCH",
                format!("SHA-1 mismatch on piece {idx}"),
                true,
            ),
            TorrentError::Storage(msg) => Fault::storage_error(msg, true),
            TorrentError::Io(e) => Fault::new("TORRENT_IO_ERROR", e.to_string(), true),
        }
    }
}
