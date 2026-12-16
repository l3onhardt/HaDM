//! OS-level filesystem and volume primitives (Windows Win32 via `windows-sys`, Unix fallback).
//!
//! Strictly excludes `SetFileValidData` (security/privilege hazard) and never mixes sequential
//! `read`/`write`/`seek` with explicit-offset `seek_write`/`seek_read` on `.pdm.part` handles.

use std::fs::File;
use std::io;
use std::path::PathBuf;

use pdm_core::StorageCapabilities;

/// Stable OS file identity (Windows 64-bit Volume Serial + 128-bit `FILE_ID_INFO`, or Unix dev+ino).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct FileIdentity {
    pub volume_id: u64,
    pub file_id: [u8; 16],
}

impl FileIdentity {
    pub const BYTE_LEN: usize = 24;

    pub fn to_bytes(self) -> [u8; Self::BYTE_LEN] {
        let mut out = [0u8; Self::BYTE_LEN];
        out[0..8].copy_from_slice(&self.volume_id.to_le_bytes());
        out[8..24].copy_from_slice(&self.file_id);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::BYTE_LEN {
            return None;
        }
        let volume_id = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
        let mut file_id = [0u8; 16];
        file_id.copy_from_slice(&bytes[8..24]);
        Some(Self { volume_id, file_id })
    }
}

/// Identity captured before publication. Directories are explicit entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedPath {
    pub path: PathBuf,
    pub identity: FileIdentity,
    pub directory: bool,
}

impl OwnedPath {
    pub fn verify(&self) -> io::Result<()> {
        let meta = self.path.symlink_metadata()?;
        if meta.file_type().is_symlink() || meta.is_dir() != self.directory
            || file_identity_from_path(&self.path)? != self.identity {
            return Err(io::Error::other("file identity changed"));
        }
        Ok(())
    }

    #[cfg(windows)]
    pub fn remove(&self) -> io::Result<()> {
        use std::os::windows::{fs::{OpenOptionsExt, MetadataExt}, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::*;
        // DELETE through the verified handle, so a path swap cannot redirect deletion.
        let handle = std::fs::OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.path)?;
        let meta = handle.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || meta.is_dir() != self.directory || file_identity(&handle)? != self.identity {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "file identity changed"));
        }
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        let ok = unsafe { SetFileInformationByHandle(handle.as_raw_handle(), FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(), std::mem::size_of_val(&disposition) as u32) };
        if ok == 0 { return Err(io::Error::last_os_error()); }
        Ok(())
    }

    #[cfg(unix)]
    pub fn remove(&self) -> io::Result<()> {
        self.verify().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if self.directory { std::fs::remove_dir(&self.path) } else { std::fs::remove_file(&self.path) }
    }
}

/// Result of probing a target directory's backing volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeProbe {
    pub capabilities: StorageCapabilities,
    pub volume_root: PathBuf,
    pub volume_serial: u64,
    pub filesystem_name: String,
    pub free_bytes_available: u64,
    pub total_bytes: u64,
}

/// Default write coalescing size (512 KiB).
pub const DEFAULT_PREFERRED_WRITE_SIZE: usize = 512 * 1024;
/// Default bounded write-ahead frontier for `SequentialGrowth` volumes (32 MiB).
pub const DEFAULT_SEQUENTIAL_WRITE_AHEAD: u64 = 32 * 1024 * 1024;
/// FAT32 maximum file size (`4 GiB - 1`).
pub const FAT32_MAX_FILE_SIZE: u64 = 4_294_967_295;

/// Outcome of a non-overwriting atomic rename attempt.
#[derive(Debug)]
pub enum AtomicRenameOutcome {
    Renamed,
    AlreadyExists,
    TransientLock(io::Error),
    Error(io::Error),
}

