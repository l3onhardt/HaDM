//! Synchronous Windows Named Pipe client with overlapped full-duplex I/O, mutual server
//! PID/start-time verification, and trusted `pdm-daemon.exe` auto-spawn (zero Tokio, zero handle inheritance).

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use pdm_ipc::{RuntimeDiscovery, default_runtime_dir, runtime_file_path};

#[cfg(windows)]
use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
    ERROR_PIPE_NOT_CONNECTED, FILETIME, HANDLE, INVALID_HANDLE_VALUE,
};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_DATA,
    OPEN_EXISTING, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
    WriteFile,
};
#[cfg(windows)]
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
#[cfg(windows)]
use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, CreateProcessW, GetCurrentProcess, GetProcessTimes,
    OpenProcess, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};

#[cfg(windows)]
struct EventGuard(HANDLE);

#[cfg(windows)]
impl EventGuard {
    fn new_manual_reset() -> io::Result<Self> {
        let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(h))
    }
}

#[cfg(windows)]
impl Drop for EventGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
pub struct NamedPipeStream {
    handle: HANDLE,
}

#[cfg(windows)]
unsafe impl Send for NamedPipeStream {}

#[cfg(windows)]
impl NamedPipeStream {
    /// Opens a Windows Named Pipe with `FILE_FLAG_OVERLAPPED` (required for concurrent full-duplex
    /// `ReadFile` + `WriteFile` across duplicated handles without kernel `FILE_OBJECT` serialization)
    /// and strict `0x00100083` access rights (`FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE`).
    fn open_overlapped(endpoint: &str) -> io::Result<Self> {
        let wide = to_wide_null(endpoint);
        // Never request GENERIC_WRITE (FILE_APPEND_DATA aliases FILE_CREATE_PIPE_INSTANCE on Windows!)
        let access = FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
        let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;

        let handle = unsafe {
            let h = CreateFileW(
                wide.as_ptr(),
                access,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                flags,
                std::ptr::null_mut(),
            );
            if h == INVALID_HANDLE_VALUE {
                // Brief wait if pipe instance is momentarily busy
                if WaitNamedPipeW(wide.as_ptr(), 250) != 0 {
                    CreateFileW(
                        wide.as_ptr(),
                        access,
                        0,
                        std::ptr::null(),
                        OPEN_EXISTING,
                        flags,
                        std::ptr::null_mut(),
                    )
                } else {
                    INVALID_HANDLE_VALUE
                }
            } else {
                h
            }
        };

        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle })
    }

    /// Connects to a verified `pdm-daemon` Named Pipe endpoint (checks PID + process creation FILETIME
    /// *before* caller transmits Bearer token, per `protocol-and-ipc.md` §2.3).
    pub fn connect_verified(discovery: &RuntimeDiscovery) -> io::Result<Self> {
        if discovery.transport != "named_pipe" || !discovery.endpoint.starts_with(r"\\.\pipe\") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported daemon transport or endpoint",
            ));
        }
        let stream = Self::open_overlapped(&discovery.endpoint)?;
        verify_server_peer(stream.handle, discovery)?;
        Ok(stream)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        let mut dup: HANDLE = std::ptr::null_mut();
        let ok = unsafe {
            let cur = GetCurrentProcess();
            DuplicateHandle(
                cur,
                self.handle,
                cur,
                &mut dup,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 || dup.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle: dup })
    }
}

#[cfg(windows)]
impl Read for NamedPipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let ev = EventGuard::new_manual_reset()?;
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = ev.0;

        let to_read = buf.len().min(u32::MAX as usize) as u32;
        let mut read_bytes: u32 = 0;
        let ok = unsafe {
            ReadFile(
                self.handle,
                buf.as_mut_ptr(),
                to_read,
                &mut read_bytes,
                &mut ov,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error().map(|c| c as u32);
            if raw == Some(ERROR_IO_PENDING) {
                let waited =
                    unsafe { GetOverlappedResult(self.handle, &ov, &mut read_bytes, 1) };
                if waited == 0 {
                    let werr = io::Error::last_os_error();
                    let wraw = werr.raw_os_error().map(|c| c as u32);
                    if wraw == Some(ERROR_BROKEN_PIPE) || wraw == Some(ERROR_PIPE_NOT_CONNECTED) {
                        return Ok(0);
                    }
                    return Err(werr);
                }
            } else if raw == Some(ERROR_BROKEN_PIPE) || raw == Some(ERROR_PIPE_NOT_CONNECTED) {
                return Ok(0);
            } else {
                return Err(err);
            }
        }
        Ok(read_bytes as usize)
    }
}

#[cfg(windows)]
impl Write for NamedPipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let ev = EventGuard::new_manual_reset()?;
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = ev.0;

        let to_write = buf.len().min(u32::MAX as usize) as u32;
        let mut written: u32 = 0;
        let ok = unsafe {
            WriteFile(
                self.handle,
                buf.as_ptr(),
                to_write,
                &mut written,
                &mut ov,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error().map(|c| c as u32) == Some(ERROR_IO_PENDING) {
                let waited =
                    unsafe { GetOverlappedResult(self.handle, &ov, &mut written, 1) };
                if waited == 0 {
                    return Err(io::Error::last_os_error());
                }
            } else {
                return Err(err);
            }
        }
        Ok(written as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for NamedPipeStream {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(windows)]
fn verify_server_peer(pipe: HANDLE, discovery: &RuntimeDiscovery) -> io::Result<()> {
    let mut server_pid: u32 = 0;
    let ok = unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if server_pid != discovery.pid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "pipe server PID mismatch: expected {}, got {server_pid}",
                discovery.pid
            ),
        ));
    }

    // Verify process creation FILETIME matches discovery.process_start_filetime (prevents PID reuse spoofing)
    let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
    if proc_handle.is_null() {
        return Err(io::Error::last_os_error());
    }

    let mut created = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut user = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let got_times = unsafe {
        let r = GetProcessTimes(proc_handle, &mut created, &mut exit, &mut kernel, &mut user);
        CloseHandle(proc_handle);
        r
    };
    if got_times == 0 {
        return Err(io::Error::last_os_error());
    }

    let ft_u64 = ((created.dwHighDateTime as u64) << 32) | (created.dwLowDateTime as u64);
    if !discovery.process_start_filetime.is_empty()
        && ft_u64.to_string() != discovery.process_start_filetime
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "daemon process creation FILETIME mismatch",
        ));
    }
    Ok(())
}

