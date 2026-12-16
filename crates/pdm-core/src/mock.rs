//! In-memory `MemoryStore` and `MockEngine` implementations of `pdm-core` traits for
//! Stage 1 daemon/transfer/UI integration tests without touching the network or disk.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::engine::{
    Context, Exit, Intent, Prepared, ProbeResult, ProtocolEngine, Session,
};
use crate::error::{Fault, Op};
use crate::progress::{ProgressSnapshot, WorkerTelemetry};
use crate::segment_map::SegmentOverview;
use crate::storage::{CHUNK_BYTES, Layout, Ledger, Sink, Store, bitmap_bytes, chunk_count};
use crate::task::{TaskDescriptor, TaskSource, TaskStatus};

#[derive(Default)]
struct MemorySinkState {
    layout: Option<Layout>,
    buf: Vec<u8>,
    accepted_bits: Vec<u8>,
    durable_bits: Vec<u8>,
    leases: HashMap<u64, Range<u64>>,
    next_lease: u64,
    generation: u64,
    eof: Option<u64>,
    published: bool,
    external_size: Option<u64>,
}

/// Thread-safe in-memory `Sink` enforcing disjoint leases, offset writes, and durable checkpoints.
pub struct MemorySink {
    state: Mutex<MemorySinkState>,
}

impl MemorySink {
    pub fn new(layout: Layout) -> Self {
        let total = layout
            .files
            .first()
            .and_then(|(_, sz)| *sz)
            .unwrap_or(0);
        let unit = layout.unit_bytes.unwrap_or(CHUNK_BYTES).max(1);
        let units = total.div_ceil(unit);
        let b_len = units.div_ceil(8) as usize;
        Self {
            state: Mutex::new(MemorySinkState {
                layout: Some(layout),
                buf: vec![0u8; total as usize],
                accepted_bits: vec![0u8; b_len],
                durable_bits: vec![0u8; b_len],
                leases: HashMap::new(),
                next_lease: 1,
                generation: 1,
                eof: None,
                published: false,
                external_size: None,
            }),
        }
    }

    pub fn snapshot_bytes(&self) -> Vec<u8> {
        self.state.lock().unwrap().buf.clone()
    }

    pub fn is_published(&self) -> bool {
        self.state.lock().unwrap().published
    }
}

impl Sink for MemorySink {
    fn resume(&self) -> Op<'_, Ledger> {
        let ledger = {
            let st = self.state.lock().unwrap();
            Ledger {
                generation: st.generation,
                bits: st.durable_bits.clone(),
                eof: st.eof,
            }
        };
        Box::pin(async move { Ok(ledger) })
    }

    fn claim(&self, span: Range<u64>) -> Op<'_, u64> {
        let res = {
            let mut st = self.state.lock().unwrap();
            let overlaps = st
                .leases
                .values()
                .any(|existing| existing.start < span.end && span.start < existing.end);
            if overlaps {
                Err(Fault::invalid_state("overlapping active lease claimed"))
            } else {
                let id = st.next_lease;
                st.next_lease += 1;
                st.leases.insert(id, span);
                Ok(id)
            }
        };
        Box::pin(async move { res })
    }

    fn release(&self, lease: u64) -> Op<'_, ()> {
        self.state.lock().unwrap().leases.remove(&lease);
        Box::pin(async { Ok(()) })
    }

    fn write(&self, lease: u64, at: u64, data: Vec<u8>) -> Op<'_, Vec<u8>> {
        let res = {
            let mut st = self.state.lock().unwrap();
            let Some(span) = st.leases.get(&lease).cloned() else {
                return Box::pin(async {
                    Err(Fault::invalid_state("write with unknown or released lease"))
                });
            };
            let end = at.saturating_add(data.len() as u64);
            if at < span.start || end > span.end {
                return Box::pin(async {
                    Err(Fault::invalid_state("write outside claimed lease span"))
                });
            }
            if (end as usize) > st.buf.len() {
                st.buf.resize(end as usize, 0);
            }
            st.buf[at as usize..end as usize].copy_from_slice(&data);
            Ok(data)
        };
        Box::pin(async move { res })
    }

    fn read(&self, span: Range<u64>) -> Op<'_, Vec<u8>> {
        let res = {
            let st = self.state.lock().unwrap();
            let start = (span.start as usize).min(st.buf.len());
            let end = (span.end as usize).min(st.buf.len());
            Ok(st.buf[start..end].to_vec())
        };
        Box::pin(async move { res })
    }

    fn accept(&self, lease: u64, units: Range<u64>) -> Op<'_, ()> {
        let res = {
            let mut st = self.state.lock().unwrap();
            if !st.leases.contains_key(&lease) {
                Err(Fault::invalid_state("accept with inactive lease"))
            } else {
                let needed_bytes = (units.end.div_ceil(8)) as usize;
                if st.accepted_bits.len() < needed_bytes {
                    st.accepted_bits.resize(needed_bytes, 0);
                }
                for u in units {
                    let idx = (u / 8) as usize;
                    let bit = (u % 8) as u8;
                    st.accepted_bits[idx] |= 1u8 << bit;
                }
                Ok(())
            }
        };
        Box::pin(async move { res })
    }

    fn checkpoint(&self, eof: Option<u64>) -> Op<'_, u64> {
        let gen_val = {
            let mut st = self.state.lock().unwrap();
            st.durable_bits = st.accepted_bits.clone();
            if eof.is_some() {
                st.eof = eof;
            }
            st.generation += 1;
            st.generation
        };
        Box::pin(async move { Ok(gen_val) })
    }

    fn external_target(&self) -> Op<'_, PathBuf> {
        let path = self
            .state
            .lock()
            .unwrap()
            .layout
            .as_ref()
            .and_then(|l| l.files.first().map(|(p, _)| p.clone()))
            .unwrap_or_else(|| PathBuf::from("memory.pdm.part"));
        Box::pin(async move { Ok(path) })
    }

    fn seal_external(&self, size: u64) -> Op<'_, ()> {
        self.state.lock().unwrap().external_size = Some(size);
        Box::pin(async { Ok(()) })
    }

    fn publish(&self) -> Op<'_, ()> {
        self.state.lock().unwrap().published = true;
        Box::pin(async { Ok(()) })
    }
}