/// Returns `true` if `err` represents a disk-full OS error (`ERROR_DISK_FULL`, `ERROR_HANDLE_DISK_FULL`, `ENOSPC`).
pub fn is_disk_full_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL};
        if let Some(code) = err.raw_os_error() {
            let code = code as u32;
            return code == ERROR_DISK_FULL || code == ERROR_HANDLE_DISK_FULL;
        }
    }
    #[cfg(unix)]
    {
        if err.raw_os_error() == Some(28) {
            return true;
        }
    }
    false
}

/// Explicit-offset write-all loop (never mutates sequential stream state with `seek`/`write`).
pub fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;

    while !buf.is_empty() {
        #[cfg(windows)]
        let res = file.seek_write(buf, offset);
        #[cfg(unix)]
        let res = file.write_at(buf, offset);

        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole buffer at offset",
                ));
            }
            Ok(n) => {
                buf = &buf[n..];
                offset = offset.checked_add(n as u64).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "file offset overflow")
                })?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Explicit-offset read-exact loop.
pub fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;

    while !buf.is_empty() {
        #[cfg(windows)]
        let res = file.seek_read(buf, offset);
        #[cfg(unix)]
        let res = file.read_at(buf, offset);

        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer at offset",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset = offset.checked_add(n as u64).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "file offset overflow")
                })?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ================================================================================================
