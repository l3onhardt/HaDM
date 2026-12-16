//! BEP-5 Lightweight UDP DHT (`get_peers`) bootstrapper + BEP-11 PEX (`ut_pex`) codec.
//!
//! Strictly honors the BEP-27 `private` torrent flag: when `is_private == true`, zero DHT
//! packets are ever transmitted.

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use rand::Rng;
use tokio::net::{UdpSocket, lookup_host};
use tokio::time::{Instant, timeout};

use crate::bencode::{BencodeValue, decode, encode};
use crate::error::TorrentError;
use crate::tracker::{parse_compact_peers_v4, parse_compact_peers_v6};

/// Default public BEP-5 DHT bootstrap routers (only contacted when `is_private == false` and
/// `enable_dht == true`).
pub const DEFAULT_DHT_BOOTSTRAP_NODES: &[&str] = &[
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "router.utorrent.com:6881",
];

/// Configuration for lightweight BEP-5 DHT `get_peers` discovery.
#[derive(Clone, Debug)]
pub struct DhtConfig {
    pub bootstrap_nodes: Vec<String>,
    pub query_timeout: Duration,
    pub max_rounds: usize,
    pub max_nodes_per_round: usize,
}

impl Default for DhtConfig {
    fn default() -> Self {
        Self {
            bootstrap_nodes: DEFAULT_DHT_BOOTSTRAP_NODES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            query_timeout: Duration::from_millis(1200),
            max_rounds: 8,
            max_nodes_per_round: 32,
        }
    }
}

/// Compact DHT routing table node (26 bytes: 20-byte node ID + 4-byte IPv4 + 2-byte port).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DhtNode {
    pub id: [u8; 20],
    pub addr: SocketAddr,
}

/// Parsed KRPC `get_peers` reply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GetPeersReply {
    pub peers: Vec<SocketAddr>,
    pub nodes: Vec<DhtNode>,
}

/// Builds a canonical BEP-5 KRPC `get_peers` query packet.
pub fn encode_get_peers_query(
    tx_id: &[u8],
    node_id: &[u8; 20],
    info_hash: &[u8; 20],
) -> Vec<u8> {
    let mut args = BTreeMap::new();
    args.insert(b"id".to_vec(), BencodeValue::Bytes(node_id.to_vec()));
    args.insert(
        b"info_hash".to_vec(),
        BencodeValue::Bytes(info_hash.to_vec()),
    );

    let mut root = BTreeMap::new();
    root.insert(b"a".to_vec(), BencodeValue::Dict(args));
    root.insert(b"q".to_vec(), BencodeValue::str_bytes("get_peers"));
    root.insert(b"t".to_vec(), BencodeValue::Bytes(tx_id.to_vec()));
    root.insert(b"y".to_vec(), BencodeValue::str_bytes("q"));
    encode(&BencodeValue::Dict(root))
}

/// Decodes a BEP-5 KRPC response packet, extracting peer `values` and closer `nodes`.
pub fn parse_krpc_get_peers_response(packet: &[u8]) -> Result<GetPeersReply, TorrentError> {
    let val = decode(packet)?;
    if val.dict_get(b"y").and_then(BencodeValue::as_str) != Some("r") {
        return Ok(GetPeersReply::default());
    }
    let Some(r) = val.dict_get(b"r") else {
        return Ok(GetPeersReply::default());
    };

    let mut peers = Vec::new();
    if let Some(values) = r.dict_get(b"values").and_then(BencodeValue::as_list) {
        for item in values {
            if let Some(raw) = item.as_bytes() {
                if raw.len() == 6 {
                    peers.extend(parse_compact_peers_v4(raw));
                } else if raw.len() == 18 {
                    peers.extend(parse_compact_peers_v6(raw));
                }
            }
        }
    }

    let nodes = r
        .dict_get(b"nodes")
        .and_then(BencodeValue::as_bytes)
        .map(parse_compact_nodes)
        .unwrap_or_default();

    Ok(GetPeersReply { peers, nodes })
}

/// Decodes BEP-5 compact IPv4 node records (26 bytes each).
pub fn parse_compact_nodes(raw: &[u8]) -> Vec<DhtNode> {
    let mut out = Vec::with_capacity(raw.len() / 26);
    for chunk in raw.chunks_exact(26) {
        let mut id = [0u8; 20];
        id.copy_from_slice(&chunk[0..20]);
        let ip = Ipv4Addr::new(chunk[20], chunk[21], chunk[22], chunk[23]);
        let port = u16::from_be_bytes([chunk[24], chunk[25]]);
        if port != 0 {
            out.push(DhtNode {
                id,
                addr: SocketAddr::new(IpAddr::V4(ip), port),
            });
        }
    }
    out
}

