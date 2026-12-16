//! Zero-merge storage engine (`PartStore` implementing `pdm_core::Store`,
//! `PartSink` implementing `pdm_core::Sink`).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hmac::{Hmac, Mac};
use pdm_core::{
    AllocationMode, CHUNK_BYTES, Fault, Layout, Ledger, MetaFlags, MetaHeaderV1, Op,
    PDM_META_HEADER_LEN, PDM_META_VERSION, Sink, StorageCapabilities, Store, TaskId,
};
use sha2::{Digest, Sha256};

use crate::path_util::{StagingPaths, collision_candidate, staging_paths_for};
use crate::platform::{
    AtomicRenameOutcome, OwnedPath, FileIdentity, configure_sparse_and_eof, file_identity, file_logical_len,
    is_file_sparse, probe_volume_capabilities, read_exact_at, try_atomic_rename_no_replace,
    write_mark_of_the_web,
};

use super::budget::{DEFAULT_SAFETY_MARGIN_BYTES, SpaceBudget, SpaceReservation};
use super::meta::{
    bitmap_len_for_units, bitmap_set, count_completed_bytes, is_bitmap_complete,
    load_meta_with_fallback, normalize_bitmap, write_meta_atomic,
};
use super::writer::{DiskWriterConfig, DiskWriterPool};

type HmacSha256 = Hmac<Sha256>;

/// File collision resolution policy during atomic publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
    /// Atomically find the next unused `stem (n).ext` name without overwriting existing files.
    #[default]
    Rename,
    /// Fail publication with `PATH_CONFLICT` if the destination already exists.
    Fail,
}

/// Default Windows Defender / AV sharing-violation exponential backoff schedule (ms).
pub const DEFAULT_PUBLISH_RETRY_DELAYS_MS: &[u64] = &[50, 100, 200, 400, 800, 1600, 3200, 5000];

/// Configuration for `PartStore`.
#[derive(Clone, Debug)]
pub struct PartStoreConfig {
    pub hmac_key: [u8; 32],
    pub writer: DiskWriterConfig,
    pub space_safety_margin_bytes: u64,
    pub conflict_policy: ConflictPolicy,
    pub mark_of_the_web: bool,
    pub publish_retry_delays_ms: Vec<u64>,
    pub infer_missing_extension: bool,
}

impl Default for PartStoreConfig {
    fn default() -> Self {
        Self {
            hmac_key: [0x5A; 32],
            writer: DiskWriterConfig::default(),
            space_safety_margin_bytes: DEFAULT_SAFETY_MARGIN_BYTES,
            conflict_policy: ConflictPolicy::Rename,
            mark_of_the_web: true,
            publish_retry_delays_ms: DEFAULT_PUBLISH_RETRY_DELAYS_MS.to_vec(),
            infer_missing_extension: false,
        }
    }
}

/// Explicit per-task options for `PartStore::open_task` (used by `pdm-transfer`).
#[derive(Clone, Debug)]
pub struct OpenTaskOptions {
    pub task_id: TaskId,
    pub identity_key: Vec<u8>,
    pub layout: Layout,
    pub execution_epoch: u64,
    pub strong_validator: bool,
    pub expected_sha256: Option<[u8; 32]>,
    pub conflict_policy: Option<ConflictPolicy>,
    pub mark_of_the_web: Option<bool>,
    pub infer_missing_extension: Option<bool>,
}

/// Zero-merge file storage factory implementing `pdm_core::Store`.
pub struct PartStore {
    execution: Option<(TaskId, u64, Option<[u8; 32]>)>,
    staging: Arc<Mutex<Vec<OwnedPath>>>,
    publication: Arc<Mutex<Vec<OwnedPath>>>,
    config: PartStoreConfig,
    writer_pool: Arc<DiskWriterPool>,
    space_budget: SpaceBudget,
}

impl Default for PartStore {
    fn default() -> Self {
        Self::new(PartStoreConfig::default())
    }
}

impl PartStore {
    /// Isolate a single execution's publish result while sharing disk workers and reservations.
    pub fn for_execution(&self) -> Self {
        Self {
            config: self.config.clone(),
            writer_pool: self.writer_pool.clone(),
            space_budget: self.space_budget.clone(),
            publication: Default::default(),
            execution: None,
            staging: Default::default(),
        }
    }

    pub fn published_path(&self) -> Option<PathBuf> {
        self.publication.lock().unwrap().first().map(|p| p.path.clone())
    }

    pub fn bind(&self, id: TaskId, epoch: u64, sha: Option<[u8;32]>) -> Self {
        let mut store = self.for_execution();
        store.execution = Some((id, epoch, sha));
        store
    }

    pub fn owned_paths(&self, published: bool) -> Vec<OwnedPath> {
        if published { self.publication.lock().unwrap().clone() }
        else { self.staging.lock().unwrap().clone() }
    }

    pub fn new(config: PartStoreConfig) -> Self {
        let writer_pool = Arc::new(DiskWriterPool::new(config.writer.clone()));
        let space_budget = SpaceBudget::new(config.space_safety_margin_bytes);
        Self {
            publication: Default::default(),
            execution: None,
            staging: Default::default(),
            config,
            writer_pool,
            space_budget,
        }
    }

    pub fn space_budget(&self) -> &SpaceBudget {
        &self.space_budget
    }

    /// Computes the HMAC-SHA256 identity binding tag for `identity_key`.
    pub fn compute_identity_hmac(&self, identity_key: &[u8]) -> [u8; 32] {
        let mut mac =
            HmacSha256::new_from_slice(&self.config.hmac_key).expect("HMAC key accepts any size");
        mac.update(b"PDM-IDENTITY-v1\0");
        mac.update(identity_key);
        mac.finalize().into_bytes().into()
    }

    /// Opens or recovers a `PartSink` with full task options (usable directly by `pdm-transfer`).
    pub fn open_task(&self, opts: OpenTaskOptions) -> Result<Arc<PartSink>, Fault> {
        self.open_with_policy(opts, None)
    }

