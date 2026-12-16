use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Object-safe boxed future used on low-frequency control & lifecycle traits.
pub type Op<'a, T> = Pin<Box<dyn Future<Output = Result<T, Fault>> + Send + 'a>>;

/// Structured, redacted domain error matching the error codes in `docs/protocol-and-ipc.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("{code}: {message}")]
pub struct Fault {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_ms: Option<u64>,
    pub upstream_status: Option<u16>,
}

impl Fault {
    pub fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
            retry_ms: None,
            upstream_status: None,
        }
    }

    pub fn with_retry_ms(mut self, retry_ms: u64) -> Self {
        self.retry_ms = Some(retry_ms);
        self
    }

    pub fn with_upstream_status(mut self, status: u16) -> Self {
        self.upstream_status = Some(status);
        self
    }

    pub fn unsupported_source(msg: impl Into<String>) -> Self {
        Self::new("UNSUPPORTED_SOURCE", msg, false)
    }

    pub fn invalid_state(msg: impl Into<String>) -> Self {
        Self::new("INVALID_STATE", msg, false)
    }

    pub fn storage_error(msg: impl Into<String>, retryable: bool) -> Self {
        Self::new("STORAGE_ERROR", msg, retryable)
    }
}