// Windows Implementation
// ================================================================================================
#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};

    use pdm_core::{AllocationMode, StorageCapabilities};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_LOCK_VIOLATION,
        ERROR_SHARING_VIOLATION, HANDLE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_SPARSE_FILE, FILE_BASIC_INFO,
        FILE_END_OF_FILE_INFO, FILE_ID_INFO, FILE_STANDARD_INFO, FileBasicInfo,
        FileEndOfFileInfo, FileIdInfo, FileStandardInfo, FlushFileBuffers,
        GetDiskFreeSpaceExW, GetDriveTypeW, GetFileInformationByHandle,
        GetFileInformationByHandleEx, GetVolumeInformationW, GetVolumePathNameW, MoveFileExW,
        REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;

    use super::{
        AtomicRenameOutcome, DEFAULT_PREFERRED_WRITE_SIZE, DEFAULT_SEQUENTIAL_WRITE_AHEAD,
        FAT32_MAX_FILE_SIZE, FileIdentity, VolumeProbe,
    };

    const DRIVE_REMOTE: u32 = 4;
    /// `FILE_SUPPORTS_SPARSE_FILES` from `winnt.h` (volume supports sparse files).
    const FILE_SUPPORTS_SPARSE_FILES: u32 = 0x0000_0040;
    const ERROR_UNABLE_TO_MOVE_REPLACEMENT: u32 = 1176;
    const ERROR_UNABLE_TO_MOVE_REPLACEMENT_2: u32 = 1177;

    /// Converts a path to a null-terminated UTF-16 buffer, applying `\\?\` extended-length
    /// prefix for long absolute paths (`>= 240` chars) so Windows 260-char MAX_PATH never trips.
    pub(super) fn to_wide_path(path: &Path) -> Vec<u16> {
        let normalized = maybe_extended_length(path);
        OsStr::new(&normalized)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub(super) fn maybe_extended_length(path: &Path) -> PathBuf {
        let s = path.to_string_lossy();
        if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
            return path.to_path_buf();
        }
        if path.is_absolute() && s.len() >= 240 {
            let replaced = s.replace('/', "\\");
            if let Some(unc) = replaced.strip_prefix(r"\\") {
                return PathBuf::from(format!(r"\\?\UNC\{unc}"));
            }
            return PathBuf::from(format!(r"\\?\{replaced}"));
        }
        path.to_path_buf()
    }

    pub fn flush_file_data(file: &File) -> io::Result<()> {
        let handle = file.as_raw_handle() as HANDLE;
        // SAFETY: `file` holds a valid open Win32 file handle for the duration of this call.
        let ok = unsafe { FlushFileBuffers(handle) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn file_identity(file: &File) -> io::Result<FileIdentity> {
        let handle = file.as_raw_handle() as HANDLE;
        let mut info: FILE_ID_INFO = unsafe { zeroed() };
        // SAFETY: Valid handle and properly sized output struct for `FileIdInfo`.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&mut info as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok != 0 {
            return Ok(FileIdentity {
                volume_id: info.VolumeSerialNumber,
                file_id: info.FileId.Identifier,
            });
        }

        // Fallback for FAT32/older filesystems that do not support 128-bit `FileIdInfo`.
        let mut legacy: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        let ok = unsafe { GetFileInformationByHandle(handle, &mut legacy) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file_id = [0u8; 16];
        file_id[0..4].copy_from_slice(&legacy.nFileIndexLow.to_le_bytes());
        file_id[4..8].copy_from_slice(&legacy.nFileIndexHigh.to_le_bytes());
        Ok(FileIdentity {
            volume_id: legacy.dwVolumeSerialNumber as u64,
            file_id,
        })
    }

    pub fn file_identity_from_path(path: &Path) -> io::Result<FileIdentity> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES};
        let opened = OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(maybe_extended_length(path))?;
        file_identity(&opened)
    }

    pub fn is_file_sparse(file: &File) -> io::Result<bool> {
        let handle = file.as_raw_handle() as HANDLE;
        let mut basic: FILE_BASIC_INFO = unsafe { zeroed() };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((basic.FileAttributes & FILE_ATTRIBUTE_SPARSE_FILE) != 0)
    }

    pub fn file_logical_len(file: &File) -> io::Result<u64> {
        let handle = file.as_raw_handle() as HANDLE;
        let mut std_info: FILE_STANDARD_INFO = unsafe { zeroed() };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileStandardInfo,
                (&mut std_info as *mut FILE_STANDARD_INFO).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(std_info.EndOfFile.max(0) as u64)
    }

    /// Sets `FSCTL_SET_SPARSE` on an empty newly created file, then sets logical EOF via
    /// `SetFileInformationByHandle(FileEndOfFileInfo)` (strictly NEVER `SetFileValidData`).
    /// Returns `Ok(true)` if sparse mode is active, or `Ok(false)` if sparse is unsupported and
    /// caller should fall back to `SequentialGrowth`.
    pub fn configure_sparse_and_eof(file: &File, target_size: Option<u64>) -> io::Result<bool> {
        let handle = file.as_raw_handle() as HANDLE;
        let mut bytes_returned: u32 = 0;

        // SAFETY: `FSCTL_SET_SPARSE` takes NULL input/output buffers when marking sparse=true.
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_SET_SPARSE,
                null(),
                0,
                null_mut(),
                0,
                &mut bytes_returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Ok(false);
        }

        if !is_file_sparse(file)? {
            return Ok(false);
        }

        if let Some(size) = target_size {
            if size > i64::MAX as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "target file size exceeds i64::MAX",
                ));
            }
            let eof_info = FILE_END_OF_FILE_INFO {
                EndOfFile: size as i64,
            };
            // SAFETY: Valid file handle and `FILE_END_OF_FILE_INFO` struct.
            let ok = unsafe {
                SetFileInformationByHandle(
                    handle,
                    FileEndOfFileInfo,
                    (&eof_info as *const FILE_END_OF_FILE_INFO).cast(),
                    size_of::<FILE_END_OF_FILE_INFO>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let actual_eof = file_logical_len(file)?;
            if actual_eof != size {
                return Err(io::Error::other(format!(
                    "expected EOF {size} after FileEndOfFileInfo, observed {actual_eof}"
                )));
            }
        }

        Ok(true)
    }

    /// Queries volume capabilities and free space for `dir` (or nearest existing ancestor).
    pub fn probe_volume_capabilities(dir: &Path) -> io::Result<VolumeProbe> {
        let mut existing = dir.to_path_buf();
        while !existing.exists() {
            if !existing.pop() {
                existing = std::env::current_dir()?;
                break;
            }
        }
        let abs = std::fs::canonicalize(&existing).unwrap_or(existing);
        let wide_dir = to_wide_path(&abs);

        let mut vol_path_buf = vec![0u16; 1024];
        // SAFETY: Valid null-terminated wide path and output buffer.
        let ok = unsafe {
            GetVolumePathNameW(
                wide_dir.as_ptr(),
                vol_path_buf.as_mut_ptr(),
                vol_path_buf.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let vol_len = vol_path_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(vol_path_buf.len());
        let vol_root_str = String::from_utf16_lossy(&vol_path_buf[..vol_len]);
        let volume_root = PathBuf::from(&vol_root_str);

        let mut fs_name_buf = [0u16; 64];
        let mut vol_serial: u32 = 0;
        let mut max_comp_len: u32 = 0;
        let mut fs_flags: u32 = 0;
        let ok = unsafe {
            GetVolumeInformationW(
                vol_path_buf.as_ptr(),
                null_mut(),
                0,
                &mut vol_serial,
                &mut max_comp_len,
                &mut fs_flags,
                fs_name_buf.as_mut_ptr(),
                fs_name_buf.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let fs_len = fs_name_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fs_name_buf.len());
        let filesystem_name = String::from_utf16_lossy(&fs_name_buf[..fs_len]);

        let drive_type = unsafe { GetDriveTypeW(vol_path_buf.as_ptr()) };
        let is_remote = drive_type == DRIVE_REMOTE || vol_root_str.starts_with(r"\\");

        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                vol_path_buf.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        let fs_upper = filesystem_name.to_ascii_uppercase();
        let supports_sparse = (fs_flags & FILE_SUPPORTS_SPARSE_FILES) != 0;

        let capabilities = if fs_upper == "FAT32" || fs_upper == "FAT" {
            StorageCapabilities {
                allocation: AllocationMode::SequentialGrowth,
                supports_random_write: false,
                max_file_size: FAT32_MAX_FILE_SIZE,
                preferred_write_size: DEFAULT_PREFERRED_WRITE_SIZE,
                max_write_ahead: Some(DEFAULT_SEQUENTIAL_WRITE_AHEAD),
            }
        } else if supports_sparse && !is_remote && (fs_upper == "NTFS" || fs_upper == "REFS") {
            StorageCapabilities {
                allocation: AllocationMode::Sparse,
                supports_random_write: true,
                max_file_size: i64::MAX as u64,
                preferred_write_size: DEFAULT_PREFERRED_WRITE_SIZE,
                max_write_ahead: None,
            }
        } else {
            StorageCapabilities {
                allocation: AllocationMode::SequentialGrowth,
                supports_random_write: false,
                max_file_size: i64::MAX as u64,
                preferred_write_size: DEFAULT_PREFERRED_WRITE_SIZE,
                max_write_ahead: Some(DEFAULT_SEQUENTIAL_WRITE_AHEAD),
            }
        };

        Ok(VolumeProbe {
            capabilities,
            volume_root,
            volume_serial: vol_serial as u64,
            filesystem_name,
            free_bytes_available: free_avail,
            total_bytes,
        })
    }

    /// Queries current quota-aware free bytes on the volume backing `dir`.
    pub fn query_volume_free_bytes(dir: &Path) -> io::Result<u64> {
        let mut existing = dir.to_path_buf();
        while !existing.exists() {
            if !existing.pop() {
                existing = std::env::current_dir()?;
                break;
            }
        }
        let wide = to_wide_path(&existing);
        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(free_avail)
        }
    }

    /// Atomically installs `tmp_path` into `meta_path`:
    /// - First checkpoint (when `meta_path` does not exist): same-volume non-overwriting rename.
    /// - Subsequent checkpoints: `ReplaceFileW(meta_path, tmp_path, bak_path, REPLACEFILE_IGNORE_MERGE_ERRORS, ...)`,
    ///   retaining `.bak` for partial-failure recovery and avoiding unsupported `REPLACEFILE_WRITE_THROUGH`.
    pub fn atomic_replace_meta(
        tmp_path: &Path,
        meta_path: &Path,
        bak_path: &Path,
    ) -> io::Result<()> {
        let wide_tmp = to_wide_path(tmp_path);
        let wide_meta = to_wide_path(meta_path);
        let wide_bak = to_wide_path(bak_path);

        if !meta_path.exists() {
            let ok = unsafe { MoveFileExW(wide_tmp.as_ptr(), wide_meta.as_ptr(), 0) };
            if ok != 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            let code = err.raw_os_error().unwrap_or(0) as u32;
            if code != ERROR_ALREADY_EXISTS && code != ERROR_FILE_EXISTS {
                return Err(err);
            }
        }

        // Retry briefly on transient AV scanner locks on `.pdm.meta`.
        let delays = [10u64, 25, 50, 100, 200];
        let mut last_err = None;
        for attempt in 0..=delays.len() {
            let ok = unsafe {
                ReplaceFileW(
                    wide_meta.as_ptr(),
                    wide_tmp.as_ptr(),
                    wide_bak.as_ptr(),
                    REPLACEFILE_IGNORE_MERGE_ERRORS,
                    null_mut(),
                    null_mut(),
                )
            };
            if ok != 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            let code = err.raw_os_error().unwrap_or(0) as u32;
            let is_transient = matches!(
                code,
                ERROR_SHARING_VIOLATION
                    | ERROR_LOCK_VIOLATION
                    | ERROR_ACCESS_DENIED
                    | ERROR_UNABLE_TO_MOVE_REPLACEMENT
                    | ERROR_UNABLE_TO_MOVE_REPLACEMENT_2
            );
            last_err = Some(err);
            if !is_transient || attempt == delays.len() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(delays[attempt]));
        }

        Err(last_err.unwrap_or_else(|| io::Error::other("ReplaceFileW failed")))
    }

    /// Performs a single same-volume **non-overwriting** atomic rename (`MoveFileExW(..., 0)`).
    pub fn try_atomic_rename_no_replace(src: &Path, dst: &Path) -> AtomicRenameOutcome {
        let wide_src = to_wide_path(src);
        let wide_dst = to_wide_path(dst);
        let ok = unsafe { MoveFileExW(wide_src.as_ptr(), wide_dst.as_ptr(), 0) };
        if ok != 0 {
            return AtomicRenameOutcome::Renamed;
        }
        let err = io::Error::last_os_error();
        let code = err.raw_os_error().unwrap_or(0) as u32;
        if code == ERROR_ALREADY_EXISTS || code == ERROR_FILE_EXISTS || dst.symlink_metadata().is_ok() {
            AtomicRenameOutcome::AlreadyExists
        } else if code == ERROR_SHARING_VIOLATION || code == ERROR_LOCK_VIOLATION {
            AtomicRenameOutcome::TransientLock(err)
        } else if code == ERROR_ACCESS_DENIED {
            // Distinguish transient AV scan lock from permanent ACL denial by checking whether
            // source exists and parent directory is writable/accessible.
            if src.exists() && dst.parent().is_some_and(Path::exists) {
                AtomicRenameOutcome::TransientLock(err)
            } else {
                AtomicRenameOutcome::Error(err)
            }
        } else {
            AtomicRenameOutcome::Error(err)
        }
    }

    /// Writes Windows Mark of the Web (`Zone.Identifier` ADS, `ZoneId=3`) without leaking URLs.
    /// Silently ignores failures on non-NTFS volumes (FAT32/exFAT).
    pub fn write_mark_of_the_web(final_path: &Path) {
        use std::io::Write;
        let mut ads = final_path.as_os_str().to_os_string();
        ads.push(":Zone.Identifier");
        if let Ok(mut f) = OpenOptions::new().create(true).write(true).truncate(true).open(ads) {
            let _ = f.write_all(b"[ZoneTransfer]\r\nZoneId=3\r\n");
        }
    }
}