    fn open_with_policy(
        &self,
        opts: OpenTaskOptions,
        policy: Option<pdm_core::storage::ResumePolicy>,
    ) -> Result<Arc<PartSink>, Fault> {
        if opts.layout.files.is_empty() {
            return Err(Fault::invalid_state("Layout.files must not be empty"));
        }

        let unit_size = opts.layout.unit_bytes.unwrap_or(CHUNK_BYTES);
        if unit_size == 0 {
            return Err(Fault::invalid_state("Layout.unit_bytes must be > 0"));
        }

        let primary_final = &opts.layout.files[0].0;
        let primary_dir = primary_final
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(primary_dir).map_err(|e| {
            Fault::storage_error(
                format!(
                    "failed to create destination directory {}: {e}",
                    primary_dir.display()
                ),
                false,
            )
        })?;

        let probe = probe_volume_capabilities(primary_dir).map_err(|e| {
            Fault::storage_error(format!("failed to probe volume capabilities: {e}"), true)
        })?;

        let total_known_size = compute_layout_total_size(&opts.layout);
        if let Some(total) = total_known_size
            && total > probe.capabilities.max_file_size
        {
            return Err(Fault::storage_error(
                format!(
                    "file size {total} bytes exceeds {} maximum file size ({} bytes)",
                    probe.filesystem_name, probe.capabilities.max_file_size
                ),
                false,
            ));
        }

        let short_id = uuid::Uuid::from_bytes(opts.task_id).simple().to_string();
        let identity_hmac = self.compute_identity_hmac(&opts.identity_key);
        let primary_staging = staging_paths_for(primary_final, &short_id);

        // Older HTTP sessions keyed both the filename and header by the validator hash.
        // Validate the entire previous checkpoint before adopting it into the task namespace.
        if !primary_staging.part.try_exists().unwrap_or(true) && opts.layout.files.len() == 1 {
            let legacy_id: TaskId = blake3::hash(&opts.identity_key).as_bytes()[..16].try_into().unwrap();
            for id in [opts.task_id, legacy_id] {
                let old = staging_paths_for(primary_final, &hex_short_id(&id));
                if let RecoveryOutcome::Resumed { mut header, bitmap, .. } = try_recover_existing(
                    &old, &id, &identity_hmac, total_known_size, unit_size,
                ) {
                    header.task_id = opts.task_id;
                    header.execution_epoch = opts.execution_epoch;
                    write_meta_atomic(&primary_staging.meta_tmp, &primary_staging.meta,
                        &primary_staging.meta_bak, &header, &bitmap, &[])
                        .map_err(|e| Fault::storage_error(e.to_string(), true))?;
                    atomic_publish_file_with_retry(&old.part, &primary_staging.part,
                        ConflictPolicy::Fail, &self.config.publish_retry_delays_ms)?;
                    break;
                }
            }
        }

        // Attempt crash-safe recovery from `.pdm.meta` (with `.pdm.meta.bak` fallback).
        let mut recovered = try_recover_existing(
            &primary_staging,
            &opts.task_id,
            &identity_hmac,
            total_known_size,
            unit_size,
        );

        if let Some(policy) = &policy
            && matches!(recovered, RecoveryOutcome::Reset { .. })
            && primary_staging.part.try_exists().unwrap_or(true)
        {
            // Preserve the previous checkpoint until a new one is committed.
            // A confirmed move can reopen only a weak, same-size part owned
            // by this task. The engine checks its samples before any write.
            let mut alternate = policy
                .legacy_identity
                .as_deref()
                .map(|key| self.compute_identity_hmac(key));
            if policy.confirm_sample_resume
                && !policy.strong
                && total_known_size.is_some()
                && let Ok(Some(previous)) =
                    load_meta_with_fallback(&primary_staging.meta, &primary_staging.meta_bak)
                && !previous
                    .decoded
                    .header
                    .flags
                    .contains(MetaFlags::STRONG_VALIDATOR)
                && previous
                    .decoded
                    .header
                    .flags
                    .contains(MetaFlags::KNOWN_LENGTH)
            {
                alternate = Some(previous.decoded.header.identity_hmac);
            }
            if let Some(binding) = alternate {
                recovered = try_recover_existing(
                    &primary_staging,
                    &opts.task_id,
                    &binding,
                    total_known_size,
                    unit_size,
                );
            }
        }
        let (
            generation,
            execution_epoch,
            checkpoint_seq,
            durable_bitmap,
            known_logical_len,
            eof_observed,
            recovered_from_backup,
            existing_valid,
            prior_generation,
        ) = match recovered {
            RecoveryOutcome::Resumed {
                header,
                bitmap,
                from_backup,
            } => {
                let eof_obs = header.flags.contains(MetaFlags::EOF_OBSERVED);
                let next_epoch = opts.execution_epoch;
                (
                    header.generation,
                    next_epoch,
                    header.checkpoint_seq,
                    bitmap,
                    header.known_logical_len,
                    eof_obs,
                    from_backup,
                    true,
                    header.generation,
                )
            }
            RecoveryOutcome::Reset { prev_generation } => {
                if policy.is_some() && primary_staging.part.try_exists().unwrap_or(true) {
                    return Err(Fault::new(
                        "SOURCE_CHANGED",
                        "HTTP checkpoint identity or file changed. Original part preserved.",
                        false,
                    ));
                }
                let initial_units = total_known_size.map_or(0, |s| s.div_ceil(unit_size));
                let bitmap = vec![0u8; bitmap_len_for_units(initial_units)];
                (
                    prev_generation.saturating_add(1),
                    opts.execution_epoch,
                    0,
                    bitmap,
                    0,
                    false,
                    false,
                    false,
                    prev_generation,
                )
            }
        };
        let _ = prior_generation;

        // Calculate virtual remaining bytes to reserve on the destination volume.
        let durable_bytes = match total_known_size {
            Some(total) => count_completed_bytes(&durable_bitmap, total, unit_size),
            None => count_completed_bytes(&durable_bitmap, known_logical_len, unit_size),
        };
        let remaining_to_reserve = total_known_size
            .map(|total| total.saturating_sub(durable_bytes))
            .unwrap_or(0);
        let reservation = self.space_budget.reserve(
            probe.volume_root.clone(),
            primary_dir,
            remaining_to_reserve,
        )?;

        // Open or create `.pdm.part` handles for every file in `layout.files`.
        let mut part_files = Vec::with_capacity(opts.layout.files.len());
        let mut effective_sparse = probe.capabilities.allocation == AllocationMode::Sparse;
        let mut primary_file_identity = FileIdentity::default();

        for (idx, (final_path, maybe_len)) in opts.layout.files.iter().enumerate() {
            if let Some(parent) = final_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(|e| {
                    Fault::storage_error(format!("failed to create dir {}: {e}", parent.display()), false)
                })?;
            }
            let staging = if idx == 0 {
                primary_staging.clone()
            } else {
                staging_paths_for(final_path, &format!("{short_id}f{idx}"))
            };

            let file = if existing_valid && staging.part.exists() {
                let f = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&staging.part)
                    .map_err(|e| {
                        Fault::storage_error(
                            format!("failed to reopen part file {}: {e}", staging.part.display()),
                            true,
                        )
                    })?;
                if idx == 0 {
                    effective_sparse = is_file_sparse(&f).unwrap_or(false);
                }
                f
            } else {
                if staging.part.exists() {
                    let previous = load_meta_with_fallback(&staging.meta, &staging.meta_bak)
                        .ok().flatten().map(|m| m.decoded.header)
                        .filter(|h| h.task_id == opts.task_id)
                        .ok_or_else(|| Fault::storage_error("unowned staging file", false))?;
                    OwnedPath { path: staging.part.clone(), directory: false,
                        identity: FileIdentity { volume_id: previous.volume_id, file_id: previous.part_file_id } }
                        .remove().map_err(|e| Fault::storage_error(e.to_string(), false))?;
                }
                let f = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&staging.part)
                    .map_err(|e| {
                        Fault::storage_error(
                            format!("failed to create part file {}: {e}", staging.part.display()),
                            true,
                        )
                    })?;
                if probe.capabilities.allocation == AllocationMode::Sparse {
                    let sparse_ok = configure_sparse_and_eof(&f, *maybe_len).map_err(|e| {
                        Fault::storage_error(
                            format!(
                                "failed to configure sparse EOF on {}: {e}",
                                staging.part.display()
                            ),
                            true,
                        )
                    })?;
                    if !sparse_ok {
                        effective_sparse = false;
                    }
                }
                f
            };

            let fid = file_identity(&file).map_err(|e| {
                Fault::storage_error(format!("failed to query FileIdentity: {e}"), true)
            })?;
            if idx == 0 {
                primary_file_identity = fid;
            }

            let arc_file = Arc::new(file);
            part_files.push(PartFileSlot {
                final_path: final_path.clone(),
                staging,
                handle: Some(arc_file),
                writer_key: None,
                identity: fid,
            });
        }

        for slot in &mut part_files {
            slot.writer_key = Some(self.writer_pool.register_file(slot.handle.as_ref().unwrap().clone()));
        }
        let mut flags = MetaFlags(0);
        if total_known_size.is_some() {
            flags.0 |= MetaFlags::KNOWN_LENGTH;
        }
        if opts.strong_validator {
            flags.0 |= MetaFlags::STRONG_VALIDATOR;
        }
        if eof_observed {
            flags.0 |= MetaFlags::EOF_OBSERVED;
        }
        if effective_sparse {
            flags.0 |= MetaFlags::SPARSE;
        } else if !probe.capabilities.supports_random_write {
            flags.0 |= MetaFlags::SEQUENTIAL_ONLY;
        }
        if opts.layout.unit_bytes.is_some_and(|u| u != CHUNK_BYTES) {
            flags.0 |= MetaFlags::VARIABLE_UNITS;
        }

        let mut capabilities = probe.capabilities;
        if !effective_sparse && capabilities.allocation == AllocationMode::Sparse {
            capabilities.allocation = AllocationMode::SequentialGrowth;
            capabilities.supports_random_write = false;
            capabilities.max_write_ahead = Some(crate::platform::DEFAULT_SEQUENTIAL_WRITE_AHEAD);
        }

        let conflict_policy = opts.conflict_policy.unwrap_or(self.config.conflict_policy);
        let mark_of_the_web = opts.mark_of_the_web.unwrap_or(self.config.mark_of_the_web);
        let infer_missing_extension = opts
            .infer_missing_extension
            .unwrap_or(self.config.infer_missing_extension);

        *self.staging.lock().unwrap() = part_files.iter().map(|slot| OwnedPath {
            path: slot.staging.part.clone(), identity: slot.identity, directory: false,
        }).collect();
        let sink = PartSink {
            publication: self.publication.clone(),
            task_id: opts.task_id,
            identity_hmac,
            layout: opts.layout,
            unit_size,
            capabilities,
            writer_pool: Arc::clone(&self.writer_pool),
            conflict_policy,
            mark_of_the_web,
            infer_missing_extension,
            publish_retry_delays_ms: self.config.publish_retry_delays_ms.clone(),
            expected_sha256: opts.expected_sha256,
            primary_staging,
            primary_file_identity,
            recovered_from_backup,
            reservation,
            state: Mutex::new(SinkState {
                generation,
                execution_epoch,
                checkpoint_seq,
                flags,
                total_bytes: total_known_size,
                known_logical_len,
                accepted_bitmap: durable_bitmap.clone(),
                durable_bitmap,
                next_lease_id: 1,
                active_leases: HashMap::new(),
                files: part_files,
                published: false,
                published_paths: Vec::new(),
            }),
        };

        Ok(Arc::new(sink))
    }
}

