//! Bounded coalescing dedicated disk writer pool (`architecture.md` §4.3).
//!
//! HTTP/media workers push owned write buffers into a bounded byte-budgeted queue (`Semaphore`),
//! applying clean async backpressure when network throughput exceeds disk throughput.
//! Dedicated OS worker threads shard files deterministically by `file_key % workers`, coalesce
//! contiguous chunks (`prev.offset + prev.len == next.offset`) into 256 KiB–1 MiB batches
//! (default target 512 KiB, flush deadline 15 ms), and execute explicit-offset `write_all_at`
//! (`FileExt::seek_write` on Windows / `write_at` on Unix).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pdm_core::Fault;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::platform::{flush_file_data, is_disk_full_error, write_all_at};

/// Permit granularity for byte-level backpressure (1 KiB per permit).
const PERMIT_UNIT_BYTES: usize = 1024;

/// Configuration for the bounded coalescing disk writer pool.
#[derive(Clone, Debug)]
pub struct DiskWriterConfig {
    pub worker_threads: usize,
    pub queue_max_bytes: usize,
    pub coalesce_target_bytes: usize,
    pub coalesce_max_bytes: usize,
    pub coalesce_flush_deadline: Duration,
}

impl Default for DiskWriterConfig {
    fn default() -> Self {
        Self {
            worker_threads: 2,
            queue_max_bytes: 32 * 1024 * 1024,
            coalesce_target_bytes: 512 * 1024,
            coalesce_max_bytes: 1024 * 1024,
            coalesce_flush_deadline: Duration::from_millis(15),
        }
    }
}

enum WorkerCmd {
    RegisterFile {
        key: u64,
        file: Arc<File>,
    },
    Write {
        key: u64,
        offset: u64,
        data: Vec<u8>,
        _permit: OwnedSemaphorePermit,
    },
    Drain {
        key: u64,
        ack: oneshot::Sender<Result<(), Fault>>,
    },
    FlushBarrier {
        key: u64,
        ack: oneshot::Sender<Result<(), Fault>>,
    },
    CloseFile {
        key: u64,
        ack: oneshot::Sender<Result<(), Fault>>,
    },
    Discard { key: u64, ack: std::sync::mpsc::Sender<()> },
    Shutdown,
}

struct ShardQueue {
    queue: Mutex<VecDeque<WorkerCmd>>,
    cv: Condvar,
}

impl ShardQueue {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }
    }

    fn push(&self, cmd: WorkerCmd) {
        let mut q = self.queue.lock().unwrap();
        q.push_back(cmd);
        self.cv.notify_one();
    }
}

struct PendingChunk {
    data: Vec<u8>,
    _permits: Vec<OwnedSemaphorePermit>,
    enqueued_at: Instant,
}

struct FileCoalescer {
    file: Arc<File>,
    /// Pending chunks keyed by starting byte offset for O(log N) adjacency coalescing.
    pending: BTreeMap<u64, PendingChunk>,
    pending_bytes: usize,
    oldest_enqueued: Option<Instant>,
    sticky_error: Option<Fault>,
}

impl FileCoalescer {
    fn new(file: Arc<File>) -> Self {
        Self {
            file,
            pending: BTreeMap::new(),
            pending_bytes: 0,
            oldest_enqueued: None,
            sticky_error: None,
        }
    }

    fn insert(&mut self, offset: u64, data: Vec<u8>, permit: OwnedSemaphorePermit, max_batch: usize) {
        if data.is_empty() {
            return;
        }
        let end = offset.saturating_add(data.len() as u64);

        // Preserve strict temporal ordering if a retry overlaps any already-buffered pending range.
        let overlaps_existing = self.pending.range(..end).any(|(&k, chunk)| {
            let chunk_end = k.saturating_add(chunk.data.len() as u64);
            k < end && offset < chunk_end
        });
        if overlaps_existing {
            let _ = self.drain_all();
        }

        let now = Instant::now();
        self.pending_bytes += data.len();
        if self.oldest_enqueued.is_none() {
            self.oldest_enqueued = Some(now);
        }

        // Try coalescing with an immediately preceding contiguous chunk (`prev_off + prev_len == offset`).
        let prev_key = self
            .pending
            .range(..=offset)
            .next_back()
            .and_then(|(&k, chunk)| {
                if k + chunk.data.len() as u64 == offset
                    && chunk.data.len() + data.len() <= max_batch
                {
                    Some(k)
                } else {
                    None
                }
            });

        let inserted_key = if let Some(pk) = prev_key {
            let prev = self.pending.get_mut(&pk).unwrap();
            prev.data.extend_from_slice(&data);
            prev._permits.push(permit);
            pk
        } else {
            self.pending.insert(
                offset,
                PendingChunk {
                    data,
                    _permits: vec![permit],
                    enqueued_at: now,
                },
            );
            offset
        };

        // Also coalesce with an immediately following contiguous chunk if within `max_batch`.
        let next_expected = {
            let cur = self.pending.get(&inserted_key).unwrap();
            inserted_key + cur.data.len() as u64
        };
        let can_merge_next = self.pending.get(&next_expected).is_some_and(|next| {
            let cur = self.pending.get(&inserted_key).unwrap();
            cur.data.len() + next.data.len() <= max_batch
        });
        if can_merge_next
            && let Some(mut next_chunk) = self.pending.remove(&next_expected)
        {
            let cur = self.pending.get_mut(&inserted_key).unwrap();
            cur.data.extend_from_slice(&next_chunk.data);
            cur._permits.append(&mut next_chunk._permits);
            if next_chunk.enqueued_at < cur.enqueued_at {
                cur.enqueued_at = next_chunk.enqueued_at;
            }
        }
    }

