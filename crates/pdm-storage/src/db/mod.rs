//! SQLite single-writer repository (`db` feature) with 13 `STRICT` tables and Windows DPAPI.

pub mod dpapi;
pub mod models;
pub mod repo;
pub mod schema;

use thiserror::Error;

pub use dpapi::{
    DpapiError, SecretBytes, SecretString, protect_envelope, protect_string, unprotect_envelope,
    unprotect_string,
};
pub use models::*;
pub use repo::DbRepository;
pub use schema::{DDL_V1, MAX_SUPPORTED_SCHEMA_VERSION, MIGRATION_V1_TO_V2};

/// Structured error type for `DbRepository` operations.
#[derive(Debug, Error)]
pub enum DbError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("DPAPI error: {0}")]
    Dpapi(#[from] DpapiError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("DATABASE_VERSION_TOO_NEW: found schema version {found}, max supported is {max_supported}")]
    DatabaseVersionTooNew { found: u32, max_supported: u32 },

    #[error("database integrity check failed: {0}")]
    IntegrityCheckFailed(String),

    #[error("TASK_NOT_FOUND: {0}")]
    TaskNotFound(String),

    #[error("REVISION_CONFLICT: current_rev is {current_rev}")]
    RevisionConflict { current_rev: i64 },

    #[error("SECRET_EXPIRED: credentials for task {0} have been scrubbed")]
    SecretExpired(String),

    #[error("PATH_CONFLICT: path already registered ({0})")]
    PathConflict(String),

    #[error("IDEMPOTENCY_CONFLICT: key already used with different request payload")]
    IdempotencyConflict,

    #[error("INVALID_STATE: {0}")]
    InvalidState(String),

    #[error("FILE_IDENTITY_CHANGED: refusing to delete user-modified file at {0}")]
    FileIdentityChanged(String),
}
