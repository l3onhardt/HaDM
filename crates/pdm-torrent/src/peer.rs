//! BEP-3 Peer Wire Protocol, BEP-10 Extension Protocol, BEP-9 `ut_metadata`, and BEP-3 bitfields.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use rand::Rng;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout};

use crate::bencode::{BencodeValue, decode, decode_prefix, encode};
use crate::error::TorrentError;

/// BEP-3 protocol identifier string.
pub const PROTOCOL_STRING: &[u8; 19] = b"BitTorrent protocol";
/// Total length of a BEP-3 handshake packet.
pub const HANDSHAKE_LEN: usize = 68;
/// Standard 16 KiB block request size.
pub const BLOCK_SIZE: u32 = 16 * 1024;
/// Maximum allowed wire message payload length (2 MiB safety cap).
pub const MAX_WIRE_MESSAGE_LEN: usize = 2 * 1024 * 1024;
/// BEP-9 metadata piece size (fixed 16 KiB).
pub const METADATA_PIECE_SIZE: usize = 16 * 1024;
/// Maximum accepted BEP-9 `metadata_size` (16 MiB OOM guard).
pub const MAX_METADATA_SIZE: usize = 16 * 1024 * 1024;

/// Local BEP-10 extension ID advertised for `ut_metadata` (BEP-9).
pub const LOCAL_EXT_ID_METADATA: u8 = 1;
/// Local BEP-10 extension ID advertised for `ut_pex` (BEP-11).
pub const LOCAL_EXT_ID_PEX: u8 = 2;

/// Generates an Azureus-style 20-byte PDM peer ID (`-PD0100-<12 random ASCII chars>`).
pub fn generate_peer_id() -> [u8; 20] {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut id = [0u8; 20];
    id[..8].copy_from_slice(b"-PD0100-");
    let mut rng = rand::rng();
    for slot in &mut id[8..] {
        let idx = rng.random_range(0..ALPHABET.len());
        *slot = ALPHABET[idx];
    }
    id
}

/// BEP-3 68-byte peer wire handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handshake {
    pub reserved: [u8; 8],
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
}

impl Handshake {
    /// Creates a PDM handshake advertising BEP-10 extension support (`reserved[5] |= 0x10`).
    pub fn new(info_hash: [u8; 20], peer_id: [u8; 20]) -> Self {
        let mut reserved = [0u8; 8];
        reserved[5] |= 0x10; // BEP-10 Extension Protocol
        Self {
            reserved,
            info_hash,
            peer_id,
        }
    }

    pub fn supports_extensions(&self) -> bool {
        (self.reserved[5] & 0x10) != 0
    }

    pub fn encode(&self) -> [u8; HANDSHAKE_LEN] {
        let mut buf = [0u8; HANDSHAKE_LEN];
        buf[0] = PROTOCOL_STRING.len() as u8;
        buf[1..20].copy_from_slice(PROTOCOL_STRING);
        buf[20..28].copy_from_slice(&self.reserved);
        buf[28..48].copy_from_slice(&self.info_hash);
        buf[48..68].copy_from_slice(&self.peer_id);
        buf
    }

    pub fn decode(buf: &[u8; HANDSHAKE_LEN]) -> Result<Self, TorrentError> {
        if buf[0] as usize != PROTOCOL_STRING.len() || &buf[1..20] != PROTOCOL_STRING {
            return Err(TorrentError::PeerProtocol(
                "invalid BitTorrent protocol handshake header".to_string(),
            ));
        }
        let mut reserved = [0u8; 8];
        let mut info_hash = [0u8; 20];
        let mut peer_id = [0u8; 20];
        reserved.copy_from_slice(&buf[20..28]);
        info_hash.copy_from_slice(&buf[28..48]);
        peer_id.copy_from_slice(&buf[48..68]);
        Ok(Self {
            reserved,
            info_hash,
            peer_id,
        })
    }
}