    /// Flushes chunks that have reached `target_bytes` or exceeded `flush_deadline`.
    fn flush_ready(&mut self, target_bytes: usize, flush_deadline: Duration) {
        let now = Instant::now();
        let ready_offsets: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, chunk)| {
                chunk.data.len() >= target_bytes
                    || now.duration_since(chunk.enqueued_at) >= flush_deadline
            })
            .map(|(&off, _)| off)
            .collect();

        for off in ready_offsets {
            if let Some(chunk) = self.pending.remove(&off) {
                self.pending_bytes = self.pending_bytes.saturating_sub(chunk.data.len());
                self.write_chunk(off, &chunk.data);
                // Dropping `chunk` automatically releases its `OwnedSemaphorePermit`s.
            }
        }

        self.oldest_enqueued = self.pending.values().map(|c| c.enqueued_at).min();
    }

    /// Drains ALL pending chunks for this file to the OS page cache in offset order.
    fn drain_all(&mut self) -> Result<(), Fault> {
        let chunks = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        self.oldest_enqueued = None;
        for (off, chunk) in chunks {
            self.write_chunk(off, &chunk.data);
        }
        if let Some(err) = self.sticky_error.take() {
            return Err(err);
        }
        Ok(())
    }

    fn write_chunk(&mut self, offset: u64, data: &[u8]) {
        if self.sticky_error.is_some() {
            return;
        }
        if let Err(e) = write_all_at(&self.file, offset, data) {
            let fault = if is_disk_full_error(&e) {
                Fault::new(
                    "DISK_FULL",
                    format!("disk full while writing offset {offset}: {e}"),
                    true,
                )
            } else {
                Fault::storage_error(format!("disk write failed at offset {offset}: {e}"), true)
            };
            self.sticky_error = Some(fault);
        }
    }
}