// ================================================================================================
// Non-Windows (Unix) Fallback Implementation
// ================================================================================================
#[cfg(not(windows))]
mod imp {
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::path::{Path, PathBuf};

    use pdm_core::{AllocationMode, StorageCapabilities};

    use super::{AtomicRenameOutcome, DEFAULT_PREFERRED_WRITE_SIZE, FileIdentity, VolumeProbe};

    pub fn flush_file_data(file: &File) -> io::Result<()> {
        file.sync_data()
    }

    pub fn file_identity(file: &File) -> io::Result<FileIdentity> {
        let meta = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let mut file_id = [0u8; 16];
            file_id[0..8].copy_from_slice(&meta.ino().to_le_bytes());
            Ok(FileIdentity {
                volume_id: meta.dev(),
                file_id,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            Ok(FileIdentity::default())
        }
    }

    pub fn file_identity_from_path(path: &Path) -> io::Result<FileIdentity> {
        let f = OpenOptions::new().read(true).open(path)?;
        file_identity(&f)
    }

    pub fn is_file_sparse(_file: &File) -> io::Result<bool> {
        Ok(true)
    }

    pub fn file_logical_len(file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.len())
    }

    pub fn configure_sparse_and_eof(file: &File, target_size: Option<u64>) -> io::Result<bool> {
        if let Some(size) = target_size {
            file.set_len(size)?;
        }
        Ok(true)
    }

