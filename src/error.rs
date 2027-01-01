#![forbid(unsafe_code)]

use thiserror::Error;

#[derive(Debug, Error)]
pub enum WebError {
    #[error("unauthenticated")]
    Unauthenticated,
    #[error("unavailable")]
    Unavailable,
    #[error("invalid configuration: {0}")]
    InvalidConfiguration(&'static str),
    #[error("configuration resolution failed: {0}")]
    ConfigurationResolution(String),
    #[error("server I/O failed: {0}")]
    Io(#[from] std::io::Error),
}