impl Store for PartStore {
    fn open(&self, key: Vec<u8>, layout: Layout) -> Op<'_, Arc<dyn Sink>> {
        // Legacy callers may supply an opaque resource key without an execution context.
        let (task_id, execution_epoch, expected_sha256) = self.execution.unwrap_or_else(|| {
            let id = key.as_slice().try_into().unwrap_or_else(|_| *uuid::Uuid::new_v4().as_bytes());
            (id, 0, None)
        });
        self.open_for_task(pdm_core::storage::StoreRequest { resume_policy: None,
            task_id, execution_epoch, expected_sha256, resource_identity: key, directory_root: None,
        }, layout)
    }

    fn open_for_task(&self, request: pdm_core::storage::StoreRequest, layout: Layout) -> Op<'_, Arc<dyn Sink>> {
        Box::pin(async move {
            let sink = self.open_with_policy(
                OpenTaskOptions {
                    task_id: request.task_id,
                    strong_validator: request.resume_policy.as_ref().is_none_or(|p| p.strong),
                    identity_key: request.resource_identity,
                    layout,
                    execution_epoch: request.execution_epoch,
                    expected_sha256: request
                        .expected_sha256
                        .or_else(|| self.execution.and_then(|e| e.2)),
                    conflict_policy: None,
                    mark_of_the_web: None,
                    infer_missing_extension: None,
                },
                request.resume_policy,
            )?;
            // A crash before the first data checkpoint must still leave a verifiable part.
            if sink.state.lock().unwrap().checkpoint_seq == 0 {
                sink.checkpoint(None).await?;
            }
            Ok(sink as Arc<dyn Sink>)
        })
    }
}

