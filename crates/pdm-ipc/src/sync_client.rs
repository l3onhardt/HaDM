//! Zero-Tokio synchronous Named Pipe helpers for `pdm-native-host` (`sync-client` feature).

#[cfg(all(windows, feature = "sync-client"))]
mod imp {
    use std::fs::File;
    use std::io;

    use crate::discovery::RuntimeDiscovery;
    use crate::win_security::{open_pipe_file, verify_server_peer};

    /// Opens the daemon's Named Pipe synchronously with exact `0x00100083` client rights
    /// and verifies server PID, creation FILETIME, and Windows user SID before returning.
    pub fn open_verified_sync_pipe(discovery: &RuntimeDiscovery) -> io::Result<File> {
        let file = open_pipe_file(&discovery.endpoint, false, 1500)?;
        verify_server_peer(&file, discovery)?;
        Ok(file)
    }
}

#[cfg(all(windows, feature = "sync-client"))]
pub use imp::*;
