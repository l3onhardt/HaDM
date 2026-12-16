//! Pure-Rust AES-128-CBC PKCS#7 segment decryption, HLS IV derivation, and zeroized key cache.

use std::collections::HashMap;
use std::sync::Arc;

use aes::Aes128;
use cipher::block_padding::Pkcs7;
use cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use http::{HeaderMap, Method};
use pdm_core::Fault;
use pdm_net::{HttpRequest, HttpTransport};
use tokio::sync::Mutex;
use url::Url;
use zeroize::Zeroizing;

type Aes128CbcDec = cbc::Decryptor<Aes128>;
type Aes128CbcEnc = cbc::Encryptor<Aes128>;

/// Derives an HLS AES-128 IV from a 64-bit media sequence number per RFC 8216 §5.2
/// (big-endian unsigned 128-bit integer).
#[inline]
pub fn derive_hls_sequence_iv(media_sequence: u64) -> [u8; 16] {
    u128::from(media_sequence).to_be_bytes()
}

/// Parses an HLS `IV=0x...` hexadecimal attribute value into a 16-byte IV.
///
/// Accepts `0x` or `0X` prefix and 1..=32 hex digits (left-padded with zeros to 16 bytes).
pub fn parse_hls_iv(raw: &str) -> Result<[u8; 16], Fault> {
    let trimmed = raw.trim();
    let hex_digits = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .ok_or_else(|| {
            Fault::new(
                "INVALID_MANIFEST",
                "HLS AES-128 IV must begin with 0x",
                false,
            )
        })?;
    if hex_digits.is_empty() || hex_digits.len() > 32 {
        return Err(Fault::new(
            "INVALID_MANIFEST",
            "HLS AES-128 IV must contain 1 to 32 hex digits",
            false,
        ));
    }
    let padded = format!("{hex_digits:0>32}");
    let mut iv = [0u8; 16];
    hex::decode_to_slice(&padded, &mut iv).map_err(|_| {
        Fault::new(
            "INVALID_MANIFEST",
            "HLS AES-128 IV contains invalid hex characters",
            false,
        )
    })?;
    Ok(iv)
}

/// Decrypts an AES-128-CBC ciphertext buffer with PKCS#7 unpadding.
pub fn decrypt_aes128_cbc(
    ciphertext: &[u8],
    key: &[u8; 16],
    iv: &[u8; 16],
) -> Result<Vec<u8>, Fault> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return Err(Fault::new(
            "DECRYPTION_FAILED",
            format!(
                "AES-128-CBC ciphertext length {} is invalid (must be non-empty multiple of 16)",
                ciphertext.len()
            ),
            false,
        ));
    }
    let secret_key = Zeroizing::new(*key);
    let mut buf = ciphertext.to_vec();
    let decryptor = Aes128CbcDec::new(secret_key.as_slice().into(), iv.as_slice().into());
    let plain_len = decryptor
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| {
            Fault::new(
                "DECRYPTION_FAILED",
                "AES-128-CBC PKCS#7 decryption/unpadding failed (wrong key or corrupt segment)",
                false,
            )
        })?
        .len();
    buf.truncate(plain_len);
    Ok(buf)
}

/// Encrypts a plaintext buffer using AES-128-CBC with PKCS#7 padding.
pub fn encrypt_aes128_cbc(plaintext: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    let secret_key = Zeroizing::new(*key);
    let msg_len = plaintext.len();
    let padded_len = (msg_len / 16 + 1) * 16;
    let mut buf = vec![0u8; padded_len];
    buf[..msg_len].copy_from_slice(plaintext);
    let encryptor = Aes128CbcEnc::new(secret_key.as_slice().into(), iv.as_slice().into());
    let ct_len = encryptor
        .encrypt_padded_mut::<Pkcs7>(&mut buf, msg_len)
        .expect("output buffer sized for PKCS#7 padding")
        .len();
    buf.truncate(ct_len);
    buf
}

/// In-memory zeroized AES-128 key cache deduplicating fetches across rotated key URIs.
#[derive(Default)]
pub struct KeyCache {
    keys: Mutex<HashMap<Url, Arc<Zeroizing<[u8; 16]>>>>,
}

impl KeyCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-inserts a key (useful for tests or inline keys).
    pub async fn insert(&self, uri: Url, key: [u8; 16]) {
        self.keys
            .lock()
            .await
            .insert(uri, Arc::new(Zeroizing::new(key)));
    }

    /// Returns cached 16-byte AES key or fetches it once from `uri` via `transport`.
    pub async fn get_or_fetch(
        &self,
        uri: &Url,
        headers: &HeaderMap,
        transport: &dyn HttpTransport,
    ) -> Result<Arc<Zeroizing<[u8; 16]>>, Fault> {
        {
            let guard = self.keys.lock().await;
            if let Some(k) = guard.get(uri) {
                return Ok(k.clone());
            }
        }

        let req = HttpRequest {
            method: Method::GET,
            url: uri.clone(),
            headers: headers.clone(),
            body: None,
            credential_partition: 0,
            request_id: 0,
        };
        let mut resp = transport.execute(req).await?;
        if !resp.status.is_success() {
            let status = resp.status.as_u16();
            let code = if status == 401 || status == 403 || status == 410 {
                "AUTH_EXPIRED"
            } else {
                "KEY_FETCH_FAILED"
            };
            return Err(Fault::new(
                code,
                format!("AES-128 key fetch returned HTTP {status}"),
                status == 429 || status >= 500,
            )
            .with_upstream_status(status));
        }

        let mut raw = Zeroizing::new(Vec::with_capacity(16));
        while let Some(chunk) = resp.body.next_chunk().await? {
            if raw.len() + chunk.len() > 64 {
                return Err(Fault::new(
                    "DECRYPTION_FAILED",
                    "AES-128 key response exceeded expected 16-byte length",
                    false,
                ));
            }
            raw.extend_from_slice(&chunk);
        }

        if raw.len() != 16 {
            return Err(Fault::new(
                "DECRYPTION_FAILED",
                format!(
                    "AES-128 key response has invalid length {} (expected 16 bytes)",
                    raw.len()
                ),
                false,
            ));
        }

        let mut key_arr = Zeroizing::new([0u8; 16]);
        key_arr.copy_from_slice(&raw);
        let arc_key = Arc::new(key_arr);

        let mut guard = self.keys.lock().await;
        let entry = guard
            .entry(uri.clone())
            .or_insert_with(|| arc_key.clone())
            .clone();
        Ok(entry)
    }
}
