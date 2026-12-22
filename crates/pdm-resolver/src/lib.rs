pub mod cache;
pub mod model;
pub mod providers {
    pub mod bilibili;
    pub mod generic;
    pub mod ytdlp;
}
pub mod process;
pub mod proxy;
pub mod router;
pub mod tools;
pub mod updater;
use pdm_ipc::WireError;
pub type Result<T> = std::result::Result<T, WireError>;
pub fn error(code: &str) -> WireError {
    WireError {
        code: code.into(),
        message: code.replace('_', " "),
        retryable: matches!(
            code,
            "RESOLVE_TIMEOUT"
                | "MEDIA_URL_EXPIRED"
                | "RATE_LIMITED"
                | "RESOLVE_FAILED"
                | "EXTERNAL_DOWNLOAD_FAILED"
        ),
        details: Default::default(),
    }
}
pub(crate) fn failed<T>(_: T) -> WireError {
    error("RESOLVE_FAILED")
}
