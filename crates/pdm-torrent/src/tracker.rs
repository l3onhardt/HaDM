//! BEP-3 HTTP/HTTPS and BEP-15 UDP tracker clients plus compact peer decoders.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use rand::Rng;
use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;
use url::Url;

use crate::bencode::{BencodeValue, decode};
use crate::error::TorrentError;

const BEP15_PROTOCOL_ID: u64 = 0x0417_2710_1980;
const BEP15_ACTION_CONNECT: u32 = 0;
const BEP15_ACTION_ANNOUNCE: u32 = 1;
const BEP15_ACTION_ERROR: u32 = 3;

/// BitTorrent tracker announce lifecycle event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrackerEvent {
    #[default]
    None,
    Started,
    Completed,
    Stopped,
}

impl TrackerEvent {
    fn as_http_str(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Started => Some("started"),
            Self::Completed => Some("completed"),
            Self::Stopped => Some("stopped"),
        }
    }

    fn as_udp_code(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Completed => 1,
            Self::Started => 2,
            Self::Stopped => 3,
        }
    }
}

/// Parameters sent in a tracker announce.
#[derive(Clone, Debug)]
pub struct AnnounceRequest {
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub event: TrackerEvent,
    pub numwant: u32,
}

/// Parsed response returned by an HTTP/HTTPS or UDP tracker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnounceResponse {
    pub interval_secs: u64,
    pub min_interval_secs: Option<u64>,
    pub complete: Option<u32>,
    pub incomplete: Option<u32>,
    pub peers: Vec<SocketAddr>,
    pub warning: Option<String>,
}

type TrackerResult = (String, Result<AnnounceResponse, TorrentError>);

pub struct TrackerBatch {
    client: TrackerClient,
    req: AnnounceRequest,
    pending: std::vec::IntoIter<String>,
    tasks: tokio::task::JoinSet<TrackerResult>,
}

impl TrackerBatch {
    fn fill(&mut self) {
        while self.tasks.len() < 16 {
            let Some(url) = self.pending.next() else { break; };
            let client = self.client.clone();
            let req = self.req.clone();
            self.tasks.spawn(async move {
                let result = client.announce(&url, &req).await;
                (url, result)
            });
        }
    }

    pub async fn next(&mut self) -> Option<TrackerResult> {
        while let Some(joined) = self.tasks.join_next().await {
            self.fill();
            if let Ok(result) = joined { return Some(result); }
        }
        None
    }
}

// Snapshot of ngosang/trackerslist trackers_best.txt. Never append to private metainfo.
pub const PUBLIC_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://open.tracker.cl:1337/announce",
    "udp://tracker.qu.ax:6969/announce",
    "udp://tracker-udp.gbitt.info:80/announce",
    "udp://tracker.bittor.pw:1337/announce",
    "udp://tracker2.dler.org:80/announce",
    "udp://explodie.org:6969/announce",
    "udp://tracker.t-rb.org:6969/announce",
    "https://tracker.aburaya.live:443/announce",
    "https://track3r.site:443/announce",
    "https://t1.hloli.org:443/announce",
];

/// Reusable BEP-3 HTTP/HTTPS + BEP-15 UDP tracker client.
#[derive(Clone, Debug)]
pub struct TrackerClient {
    http: reqwest::Client,
    http_timeout: Duration,
    udp_initial_timeout: Duration,
    udp_max_retries: usize,
}

impl Default for TrackerClient {
    fn default() -> Self {
        Self::new(Duration::from_secs(10))
    }
}

