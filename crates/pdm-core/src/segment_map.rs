use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// Number of 4-bit completion bins in the wire SegmentMap.
pub const SEGMENT_MAP_BINS: usize = 128;
/// Maximum number of active worker cursor slots in the wire SegmentMap.
pub const SEGMENT_MAP_MAX_WORKERS: usize = 32;
/// Fixed binary length: 64 bytes (128 × 4-bit bins) + 32 bytes (32 × 8-bit cursors).
pub const SEGMENT_MAP_BYTES: usize = 96;
/// Fixed Base64URL (no padding) ASCII length of 96 bytes.
pub const SEGMENT_MAP_BASE64_LEN: usize = 128;

/// Incremental `O(1)`-per-chunk aggregator producing the 96-byte / 128-char Base64URL SegmentMap.
#[derive(Clone, Debug)]
pub struct SegmentOverview {
    total_bytes: u64,
    completed_bytes: [u64; SEGMENT_MAP_BINS],
    cursors: [u8; SEGMENT_MAP_MAX_WORKERS],
    dirty: bool,
}

impl SegmentOverview {
    pub fn new(total_bytes: u64) -> Self {
        Self {
            total_bytes,
            completed_bytes: [0; SEGMENT_MAP_BINS],
            cursors: [u8::MAX; SEGMENT_MAP_MAX_WORKERS],
            dirty: true,
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    /// Computes `[bin_start, bin_end)` in bytes using `u128` to prevent overflow.
    #[inline]
    pub fn bin_bounds(total_bytes: u64, bin_idx: usize) -> (u64, u64) {
        debug_assert!(bin_idx < SEGMENT_MAP_BINS);
        let total = u128::from(total_bytes);
        let start = (u128::from(bin_idx as u64) * total / SEGMENT_MAP_BINS as u128) as u64;
        let end = (u128::from((bin_idx + 1) as u64) * total / SEGMENT_MAP_BINS as u128) as u64;
        (start, end)
    }

    /// Exact inverse of `bin_bounds` under integer division (handles `total_bytes = 1`, etc.).
    #[inline]
    pub fn bin_for_byte(byte: u64, total_bytes: u64) -> usize {
        debug_assert!(total_bytes > 0 && byte < total_bytes);
        let numerator = (u128::from(byte) + 1) * (SEGMENT_MAP_BINS as u128);
        let idx = numerator.div_ceil(u128::from(total_bytes)) - 1;
        (idx as usize).min(SEGMENT_MAP_BINS - 1)
    }

    /// Records a newly completed byte span `[start, end_excl)` in `O(intersecting_bins)`.
    pub fn mark_completed_span(&mut self, start: u64, end_excl: u64) {
        if self.total_bytes == 0 || start >= end_excl {
            return;
        }
        let clamped_end = end_excl.min(self.total_bytes);
        if start >= clamped_end {
            return;
        }
        let first_bin = Self::bin_for_byte(start, self.total_bytes);
        let last_bin = Self::bin_for_byte(clamped_end - 1, self.total_bytes);

        for idx in first_bin..=last_bin {
            let (b_start, b_end) = Self::bin_bounds(self.total_bytes, idx);
            let overlap_start = start.max(b_start);
            let overlap_end = clamped_end.min(b_end);
            if overlap_end > overlap_start {
                let b_len = b_end - b_start;
                self.completed_bytes[idx] =
                    (self.completed_bytes[idx].saturating_add(overlap_end - overlap_start))
                        .min(b_len);
                self.dirty = true;
            }
        }
    }

    /// Updates a worker slot cursor (`0..=31`). Pass `None` when the slot becomes inactive.
    pub fn set_worker_cursor(&mut self, slot: u8, cursor_byte: Option<u64>) {
        let idx = slot as usize;
        if idx >= SEGMENT_MAP_MAX_WORKERS {
            return;
        }
        let encoded = match cursor_byte {
            Some(pos) if self.total_bytes > 0 => {
                let clamped = pos.min(self.total_bytes);
                ((254u128 * u128::from(clamped)) / u128::from(self.total_bytes)) as u8
            }
            Some(_) => 0,
            None => u8::MAX,
        };
        if self.cursors[idx] != encoded {
            self.cursors[idx] = encoded;
            self.dirty = true;
        }
    }

    /// Encodes the current overview into the canonical 96-byte binary buffer.
    pub fn encode_bytes(&self) -> [u8; SEGMENT_MAP_BYTES] {
        let mut bins = [0u8; SEGMENT_MAP_BINS];
        for (idx, out) in bins.iter_mut().enumerate() {
            let (b_start, b_end) = Self::bin_bounds(self.total_bytes, idx);
            let b_len = b_end - b_start;
            if b_len == 0 {
                *out = 15;
            } else {
                let done = self.completed_bytes[idx].min(b_len);
                *out = if done == 0 {
                    0
                } else if done >= b_len {
                    15
                } else {
                    let q = (15u128 * u128::from(done) / u128::from(b_len)) as u8;
                    q.clamp(1, 14)
                };
            }
        }
        encode_segment_map(&bins, &self.cursors)
    }

    /// Encodes the current overview into the canonical 128-char Base64URL string.
    pub fn encode_base64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.encode_bytes())
    }
}