struct PartFileSlot {
    final_path: PathBuf,
    staging: StagingPaths,
    handle: Option<Arc<File>>,
    writer_key: Option<u64>,
    identity: FileIdentity,
}

struct ActiveLease {
    span: Range<u64>,
}

struct SinkState {
    generation: u64,
    execution_epoch: u64,
    checkpoint_seq: u64,
    flags: MetaFlags,
    total_bytes: Option<u64>,
    known_logical_len: u64,
    accepted_bitmap: Vec<u8>,
    durable_bitmap: Vec<u8>,
    next_lease_id: u64,
    active_leases: HashMap<u64, ActiveLease>,
    files: Vec<PartFileSlot>,
    published: bool,
    published_paths: Vec<PathBuf>,
}

/// Active per-task zero-merge storage sink implementing `pdm_core::Sink`.
pub struct PartSink {
    publication: Arc<Mutex<Vec<OwnedPath>>>,
    task_id: TaskId,
    identity_hmac: [u8; 32],
    layout: Layout,
    unit_size: u64,
    capabilities: StorageCapabilities,
    writer_pool: Arc<DiskWriterPool>,
    conflict_policy: ConflictPolicy,
    mark_of_the_web: bool,
    infer_missing_extension: bool,
    publish_retry_delays_ms: Vec<u64>,
    expected_sha256: Option<[u8; 32]>,
    primary_staging: StagingPaths,
    primary_file_identity: FileIdentity,
    recovered_from_backup: bool,
    reservation: SpaceReservation,
    state: Mutex<SinkState>,
}

impl PartSink {
    /// Returns the negotiated volume capabilities (`Sparse` vs `SequentialGrowth`, write-ahead cap).
    pub fn capabilities(&self) -> StorageCapabilities {
        self.capabilities
    }

    /// Returns the staging paths for the primary file (`.pdm.part`, `.pdm.meta`, `.tmp`, `.bak`).
    pub fn primary_staging(&self) -> &StagingPaths {
        &self.primary_staging
    }

    /// Returns the OS `FileIdentity` (Volume ID + 128-bit `FILE_ID_INFO`) of the primary `.pdm.part`.
    pub fn primary_file_identity(&self) -> FileIdentity {
        self.state
            .lock()
            .unwrap()
            .files
            .first()
            .map(|f| f.identity)
            .unwrap_or(self.primary_file_identity)
    }

    /// Returns the OS `FileIdentity` for every `.pdm.part` file slot in the layout.
    pub fn file_identities(&self) -> Vec<FileIdentity> {
        self.state
            .lock()
            .unwrap()
            .files
            .iter()
            .map(|f| f.identity)
            .collect()
    }

    /// Returns `true` if open recovered state from `.pdm.meta.bak` after primary `.pdm.meta` corruption.
    pub fn recovered_from_backup(&self) -> bool {
        self.recovered_from_backup
    }

    /// Returns the resolved final path(s) after `publish()` completes (reflecting collision renaming).
    pub fn published_paths(&self) -> Vec<PathBuf> {
        self.state.lock().unwrap().published_paths.clone()
    }

    /// Returns the current `MetaFlags`.
    pub fn flags(&self) -> MetaFlags {
        self.state.lock().unwrap().flags
    }

    /// Returns the current virtual bytes reserved in `SpaceBudget`.
    pub fn reserved_bytes(&self) -> u64 {
        self.reservation.current_reserved()
    }