/// Performs an outbound BEP-3 handshake (sends ours, reads & validates remote `info_hash`).
pub async fn perform_outbound_handshake<S>(
    stream: &mut S,
    info_hash: [u8; 20],
    peer_id: [u8; 20],
) -> Result<Handshake, TorrentError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let ours = Handshake::new(info_hash, peer_id);
    stream.write_all(&ours.encode()).await?;
    stream.flush().await?;

    let mut raw = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut raw).await?;
    let remote = Handshake::decode(&raw)?;
    if remote.info_hash != info_hash {
        return Err(TorrentError::PeerProtocol(
            "peer handshake info_hash mismatch".to_string(),
        ));
    }
    if remote.peer_id == peer_id {
        return Err(TorrentError::PeerProtocol(
            "connected to self peer_id".to_string(),
        ));
    }
    Ok(remote)
}

/// Performs an inbound BEP-3 handshake (reads remote, validates `info_hash`, sends ours).
pub async fn perform_inbound_handshake<S>(
    stream: &mut S,
    expected_info_hash: [u8; 20],
    peer_id: [u8; 20],
) -> Result<Handshake, TorrentError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut raw = [0u8; HANDSHAKE_LEN];
    stream.read_exact(&mut raw).await?;
    let remote = Handshake::decode(&raw)?;
    if remote.info_hash != expected_info_hash {
        return Err(TorrentError::PeerProtocol(
            "inbound handshake info_hash mismatch".to_string(),
        ));
    }
    let ours = Handshake::new(expected_info_hash, peer_id);
    stream.write_all(&ours.encode()).await?;
    stream.flush().await?;
    Ok(remote)
}

/// BEP-3 + BEP-10 peer wire messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerMessage {
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(u32),
    Bitfield(Vec<u8>),
    Request { index: u32, begin: u32, length: u32 },
    Piece { index: u32, begin: u32, block: Vec<u8> },
    Cancel { index: u32, begin: u32, length: u32 },
    Extended { ext_id: u8, payload: Vec<u8> },
}

/// Writes one length-prefixed BEP-3/BEP-10 message to `writer`.
pub async fn write_message<W>(writer: &mut W, msg: &PeerMessage) -> Result<(), TorrentError>
where
    W: AsyncWrite + Unpin,
{
    match msg {
        PeerMessage::KeepAlive => {
            writer.write_all(&0u32.to_be_bytes()).await?;
        }
        PeerMessage::Choke => {
            writer.write_all(&[0, 0, 0, 1, 0]).await?;
        }
        PeerMessage::Unchoke => {
            writer.write_all(&[0, 0, 0, 1, 1]).await?;
        }
        PeerMessage::Interested => {
            writer.write_all(&[0, 0, 0, 1, 2]).await?;
        }
        PeerMessage::NotInterested => {
            writer.write_all(&[0, 0, 0, 1, 3]).await?;
        }
        PeerMessage::Have(index) => {
            let mut buf = [0u8; 9];
            buf[0..4].copy_from_slice(&5u32.to_be_bytes());
            buf[4] = 4;
            buf[5..9].copy_from_slice(&index.to_be_bytes());
            writer.write_all(&buf).await?;
        }
        PeerMessage::Bitfield(bits) => {
            let len = u32::try_from(1 + bits.len())
                .map_err(|_| TorrentError::PeerProtocol("bitfield too large".to_string()))?;
            writer.write_all(&len.to_be_bytes()).await?;
            writer.write_all(&[5]).await?;
            writer.write_all(bits).await?;
        }
        PeerMessage::Request {
            index,
            begin,
            length,
        } => {
            let mut buf = [0u8; 17];
            buf[0..4].copy_from_slice(&13u32.to_be_bytes());
            buf[4] = 6;
            buf[5..9].copy_from_slice(&index.to_be_bytes());
            buf[9..13].copy_from_slice(&begin.to_be_bytes());
            buf[13..17].copy_from_slice(&length.to_be_bytes());
            writer.write_all(&buf).await?;
        }
        PeerMessage::Piece {
            index,
            begin,
            block,
        } => {
            let len = u32::try_from(9 + block.len())
                .map_err(|_| TorrentError::PeerProtocol("piece block too large".to_string()))?;
            let mut hdr = [0u8; 13];
            hdr[0..4].copy_from_slice(&len.to_be_bytes());
            hdr[4] = 7;
            hdr[5..9].copy_from_slice(&index.to_be_bytes());
            hdr[9..13].copy_from_slice(&begin.to_be_bytes());
            writer.write_all(&hdr).await?;
            writer.write_all(block).await?;
        }
        PeerMessage::Cancel {
            index,
            begin,
            length,
        } => {
            let mut buf = [0u8; 17];
            buf[0..4].copy_from_slice(&13u32.to_be_bytes());
            buf[4] = 8;
            buf[5..9].copy_from_slice(&index.to_be_bytes());
            buf[9..13].copy_from_slice(&begin.to_be_bytes());
            buf[13..17].copy_from_slice(&length.to_be_bytes());
            writer.write_all(&buf).await?;
        }
        PeerMessage::Extended { ext_id, payload } => {
            let len = u32::try_from(2 + payload.len())
                .map_err(|_| TorrentError::PeerProtocol("extended payload too large".to_string()))?;
            let mut hdr = [0u8; 6];
            hdr[0..4].copy_from_slice(&len.to_be_bytes());
            hdr[4] = 20;
            hdr[5] = *ext_id;
            writer.write_all(&hdr).await?;
            writer.write_all(payload).await?;
        }
    }
    writer.flush().await?;
    Ok(())
}

