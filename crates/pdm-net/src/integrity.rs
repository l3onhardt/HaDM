use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use http::header::RANGE;
use http::{HeaderMap, Method, StatusCode};
use pdm_core::{CHUNK_BYTES, Fault, Sink, chunk_count};
use rand::Rng;
use sha2::{Digest, Sha256};
use url::Url;

use crate::probe::{PerformanceProfile, ResponseEvidence, changed, check_range};
use crate::{HttpRequest, HttpTransport};

pub(crate) fn verify_chunk(chunks: &[[u8; 32]], unit: u64, data: &[u8]) -> Result<(), Fault> {
    if !chunks.is_empty() && chunks.get(unit as usize) != Some(&Sha256::digest(data).into()) {
        return Err(Fault::new(
            "HASH_MISMATCH",
            format!("Chunk {unit} SHA-256 mismatch"),
            false,
        ));
    }
    Ok(())
}

// Select by rank among committed units. The sample stays inside one unit,
// including when the last unit is shorter than the requested sample.
fn samples(bits: &[u8], total: u64) -> Vec<Range<u64>> {
    let committed = (0..chunk_count(total)).filter(|i| {
        bits.get((i / 8) as usize)
            .is_some_and(|b| b & (1 << (i % 8)) != 0)
    });
    let count = committed.clone().count();
    if count == 0 {
        return Vec::new();
    }
    let mut spans = Vec::with_capacity(6);
    let prefix = committed
        .clone()
        .enumerate()
        .take_while(|(rank, unit)| *rank as u64 == *unit)
        .count();
    if prefix > 0 {
        spans.push(0..total.min(16384));
        let end = (prefix as u64 * CHUNK_BYTES).min(total);
        spans.push(end.saturating_sub(16384)..end);
    }
    let mut rng = rand::rng();
    let ranks = [
        count / 2,
        prefix / 2,
        rng.random_range(0..count),
        rng.random_range(0..count),
    ];
    for (index, rank) in ranks.into_iter().enumerate() {
        let start = committed.clone().nth(rank).unwrap() * CHUNK_BYTES;
        let end = start.saturating_add(CHUNK_BYTES).min(total);
        let len = (end - start).min(4096);
        let at = match index {
            0 => start,
            1 if prefix.is_multiple_of(2) && prefix != count => start,
            1 => start + (end - start - len) / 2,
            _ => rng.random_range(start..=end - len),
        };
        spans.push(at..at + len);
    }
    spans.sort_by_key(|s| s.start);
    spans.dedup();
    spans
}

pub(crate) fn inconclusive() -> Fault {
    Fault::new(
        "VERIFICATION_INCONCLUSIVE",
        "Unable to verify committed ranges. Retry with the original part.",
        true,
    )
}

pub(crate) struct SampleVerifier<'a> {
    pub transport: &'a Arc<dyn HttpTransport>,
    pub url: &'a Url,
    pub headers: &'a HeaderMap,
    pub evidence: &'a mut ResponseEvidence,
    pub partition: u64,
    pub timeout: Duration,
    pub profile: &'a std::sync::Mutex<PerformanceProfile>,
}

impl SampleVerifier<'_> {
    pub async fn verify(&mut self, sink: &dyn Sink, bits: &[u8], total: u64) -> Result<(), Fault> {
        let spans = samples(bits, total);
        if spans.is_empty() {
            return Err(inconclusive());
        }
        for span in spans {
            let local = sink.read(span.clone()).await.map_err(|_| inconclusive())?;
            if local.len() as u64 != span.end - span.start {
                return Err(inconclusive());
            }
            let remote = tokio::time::timeout(self.timeout, self.fetch(span, total))
                .await
                .map_err(|_| inconclusive())??;
            if local != remote {
                return Err(changed("Committed sample differs from remote content"));
            }
        }
        Ok(())
    }

    async fn fetch(&mut self, span: Range<u64>, total: u64) -> Result<Vec<u8>, Fault> {
        let mut headers = self.headers.clone();
        headers.insert(
            RANGE,
            format!("bytes={}-{}", span.start, span.end - 1)
                .parse()
                .unwrap(),
        );
        let request = HttpRequest {
            method: Method::GET,
            url: self.url.clone(),
            headers,
            body: None,
            credential_partition: self.partition,
            request_id: span.start,
        };
        let mut response = self
            .transport
            .execute(request)
            .await
            .map_err(|_| inconclusive())?;
        if matches!(response.status.as_u16(), 429 | 503) {
            let wait =
                crate::parse_retry_after(&response.headers).unwrap_or(Duration::from_secs(1));
            let mut profile = self.profile.lock().unwrap();
            let cap = usize::from(profile.safe_connections / 2);
            profile.throttle(wait, cap);
        }
        if response.status != StatusCode::PARTIAL_CONTENT
            || response.final_url.origin() != self.url.origin()
            || response.final_url.path() != self.url.path()
        {
            return Err(inconclusive());
        }
        check_range(&response.headers, span.start, Some(span.end), Some(total))
            .map_err(|_| inconclusive())?;
        self.evidence.observe(&response.headers)?;
        let len = (span.end - span.start) as usize;
        let mut data = Vec::with_capacity(len);
        while let Some(chunk) = response
            .body
            .next_chunk()
            .await
            .map_err(|_| inconclusive())?
        {
            if data.len() + chunk.len() > len {
                return Err(inconclusive());
            }
            data.extend_from_slice(&chunk);
        }
        if data.len() != len {
            return Err(inconclusive());
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_never_touch_sparse_holes() {
        for bits in [0b10100011, 0b01010000, 0b10000000, 0b11111111] {
            let total = CHUNK_BYTES * 7 + 17;
            let ranges = samples(&[bits], total);
            assert!(!ranges.is_empty());
            for span in ranges {
                assert!(span.end <= total && span.start < span.end);
                for unit in span.start / CHUNK_BYTES..=(span.end - 1) / CHUNK_BYTES {
                    assert_ne!(bits & (1 << unit), 0);
                }
            }
        }
    }
}