impl TrackerClient {
    pub fn new(timeout_dur: Duration) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("PDM/0.1.0")
            .timeout(timeout_dur)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            http_timeout: timeout_dur,
            udp_initial_timeout: Duration::from_secs(2),
            udp_max_retries: 2,
        }
    }

    pub fn with_udp_timeouts(mut self, initial: Duration, max_retries: usize) -> Self {
        self.udp_initial_timeout = initial;
        self.udp_max_retries = max_retries;
        self
    }

    /// Announces to a single `http://`, `https://`, or `udp://` tracker URL.
    pub async fn announce(
        &self,
        tracker_url: &str,
        req: &AnnounceRequest,
    ) -> Result<AnnounceResponse, TorrentError> {
        let trimmed = tracker_url.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            self.announce_http(trimmed, req).await
        } else if lower.starts_with("udp://") {
            self.announce_udp(trimmed, req).await
        } else {
            Err(TorrentError::Tracker(format!(
                "unsupported tracker scheme: {trimmed}"
            )))
        }
    }

    /// Dropping the stream aborts outstanding queries, including during pause and metadata resolution.
    pub fn announce_all(&self, trackers: &[String], req: &AnnounceRequest) -> TrackerBatch {
        let mut batch = TrackerBatch {
            client: self.clone(), req: req.clone(), pending: trackers.to_vec().into_iter(), tasks: Default::default(),
        };
        batch.fill();
        batch
    }

    /// BEP-3 HTTP/HTTPS tracker announce.
    pub async fn announce_http(
        &self,
        tracker_url: &str,
        req: &AnnounceRequest,
    ) -> Result<AnnounceResponse, TorrentError> {
        let full_url = build_http_announce_url(tracker_url, req);
        let resp = timeout(self.http_timeout, self.http.get(&full_url).send())
            .await
            .map_err(|_| TorrentError::Tracker(format!("HTTP tracker timeout: {tracker_url}")))?
            .map_err(|e| TorrentError::Tracker(format!("HTTP tracker request failed: {e}")))?;

        let status = resp.status();
        let body = timeout(self.http_timeout, resp.bytes())
            .await
            .map_err(|_| TorrentError::Tracker("HTTP tracker body timeout".to_string()))?
            .map_err(|e| TorrentError::Tracker(format!("HTTP tracker body read failed: {e}")))?;

        if !status.is_success() {
            return Err(TorrentError::Tracker(format!(
                "HTTP tracker returned status {status}"
            )));
        }

        parse_http_tracker_response(&body)
    }

    /// BEP-15 UDP tracker `connect` -> `announce` with transaction ID verification & backoff.
    pub async fn announce_udp(
        &self,
        tracker_url: &str,
        req: &AnnounceRequest,
    ) -> Result<AnnounceResponse, TorrentError> {
        let parsed = Url::parse(tracker_url)
            .map_err(|e| TorrentError::Tracker(format!("invalid UDP tracker URL: {e}")))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| TorrentError::Tracker("UDP tracker URL missing host".to_string()))?;
        let port = parsed.port().unwrap_or(80);

        let target = timeout(self.http_timeout, lookup_host((host, port)))
            .await
            .map_err(|_| TorrentError::Tracker(format!("DNS lookup timeout for {host}:{port}")))?
            .map_err(|e| TorrentError::Tracker(format!("DNS lookup failed for {host}:{port}: {e}")))?
            .next()
            .ok_or_else(|| {
                TorrentError::Tracker(format!("DNS lookup returned no addresses for {host}:{port}"))
            })?;

        let bind_addr: SocketAddr = match target {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let socket = UdpSocket::bind(bind_addr).await?;
        socket.connect(target).await?;

        // Step 1: BEP-15 connect handshake.
        let conn_id = self.udp_connect(&socket).await?;

        // Step 2: BEP-15 announce request (98 bytes).
        let tx_id: u32 = rand::rng().random();
        let key: u32 = rand::rng().random();
        let mut announce_pkt = [0u8; 98];
        announce_pkt[0..8].copy_from_slice(&conn_id.to_be_bytes());
        announce_pkt[8..12].copy_from_slice(&BEP15_ACTION_ANNOUNCE.to_be_bytes());
        announce_pkt[12..16].copy_from_slice(&tx_id.to_be_bytes());
        announce_pkt[16..36].copy_from_slice(&req.info_hash);
        announce_pkt[36..56].copy_from_slice(&req.peer_id);
        announce_pkt[56..64].copy_from_slice(&req.downloaded.to_be_bytes());
        announce_pkt[64..72].copy_from_slice(&req.left.to_be_bytes());
        announce_pkt[72..80].copy_from_slice(&req.uploaded.to_be_bytes());
        announce_pkt[80..84].copy_from_slice(&req.event.as_udp_code().to_be_bytes());
        announce_pkt[84..88].copy_from_slice(&0u32.to_be_bytes()); // IP = default
        announce_pkt[88..92].copy_from_slice(&key.to_be_bytes());
        announce_pkt[92..96].copy_from_slice(&(req.numwant as i32).to_be_bytes());
        announce_pkt[96..98].copy_from_slice(&req.port.to_be_bytes());

        let resp_buf = self
            .udp_exchange(&socket, &announce_pkt, tx_id, BEP15_ACTION_ANNOUNCE, 20)
            .await?;

        let interval = u32::from_be_bytes(resp_buf[8..12].try_into().unwrap()) as u64;
        let leechers = u32::from_be_bytes(resp_buf[12..16].try_into().unwrap());
        let seeders = u32::from_be_bytes(resp_buf[16..20].try_into().unwrap());
        let peers_raw = &resp_buf[20..];
        let peers = match target {
            SocketAddr::V4(_) => parse_compact_peers_v4(peers_raw),
            SocketAddr::V6(_) => parse_compact_peers_v6(peers_raw),
        };

        Ok(AnnounceResponse {
            interval_secs: interval.max(10),
            min_interval_secs: None,
            complete: Some(seeders),
            incomplete: Some(leechers),
            peers,
            warning: None,
        })
    }

    async fn udp_connect(&self, socket: &UdpSocket) -> Result<u64, TorrentError> {
        let tx_id: u32 = rand::rng().random();
        let mut pkt = [0u8; 16];
        pkt[0..8].copy_from_slice(&BEP15_PROTOCOL_ID.to_be_bytes());
        pkt[8..12].copy_from_slice(&BEP15_ACTION_CONNECT.to_be_bytes());
        pkt[12..16].copy_from_slice(&tx_id.to_be_bytes());

        let resp = self
            .udp_exchange(socket, &pkt, tx_id, BEP15_ACTION_CONNECT, 16)
            .await?;
        Ok(u64::from_be_bytes(resp[8..16].try_into().unwrap()))
    }

    async fn udp_exchange(
        &self,
        socket: &UdpSocket,
        packet: &[u8],
        expected_tx: u32,
        expected_action: u32,
        min_len: usize,
    ) -> Result<Vec<u8>, TorrentError> {
        let mut buf = vec![0u8; 65_535];
        for attempt in 0..=self.udp_max_retries {
            socket.send(packet).await?;
            let wait = self
                .udp_initial_timeout
                .saturating_mul(1u32 << attempt.min(4));
            match timeout(wait, socket.recv(&mut buf)).await {
                Ok(Ok(n)) if n >= 8 => {
                    let action = u32::from_be_bytes(buf[0..4].try_into().unwrap());
                    let tx = u32::from_be_bytes(buf[4..8].try_into().unwrap());
                    if tx != expected_tx {
                        continue;
                    }
                    if action == BEP15_ACTION_ERROR {
                        let msg = String::from_utf8_lossy(&buf[8..n]).into_owned();
                        return Err(TorrentError::Tracker(format!(
                            "UDP tracker error: {msg}"
                        )));
                    }
                    if action == expected_action && n >= min_len {
                        return Ok(buf[..n].to_vec());
                    }
                }
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => return Err(TorrentError::Io(e)),
                Err(_) => continue,
            }
        }
        Err(TorrentError::Tracker(
            "UDP tracker timed out after retries".to_string(),
        ))
    }
}

