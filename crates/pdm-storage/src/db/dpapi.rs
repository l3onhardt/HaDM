//! Windows Current-User DPAPI credential envelope encryption (`CryptProtectData` / `CryptUnprotectData`).
//!
//! Every secret blob is wrapped in a versioned `{version: 1, task_id, purpose, data}` envelope
//! and bound via optional entropy `SHA-256("PDM-DPAPI-v1\0" || task_id || "\0" || purpose)`.
//! On decryption, both DPAPI entropy verification and envelope `(task_id, purpose)` equality
//! are checked to prevent ciphertext-swap attacks across tasks or fields.

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

/// Current envelope format version.
pub const DPAPI_ENVELOPE_VERSION: u32 = 1;

/// Canonical purpose tags for DPAPI-protected SQLite columns.
pub mod purpose {
    pub const META_HMAC_KEY: &str = "meta.hmac_key";
    pub const TASK_SOURCE: &str = "tasks.source";
    pub const TASK_HEADERS: &str = "tasks.headers";
    pub const MEDIA_MANIFEST: &str = "media_streams.manifest";
    pub const MEDIA_LOCATOR: &str = "media_tracks.locator";
    pub const TORRENT_MAGNET: &str = "torrent_metadata.magnet_uri";
    pub const TORRENT_TRACKERS: &str = "torrent_metadata.trackers";
    pub const TORRENT_METAINFO: &str = "torrent_metadata.metainfo";
    pub const SETTINGS_PROXY: &str = "settings.proxy";
    pub const HANDOFF_REQUEST: &str = "handoffs.request";
}

/// Zeroizing byte buffer with redacted `Debug` output so secrets never leak into logs.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretBytes(Zeroizing<Vec<u8>>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<Vec<u8>> for SecretBytes {
    fn from(v: Vec<u8>) -> Self {
        Self::new(v)
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED {} bytes]", self.0.len())
    }
}

/// Zeroizing UTF-8 string with redacted `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(Zeroizing::new(s))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl From<String> for SecretString {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED]")
    }
}

#[derive(Debug, Error)]
pub enum DpapiError {
    #[error("DPAPI protect failed: {0}")]
    ProtectFailed(String),
    #[error("DPAPI unprotect failed: {0}")]
    UnprotectFailed(String),
    #[error("DPAPI envelope serialization failed: {0}")]
    Codec(String),
    #[error("DPAPI envelope binding mismatch (expected task_id/purpose did not match)")]
    BindingMismatch,
    #[error("unsupported DPAPI envelope version: {0}")]
    UnsupportedVersion(u32),
}

#[derive(Serialize, Deserialize)]
struct DpapiEnvelope {
    version: u32,
    task_id: String,
    purpose: String,
    data: Vec<u8>,
}

impl Drop for DpapiEnvelope {
    fn drop(&mut self) {
        self.data.zeroize();
    }
}

fn derive_entropy(task_id: &str, purpose: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"PDM-DPAPI-v1\0");
    hasher.update(task_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(purpose.as_bytes());
    hasher.finalize().into()
}

/// Encrypts `plaintext` into a DPAPI envelope bound to `(task_id, purpose)`.
pub fn protect_envelope(
    task_id: &str,
    purpose: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>, DpapiError> {
    let envelope = DpapiEnvelope {
        version: DPAPI_ENVELOPE_VERSION,
        task_id: task_id.to_string(),
        purpose: purpose.to_string(),
        data: plaintext.to_vec(),
    };
    let serialized = Zeroizing::new(
        serde_json::to_vec(&envelope).map_err(|e| DpapiError::Codec(e.to_string()))?,
    );
    let entropy = derive_entropy(task_id, purpose);
    os_protect(&serialized, &entropy)
}

/// Decrypts a DPAPI envelope and verifies both DPAPI entropy and embedded `(task_id, purpose)`.
pub fn unprotect_envelope(
    expected_task_id: &str,
    expected_purpose: &str,
    ciphertext: &[u8],
) -> Result<SecretBytes, DpapiError> {
    let entropy = derive_entropy(expected_task_id, expected_purpose);
    let decrypted = Zeroizing::new(os_unprotect(ciphertext, &entropy)?);
    let mut envelope: DpapiEnvelope =
        serde_json::from_slice(&decrypted).map_err(|e| DpapiError::Codec(e.to_string()))?;
    if envelope.version != DPAPI_ENVELOPE_VERSION {
        return Err(DpapiError::UnsupportedVersion(envelope.version));
    }
    if envelope.task_id != expected_task_id || envelope.purpose != expected_purpose {
        return Err(DpapiError::BindingMismatch);
    }
    let secret = SecretBytes::new(std::mem::take(&mut envelope.data));
    Ok(secret)
}

/// Convenience wrapper for UTF-8 secret strings.
pub fn protect_string(
    task_id: &str,
    purpose: &str,
    plaintext: &str,
) -> Result<Vec<u8>, DpapiError> {
    protect_envelope(task_id, purpose, plaintext.as_bytes())
}

/// Convenience wrapper for decrypting UTF-8 secret strings.
pub fn unprotect_string(
    expected_task_id: &str,
    expected_purpose: &str,
    ciphertext: &[u8],
) -> Result<SecretString, DpapiError> {
    let bytes = unprotect_envelope(expected_task_id, expected_purpose, ciphertext)?;
    let s = String::from_utf8(bytes.as_slice().to_vec())
        .map_err(|e| DpapiError::Codec(e.to_string()))?;
    Ok(SecretString::new(s))
}

#[cfg(windows)]
fn os_protect(plaintext: &[u8], entropy: &[u8; 32]) -> Result<Vec<u8>, DpapiError> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };

    let cb_data = u32::try_from(plaintext.len())
        .map_err(|_| DpapiError::ProtectFailed("plaintext exceeds u32::MAX".into()))?;

    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cb_data,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };

    // Current-user scope only (never `CRYPTPROTECT_LOCAL_MACHINE`), strictly UI-forbidden.
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            null(),
            &entropy_blob,
            null_mut(),
            null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(DpapiError::ProtectFailed(
            std::io::Error::last_os_error().to_string(),
        ));
    }

    // SAFETY: `CryptProtectData` allocated `out_blob.pbData` with `LocalAlloc` for `cbData` bytes.
    let result = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let vec = slice.to_vec();
        LocalFree(out_blob.pbData.cast());
        vec
    };
    Ok(result)
}