    /// Maps logical range `[offset, offset + len)` across `layout.extents` into physical
    /// `(file_idx_or_pad, local_offset, slice_start, slice_len)` segments.
    fn map_logical_range(&self, offset: u64, len: usize) -> Result<Vec<MappedSlice>, Fault> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| Fault::invalid_state("logical offset overflow"))?;

        // Fast path for single-file Growing or empty extents.
        if self.layout.extents.is_empty() {
            if self.layout.files.len() == 1 {
                return Ok(vec![MappedSlice {
                    target: Some((0, offset)),
                    buf_range: 0..len,
                }]);
            }
            return Err(Fault::invalid_state(
                "multi-file layout requires explicit extents",
            ));
        }

        let mut slices = Vec::new();
        let mut covered = 0u64;
        for ext in &self.layout.extents {
            if ext.logical.end <= offset || ext.logical.start >= end {
                continue;
            }
            let overlap_start = offset.max(ext.logical.start);
            let overlap_end = end.min(ext.logical.end);
            let slice_len = (overlap_end - overlap_start) as usize;
            let buf_start = (overlap_start - offset) as usize;
            let target = ext.target.map(|(file_idx, base_off)| {
                (file_idx as usize, base_off + (overlap_start - ext.logical.start))
            });
            slices.push(MappedSlice {
                target,
                buf_range: buf_start..buf_start + slice_len,
            });
            covered += slice_len as u64;
        }

        if covered != len as u64 {
            return Err(Fault::invalid_state(format!(
                "logical span {offset}..{end} exceeds layout extents"
            )));
        }
        Ok(slices)
    }

    async fn run_checkpoint_internal(
        &self,
        eof: Option<u64>,
        extra_flags: u32,
    ) -> Result<u64, Fault> {
        // Phase 1: Snapshot accepted bitmap and metadata under lock.
        let (
            file_keys,
            mut bitmap_snapshot,
            generation,
            execution_epoch,
            next_seq,
            flags,
            total_bytes,
            known_logical_len,
            unit_count,
            durable_bytes,
        ) = {
            let mut st = self.state.lock().unwrap();
            if st.published {
                return Err(Fault::invalid_state("cannot checkpoint after publish"));
            }
            st.flags.0 |= extra_flags;
            if let Some(eof_len) = eof {
                st.flags.0 |= MetaFlags::EOF_OBSERVED;
                st.known_logical_len = eof_len;
                if st.total_bytes.is_none() {
                    st.total_bytes = Some(eof_len);
                    st.flags.0 |= MetaFlags::KNOWN_LENGTH;
                }
            }
            let logical_len = st.total_bytes.unwrap_or(st.known_logical_len);
            let unit_count = logical_len.div_ceil(self.unit_size);
            normalize_bitmap(&mut st.accepted_bitmap, unit_count);
            let snap = st.accepted_bitmap.clone();
            let durable_bytes = count_completed_bytes(&snap, logical_len, self.unit_size);
            let next_seq = st.checkpoint_seq.saturating_add(1);
            let keys: Vec<u64> = st.files.iter().filter_map(|f| f.writer_key).collect();
            (
                keys,
                snap,
                st.generation,
                st.execution_epoch,
                next_seq,
                st.flags,
                st.total_bytes.unwrap_or(0),
                st.known_logical_len,
                unit_count,
                durable_bytes,
            )
        };

        // Phase 2 (strict durability barrier): Drain all coalesced writes AND `FlushFileBuffers`
        // on every `.pdm.part` file handle BEFORE writing `.pdm.meta.tmp`.
        for key in file_keys {
            self.writer_pool.flush_barrier(key).await?;
        }

        // Phase 3: Write `.pdm.meta.tmp` + flush -> atomic `ReplaceFileW` to `.pdm.meta` (retaining `.bak`).
        normalize_bitmap(&mut bitmap_snapshot, unit_count);
        let primary_fid = self.primary_file_identity();
        let header = MetaHeaderV1 {
            version: PDM_META_VERSION,
            header_len: PDM_META_HEADER_LEN,
            flags,
            task_id: self.task_id,
            generation,
            execution_epoch,
            checkpoint_seq: next_seq,
            total_bytes,
            known_logical_len,
            unit_size: self.unit_size,
            unit_count,
            durable_bytes,
            bitmap_len: bitmap_snapshot.len() as u64,
            ext_len: 0,
            identity_hmac: self.identity_hmac,
            part_file_id: primary_fid.file_id,
            volume_id: primary_fid.volume_id,
            body_len: bitmap_snapshot.len() as u64,
            body_crc32c: 0,
            header_crc32c: 0,
        };

        write_meta_atomic(
            &self.primary_staging.meta_tmp,
            &self.primary_staging.meta,
            &self.primary_staging.meta_bak,
            &header,
            &bitmap_snapshot,
            &[],
        )
        .map_err(|e| Fault::storage_error(format!("failed to commit .pdm.meta: {e}"), true))?;

        // Phase 4: Promote durable snapshot in memory and update space reservation.
        {
            let mut st = self.state.lock().unwrap();
            if next_seq > st.checkpoint_seq {
                st.checkpoint_seq = next_seq;
                st.durable_bitmap = bitmap_snapshot;
            }
            if let Some(total) = st.total_bytes {
                self.reservation
                    .update_remaining(total.saturating_sub(durable_bytes));
            }
        }

        Ok(next_seq)
    }

    async fn close_all_handles(&self) -> Result<(), Fault> {
        let keys: Vec<u64> = {
            let mut st = self.state.lock().unwrap();
            let mut out = Vec::new();
            for slot in &mut st.files {
                if let Some(k) = slot.writer_key.take() {
                    out.push(k);
                }
                slot.handle = None;
            }
            out
        };
        for key in keys {
            self.writer_pool.close_file(key).await?;
        }
        Ok(())
    }

    fn verify_expected_sha256(&self, total_bytes: u64) -> Result<(), Fault> {
        let Some(expected) = self.expected_sha256 else {
            return Ok(());
        };
        let handle = {
            let st = self.state.lock().unwrap();
            st.files[0].handle.clone()
        };
        let file = match handle {
            Some(f) => f,
            None => Arc::new(
                OpenOptions::new()
                    .read(true)
                    .open(&self.primary_staging.part)
                    .map_err(|e| {
                        Fault::storage_error(format!("failed to open part for SHA-256: {e}"), true)
                    })?,
            ),
        };

        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut offset = 0u64;
        while offset < total_bytes {
            let to_read = ((total_bytes - offset) as usize).min(buf.len());
            read_exact_at(&file, offset, &mut buf[..to_read]).map_err(|e| {
                Fault::storage_error(format!("SHA-256 read failed at offset {offset}: {e}"), true)
            })?;
            hasher.update(&buf[..to_read]);
            offset += to_read as u64;
        }
        let actual: [u8; 32] = hasher.finalize().into();
        if actual != expected {
            return Err(Fault::new(
                "CHECKSUM_MISMATCH",
                "SHA-256 verification failed on downloaded file",
                false,
            ));
        }
        Ok(())
    }

    /// Sniffs the first 4 KiB via `infer` when the destination filename has no extension and
    /// `infer_missing_extension` is enabled.
    fn maybe_infer_extension(&self, final_path: &Path, total_bytes: u64) -> PathBuf {
        if !self.infer_missing_extension || final_path.extension().is_some() || total_bytes == 0 {
            return final_path.to_path_buf();
        }
        let Ok(file) = OpenOptions::new().read(true).open(&self.primary_staging.part) else {
            return final_path.to_path_buf();
        };
        let to_read = (total_bytes as usize).min(4096);
        let mut sample = vec![0u8; to_read];
        if read_exact_at(&file, 0, &mut sample).is_err() {
            return final_path.to_path_buf();
        }
        if let Some(kind) = infer::get(&sample) {
            let ext = kind.extension();
            if !ext.is_empty() {
                let mut new_name = final_path.as_os_str().to_os_string();
                new_name.push(".");
                new_name.push(ext);
                return PathBuf::from(new_name);
            }
        }
        final_path.to_path_buf()
    }
}

struct MappedSlice {
    target: Option<(usize, u64)>,
    buf_range: Range<usize>,
}

impl Drop for PartSink {
    fn drop(&mut self) {
        if let Ok(st) = self.state.get_mut() {
            for slot in &mut st.files {
                if let Some(key) = slot.writer_key.take() { self.writer_pool.discard(key); }
            }
        }
    }
}