/// XOR distance between two 160-bit Kademlia IDs.
pub fn xor_distance(a: &[u8; 20], b: &[u8; 20]) -> [u8; 20] {
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = a[i] ^ b[i];
    }
    out
}

/// Runs a bounded iterative BEP-5 `get_peers` DHT lookup.
///
/// Strictly respects BEP-27: if `is_private` is `true`, returns immediately with an empty list
/// without opening a UDP socket or sending any packets.
pub async fn dht_get_peers(
    info_hash: [u8; 20],
    is_private: bool,
    config: &DhtConfig,
) -> Result<Vec<SocketAddr>, TorrentError> {
    discover(info_hash, is_private, config, None, |_| {}).await
}

pub(crate) async fn discover(
    info_hash: [u8;20], is_private: bool, config: &DhtConfig,
    scratch: Option<&std::path::Path>, mut emit: impl FnMut(Vec<SocketAddr>),
) -> Result<Vec<SocketAddr>, TorrentError> {
    if is_private { return Ok(Vec::new()); }
    let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).await?;
    let mut node_id = [0u8; 20];
    rand::rng().fill(&mut node_id);
    let cache = scratch.map(|p| p.join("dht-v4.nodes"));
    let mut frontier: Vec<SocketAddr> = Vec::new();
    if let Some(path) = &cache && let Ok(raw) = tokio::fs::read_to_string(path).await {
        frontier.extend(raw.lines().take(128).filter_map(|s| s.parse::<SocketAddr>().ok()).filter(SocketAddr::is_ipv4));
    }
    let mut routers = tokio::task::JoinSet::new();
    for host in config.bootstrap_nodes.clone() {
        routers.spawn(async move {
            match timeout(Duration::from_millis(800), lookup_host(host)).await {
                Ok(Ok(addrs)) => addrs.filter(SocketAddr::is_ipv4).take(2).collect::<Vec<_>>(),
                _ => vec![],
            }
        });
    }
    let mut live = HashSet::new();
    let mut queried: HashSet<SocketAddr> = HashSet::new();
    let mut discovered_peers: HashSet<SocketAddr> = HashSet::new();
    let mut buf = vec![0u8; 4096];

    for round in 0..config.max_rounds {
        while frontier.is_empty() && let Some(result) = routers.join_next().await {
            if let Ok(addrs) = result { frontier.extend(addrs); }
        }
        while let Some(Ok(addrs)) = routers.try_join_next() { frontier.extend(addrs); }
        let batch: Vec<SocketAddr> = frontier
            .iter()
            .copied()
            .filter(|a| queried.insert(*a))
            .take(config.max_nodes_per_round)
            .collect();
        if batch.is_empty() {
            break;
        }

        let tx_id = [b'p', b'd', (round as u8), rand::rng().random()];
        let pkt = encode_get_peers_query(&tx_id, &node_id, &info_hash);
        for target in &batch {
            let _ = socket.send_to(&pkt, target).await;
        }

        let mut next_nodes: Vec<DhtNode> = Vec::new();
        let deadline = Instant::now() + config.query_timeout;
        let mut pending: HashSet<_> = batch.iter().copied().collect();
        while !pending.is_empty() && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match timeout(remaining, socket.recv_from(&mut buf)).await {
                Ok(Ok((n, from))) => {
                    if !pending.contains(&from) { continue; }
                    if let Ok(packet) = decode(&buf[..n])
                        && packet.dict_get(b"t").and_then(BencodeValue::as_bytes) == Some(&tx_id[..])
                        && packet.dict_get(b"r").is_some()
                        && let Ok(reply) = parse_krpc_get_peers_response(&buf[..n]) {
                        pending.remove(&from);
                        live.insert(from);
                        let fresh: Vec<_> = reply.peers.into_iter().filter(|p| discovered_peers.insert(*p)).collect();
                        if !fresh.is_empty() { emit(fresh); }
                        next_nodes.extend(reply.nodes);
                    }
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }

        if let Some(path) = &cache && !live.is_empty() {
            let nodes = live.iter().take(128).map(ToString::to_string).collect::<Vec<_>>().join("\n");
            let tmp = path.with_extension(format!("{}.tmp", rand::random::<u64>()));
            let _ = tokio::fs::create_dir_all(path.parent().unwrap()).await;
            if tokio::fs::write(&tmp, nodes).await.is_ok() && tokio::fs::rename(&tmp, path).await.is_err() {
                let _ = tokio::fs::remove_file(tmp).await;
            }
        }

        // Order next-round candidates by XOR proximity to `info_hash`.
        next_nodes.sort_by_key(|node| xor_distance(&node.id, &info_hash));
        frontier = next_nodes
            .into_iter()
            .map(|n| n.addr)
            .chain(frontier.into_iter())
            .filter(|a| !queried.contains(a))
            .take(config.max_nodes_per_round)
            .collect();
    }

    Ok(discovered_peers.into_iter().collect())
}