/// Packs 128 × 4-bit bins (`0..=15`) + 32 × 8-bit cursors into the 96-byte wire format.
pub fn encode_segment_map(
    bins: &[u8; SEGMENT_MAP_BINS],
    cursors: &[u8; SEGMENT_MAP_MAX_WORKERS],
) -> [u8; SEGMENT_MAP_BYTES] {
    let mut raw = [0u8; SEGMENT_MAP_BYTES];
    for i in 0..(SEGMENT_MAP_BINS / 2) {
        let lo = bins[2 * i] & 0x0F;
        let hi = bins[2 * i + 1] & 0x0F;
        raw[i] = lo | (hi << 4);
    }
    raw[64..96].copy_from_slice(cursors);
    raw
}

/// Decodes a 128-char Base64URL wire SegmentMap back into `(bins[128], cursors[32])`.
pub fn decode_segment_map(
    b64: &str,
) -> Result<([u8; SEGMENT_MAP_BINS], [u8; SEGMENT_MAP_MAX_WORKERS]), &'static str> {
    if b64.len() != SEGMENT_MAP_BASE64_LEN {
        return Err("invalid segment map base64 length");
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(b64.as_bytes())
        .map_err(|_| "invalid base64url encoding")?;
    if bytes.len() != SEGMENT_MAP_BYTES {
        return Err("decoded segment map must be 96 bytes");
    }
    let mut bins = [0u8; SEGMENT_MAP_BINS];
    for i in 0..(SEGMENT_MAP_BINS / 2) {
        bins[2 * i] = bytes[i] & 0x0F;
        bins[2 * i + 1] = (bytes[i] >> 4) & 0x0F;
    }
    let mut cursors = [u8::MAX; SEGMENT_MAP_MAX_WORKERS];
    cursors.copy_from_slice(&bytes[64..96]);
    Ok((bins, cursors))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_50gib_segment_map() {
        let total = 50u64 * 1024 * 1024 * 1024;
        let mut overview = SegmentOverview::new(total);
        overview.mark_completed_span(0, total / 2);
        overview.set_worker_cursor(0, Some(total / 2));
        overview.set_worker_cursor(1, Some(total * 3 / 4));

        let b64 = overview.encode_base64();
        assert_eq!(b64.len(), SEGMENT_MAP_BASE64_LEN);

        let (bins, cursors) = decode_segment_map(&b64).expect("decode");
        assert_eq!(bins[0], 15);
        assert_eq!(bins[63], 15);
        assert_eq!(bins[64], 0);
        assert_eq!(cursors[0], 127);
        assert_eq!(cursors[1], 190);
        assert_eq!(cursors[2], 255);
    }

    #[test]
    fn small_and_unaligned_file_sizes_map_cleanly() {
        for total in [0u64, 1, 127, 128, 129, 65_537] {
            let mut ov = SegmentOverview::new(total);
            if total > 0 {
                ov.mark_completed_span(0, total);
            }
            let (bins, _) = decode_segment_map(&ov.encode_base64()).expect("decode");
            assert!(
                bins.iter().all(|&b| b == 15),
                "total={total} expected all bins complete, got {bins:?}"
            );
        }
    }
}