#[cfg(windows)]
fn os_unprotect(ciphertext: &[u8], entropy: &[u8; 32]) -> Result<Vec<u8>, DpapiError> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };

    let cb_data = u32::try_from(ciphertext.len())
        .map_err(|_| DpapiError::UnprotectFailed("ciphertext exceeds u32::MAX".into()))?;

    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cb_data,
        pbData: ciphertext.as_ptr() as *mut u8,
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };

    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            null_mut(),
            &entropy_blob,
            null_mut(),
            null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(DpapiError::UnprotectFailed(
            std::io::Error::last_os_error().to_string(),
        ));
    }

    // SAFETY: `CryptUnprotectData` allocated `out_blob.pbData` with `LocalAlloc`.
    // Zeroize the Win32 heap buffer before freeing it.
    let result = unsafe {
        let slice = std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
        let vec = slice.to_vec();
        slice.zeroize();
        LocalFree(out_blob.pbData.cast());
        vec
    };
    Ok(result)
}

// Non-Windows fallback using keyed SHA-256 stream + HMAC-SHA256 authentication so Unix CI builds
// and tests envelope binding semantics without Win32 DPAPI.
#[cfg(not(windows))]
fn os_protect(plaintext: &[u8], entropy: &[u8; 32]) -> Result<Vec<u8>, DpapiError> {
    use hmac::{Hmac, Mac};
    type HmacSha256 = Hmac<Sha256>;

    let nonce = *uuid::Uuid::new_v4().as_bytes();
    let mut ciphertext = Vec::with_capacity(16 + plaintext.len() + 32);
    ciphertext.extend_from_slice(&nonce);

    let mut enc = plaintext.to_vec();
    xor_keystream(&mut enc, entropy, &nonce);
    ciphertext.extend_from_slice(&enc);

    let mut mac =
        HmacSha256::new_from_slice(entropy).map_err(|e| DpapiError::ProtectFailed(e.to_string()))?;
    mac.update(&ciphertext);
    ciphertext.extend_from_slice(&mac.finalize().into_bytes());
    Ok(ciphertext)
}

#[cfg(not(windows))]
fn os_unprotect(ciphertext: &[u8], entropy: &[u8; 32]) -> Result<Vec<u8>, DpapiError> {
    use hmac::{Hmac, Mac};
    type HmacSha256 = Hmac<Sha256>;

    if ciphertext.len() < 16 + 32 {
        return Err(DpapiError::UnprotectFailed("truncated ciphertext".into()));
    }
    let (body, tag) = ciphertext.split_at(ciphertext.len() - 32);
    let mut mac = HmacSha256::new_from_slice(entropy)
        .map_err(|e| DpapiError::UnprotectFailed(e.to_string()))?;
    mac.update(body);
    mac.verify_slice(tag)
        .map_err(|_| DpapiError::BindingMismatch)?;

    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&body[..16]);
    let mut plain = body[16..].to_vec();
    xor_keystream(&mut plain, entropy, &nonce);
    Ok(plain)
}

#[cfg(not(windows))]
fn xor_keystream(buf: &mut [u8], key: &[u8; 32], nonce: &[u8; 16]) {
    let mut counter: u64 = 0;
    for chunk in buf.chunks_mut(32) {
        let mut h = Sha256::new();
        h.update(key);
        h.update(nonce);
        h.update(counter.to_le_bytes());
        let block = h.finalize();
        for (b, k) in chunk.iter_mut().zip(block.iter()) {
            *b ^= *k;
        }
        counter += 1;
    }
}
