//! Windows 11 Named Pipe security, user-SID DACL construction, single-instance lockfile,
//! atomic `runtime.json` publication, mutual PID/StartTime/SID peer verification, and RSS query.
//!
//! Intentionally zero-Tokio so `pdm-native-host` shares exact ACL & verification helpers.

#[cfg(windows)]
mod imp {
    use std::fs::{self, File};
    use std::io::{self, Write};
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::ptr::{from_mut, null, null_mut};

    use windows_sys::Win32::Foundation::{
        BOOL, ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY, FILETIME, GENERIC_READ, GENERIC_WRITE,
        HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1, SE_KERNEL_OBJECT, SetSecurityInfo,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
        PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_DATA,
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS,
        OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::Pipes::{
        GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, WaitNamedPipeW,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX, PROCESS_MEMORY_COUNTERS_EX2,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use crate::discovery::RuntimeDiscovery;

    /// Verified minimum client access mask on Windows 11 (`0x00100083`):
    /// `FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE`.
    /// Deliberately excludes `FILE_APPEND_DATA` (= `FILE_CREATE_PIPE_INSTANCE`) and `WRITE_DAC`.
    pub const PIPE_CLIENT_ACCESS: u32 =
        FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE;

    fn check(ok: BOOL) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn wide_str(s: &std::ffi::OsStr) -> io::Result<Vec<u16>> {
        let mut units: Vec<u16> = s.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "interior NUL in Windows path",
            ));
        }
        units.push(0);
        Ok(units)
    }

    struct LocalGuard(HLOCAL);

    impl Drop for LocalGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    /// Queries the string SID (e.g. `S-1-5-21-...`) of a process handle.
    ///
    /// # Safety
    /// `process` must be a valid Windows process handle (or current-process pseudo-handle).
    pub unsafe fn process_user_sid(process: HANDLE) -> io::Result<String> {
        unsafe {
            let mut token: HANDLE = null_mut();
            check(OpenProcessToken(process, TOKEN_QUERY, &mut token))?;
            let _token_guard = OwnedHandle::from_raw_handle(token);

            let mut required: u32 = 0;
            if GetTokenInformation(token, TokenUser, null_mut(), 0, &mut required) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected TokenUser size query success",
                ));
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return Err(err);
            }

            let mut buf = vec![0usize; (required as usize).div_ceil(size_of::<usize>())];
            check(GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                required,
                &mut required,
            ))?;
            if (required as usize) < size_of::<TOKEN_USER>() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated TOKEN_USER buffer",
                ));
            }

            let mut text = null_mut();
            check(ConvertSidToStringSidW(
                (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid,
                &mut text,
            ))?;
            let _text_guard = LocalGuard(text.cast());

            let mut len = 0usize;
            while *text.add(len) != 0 {
                len += 1;
            }
            String::from_utf16(std::slice::from_raw_parts(text, len))
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-16 SID"))
        }
    }

    /// Returns the current Windows user's string SID.
    pub fn current_user_sid() -> io::Result<String> {
        unsafe { process_user_sid(GetCurrentProcess()) }
    }

    /// Returns the current process creation timestamp as a 64-bit Windows `FILETIME` value.
    pub fn current_process_start_filetime() -> io::Result<u64> {
        process_start_filetime(unsafe { GetCurrentProcess() })
    }

    fn process_start_filetime(process: HANDLE) -> io::Result<u64> {
        unsafe {
            let mut creation: FILETIME = zeroed();
            let mut exit: FILETIME = zeroed();
            let mut kernel: FILETIME = zeroed();
            let mut user: FILETIME = zeroed();
            check(GetProcessTimes(
                process,
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            ))?;
            Ok((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
        }
    }

    /// Returns the current process's Private Working Set (preferred) or Working Set in bytes.
    pub fn current_process_rss_bytes() -> Option<u64> {
        unsafe {
            let mut ex2: PROCESS_MEMORY_COUNTERS_EX2 = zeroed();
            let ex2_size = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
            ex2.cb = ex2_size;
            if GetProcessMemoryInfo(
                GetCurrentProcess(),
                from_mut(&mut ex2).cast(),
                ex2_size,
            ) != 0
                && ex2.PrivateWorkingSetSize > 0
            {
                return Some(ex2.PrivateWorkingSetSize as u64);
            }

            let mut ex: PROCESS_MEMORY_COUNTERS_EX = zeroed();
            let ex_size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            ex.cb = ex_size;
            if GetProcessMemoryInfo(
                GetCurrentProcess(),
                from_mut(&mut ex).cast(),
                ex_size,
            ) != 0
            {
                return Some(ex.WorkingSetSize as u64);
            }
            None
        }
    }

    pub fn file_sddl(user_sid: &str) -> String {
        format!("D:P(A;;FA;;;{user_sid})(A;;FA;;;SY)")
    }

    pub fn pipe_bootstrap_sddl(user_sid: &str) -> String {
        format!("D:P(A;;0x0012019f;;;{user_sid})(A;;FA;;;SY)")
    }

    pub fn pipe_locked_sddl(user_sid: &str) -> String {
        format!("D:P(D;;WD;;;OW)(A;;0x00100083;;;{user_sid})(A;;FA;;;SY)")
    }

    /// Executes `action` with a non-inheritable `SECURITY_ATTRIBUTES` parsed from `sddl`.
    pub fn with_security_attributes<T>(
        sddl: &str,
        action: impl FnOnce(&mut SECURITY_ATTRIBUTES) -> io::Result<T>,
    ) -> io::Result<T> {
        let wide = wide_str(Path::new(sddl).as_os_str())?;
        let mut descriptor = null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        let _guard = LocalGuard(descriptor);
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        action(&mut sa)
    }

    /// Tightens the DACL on a kernel object handle (such as `pipes[0]`) to `sddl`.
    ///
    /// # Safety
    /// `handle` must be a valid Windows kernel object handle opened with `WRITE_DAC`.
    pub unsafe fn apply_kernel_object_dacl(handle: HANDLE, sddl: &str) -> io::Result<()> {
        with_security_attributes(sddl, |sa| unsafe {
            let mut present: BOOL = 0;
            let mut defaulted: BOOL = 0;
            let mut dacl = null_mut();
            check(GetSecurityDescriptorDacl(
                sa.lpSecurityDescriptor,
                &mut present,
                &mut dacl,
                &mut defaulted,
            ))?;
            if present == 0 || dacl.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "parsed SDDL missing DACL",
                ));
            }
            let rc = SetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                dacl,
                null(),
            );
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            Ok(())
        })
    }

    fn open_win_file(
        path: &Path,
        access: u32,
        creation: u32,
        flags: u32,
        sa: Option<&SECURITY_ATTRIBUTES>,
    ) -> io::Result<File> {
        let wide = wide_str(path.as_os_str())?;
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                0,
                sa.map_or(null(), std::ptr::from_ref),
                creation,
                flags,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    /// Acquires the exclusive `%LOCALAPPDATA%\PDM\daemon.lock` handle (`dwShareMode = 0`).
    pub fn acquire_daemon_lock(path: &Path, user_sid: &str) -> io::Result<File> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let sddl = file_sddl(user_sid);
        with_security_attributes(&sddl, |sa| {
            open_win_file(
                path,
                GENERIC_READ | GENERIC_WRITE,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                Some(sa),
            )
        })
    }

    /// Atomically publishes `runtime.json` with user+SYSTEM-only non-inheriting DACL.
    pub fn publish_runtime_discovery(
        dir: &Path,
        discovery: &RuntimeDiscovery,
        user_sid: &str,
    ) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let temp = dir.join(format!("runtime.{}.tmp", discovery.boot_id));
        let target = dir.join("runtime.json");
        let sddl = file_sddl(user_sid);

        let mut f = with_security_attributes(&sddl, |sa| {
            open_win_file(
                &temp,
                GENERIC_WRITE,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                Some(sa),
            )
        })?;

        let res = (|| -> io::Result<()> {
            serde_json::to_writer(&mut f, discovery)?;
            f.flush()?;
            f.sync_all()?;
            drop(f);

            let src = wide_str(temp.as_os_str())?;
            let dst = wide_str(target.as_os_str())?;
            check(unsafe {
                MoveFileExW(
                    src.as_ptr(),
                    dst.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            })
        })();

        if res.is_err() {
            let _ = fs::remove_file(&temp);
        }
        res
    }

    /// Opens a PDM Named Pipe with minimal `0x00100083` rights + `SECURITY_IDENTIFICATION`.
    pub fn open_pipe_file(endpoint: &str, overlapped: bool, wait_ms: u32) -> io::Result<File> {
        let path = Path::new(endpoint);
        let wide = wide_str(path.as_os_str())?;
        let flags = SECURITY_SQOS_PRESENT
            | SECURITY_IDENTIFICATION
            | if overlapped { FILE_FLAG_OVERLAPPED } else { 0 };

        for attempt in 0..5 {
            match open_win_file(path, PIPE_CLIENT_ACCESS, OPEN_EXISTING, flags, None) {
                Ok(f) => return Ok(f),
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && attempt < 4 =>
                {
                    unsafe {
                        let _ = WaitNamedPipeW(wide.as_ptr(), wait_ms);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        open_win_file(path, PIPE_CLIENT_ACCESS, OPEN_EXISTING, flags, None)
    }

    /// Verified peer process identity on either end of a Named Pipe.
    pub struct VerifiedPeer {
        pub _process: OwnedHandle,
        pub pid: u32,
        pub start_filetime: u64,
        pub user_sid: String,
    }

    fn inspect_peer(handle: HANDLE, server_end: bool) -> io::Result<VerifiedPeer> {
        unsafe {
            let mut pid: u32 = 0;
            let ok = if server_end {
                GetNamedPipeClientProcessId(handle, &mut pid)
            } else {
                GetNamedPipeServerProcessId(handle, &mut pid)
            };
            check(ok)?;

            let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let process = OwnedHandle::from_raw_handle(proc_handle);
            let start_filetime = process_start_filetime(proc_handle)?;
            let user_sid = process_user_sid(proc_handle)?;

            // Re-verify pipe peer PID has not changed while inspecting
            let mut pid2: u32 = 0;
            let ok2 = if server_end {
                GetNamedPipeClientProcessId(handle, &mut pid2)
            } else {
                GetNamedPipeServerProcessId(handle, &mut pid2)
            };
            check(ok2)?;
            if pid2 != pid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "pipe peer PID changed during verification",
                ));
            }

            Ok(VerifiedPeer {
                _process: process,
                pid,
                start_filetime,
                user_sid,
            })
        }
    }

    /// Client-side verification BEFORE transmitting the Bearer token:
    /// checks server PID, creation FILETIME, and current user SID against `runtime.json`.
    pub fn verify_server_peer(
        pipe: &impl AsRawHandle,
        discovery: &RuntimeDiscovery,
    ) -> io::Result<VerifiedPeer> {
        let peer = inspect_peer(pipe.as_raw_handle(), false)?;
        let expected_start: u64 = discovery.process_start_filetime.parse().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid discovery filetime")
        })?;
        let my_sid = current_user_sid()?;
        if peer.pid != discovery.pid
            || peer.start_filetime != expected_start
            || peer.user_sid != my_sid
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "named pipe server identity mismatch",
            ));
        }
        Ok(peer)
    }

    /// Server-side verification upon client connect: requires client SID == daemon user SID.
    pub fn verify_client_peer(
        pipe: &impl AsRawHandle,
        expected_user_sid: &str,
    ) -> io::Result<VerifiedPeer> {
        let peer = inspect_peer(pipe.as_raw_handle(), true)?;
        if peer.user_sid != expected_user_sid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "named pipe client SID mismatch",
            ));
        }
        Ok(peer)
    }
}

#[cfg(windows)]
pub use imp::*;