impl Sink for PartSink {
    fn resume(&self) -> Op<'_, Ledger> {
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            let eof = if st.flags.contains(MetaFlags::EOF_OBSERVED) || st.total_bytes.is_some() {
                st.total_bytes.or(Some(st.known_logical_len))
            } else {
                None
            };
            Ok(Ledger {
                generation: st.generation,
                bits: st.durable_bitmap.clone(),
                eof,
            })
        })
    }

    fn claim(&self, span: Range<u64>) -> Op<'_, u64> {
        Box::pin(async move {
            if span.start >= span.end {
                return Err(Fault::invalid_state("claim span must be non-empty"));
            }
            let mut st = self.state.lock().unwrap();
            if st.published {
                return Err(Fault::invalid_state("cannot claim lease after publish"));
            }
            for active in st.active_leases.values() {
                if span.start < active.span.end && active.span.start < span.end {
                    return Err(Fault::invalid_state(format!(
                        "claim span {}..{} overlaps active lease {}..{}",
                        span.start, span.end, active.span.start, active.span.end
                    )));
                }
            }
            let lease_id = st.next_lease_id;
            st.next_lease_id = st.next_lease_id.saturating_add(1);
            st.active_leases.insert(lease_id, ActiveLease { span });
            Ok(lease_id)
        })
    }

    fn release(&self, lease: u64) -> Op<'_, ()> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.active_leases.remove(&lease);
            Ok(())
        })
    }

    fn write(&self, lease: u64, at: u64, data: Vec<u8>) -> Op<'_, Vec<u8>> {
        Box::pin(async move {
            let len = data.len();
            if len == 0 {
                return Ok(data);
            }
            let end = at
                .checked_add(len as u64)
                .ok_or_else(|| Fault::invalid_state("write offset overflow"))?;

            let mapped = self.map_logical_range(at, len)?;

            // Validate active lease and collect target writer keys.
            let targets: Vec<(Option<u64>, u64, Range<usize>)> = {
                let mut st = self.state.lock().unwrap();
                if st.published {
                    return Err(Fault::invalid_state("cannot write after publish"));
                }
                let active = st.active_leases.get(&lease).ok_or_else(|| {
                    Fault::invalid_state(format!("unknown or released lease {lease}"))
                })?;
                if at < active.span.start || end > active.span.end {
                    return Err(Fault::invalid_state(format!(
                        "write {at}..{end} outside lease {}..{}",
                        active.span.start, active.span.end
                    )));
                }
                if end > st.known_logical_len {
                    st.known_logical_len = end;
                }
                let mut out = Vec::with_capacity(mapped.len());
                for slice in mapped {
                    match slice.target {
                        Some((file_idx, local_off)) => {
                            let wk = st.files.get(file_idx).and_then(|f| f.writer_key).ok_or_else(
                                || Fault::invalid_state("target file handle is closed"),
                            )?;
                            out.push((Some(wk), local_off, slice.buf_range));
                        }
                        None => {
                            // Virtual BitTorrent v2 pad block: discard without disk write.
                            out.push((None, 0, slice.buf_range));
                        }
                    }
                }
                out
            };

            if targets.len() == 1 {
                if let Some(wk) = targets[0].0 {
                    let local_off = targets[0].1;
                    self.writer_pool.enqueue_write(wk, local_off, data).await?;
                }
                Ok(Vec::new())
            } else {
                for (maybe_wk, local_off, range) in targets {
                    if let Some(wk) = maybe_wk {
                        self.writer_pool
                            .enqueue_write(wk, local_off, data[range].to_vec())
                            .await?;
                    }
                }
                let mut recycled = data;
                recycled.clear();
                Ok(recycled)
            }
        })
    }

    fn read(&self, span: Range<u64>) -> Op<'_, Vec<u8>> {
        Box::pin(async move {
            if span.start >= span.end {
                return Ok(Vec::new());
            }
            let len = usize::try_from(span.end - span.start)
                .map_err(|_| Fault::invalid_state("read span too large"))?;
            let mapped = self.map_logical_range(span.start, len)?;

            // Collect writer keys to drain and file handles to read.
            let (keys_to_drain, read_ops) = {
                let st = self.state.lock().unwrap();
                let mut keys = Vec::new();
                let mut ops = Vec::with_capacity(mapped.len());
                for slice in mapped {
                    match slice.target {
                        Some((file_idx, local_off)) => {
                            let slot = st
                                .files
                                .get(file_idx)
                                .ok_or_else(|| Fault::invalid_state("invalid file_idx"))?;
                            if let Some(wk) = slot.writer_key
                                && !keys.contains(&wk)
                            {
                                keys.push(wk);
                            }
                            let handle = match &slot.handle {
                                Some(h) => Arc::clone(h),
                                None => Arc::new(
                                    OpenOptions::new()
                                        .read(true)
                                        .open(&slot.staging.part)
                                        .map_err(|e| {
                                            Fault::storage_error(
                                                format!("failed to open part for read: {e}"),
                                                true,
                                            )
                                        })?,
                                ),
                            };
                            ops.push((Some((handle, local_off)), slice.buf_range));
                        }
                        None => ops.push((None, slice.buf_range)),
                    }
                }
                (keys, ops)
            };

            // Drain coalesced writes before reading so `read()` always observes prior `write()`.
            for wk in keys_to_drain {
                self.writer_pool.drain(wk).await?;
            }

            let mut out = vec![0u8; len];
            for (target, range) in read_ops {
                if let Some((file, local_off)) = target {
                    read_exact_at(&file, local_off, &mut out[range]).map_err(|e| {
                        Fault::storage_error(
                            format!("read failed at offset {local_off}: {e}"),
                            true,
                        )
                    })?;
                }
            }
            Ok(out)
        })
    }

    fn accept(&self, lease: u64, units: Range<u64>) -> Op<'_, ()> {
        Box::pin(async move {
            if units.start >= units.end {
                return Ok(());
            }
            let mut st = self.state.lock().unwrap();
            if st.published {
                return Err(Fault::invalid_state("cannot accept units after publish"));
            }
            let active = st.active_leases.get(&lease).ok_or_else(|| {
                Fault::invalid_state(format!("cannot accept on unknown/released lease {lease}"))
            })?;
            let byte_start = units
                .start
                .checked_mul(self.unit_size)
                .ok_or_else(|| Fault::invalid_state("unit start overflow"))?;
            let raw_byte_end = units
                .end
                .checked_mul(self.unit_size)
                .ok_or_else(|| Fault::invalid_state("unit end overflow"))?;
            let effective_end = match st.total_bytes {
                Some(total) => raw_byte_end.min(total),
                None if st.known_logical_len > byte_start => raw_byte_end.min(st.known_logical_len),
                None => raw_byte_end,
            };
            if byte_start < active.span.start || effective_end > active.span.end {
                return Err(Fault::invalid_state(format!(
                    "accepted units {}..{} (bytes {}..{}) exceed lease {}..{}",
                    units.start, units.end, byte_start, effective_end, active.span.start, active.span.end
                )));
            }

            for unit in units {
                bitmap_set(&mut st.accepted_bitmap, unit);
            }
            if let Some(total) = st.total_bytes {
                let done = count_completed_bytes(&st.accepted_bitmap, total, self.unit_size);
                self.reservation
                    .update_remaining(total.saturating_sub(done));
            }
            Ok(())
        })
    }

    fn checkpoint(&self, eof: Option<u64>) -> Op<'_, u64> {
        Box::pin(async move { self.run_checkpoint_internal(eof, 0).await })
    }

    fn external_target(&self) -> Op<'_, PathBuf> {
        Box::pin(async move {
            // Release all open handles so external muxer (e.g. `ffmpeg -c copy`) can write directly.
            self.close_all_handles().await?;
            Ok(self.primary_staging.part.clone())
        })
    }

    fn seal_external(&self, size: u64) -> Op<'_, ()> {
        Box::pin(async move {
            let meta = std::fs::metadata(&self.primary_staging.part).map_err(|e| {
                Fault::storage_error(
                    format!(
                        "external target {} missing: {e}",
                        self.primary_staging.part.display()
                    ),
                    false,
                )
            })?;
            if meta.len() != size {
                return Err(Fault::storage_error(
                    format!(
                        "external target size mismatch: expected {size}, actual {}",
                        meta.len()
                    ),
                    false,
                ));
            }

            let refreshed_fid = crate::platform::file_identity_from_path(&self.primary_staging.part)
                .unwrap_or_else(|_| self.primary_file_identity());
            let unit_count = size.div_ceil(self.unit_size);
            {
                let mut st = self.state.lock().unwrap();
                if let Some(slot) = st.files.first_mut() {
                    slot.identity = refreshed_fid;
                }
                st.total_bytes = Some(size);
                st.known_logical_len = size;
                st.flags.0 |= MetaFlags::KNOWN_LENGTH | MetaFlags::EOF_OBSERVED;
                st.accepted_bitmap.clear();
                for u in 0..unit_count {
                    bitmap_set(&mut st.accepted_bitmap, u);
                }
                normalize_bitmap(&mut st.accepted_bitmap, unit_count);
            }

            self.run_checkpoint_internal(Some(size), 0).await?;
            Ok(())
        })
    }

    fn set_output_extension(&self, extension: &str) -> Result<(), Fault> {
        if !matches!(extension, "mkv" | "mp4" | "webm" | "m4a") {
            return Err(Fault::storage_error("Invalid output container", false));
        }
        self.state.lock().unwrap().files[0]
            .final_path
            .set_extension(extension);
        Ok(())
    }

    fn publish(&self) -> Op<'_, ()> {
        Box::pin(async move {
            // Step 1: Verify completeness (all units accepted).
            let (total_bytes, file_keys) = {
                let st = self.state.lock().unwrap();
                if st.published {
                    return Ok(());
                }
                let logical_len = match st.total_bytes {
                    Some(t) => t,
                    None if st.flags.contains(MetaFlags::EOF_OBSERVED) => st.known_logical_len,
                    None => {
                        return Err(Fault::invalid_state(
                            "cannot publish unknown-length stream before EOF checkpoint",
                        ));
                    }
                };
                let unit_count = logical_len.div_ceil(self.unit_size);
                if !is_bitmap_complete(&st.accepted_bitmap, unit_count) {
                    return Err(Fault::invalid_state(
                        "cannot publish incomplete download (missing accepted units)",
                    ));
                }
                let keys: Vec<u64> = st.files.iter().filter_map(|f| f.writer_key).collect();
                (logical_len, keys)
            };

            // Step 2: Drain & flush `.pdm.part` before verification.
            for key in file_keys {
                self.writer_pool.flush_barrier(key).await?;
            }

            // Step 3: Optional SHA-256 verification.
            self.verify_expected_sha256(total_bytes)?;
            let extra_flags = if self.expected_sha256.is_some() {
                MetaFlags::FINALIZING | MetaFlags::VERIFIED
            } else {
                MetaFlags::FINALIZING
            };

            // Step 4: Optional magic-byte extension refinement (first 4 KiB via `infer`).
            let adjusted_primary = {
                let st = self.state.lock().unwrap();
                self.maybe_infer_extension(&st.files[0].final_path, total_bytes)
            };

            // Step 5: Durable checkpoint with `MetaFlags::FINALIZING`.
            self.run_checkpoint_internal(Some(total_bytes), extra_flags)
                .await?;

            // Step 6: Close ALL open handles to `.pdm.part` before atomic rename.
            self.close_all_handles().await?;

            // Step 7: Same-volume non-overwriting atomic rename with Windows Defender retry backoff.
            let rename_pairs: Vec<(PathBuf, PathBuf, FileIdentity)> = {
                let st = self.state.lock().unwrap();
                st.files
                    .iter()
                    .enumerate()
                    .map(|(idx, slot)| {
                        let dst = if idx == 0 {
                            adjusted_primary.clone()
                        } else {
                            slot.final_path.clone()
                        };
                        (slot.staging.part.clone(), dst, slot.identity)
                    })
                    .collect()
            };

            let mut resolved_paths = Vec::with_capacity(rename_pairs.len());
            let mut receipt = Vec::new();
            for (part_path, target_path, identity) in rename_pairs {
                let mut entry = OwnedPath {path: part_path.clone(), identity, directory: false};
                entry.verify().map_err(|e| Fault::storage_error(e.to_string(), false))?;
                let final_path = atomic_publish_file_with_retry(
                    &part_path,
                    &target_path,
                    self.conflict_policy,
                    &self.publish_retry_delays_ms,
                )?;
                if self.mark_of_the_web {
                    write_mark_of_the_web(&final_path);
                }
                entry.path = final_path.clone();
                entry.verify().map_err(|e| Fault::storage_error(e.to_string(), false))?;
                receipt.push(entry);
                resolved_paths.push(final_path);
            }

            // Step 8: Clean up `.pdm.meta`, `.pdm.meta.bak`, `.pdm.meta.tmp` after rename succeeds.
            for sidecar in [
                &self.primary_staging.meta,
                &self.primary_staging.meta_bak,
                &self.primary_staging.meta_tmp,
            ] {
                if sidecar.exists() {
                    let _ = std::fs::remove_file(sidecar);
                }
            }

            // Step 9: Release virtual space reservation and record published paths.
            self.reservation.release_all();
            {
                let mut st = self.state.lock().unwrap();
                st.published = true;
                *self.publication.lock().unwrap() = receipt;
                st.published_paths = resolved_paths;
            }
            Ok(())
        })
    }
}