/// Reads one length-prefixed BEP-3/BEP-10 message from `reader`.
pub async fn read_message<R>(reader: &mut R) -> Result<PeerMessage, TorrentError>
where
    R: AsyncRead + Unpin,
{
    PeerFrameReader::default().next(reader).await
}

/// The cursor, header and payload outlive a cancelled select branch. Never read past a frame.
#[derive(Default)]
pub struct PeerFrameReader {
    header: [u8; 4],
    payload: Vec<u8>,
    filled: usize,
}

impl PeerFrameReader {
    pub async fn next<R: AsyncRead + Unpin>(&mut self, reader: &mut R) -> Result<PeerMessage, TorrentError> {
        loop {
            let buf = if self.filled < 4 {
                &mut self.header[self.filled..]
            } else {
                let size = u32::from_be_bytes(self.header) as usize;
                if size > MAX_WIRE_MESSAGE_LEN {
                    return Err(TorrentError::PeerProtocol(format!("oversized message: {size}")));
                }
                self.payload.resize(size, 0);
                if self.filled == size + 4 {
                    self.filled = 0;
                    return decode_message(&self.payload);
                }
                &mut self.payload[self.filled-4..]
            };
            let n = reader.read(buf).await?;
            if n == 0 { return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into()); }
            self.filled += n;
        }
    }
}

fn decode_message(payload: &[u8]) -> Result<PeerMessage, TorrentError> {
    if payload.is_empty() { return Ok(PeerMessage::KeepAlive); }
    let id = payload[0];
    let body = &payload[1..];

    match id {
        0 => Ok(PeerMessage::Choke),
        1 => Ok(PeerMessage::Unchoke),
        2 => Ok(PeerMessage::Interested),
        3 => Ok(PeerMessage::NotInterested),
        4 => {
            if body.len() != 4 {
                return Err(TorrentError::PeerProtocol(
                    "invalid Have message length".to_string(),
                ));
            }
            Ok(PeerMessage::Have(u32::from_be_bytes(
                body.try_into().unwrap(),
            )))
        }
        5 => Ok(PeerMessage::Bitfield(body.to_vec())),
        6 => {
            if body.len() != 12 {
                return Err(TorrentError::PeerProtocol(
                    "invalid Request message length".to_string(),
                ));
            }
            Ok(PeerMessage::Request {
                index: u32::from_be_bytes(body[0..4].try_into().unwrap()),
                begin: u32::from_be_bytes(body[4..8].try_into().unwrap()),
                length: u32::from_be_bytes(body[8..12].try_into().unwrap()),
            })
        }
        7 => {
            if body.len() < 8 {
                return Err(TorrentError::PeerProtocol(
                    "invalid Piece message length".to_string(),
                ));
            }
            Ok(PeerMessage::Piece {
                index: u32::from_be_bytes(body[0..4].try_into().unwrap()),
                begin: u32::from_be_bytes(body[4..8].try_into().unwrap()),
                block: body[8..].to_vec(),
            })
        }
        8 => {
            if body.len() != 12 {
                return Err(TorrentError::PeerProtocol(
                    "invalid Cancel message length".to_string(),
                ));
            }
            Ok(PeerMessage::Cancel {
                index: u32::from_be_bytes(body[0..4].try_into().unwrap()),
                begin: u32::from_be_bytes(body[4..8].try_into().unwrap()),
                length: u32::from_be_bytes(body[8..12].try_into().unwrap()),
            })
        }
        20 => {
            if body.is_empty() {
                return Err(TorrentError::PeerProtocol(
                    "empty BEP-10 extended message".to_string(),
                ));
            }
            Ok(PeerMessage::Extended {
                ext_id: body[0],
                payload: body[1..].to_vec(),
            })
        }
        // Unknown/optional messages (e.g. BEP-5 Port=9, BEP-6 Fast=13..17): treat as KeepAlive.
        _ => Ok(PeerMessage::KeepAlive),
    }
}