/// In-memory `Store` retaining opened sinks by key for test assertions.
#[derive(Default)]
pub struct MemoryStore {
    sinks: Mutex<BTreeMap<Vec<u8>, Arc<MemorySink>>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_sink(&self, key: &[u8]) -> Option<Arc<MemorySink>> {
        self.sinks.lock().unwrap().get(key).cloned()
    }
}

impl Store for MemoryStore {
    fn open(&self, key: Vec<u8>, layout: Layout) -> Op<'_, Arc<dyn Sink>> {
        let sink = {
            let mut map = self.sinks.lock().unwrap();
            map.entry(key)
                .or_insert_with(|| Arc::new(MemorySink::new(layout)))
                .clone()
        };
        let dyn_sink: Arc<dyn Sink> = sink;
        Box::pin(async move { Ok(dyn_sink) })
    }
}

/// Deterministic mock `ProtocolEngine` supporting `mock://` URIs (or any HTTP URI when explicitly hinted).
pub struct MockEngine {
    pub default_size: u64,
    pub step_chunks: u64,
    seq_counter: Arc<AtomicU64>,
}

impl Default for MockEngine {
    fn default() -> Self {
        Self {
            default_size: 4 * 1024 * 1024, // 4 MiB (64 chunks of 64 KiB)
            step_chunks: 4,
            seq_counter: Arc::new(AtomicU64::new(1)),
        }
    }
}

impl MockEngine {
    pub fn new(default_size: u64) -> Self {
        Self {
            default_size,
            ..Self::default()
        }
    }
}

struct MockSession {
    task: TaskDescriptor,
    cx: Context,
    total_bytes: u64,
    step_chunks: u64,
    seq_counter: Arc<AtomicU64>,
}

