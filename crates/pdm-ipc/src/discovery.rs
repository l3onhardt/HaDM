use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Maximum allowed size of `runtime.json` (16 KiB).
pub const MAX_RUNTIME_JSON_BYTES: u64 = 16 * 1024;

/// Discovery document published atomically to `%LOCALAPPDATA%\PDM\runtime.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeDiscovery {
    pub version: u32,
    pub transport: String,
    pub endpoint: String,
    pub pid: u32,
    pub process_start_filetime: String,
    pub boot_id: String,
    pub token: String,
    pub created_ms: u64,
}

impl std::fmt::Debug for RuntimeDiscovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeDiscovery")
            .field("version", &self.version)
            .field("transport", &self.transport)
            .field("endpoint", &self.endpoint)
            .field("pid", &self.pid)
            .field("process_start_filetime", &self.process_start_filetime)
            .field("boot_id", &self.boot_id)
            .field("token", &"[REDACTED]")
            .field("created_ms", &self.created_ms)
            .finish()
    }
}

impl RuntimeDiscovery {
    pub fn load_from(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        if meta.len() > MAX_RUNTIME_JSON_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "runtime.json exceeds 16 KiB limit",
            ));
        }
        let mut buf = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_RUNTIME_JSON_BYTES + 1).read_to_end(&mut buf)?;
        let disc: Self =
            serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        disc.validate()?;
        Ok(disc)
    }

    pub fn load_default() -> io::Result<Self> {
        Self::load_from(&runtime_file_path())
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.version != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported runtime.json version",
            ));
        }
        if self.transport != "named_pipe" && self.transport != "unix" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported runtime transport",
            ));
        }
        if self.pid == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid daemon pid 0",
            ));
        }
        if self.process_start_filetime.parse::<u64>().is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid process_start_filetime",
            ));
        }
        if self.token.len() != 43 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid bearer token length",
            ));
        }
        #[cfg(windows)]
        if !self.endpoint.starts_with(r"\\.\pipe\PDM") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "endpoint is not a valid local PDM named pipe",
            ));
        }
        Ok(())
    }

    /// Removes `runtime.json` only if its `boot_id` matches `expected_boot_id`.
    pub fn cleanup_if_owned(dir: &Path, expected_boot_id: &str) -> io::Result<()> {
        let path = dir.join("runtime.json");
        match Self::load_from(&path) {
            Ok(existing) if existing.boot_id == expected_boot_id => {
                let _ = fs::remove_file(path);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

pub fn default_runtime_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("PDM_RUNTIME_DIR")
        && !override_dir.trim().is_empty()
    {
        return PathBuf::from(override_dir);
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("PDM");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            return PathBuf::from(xdg).join("pdm");
        }
    }
    std::env::temp_dir().join("pdm")
}

pub fn runtime_file_path() -> PathBuf {
    default_runtime_dir().join("runtime.json")
}

pub fn lock_file_path() -> PathBuf {
    default_runtime_dir().join("daemon.lock")
}

pub fn quit_intent_path(dir: &Path) -> PathBuf {
    dir.join("quit.intent")
}