/// BEP-3 MSB-first piece availability bitfield (`bit 7 - (i % 8)` of byte `i / 8`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerBitfield {
    piece_count: usize,
    bytes: Vec<u8>,
}

impl PeerBitfield {
    pub fn new_empty(piece_count: usize) -> Self {
        Self {
            piece_count,
            bytes: vec![0u8; piece_count.div_ceil(8)],
        }
    }

    pub fn new_full(piece_count: usize) -> Self {
        let mut bf = Self::new_empty(piece_count);
        for i in 0..piece_count {
            bf.set(i);
        }
        bf
    }

    pub fn from_wire(piece_count: usize, raw: Vec<u8>) -> Self {
        let expected_len = piece_count.div_ceil(8);
        let mut bytes = vec![0u8; expected_len];
        let copy_len = raw.len().min(expected_len);
        bytes[..copy_len].copy_from_slice(&raw[..copy_len]);
        // Mask out trailing spare bits beyond `piece_count`.
        let rem = piece_count % 8;
        if rem != 0 && !bytes.is_empty() {
            let mask = 0xFFu8 << (8 - rem);
            let last = bytes.len() - 1;
            bytes[last] &= mask;
        }
        Self { piece_count, bytes }
    }

    pub fn as_wire_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn has(&self, index: usize) -> bool {
        if index >= self.piece_count {
            return false;
        }
        let byte_idx = index / 8;
        let bit_mask = 0x80u8 >> (index % 8);
        (self.bytes[byte_idx] & bit_mask) != 0
    }

    pub fn set(&mut self, index: usize) {
        if index >= self.piece_count {
            return;
        }
        let byte_idx = index / 8;
        let bit_mask = 0x80u8 >> (index % 8);
        self.bytes[byte_idx] |= bit_mask;
    }

    pub fn count_have(&self) -> usize {
        self.bytes.iter().map(|b| b.count_ones() as usize).sum()
    }

    pub fn is_seed(&self) -> bool {
        self.piece_count > 0 && self.count_have() >= self.piece_count
    }
}

/// Parsed BEP-10 extended handshake (`ext_id == 0`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtendedHandshake {
    pub ut_metadata: Option<u8>,
    pub ut_pex: Option<u8>,
    pub metadata_size: Option<usize>,
    pub client: Option<String>,
    pub reqq: Option<u32>,
}

/// Encodes our BEP-10 extended handshake payload.
pub fn encode_extended_handshake(metadata_size: Option<usize>, allow_pex: bool) -> Vec<u8> {
    let mut m = BTreeMap::new();
    m.insert(
        b"ut_metadata".to_vec(),
        BencodeValue::Int(i64::from(LOCAL_EXT_ID_METADATA)),
    );
    if allow_pex {
        m.insert(
            b"ut_pex".to_vec(),
            BencodeValue::Int(i64::from(LOCAL_EXT_ID_PEX)),
        );
    }

    let mut root = BTreeMap::new();
    root.insert(b"m".to_vec(), BencodeValue::Dict(m));
    root.insert(b"v".to_vec(), BencodeValue::str_bytes("PDM 0.1.0"));
    root.insert(b"reqq".to_vec(), BencodeValue::Int(250));
    if let Some(sz) = metadata_size {
        root.insert(b"metadata_size".to_vec(), BencodeValue::Int(sz as i64));
    }
    encode(&BencodeValue::Dict(root))
}