impl Session for MockSession {
    fn run(self: Box<Self>, _selection: Vec<String>) -> Op<'static, Exit> {
        Box::pin(async move {
            let layout = Layout::single_file(
                self.task.destination.clone(),
                Some(self.total_bytes),
                Some(CHUNK_BYTES),
            );
            let key = self.task.id.to_vec();
            let sink = self.cx.store.open(key, layout).await?;
            let ledger = sink.resume().await?;

            let total_chunks = chunk_count(self.total_bytes);
            let mut overview = SegmentOverview::new(self.total_bytes);
            let mut accepted_bytes: u64 = 0;

            // Replay already-durable chunks into SegmentOverview
            for c in 0..total_chunks {
                let byte_idx = (c / 8) as usize;
                let bit = (c % 8) as u8;
                if byte_idx < ledger.bits.len() && (ledger.bits[byte_idx] & (1u8 << bit)) != 0 {
                    let start = c * CHUNK_BYTES;
                    let end = (start + CHUNK_BYTES).min(self.total_bytes);
                    overview.mark_completed_span(start, end);
                    accepted_bytes += end - start;
                }
            }

            let mut chunk_idx = 0u64;
            while chunk_idx < total_chunks {
                match self.cx.host.current().intent {
                    Intent::Pause => {
                        let _ = sink.checkpoint(None).await?;
                        return Ok(Exit::Paused);
                    }
                    Intent::Cancel => {
                        return Ok(Exit::Cancelled);
                    }
                    Intent::Run => {}
                }

                let end_chunk = (chunk_idx + self.step_chunks).min(total_chunks);
                let span_start = chunk_idx * CHUNK_BYTES;
                let span_end = (end_chunk * CHUNK_BYTES).min(self.total_bytes);

                // Skip chunks already durable
                let mut already_done = true;
                for c in chunk_idx..end_chunk {
                    let b = (c / 8) as usize;
                    let bit = (c % 8) as u8;
                    if b >= ledger.bits.len() || (ledger.bits[b] & (1u8 << bit)) == 0 {
                        already_done = false;
                        break;
                    }
                }
                if already_done {
                    chunk_idx = end_chunk;
                    continue;
                }

                let lease = sink.claim(span_start..span_end).await?;
                let len = (span_end - span_start) as usize;
                self.cx.host.acquire(len as u32).await?;
                let payload = vec![0xABu8; len];
                let _ = sink.write(lease, span_start, payload).await?;
                sink.accept(lease, chunk_idx..end_chunk).await?;
                sink.release(lease).await?;

                accepted_bytes = accepted_bytes.saturating_add(len as u64).min(self.total_bytes);
                overview.mark_completed_span(span_start, span_end);
                overview.set_worker_cursor(0, Some(span_end));

                let durable_gen = sink.checkpoint(None).await?;
                let _ = durable_gen;

                let seq = self.seq_counter.fetch_add(1, Ordering::Relaxed);
                self.cx.host.report(ProgressSnapshot {
                    integrity_state: None,
                    diagnostic_code: None,
                    diagnostic_hint: None,
                    id: self.task.id,
                    epoch: self.cx.epoch,
                    seq,
                    status: TaskStatus::Running,
                    total_bytes: Some(self.total_bytes),
                    accepted_bytes,
                    durable_bytes: accepted_bytes,
                    wire_bytes: accepted_bytes,
                    useful_bps: 16 * 1024 * 1024,
                    eta_ms: Some(
                        self.total_bytes
                            .saturating_sub(accepted_bytes)
                            .saturating_mul(1000)
                            / (16 * 1024 * 1024),
                    ),
                    protocol: Some("h2".to_string()),
                    active_connections: 1,
                    segment_map_b64: Some(overview.encode_base64()),
                    workers: vec![WorkerTelemetry {
                        slot: 0,
                        host: "mock.local".to_string(),
                        protocol: "h2".to_string(),
                        rtt_ms: Some(12),
                        ewma_bps: 16 * 1024 * 1024,
                        start_byte: span_start,
                        end_excl: Some(span_end),
                        cursor_byte: span_end,
                        track_id: None,
                        ordinal: None,
                    }],
                    lanes: Vec::new(),
                    transient_error: None,
                });

                chunk_idx = end_chunk;
            }

            overview.set_worker_cursor(0, None);
            let _ = sink.checkpoint(Some(self.total_bytes)).await?;
            sink.publish().await?;

            let seq = self.seq_counter.fetch_add(1, Ordering::Relaxed);
            self.cx.host.report(ProgressSnapshot {
                integrity_state: None,
                diagnostic_code: None,
                diagnostic_hint: None,
                id: self.task.id,
                epoch: self.cx.epoch,
                seq,
                status: TaskStatus::Completed,
                total_bytes: Some(self.total_bytes),
                accepted_bytes: self.total_bytes,
                durable_bytes: self.total_bytes,
                wire_bytes: self.total_bytes,
                useful_bps: 0,
                eta_ms: Some(0),
                protocol: Some("h2".to_string()),
                active_connections: 0,
                segment_map_b64: Some(overview.encode_base64()),
                workers: Vec::new(),
                lanes: Vec::new(),
                transient_error: None,
            });

            let _ = bitmap_bytes(self.total_bytes);
            Ok(Exit::Completed)
        })
    }
}

impl ProtocolEngine for MockEngine {
    fn id(&self) -> &'static str {
        "mock"
    }

    fn score(&self, source: &TaskSource, _mime: Option<&str>, _prefix: &[u8]) -> u8 {
        match source {
            TaskSource::Uri(u) if u.starts_with("mock://") => 240,
            _ => 0,
        }
    }

    fn probe<'a>(&'a self, task: &'a TaskDescriptor, cx: Context) -> Op<'a, Prepared> {
        let total_bytes = self.default_size;
        let step_chunks = self.step_chunks;
        let seq_counter = self.seq_counter.clone();
        let task_clone = task.clone();
        Box::pin(async move {
            let probe = ProbeResult {
                engine: "mock".to_string(),
                identity: b"mock-etag-v1".to_vec(),
                outputs: vec![(task_clone.destination.clone(), Some(total_bytes))],
                choices: Vec::new(),
                resumable: true,
                unit_bytes: Some(CHUNK_BYTES),
                unit_count: Some(chunk_count(total_bytes)),
            };
            let session = Box::new(MockSession {
                task: task_clone,
                cx,
                total_bytes,
                step_chunks,
                seq_counter,
            });
            Ok(Prepared { probe, session })
        })
    }
}