/// Parsed BEP-11 Peer Exchange (`ut_pex`) delta message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PexUpdate {
    pub added: Vec<SocketAddr>,
    pub dropped: Vec<SocketAddr>,
}

/// Parses a BEP-11 `ut_pex` extended message payload (`added`, `added6`, `dropped`, `dropped6`).
pub fn parse_ut_pex(payload: &[u8]) -> Result<PexUpdate, TorrentError> {
    let val = decode(payload)?;
    let mut added = Vec::new();
    let mut dropped = Vec::new();

    if let Some(raw) = val.dict_get(b"added").and_then(BencodeValue::as_bytes) {
        added.extend(parse_compact_peers_v4(raw));
    }
    if let Some(raw6) = val.dict_get(b"added6").and_then(BencodeValue::as_bytes) {
        added.extend(parse_compact_peers_v6(raw6));
    }
    if let Some(raw) = val.dict_get(b"dropped").and_then(BencodeValue::as_bytes) {
        dropped.extend(parse_compact_peers_v4(raw));
    }
    if let Some(raw6) = val.dict_get(b"dropped6").and_then(BencodeValue::as_bytes) {
        dropped.extend(parse_compact_peers_v6(raw6));
    }

    Ok(PexUpdate { added, dropped })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dht_strictly_skips_private_torrents() {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let cfg = DhtConfig {
            bootstrap_nodes: vec![addr.to_string()],
            query_timeout: Duration::from_millis(200),
            max_rounds: 1,
            max_nodes_per_round: 4,
        };
        let peers = dht_get_peers([0xAA; 20], true, &cfg).await.unwrap();
        assert!(peers.is_empty());
        // Verify nothing was sent to our local listener.
        let mut buf = [0u8; 64];
        assert!(
            timeout(Duration::from_millis(100), sock.recv_from(&mut buf))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn dht_discovers_peers_from_local_node() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (n, from) = server.recv_from(&mut buf).await.unwrap();
            let req = decode(&buf[..n]).unwrap();
            assert_eq!(
                req.dict_get(b"q").and_then(BencodeValue::as_str),
                Some("get_peers")
            );
            let tx = req.dict_get(b"t").and_then(BencodeValue::as_bytes).unwrap().to_vec();

            let mut r = BTreeMap::new();
            r.insert(b"id".to_vec(), BencodeValue::Bytes(vec![0x22; 20]));
            r.insert(
                b"values".to_vec(),
                BencodeValue::List(vec![BencodeValue::Bytes(vec![127, 0, 0, 1, 0x1A, 0xE1])]),
            );
            let mut reply = BTreeMap::new();
            reply.insert(b"r".to_vec(), BencodeValue::Dict(r));
            reply.insert(b"t".to_vec(), BencodeValue::Bytes(tx));
            reply.insert(b"y".to_vec(), BencodeValue::str_bytes("r"));
            server.send_to(&encode(&BencodeValue::Dict(reply)), from).await.unwrap();
        });

        let cfg = DhtConfig {
            bootstrap_nodes: vec![server_addr.to_string()],
            query_timeout: Duration::from_millis(400),
            max_rounds: 1,
            max_nodes_per_round: 4,
        };
        let peers = dht_get_peers([0x33; 20], false, &cfg).await.unwrap();
        srv.await.unwrap();
        assert_eq!(peers, vec!["127.0.0.1:6881".parse().unwrap()]);
    }

    #[test]
    fn parses_ut_pex_added_and_dropped() {
        let mut dict = BTreeMap::new();
        dict.insert(
            b"added".to_vec(),
            BencodeValue::Bytes(vec![127, 0, 0, 1, 0x1A, 0xE1]),
        );
        dict.insert(
            b"dropped".to_vec(),
            BencodeValue::Bytes(vec![10, 0, 0, 2, 0x1F, 0x90]),
        );
        let pex = parse_ut_pex(&encode(&BencodeValue::Dict(dict))).expect("parse pex");
        assert_eq!(pex.added, vec!["127.0.0.1:6881".parse().unwrap()]);
        assert_eq!(pex.dropped, vec!["10.0.0.2:8080".parse().unwrap()]);
    }
}