/// Parses a remote BEP-10 extended handshake dictionary.
pub fn parse_extended_handshake(payload: &[u8]) -> Result<ExtendedHandshake, TorrentError> {
    let val = decode(payload)?;
    let m = val.dict_get(b"m");
    let ut_metadata = m
        .and_then(|d| d.dict_get(b"ut_metadata"))
        .and_then(BencodeValue::as_u64)
        .and_then(|v| u8::try_from(v).ok())
        .filter(|&id| id > 0);
    let ut_pex = m
        .and_then(|d| d.dict_get(b"ut_pex"))
        .and_then(BencodeValue::as_u64)
        .and_then(|v| u8::try_from(v).ok())
        .filter(|&id| id > 0);
    let metadata_size = val
        .dict_get(b"metadata_size")
        .and_then(BencodeValue::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&sz| sz > 0 && sz <= MAX_METADATA_SIZE);
    let client = val
        .dict_get(b"v")
        .and_then(BencodeValue::as_str)
        .map(ToOwned::to_owned);
    let reqq = val
        .dict_get(b"reqq")
        .and_then(BencodeValue::as_u64)
        .and_then(|v| u32::try_from(v).ok());

    Ok(ExtendedHandshake {
        ut_metadata,
        ut_pex,
        metadata_size,
        client,
        reqq,
    })
}

/// BEP-9 `ut_metadata` message variants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetadataMessage {
    Request {
        piece: u32,
    },
    Data {
        piece: u32,
        total_size: usize,
        data: Vec<u8>,
    },
    Reject {
        piece: u32,
    },
}

/// Encodes a BEP-9 `ut_metadata` message payload.
pub fn encode_metadata_message(msg: &MetadataMessage) -> Vec<u8> {
    match msg {
        MetadataMessage::Request { piece } => {
            let mut d = BTreeMap::new();
            d.insert(b"msg_type".to_vec(), BencodeValue::Int(0));
            d.insert(b"piece".to_vec(), BencodeValue::Int(i64::from(*piece)));
            encode(&BencodeValue::Dict(d))
        }
        MetadataMessage::Data {
            piece,
            total_size,
            data,
        } => {
            let mut d = BTreeMap::new();
            d.insert(b"msg_type".to_vec(), BencodeValue::Int(1));
            d.insert(b"piece".to_vec(), BencodeValue::Int(i64::from(*piece)));
            d.insert(b"total_size".to_vec(), BencodeValue::Int(*total_size as i64));
            let mut out = encode(&BencodeValue::Dict(d));
            out.extend_from_slice(data);
            out
        }
        MetadataMessage::Reject { piece } => {
            let mut d = BTreeMap::new();
            d.insert(b"msg_type".to_vec(), BencodeValue::Int(2));
            d.insert(b"piece".to_vec(), BencodeValue::Int(i64::from(*piece)));
            encode(&BencodeValue::Dict(d))
        }
    }
}

/// Decodes a BEP-9 `ut_metadata` message payload (handling raw metadata bytes after the bencoded dict).
pub fn parse_metadata_message(payload: &[u8]) -> Result<MetadataMessage, TorrentError> {
    let (header, consumed) = decode_prefix(payload)?;
    let msg_type = header
        .dict_get(b"msg_type")
        .and_then(BencodeValue::as_int)
        .ok_or_else(|| TorrentError::Metadata("ut_metadata missing msg_type".to_string()))?;
    let piece = header
        .dict_get(b"piece")
        .and_then(BencodeValue::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| TorrentError::Metadata("ut_metadata missing piece".to_string()))?;

    match msg_type {
        0 => Ok(MetadataMessage::Request { piece }),
        1 => {
            let total_size = header
                .dict_get(b"total_size")
                .and_then(BencodeValue::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&sz| sz > 0 && sz <= MAX_METADATA_SIZE)
                .ok_or_else(|| {
                    TorrentError::Metadata("ut_metadata data missing valid total_size".to_string())
                })?;
            Ok(MetadataMessage::Data {
                piece,
                total_size,
                data: payload[consumed..].to_vec(),
            })
        }
        2 => Ok(MetadataMessage::Reject { piece }),
        other => Err(TorrentError::Metadata(format!(
            "unknown ut_metadata msg_type {other}"
        ))),
    }
}