/// Performs atomic same-volume non-overwriting rename with collision numbering and
/// jittered exponential backoff for Windows Defender / AV sharing violations.
pub fn atomic_publish_file_with_retry(
    part_path: &Path,
    target_path: &Path,
    conflict_policy: ConflictPolicy,
    retry_delays_ms: &[u64],
) -> Result<PathBuf, Fault> {
    let mut candidate = target_path.to_path_buf();
    let mut collision_index: u32 = 0;

    loop {
        let mut lock_attempt = 0usize;
        loop {
            match try_atomic_rename_no_replace(part_path, &candidate) {
                AtomicRenameOutcome::Renamed => return Ok(candidate),
                AtomicRenameOutcome::AlreadyExists => match conflict_policy {
                    ConflictPolicy::Fail => {
                        return Err(Fault::new(
                            "PATH_CONFLICT",
                            format!("destination already exists: {}", candidate.display()),
                            false,
                        ));
                    }
                    ConflictPolicy::Rename => {
                        collision_index += 1;
                        if collision_index > 10_000 {
                            return Err(Fault::storage_error(
                                "exceeded maximum collision rename attempts (10000)",
                                false,
                            ));
                        }
                        candidate = if part_path.is_dir() {
                            let mut name = target_path.file_name().unwrap_or_default().to_owned();
                            name.push(format!(" ({collision_index})"));
                            target_path.with_file_name(name)
                        } else { collision_candidate(target_path, collision_index) };
                        break;
                    }
                },
                AtomicRenameOutcome::TransientLock(err) => {
                    if lock_attempt >= retry_delays_ms.len() {
                        return Err(Fault::new(
                            "FILE_LOCKED",
                            format!(
                                "cannot finalize {}: file locked by another process ({err}); retry will publish without re-downloading",
                                part_path.display()
                            ),
                            true,
                        ));
                    }
                    let base_ms = retry_delays_ms[lock_attempt];
                    let jitter_ms = jitter_20_percent(base_ms);
                    lock_attempt += 1;
                    if jitter_ms > 0 {
                        std::thread::sleep(Duration::from_millis(jitter_ms));
                    }
                }
                AtomicRenameOutcome::Error(err) => {
                    return Err(Fault::storage_error(
                        format!(
                            "atomic rename failed {} -> {}: {err}",
                            part_path.display(),
                            candidate.display()
                        ),
                        true,
                    ));
                }
            }
        }
    }
}