    pub fn probe_volume_capabilities(dir: &Path) -> io::Result<VolumeProbe> {
        let root = dir.ancestors().last().unwrap_or(Path::new("/")).to_path_buf();
        Ok(VolumeProbe {
            capabilities: StorageCapabilities {
                allocation: AllocationMode::Sparse,
                supports_random_write: true,
                max_file_size: i64::MAX as u64,
                preferred_write_size: DEFAULT_PREFERRED_WRITE_SIZE,
                max_write_ahead: None,
            },
            volume_root: root,
            volume_serial: 0,
            filesystem_name: "unix".to_string(),
            free_bytes_available: u64::MAX / 2,
            total_bytes: u64::MAX / 2,
        })
    }

    pub fn query_volume_free_bytes(_dir: &Path) -> io::Result<u64> {
        Ok(u64::MAX / 2)
    }

    pub fn atomic_replace_meta(
        tmp_path: &Path,
        meta_path: &Path,
        bak_path: &Path,
    ) -> io::Result<()> {
        if meta_path.exists() {
            let _ = fs::copy(meta_path, bak_path);
        }
        fs::rename(tmp_path, meta_path)?;
        if let Some(parent) = meta_path.parent() {
            if let Ok(dir_handle) = File::open(parent) {
                let _ = dir_handle.sync_all();
            }
        }
        Ok(())
    }