/// Percent-encodes raw bytes for BEP-3 tracker query parameters (`info_hash` / `peer_id`).
pub fn percent_encode_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            let hi = b >> 4;
            let lo = b & 0x0F;
            out.push(nibble_to_hex(hi));
            out.push(nibble_to_hex(lo));
        }
    }
    out
}

fn nibble_to_hex(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + (n - 10)) as char,
        _ => '0',
    }
}

/// Builds a complete BEP-3 HTTP announce URL preserving any pre-existing query parameters.
pub fn build_http_announce_url(base_url: &str, req: &AnnounceRequest) -> String {
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let mut url = format!(
        "{base_url}{sep}info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1&numwant={}",
        percent_encode_bytes(&req.info_hash),
        percent_encode_bytes(&req.peer_id),
        req.port,
        req.uploaded,
        req.downloaded,
        req.left,
        req.numwant,
    );
    if let Some(ev) = req.event.as_http_str() {
        url.push_str("&event=");
        url.push_str(ev);
    }
    url
}

/// Parses a BEP-3 bencoded HTTP tracker response (compact IPv4/IPv6 + dictionary peer lists).
pub fn parse_http_tracker_response(body: &[u8]) -> Result<AnnounceResponse, TorrentError> {
    let val = decode(body)?;
    if let Some(reason) = val.dict_get(b"failure reason").and_then(BencodeValue::as_str) {
        return Err(TorrentError::Tracker(reason.to_string()));
    }

    let warning = val
        .dict_get(b"warning message")
        .and_then(BencodeValue::as_str)
        .map(ToOwned::to_owned);
    let interval_secs = val
        .dict_get(b"interval")
        .and_then(BencodeValue::as_u64)
        .unwrap_or(60)
        .max(5);
    let min_interval_secs = val
        .dict_get(b"min interval")
        .and_then(BencodeValue::as_u64);
    let complete = val
        .dict_get(b"complete")
        .and_then(BencodeValue::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let incomplete = val
        .dict_get(b"incomplete")
        .and_then(BencodeValue::as_u64)
        .and_then(|v| u32::try_from(v).ok());

    let mut peers = Vec::new();
    let mut seen: HashSet<SocketAddr> = HashSet::new();

    if let Some(peers_val) = val.dict_get(b"peers") {
        match peers_val {
            BencodeValue::Bytes(raw) => {
                for addr in parse_compact_peers_v4(raw) {
                    if seen.insert(addr) {
                        peers.push(addr);
                    }
                }
            }
            BencodeValue::List(list) => {
                for entry in list {
                    let Some(ip_str) = entry.dict_get(b"ip").and_then(BencodeValue::as_str) else {
                        continue;
                    };
                    let Some(port_u64) = entry.dict_get(b"port").and_then(BencodeValue::as_u64)
                    else {
                        continue;
                    };
                    let Ok(port) = u16::try_from(port_u64) else {
                        continue;
                    };
                    if port == 0 {
                        continue;
                    }
                    if let Ok(ip) = ip_str.parse::<IpAddr>() {
                        let addr = SocketAddr::new(ip, port);
                        if seen.insert(addr) {
                            peers.push(addr);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(raw6) = val.dict_get(b"peers6").and_then(BencodeValue::as_bytes) {
        for addr in parse_compact_peers_v6(raw6) {
            if seen.insert(addr) {
                peers.push(addr);
            }
        }
    }

    Ok(AnnounceResponse {
        interval_secs,
        min_interval_secs,
        complete,
        incomplete,
        peers,
        warning,
    })
}

/// Decodes BEP-23 compact IPv4 peers (6 bytes per peer: 4-byte IP + big-endian u16 port).
pub fn parse_compact_peers_v4(raw: &[u8]) -> Vec<SocketAddr> {
    let mut out = Vec::with_capacity(raw.len() / 6);
    for chunk in raw.chunks_exact(6) {
        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port != 0 {
            out.push(SocketAddr::new(IpAddr::V4(ip), port));
        }
    }
    out
}

/// Decodes BEP-7 compact IPv6 peers (18 bytes per peer: 16-byte IP + big-endian u16 port).
pub fn parse_compact_peers_v6(raw: &[u8]) -> Vec<SocketAddr> {
    let mut out = Vec::with_capacity(raw.len() / 18);
    for chunk in raw.chunks_exact(18) {
        let mut ip_bytes = [0u8; 16];
        ip_bytes.copy_from_slice(&chunk[..16]);
        let ip = Ipv6Addr::from(ip_bytes);
        let port = u16::from_be_bytes([chunk[16], chunk[17]]);
        if port != 0 {
            out.push(SocketAddr::new(IpAddr::V6(ip), port));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::bencode::encode;

    use super::*;

    #[test]
    fn parses_compact_v4_and_v6_tracker_response() {
        let mut peers4 = Vec::new();
        peers4.extend_from_slice(&[127, 0, 0, 1, 0x1A, 0xE1]); // 127.0.0.1:6881
        let mut peers6 = Vec::new();
        peers6.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        peers6.extend_from_slice(&51413u16.to_be_bytes());

        let mut d = BTreeMap::new();
        d.insert(b"interval".to_vec(), BencodeValue::Int(120));
        d.insert(b"complete".to_vec(), BencodeValue::Int(5));
        d.insert(b"incomplete".to_vec(), BencodeValue::Int(2));
        d.insert(b"peers".to_vec(), BencodeValue::Bytes(peers4));
        d.insert(b"peers6".to_vec(), BencodeValue::Bytes(peers6));

        let resp = parse_http_tracker_response(&encode(&BencodeValue::Dict(d))).expect("parse");
        assert_eq!(resp.interval_secs, 120);
        assert_eq!(resp.complete, Some(5));
        assert_eq!(resp.incomplete, Some(2));
        assert_eq!(resp.peers.len(), 2);
        assert_eq!(resp.peers[0], "127.0.0.1:6881".parse().unwrap());
        assert_eq!(resp.peers[1], "[::1]:51413".parse().unwrap());
    }

    #[tokio::test]
    async fn udp_tracker_bep15_roundtrip() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            // 1. Connect
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 16);
            let proto = u64::from_be_bytes(buf[0..8].try_into().unwrap());
            let action = u32::from_be_bytes(buf[8..12].try_into().unwrap());
            let tx = u32::from_be_bytes(buf[12..16].try_into().unwrap());
            assert_eq!(proto, BEP15_PROTOCOL_ID);
            assert_eq!(action, BEP15_ACTION_CONNECT);

            let conn_id: u64 = 0xDEAD_BEEF_CAFE_BABEu64;
            let mut resp = [0u8; 16];
            resp[0..4].copy_from_slice(&BEP15_ACTION_CONNECT.to_be_bytes());
            resp[4..8].copy_from_slice(&tx.to_be_bytes());
            resp[8..16].copy_from_slice(&conn_id.to_be_bytes());
            server.send_to(&resp, peer).await.unwrap();

            // 2. Announce
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 98);
            assert_eq!(u64::from_be_bytes(buf[0..8].try_into().unwrap()), conn_id);
            assert_eq!(
                u32::from_be_bytes(buf[8..12].try_into().unwrap()),
                BEP15_ACTION_ANNOUNCE
            );
            let tx2 = u32::from_be_bytes(buf[12..16].try_into().unwrap());

            let mut ann_resp = Vec::new();
            ann_resp.extend_from_slice(&BEP15_ACTION_ANNOUNCE.to_be_bytes());
            ann_resp.extend_from_slice(&tx2.to_be_bytes());
            ann_resp.extend_from_slice(&60u32.to_be_bytes()); // interval
            ann_resp.extend_from_slice(&3u32.to_be_bytes()); // leechers
            ann_resp.extend_from_slice(&9u32.to_be_bytes()); // seeders
            ann_resp.extend_from_slice(&[127, 0, 0, 1, 0x1F, 0x90]); // 127.0.0.1:8080
            server.send_to(&ann_resp, peer).await.unwrap();
        });

        let client = TrackerClient::new(Duration::from_secs(3))
            .with_udp_timeouts(Duration::from_millis(500), 1);
        let req = AnnounceRequest {
            info_hash: [0x11; 20],
            peer_id: *b"-PD0100-0123456789ab",
            port: 6881,
            uploaded: 0,
            downloaded: 0,
            left: 1024,
            event: TrackerEvent::Started,
            numwant: 30,
        };
        let url = format!("udp://{addr}/announce");
        let resp = client.announce(&url, &req).await.expect("udp announce");
        server_task.await.unwrap();

        assert_eq!(resp.interval_secs, 60);
        assert_eq!(resp.complete, Some(9));
        assert_eq!(resp.incomplete, Some(3));
        assert_eq!(resp.peers, vec!["127.0.0.1:8080".parse().unwrap()]);
    }
}