enum RecoveryOutcome {
    Resumed {
        header: MetaHeaderV1,
        bitmap: Vec<u8>,
        from_backup: bool,
    },
    Reset {
        prev_generation: u64,
    },
}

fn try_recover_existing(
    staging: &StagingPaths,
    task_id: &TaskId,
    expected_identity_hmac: &[u8; 32],
    expected_total_size: Option<u64>,
    expected_unit_size: u64,
) -> RecoveryOutcome {
    if !staging.part.exists() {
        return RecoveryOutcome::Reset { prev_generation: 0 };
    }
    let loaded = match load_meta_with_fallback(&staging.meta, &staging.meta_bak) {
        Ok(Some(l)) => l,
        _ => return RecoveryOutcome::Reset { prev_generation: 0 },
    };
    let hdr = loaded.decoded.header;
    let prev_gen = hdr.generation;

    if hdr.task_id != *task_id {
        return RecoveryOutcome::Reset {
            prev_generation: prev_gen,
        };
    }
    if !constant_time_eq_32(&hdr.identity_hmac, expected_identity_hmac) {
        return RecoveryOutcome::Reset {
            prev_generation: prev_gen,
        };
    }
    if hdr.unit_size != expected_unit_size {
        return RecoveryOutcome::Reset {
            prev_generation: prev_gen,
        };
    }
    if let Some(exp_size) = expected_total_size
        && hdr.flags.contains(MetaFlags::KNOWN_LENGTH)
        && hdr.total_bytes != exp_size
    {
        return RecoveryOutcome::Reset {
            prev_generation: prev_gen,
        };
    }

    // Verify `.pdm.part` OS FileIdentity (volume_id + 128-bit file_id) and physical coverage.
    let Ok(part_file) = OpenOptions::new().read(true).open(&staging.part) else {
        return RecoveryOutcome::Reset {
            prev_generation: prev_gen,
        };
    };
    let Ok(actual_id) = file_identity(&part_file) else {
        return RecoveryOutcome::Reset {
            prev_generation: prev_gen,
        };
    };
    if actual_id.volume_id != hdr.volume_id || actual_id.file_id != hdr.part_file_id {
        return RecoveryOutcome::Reset {
            prev_generation: prev_gen,
        };
    }
    if let Ok(actual_len) = file_logical_len(&part_file)
        && hdr.durable_bytes > 0
        && actual_len < hdr.durable_bytes
    {
        return RecoveryOutcome::Reset {
            prev_generation: prev_gen,
        };
    }

    RecoveryOutcome::Resumed {
        header: hdr,
        bitmap: loaded.decoded.bitmap,
        from_backup: loaded.recovered_from_backup,
    }
}

fn compute_layout_total_size(layout: &Layout) -> Option<u64> {
    if !layout.extents.is_empty() {
        return layout.extents.iter().map(|e| e.logical.end).max();
    }
    if layout.files.len() == 1 {
        return layout.files[0].1;
    }
    let mut sum = 0u64;
    for (_, maybe_len) in &layout.files {
        sum = sum.checked_add((*maybe_len)?)?;
    }
    Some(sum)
}

fn hex_short_id(task_id: &TaskId) -> String {
    let mut s = String::with_capacity(8);
    for &b in &task_id[..4] {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn jitter_20_percent(base_ms: u64) -> u64 {
    if base_ms == 0 {
        return 0;
    }
    let rand_byte = uuid::Uuid::new_v4().as_bytes()[0] as u64;
    // Map 0..=255 -> 80%..=120% of base_ms.
    let factor = 80 + (rand_byte * 40) / 255;
    (base_ms * factor) / 100
}