    pub fn try_atomic_rename_no_replace(src: &Path, dst: &Path) -> AtomicRenameOutcome {
        if dst.exists() {
            return AtomicRenameOutcome::AlreadyExists;
        }
        #[cfg(target_os = "linux")]
        if src.is_dir() {
            use std::{ffi::CString, os::unix::ffi::OsStrExt};
            let (Ok(from), Ok(to)) = (CString::new(src.as_os_str().as_bytes()), CString::new(dst.as_os_str().as_bytes())) else {
                return AtomicRenameOutcome::Error(io::ErrorKind::InvalidInput.into());
            };
            let result = unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) };
            if result == 0 { return AtomicRenameOutcome::Renamed; }
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::AlreadyExists { AtomicRenameOutcome::AlreadyExists } else { AtomicRenameOutcome::Error(err) };
        }
        match fs::hard_link(src, dst) {
            Ok(()) => match fs::remove_file(src) {
                Ok(()) => AtomicRenameOutcome::Renamed,
                Err(e) => AtomicRenameOutcome::Error(e),
            },
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                AtomicRenameOutcome::AlreadyExists
            }
            Err(e) => AtomicRenameOutcome::Error(e),
        }
    }

    pub fn write_mark_of_the_web(_final_path: &Path) {}
}

pub use imp::{
    atomic_replace_meta, configure_sparse_and_eof, file_identity, file_identity_from_path,
    file_logical_len, flush_file_data, is_file_sparse, probe_volume_capabilities,
    query_volume_free_bytes, try_atomic_rename_no_replace, write_mark_of_the_web,
};