/// Shared bounded coalescing disk writer pool.
pub struct DiskWriterPool {
    shards: Vec<Arc<ShardQueue>>,
    permits: Arc<Semaphore>,
    next_key: AtomicU64,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl DiskWriterPool {
    pub fn new(config: DiskWriterConfig) -> Self {
        let worker_count = config.worker_threads.max(1);
        let total_permits = (config.queue_max_bytes / PERMIT_UNIT_BYTES).max(256);
        let permits = Arc::new(Semaphore::new(total_permits));

        let mut shards = Vec::with_capacity(worker_count);
        let mut threads = Vec::with_capacity(worker_count);

        for idx in 0..worker_count {
            let shard = Arc::new(ShardQueue::new());
            shards.push(Arc::clone(&shard));
            let cfg = config.clone();
            let handle = std::thread::Builder::new()
                .name(format!("pdm-disk-worker-{idx}"))
                .spawn(move || worker_loop(shard, cfg))
                .expect("failed to spawn pdm-disk-worker thread");
            threads.push(handle);
        }

        Self {
            shards,
            permits,
            next_key: AtomicU64::new(1),
            threads: Mutex::new(threads),
        }
    }

    fn shard_for(&self, key: u64) -> &Arc<ShardQueue> {
        &self.shards[(key as usize) % self.shards.len()]
    }

    /// Registers a `.pdm.part` file handle with a dedicated writer shard and returns its unique key.
    pub fn register_file(&self, file: Arc<File>) -> u64 {
        let key = self.next_key.fetch_add(1, Ordering::Relaxed);
        self.shard_for(key)
            .push(WorkerCmd::RegisterFile { key, file });
        key
    }

    /// Enqueues an explicit-offset write with async byte-budget backpressure.
    pub async fn enqueue_write(&self, key: u64, offset: u64, data: Vec<u8>) -> Result<(), Fault> {
        if data.is_empty() {
            return Ok(());
        }
        let needed = data.len().div_ceil(PERMIT_UNIT_BYTES).max(1) as u32;
        let max_permits = needed.min(16_384);
        let permit = Arc::clone(&self.permits)
            .acquire_many_owned(max_permits)
            .await
            .map_err(|_| Fault::storage_error("disk writer pool closed", false))?;
        self.shard_for(key).push(WorkerCmd::Write {
            key,
            offset,
            data,
            _permit: permit,
        });
        Ok(())
    }

    /// Drains all pending coalesced writes for `key` to OS page cache (read-your-writes barrier).
    pub async fn drain(&self, key: u64) -> Result<(), Fault> {
        let (tx, rx) = oneshot::channel();
        self.shard_for(key).push(WorkerCmd::Drain { key, ack: tx });
        rx.await
            .map_err(|_| Fault::storage_error("disk writer terminated during drain", false))?
    }

    /// Strict durability barrier: drains all pending writes for `key` AND executes
    /// `FlushFileBuffers` (`sync_data`) on the `.pdm.part` handle.
    pub async fn flush_barrier(&self, key: u64) -> Result<(), Fault> {
        let (tx, rx) = oneshot::channel();
        self.shard_for(key)
            .push(WorkerCmd::FlushBarrier { key, ack: tx });
        rx.await
            .map_err(|_| Fault::storage_error("disk writer terminated during flush", false))?
    }

    /// Drop any uncommitted tail and release the worker handle before a retry opens this path.
    pub(crate) fn discard(&self, key: u64) {
        let (ack, done) = std::sync::mpsc::channel();
        self.shard_for(key).push(WorkerCmd::Discard { key, ack });
        let _ = done.recv();
    }

    /// Drains, flushes, and drops the worker's `Arc<File>` handle so zero handles remain open
    /// prior to atomic publication rename (`MoveFileExW`) or external muxer handoff.
    pub async fn close_file(&self, key: u64) -> Result<(), Fault> {
        let (tx, rx) = oneshot::channel();
        self.shard_for(key)
            .push(WorkerCmd::CloseFile { key, ack: tx });
        rx.await
            .map_err(|_| Fault::storage_error("disk writer terminated during close", false))?
    }
}

impl Drop for DiskWriterPool {
    fn drop(&mut self) {
        for shard in &self.shards {
            shard.push(WorkerCmd::Shutdown);
        }
        let threads = std::mem::take(&mut *self.threads.lock().unwrap());
        for handle in threads {
            let _ = handle.join();
        }
    }
}

fn worker_loop(shard: Arc<ShardQueue>, cfg: DiskWriterConfig) {
    let mut files: HashMap<u64, FileCoalescer> = HashMap::new();

    loop {
        let next_deadline = files
            .values()
            .filter_map(|f| f.oldest_enqueued)
            .min()
            .map(|oldest| oldest + cfg.coalesce_flush_deadline);

        let cmd = {
            let mut q = shard.queue.lock().unwrap();
            if q.is_empty() {
                if let Some(deadline) = next_deadline {
                    let now = Instant::now();
                    if deadline > now {
                        let (guard, _) = shard.cv.wait_timeout(q, deadline - now).unwrap();
                        q = guard;
                    }
                } else {
                    q = shard.cv.wait(q).unwrap();
                }
            }
            q.pop_front()
        };

        match cmd {
            Some(WorkerCmd::RegisterFile { key, file }) => {
                files.insert(key, FileCoalescer::new(file));
            }
            Some(WorkerCmd::Write {
                key,
                offset,
                data,
                _permit,
            }) => {
                if let Some(fc) = files.get_mut(&key) {
                    fc.insert(offset, data, _permit, cfg.coalesce_max_bytes);
                    if fc.pending_bytes >= cfg.coalesce_target_bytes {
                        fc.flush_ready(cfg.coalesce_target_bytes, cfg.coalesce_flush_deadline);
                    }
                }
            }
            Some(WorkerCmd::Drain { key, ack }) => {
                let res = match files.get_mut(&key) {
                    Some(fc) => fc.drain_all(),
                    None => Ok(()),
                };
                let _ = ack.send(res);
            }
            Some(WorkerCmd::FlushBarrier { key, ack }) => {
                let res = match files.get_mut(&key) {
                    Some(fc) => fc.drain_all().and_then(|()| {
                        flush_file_data(&fc.file).map_err(|e| {
                            if is_disk_full_error(&e) {
                                Fault::new("DISK_FULL", format!("flush failed (disk full): {e}"), true)
                            } else {
                                Fault::storage_error(format!("FlushFileBuffers failed: {e}"), true)
                            }
                        })
                    }),
                    None => Ok(()),
                };
                let _ = ack.send(res);
            }
            Some(WorkerCmd::CloseFile { key, ack }) => {
                let res = match files.remove(&key) {
                    Some(mut fc) => fc.drain_all().and_then(|()| {
                        flush_file_data(&fc.file).map_err(|e| {
                            Fault::storage_error(format!("FlushFileBuffers on close failed: {e}"), true)
                        })
                    }),
                    None => Ok(()),
                };
                let _ = ack.send(res);
            }
            Some(WorkerCmd::Discard { key, ack }) => {
                files.remove(&key);
                let _ = ack.send(());
            }
            Some(WorkerCmd::Shutdown) => {
                for (_, mut fc) in files.drain() {
                    let _ = fc.drain_all();
                    let _ = flush_file_data(&fc.file);
                }
                break;
            }
            None => {
                // Coalescing flush timer elapsed: flush any aged chunks.
                for fc in files.values_mut() {
                    fc.flush_ready(cfg.coalesce_target_bytes, cfg.coalesce_flush_deadline);
                }
            }
        }
    }
}