/// Outcome of a BEP-9 metadata fetch from a single peer.
#[derive(Clone, Debug)]
pub struct FetchedMetadata {
    pub raw_info: Vec<u8>,
    pub discovered_peers: Vec<SocketAddr>,
}

/// Connects to `addr`, negotiates BEP-10 + BEP-9 `ut_metadata`, fetches all 16 KiB metadata
/// pieces, and verifies `SHA-1(raw_info) == info_hash`.
pub async fn fetch_metadata_from_peer(
    addr: SocketAddr,
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    total_timeout: Duration,
) -> Result<FetchedMetadata, TorrentError> {
    let deadline = Instant::now() + total_timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());

    let mut stream = timeout(remaining(), TcpStream::connect(addr))
        .await
        .map_err(|_| TorrentError::Metadata(format!("connect timeout to {addr}")))??;
    let _ = stream.set_nodelay(true);

    let remote_hs = timeout(
        remaining(),
        perform_outbound_handshake(&mut stream, info_hash, peer_id),
    )
    .await
    .map_err(|_| TorrentError::Metadata(format!("handshake timeout to {addr}")))??;

    if !remote_hs.supports_extensions() {
        return Err(TorrentError::Metadata(format!(
            "peer {addr} does not support BEP-10 extensions"
        )));
    }

    // Send our BEP-10 extended handshake.
    let ext_hs = PeerMessage::Extended {
        ext_id: 0,
        payload: encode_extended_handshake(None, false),
    };
    timeout(remaining(), write_message(&mut stream, &ext_hs))
        .await
        .map_err(|_| TorrentError::Metadata("extended handshake write timeout".to_string()))??;

    let mut metadata_size: Option<usize> = None;
    let mut pieces_received: Vec<Option<Vec<u8>>> = Vec::new();
    let mut requested = false;
    let discovered_peers = Vec::new();

    while Instant::now() < deadline {
        let msg = timeout(remaining(), read_message(&mut stream))
            .await
            .map_err(|_| TorrentError::Metadata("timed out reading BEP-9 metadata".to_string()))??;

        if let PeerMessage::Extended { ext_id, payload } = msg {
            if ext_id == 0 {
                let parsed = parse_extended_handshake(&payload)?;
                let remote_ut_metadata = parsed.ut_metadata;
                metadata_size = parsed.metadata_size;

                let Some(remote_meta_id) = remote_ut_metadata else {
                    return Err(TorrentError::Metadata(format!(
                        "peer {addr} does not advertise ut_metadata"
                    )));
                };
                let Some(sz) = metadata_size else {
                    return Err(TorrentError::Metadata(format!(
                        "peer {addr} did not advertise metadata_size"
                    )));
                };

                if !requested {
                    let count = sz.div_ceil(METADATA_PIECE_SIZE);
                    pieces_received = vec![None; count];
                    for idx in 0..count {
                        let req = PeerMessage::Extended {
                            ext_id: remote_meta_id,
                            payload: encode_metadata_message(&MetadataMessage::Request {
                                piece: idx as u32,
                            }),
                        };
                        timeout(remaining(), write_message(&mut stream, &req))
                            .await
                            .map_err(|_| {
                                TorrentError::Metadata("metadata request write timeout".to_string())
                            })??;
                    }
                    requested = true;
                }
            } else if ext_id == LOCAL_EXT_ID_METADATA {
                match parse_metadata_message(&payload)? {
                    MetadataMessage::Data {
                        piece,
                        total_size,
                        data,
                    } => {
                        let expected_total = metadata_size.unwrap_or(total_size);
                        if total_size != expected_total {
                            return Err(TorrentError::Metadata(
                                "inconsistent metadata total_size".to_string(),
                            ));
                        }
                        let idx = piece as usize;
                        if idx >= pieces_received.len() {
                            return Err(TorrentError::Metadata(format!(
                                "out-of-range metadata piece {piece}"
                            )));
                        }
                        let expected_piece_len = if idx + 1 == pieces_received.len() {
                            let rem = expected_total % METADATA_PIECE_SIZE;
                            if rem == 0 { METADATA_PIECE_SIZE } else { rem }
                        } else {
                            METADATA_PIECE_SIZE
                        };
                        if data.len() != expected_piece_len {
                            return Err(TorrentError::Metadata(format!(
                                "metadata piece {piece} length {} != expected {expected_piece_len}",
                                data.len()
                            )));
                        }
                        pieces_received[idx] = Some(data);

                        if pieces_received.iter().all(Option::is_some) {
                            let mut raw_info = Vec::with_capacity(expected_total);
                            for part in pieces_received.into_iter().flatten() {
                                raw_info.extend_from_slice(&part);
                            }
                            let digest: [u8; 20] = Sha1::digest(&raw_info).into();
                            if digest != info_hash {
                                return Err(TorrentError::Metadata(format!(
                                    "assembled BEP-9 metadata SHA-1 mismatch from {addr}"
                                )));
                            }
                            return Ok(FetchedMetadata {
                                raw_info,
                                discovered_peers,
                            });
                        }
                    }
                    MetadataMessage::Reject { piece } => {
                        return Err(TorrentError::Metadata(format!(
                            "peer {addr} rejected ut_metadata piece {piece}"
                        )));
                    }
                    MetadataMessage::Request { .. } => {}
                }
            }
        }
    }

    Err(TorrentError::Metadata(format!(
        "timed out assembling metadata from {addr}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fragmented_frames_survive_timer_and_broadcast_cancellation() {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let (mut tx, mut rx) = tokio::io::duplex(8192);
        let mut frames = PeerFrameReader::default();
        for chunk in [1, 16, 0] {
            let message = PeerMessage::Piece { index: 42, begin: 0, block: vec![0x55; 48] };
            let mut raw = Vec::new();
            write_message(&mut raw, &message).await.unwrap();
            let mut offset = 0;
            while offset < raw.len() {
                let size = if chunk == 0 { rng.random_range(1..=16) } else { chunk };
                let end = (offset + size).min(raw.len());
                tx.write_all(&raw[offset..end]).await.unwrap();
                offset = end;
                if offset < raw.len() {
                    tokio::select! {
                        biased;
                        msg = frames.next(&mut rx) => panic!("premature frame {msg:?}"),
                        _ = tokio::time::sleep(Duration::from_millis(1)) => {},
                        _ = tokio::task::yield_now(), if offset % 2 == 0 => {},
                    }
                }
            }
            write_message(&mut tx, &PeerMessage::KeepAlive).await.unwrap();
            write_message(&mut tx, &PeerMessage::Have(7)).await.unwrap();
            assert_eq!(frames.next(&mut rx).await.unwrap(), message);
            assert_eq!(frames.next(&mut rx).await.unwrap(), PeerMessage::KeepAlive);
            assert_eq!(frames.next(&mut rx).await.unwrap(), PeerMessage::Have(7));
        }
    }

    #[test]
    fn handshake_and_bitfield_roundtrip() {
        let info_hash = [0xAB; 20];
        let peer_id = generate_peer_id();
        assert_eq!(&peer_id[..8], b"-PD0100-");

        let hs = Handshake::new(info_hash, peer_id);
        assert!(hs.supports_extensions());
        let decoded = Handshake::decode(&hs.encode()).expect("decode");
        assert_eq!(decoded, hs);

        let mut bf = PeerBitfield::new_empty(10);
        bf.set(0);
        bf.set(7);
        bf.set(9);
        assert!(bf.has(0));
        assert!(bf.has(7));
        assert!(bf.has(9));
        assert!(!bf.has(1));
        assert!(!bf.has(8));
        assert!(!bf.is_seed());
        assert_eq!(bf.as_wire_bytes(), &[0b1000_0001, 0b0100_0000]);

        let full = PeerBitfield::new_full(10);
        assert!(full.is_seed());
        assert_eq!(full.count_have(), 10);
    }

    #[test]
    fn bep9_metadata_message_roundtrip() {
        let payload = encode_metadata_message(&MetadataMessage::Data {
            piece: 2,
            total_size: 40_000,
            data: b"RAW_BYTES_123".to_vec(),
        });
        let parsed = parse_metadata_message(&payload).expect("parse");
        assert_eq!(
            parsed,
            MetadataMessage::Data {
                piece: 2,
                total_size: 40_000,
                data: b"RAW_BYTES_123".to_vec(),
            }
        );
    }
}