/// Checks if the user explicitly quit `pdm-daemon` (sentinel file prevents passive auto-respawn).
pub fn is_explicit_quit_active() -> bool {
    default_runtime_dir().join("explicit_quit").exists()
}

/// Resolves trusted sibling `pdm-daemon.exe` next to `pdm-native-host.exe` (never via PATH).
pub fn trusted_daemon_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let candidate = dir.join("pdm-daemon.exe");
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

/// Spawns `pdm-daemon.exe` detached with `CREATE_NO_WINDOW` and `bInheritHandles = FALSE`
/// so Chrome's Native Messaging stdin/stdout pipes are NEVER inherited (`protocol-and-ipc.md` §2.4).
#[cfg(windows)]
pub fn spawn_daemon_detached() -> io::Result<()> {
    let daemon_path = trusted_daemon_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "sibling pdm-daemon.exe not found next to pdm-native-host.exe",
        )
    })?;
    let app_wide = to_wide_null(&daemon_path.to_string_lossy());
    let mut cmd_wide = to_wide_null(&format!("\"{}\"", daemon_path.to_string_lossy()));

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let ok = unsafe {
        CreateProcessW(
            app_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0, // bInheritHandles = FALSE (CRITICAL for Chrome Native Messaging stdio!)
            CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
    }
    Ok(())
}

/// Attempts to connect to `pdm-daemon`, optionally spawning it if offline and retrying with backoff.
#[cfg(windows)]
pub fn connect_or_spawn(allow_spawn: bool) -> io::Result<(NamedPipeStream, RuntimeDiscovery)> {
    let rpath = runtime_file_path();
    if let Ok(disc) = RuntimeDiscovery::load_from(&rpath)
        && let Ok(pipe) = NamedPipeStream::connect_verified(&disc)
    {
        return Ok((pipe, disc));
    }

    if !allow_spawn || is_explicit_quit_active() {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "pdm-daemon is not running",
        ));
    }

    let _ = spawn_daemon_detached();
    for delay_ms in [25u64, 50, 100, 200, 400, 500] {
        thread::sleep(Duration::from_millis(delay_ms));
        if let Ok(disc) = RuntimeDiscovery::load_from(&rpath)
            && let Ok(pipe) = NamedPipeStream::connect_verified(&disc)
        {
            return Ok((pipe, disc));
        }
    }

    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "timed out waiting for pdm-daemon Named Pipe",
    ))
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED;
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    /// Regression test for #43: verifies concurrent full-duplex ReadFile + WriteFile across
    /// duplicated `NamedPipeStream` handles never deadlocks when the reader enters `ReadFile` first.
    #[test]
    fn full_duplex_overlapped_pipe_does_not_deadlock_when_reader_blocks_first() {
        let pipe_name = format!(
            r"\\.\pipe\pdm_native_host_duplex_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let wide = to_wide_null(&pipe_name);

        let server_handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                4096,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(server_handle, INVALID_HANDLE_VALUE);
        let server_stream = NamedPipeStream {
            handle: server_handle,
        };

        let (ready_tx, ready_rx) = mpsc::channel();
        let server_thread = thread::spawn(move || {
            let mut srv = server_stream;
            let ev = EventGuard::new_manual_reset().unwrap();
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = ev.0;
            let ok = unsafe { ConnectNamedPipe(srv.handle, &mut ov) };
            if ok == 0 {
                let code = io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
                if code == ERROR_IO_PENDING {
                    let mut dummy = 0u32;
                    assert_ne!(
                        unsafe { GetOverlappedResult(srv.handle, &ov, &mut dummy, 1) },
                        0
                    );
                } else {
                    assert_eq!(code, ERROR_PIPE_CONNECTED);
                }
            }

            // Server waits for client's write BEFORE replying (so client reader MUST block first!)
            let mut buf = [0u8; 12];
            srv.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"hello-duplex");
            srv.write_all(b"reply-duplex").unwrap();
            unsafe {
                DisconnectNamedPipe(srv.handle);
            }
        });

        let client_r = NamedPipeStream::open_overlapped(&pipe_name).unwrap();
        let mut client_w = client_r.try_clone().unwrap();

        // Spawn reader thread that blocks in ReadFile BEFORE main thread writes
        let reader_thread = thread::spawn(move || {
            let mut r = client_r;
            ready_tx.send(()).unwrap();
            let mut reply = [0u8; 12];
            r.read_exact(&mut reply).unwrap();
            reply
        });

        ready_rx.recv().unwrap();
        // Give reader thread 50 ms to guarantee it is actively parked inside overlapped ReadFile
        thread::sleep(Duration::from_millis(50));

        // If the pipe were synchronous, this WriteFile would deadlock forever!
        client_w.write_all(b"hello-duplex").unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let reply = reader_thread.join().unwrap();
            let _ = done_tx.send(reply);
        });

        let reply = done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("full-duplex pipe deadlocked while reader was blocked in ReadFile");
        assert_eq!(&reply, b"reply-duplex");

        server_thread.join().unwrap();
    }
}
