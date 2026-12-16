//! Feature-split storage crate for PDM:
//! - `db`: 13-table `STRICT` SQLite WAL repository, migrations, Windows DPAPI credential envelope,
//!   and startup crash recovery (`pdm-daemon`).
//! - `part-io`: Zero-merge NTFS/Unix sparse offset writer, bounded coalescing disk workers,
//!   192-byte `.pdm.meta` v1 + 64 KiB completion bitmap, and Defender-resilient atomic publication (`pdm-transfer`).

pub mod path_util;
pub mod platform;

#[cfg(feature = "db")]
pub mod db;

#[cfg(feature = "part-io")]
pub mod part_io;
