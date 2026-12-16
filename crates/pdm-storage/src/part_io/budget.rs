//! Application-level virtual free-space budgeting for sparse files (`architecture.md` §4.2).
//!
//! Because NTFS sparse files do not reserve physical clusters upfront, `SpaceBudget` tracks
//! `virtual_reserved = Σ(remaining_bytes of active tasks on volume)` and verifies
//! `volume_free_bytes - virtual_reserved - safety_margin` before admitting new tasks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pdm_core::Fault;

use crate::platform::query_volume_free_bytes;

/// Default safety margin left unallocated on each volume (256 MiB).
pub const DEFAULT_SAFETY_MARGIN_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Default)]
struct BudgetInner {
    /// Total virtual remaining bytes reserved per volume root.
    reserved_by_volume: HashMap<PathBuf, u64>,
}

/// Thread-safe application-level free-space budget shared across all tasks in `PartStore`.
#[derive(Clone)]
pub struct SpaceBudget {
    safety_margin: u64,
    inner: Arc<Mutex<BudgetInner>>,
}

impl Default for SpaceBudget {
    fn default() -> Self {
        Self::new(DEFAULT_SAFETY_MARGIN_BYTES)
    }
}

impl SpaceBudget {
    pub fn new(safety_margin: u64) -> Self {
        Self {
            safety_margin,
            inner: Arc::new(Mutex::new(BudgetInner::default())),
        }
    }

    /// Reserves `remaining_bytes` on `volume_root`, verifying that live OS free space covers
    /// `already_reserved + remaining_bytes + safety_margin`.
    pub fn reserve(
        &self,
        volume_root: PathBuf,
        check_dir: &Path,
        remaining_bytes: u64,
    ) -> Result<SpaceReservation, Fault> {
        let free_bytes = query_volume_free_bytes(check_dir).map_err(|e| {
            Fault::storage_error(format!("failed to query free space: {e}"), true)
        })?;
        self.reserve_with_free(volume_root, free_bytes, remaining_bytes)
    }

    /// Deterministic testable variant accepting an explicit `free_bytes` reading.
    pub fn reserve_with_free(
        &self,
        volume_root: PathBuf,
        free_bytes: u64,
        remaining_bytes: u64,
    ) -> Result<SpaceReservation, Fault> {
        let mut guard = self.inner.lock().unwrap();
        let current = *guard.reserved_by_volume.get(&volume_root).unwrap_or(&0);
        let needed = current
            .saturating_add(remaining_bytes)
            .saturating_add(self.safety_margin);
        if remaining_bytes > 0 && free_bytes < needed {
            return Err(Fault::new(
                "DISK_FULL",
                format!(
                    "insufficient disk space on volume {}: free={} bytes, needed={} bytes (including {} safety margin)",
                    volume_root.display(),
                    free_bytes,
                    needed,
                    self.safety_margin
                ),
                true,
            ));
        }

        let entry = guard
            .reserved_by_volume
            .entry(volume_root.clone())
            .or_insert(0);
        *entry = entry.saturating_add(remaining_bytes);

        Ok(SpaceReservation {
            budget: self.clone(),
            volume_root,
            reserved: Mutex::new(remaining_bytes),
        })
    }

    /// Returns the total virtual bytes currently reserved for `volume_root`.
    pub fn reserved_for(&self, volume_root: &Path) -> u64 {
        let guard = self.inner.lock().unwrap();
        *guard.reserved_by_volume.get(volume_root).unwrap_or(&0)
    }

    fn adjust(&self, volume_root: &Path, delta_release: u64) {
        if delta_release == 0 {
            return;
        }
        let mut guard = self.inner.lock().unwrap();
        if let Some(val) = guard.reserved_by_volume.get_mut(volume_root) {
            *val = val.saturating_sub(delta_release);
            if *val == 0 {
                guard.reserved_by_volume.remove(volume_root);
            }
        }
    }
}

/// RAII handle tracking a single task's virtual remaining-byte reservation.
/// Automatically releases any remaining reservation on `Drop`.
pub struct SpaceReservation {
    budget: SpaceBudget,
    volume_root: PathBuf,
    reserved: Mutex<u64>,
}

impl SpaceReservation {
    /// Updates the remaining bytes still needed by this task (monotonic decrease as chunks land).
    pub fn update_remaining(&self, new_remaining: u64) {
        let mut guard = self.reserved.lock().unwrap();
        if new_remaining < *guard {
            let delta = *guard - new_remaining;
            *guard = new_remaining;
            self.budget.adjust(&self.volume_root, delta);
        }
    }

    /// Releases the entire reservation immediately (e.g. on publish or cancel).
    pub fn release_all(&self) {
        self.update_remaining(0);
    }

    pub fn current_reserved(&self) -> u64 {
        *self.reserved.lock().unwrap()
    }
}

impl Drop for SpaceReservation {
    fn drop(&mut self) {
        self.release_all();
    }
}
