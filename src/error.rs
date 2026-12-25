use std::time::Duration;

use thiserror::Error;

/// Central error type. Rate and stream limits are separate variants so that
/// the episode orchestrator can reliably detect them and retry the same
/// episode.
#[derive(Debug, Error)]
pub enum CrdlError {
    #[error("Authentication failed: {0}")]
    Auth(String),
    /// The second field is the wait time the server asked for via a
    /// `Retry-After` header, if it sent one.
    #[error("Rate limit reached: {0}")]
    RateLimited(String, Option<Duration>),
    #[error("Stream limit reached: {0}")]
    StreamLimit(String),
    #[error("Widevine error: {0}")]
    Widevine(String),
    #[error("Decryption error: {0}")]
    Decrypt(String),
    #[error("Download error: {0}")]
    Download(String),
    #[error("Mux error: {0}")]
    Mux(String),
    #[error("Configuration error: {0}")]
    Config(String),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    #[error("cancelled")]
    Cancelled,
    /// Some episodes or URLs failed; details were already reported.
    #[error("{0}")]
    Incomplete(String),
    #[error("{0}")]
    Message(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, CrdlError>;

impl CrdlError {
    /// Errors for which the same episode is retried after a cooldown.
    pub fn is_rate_limit(&self) -> bool {
        matches!(self, CrdlError::RateLimited(..) | CrdlError::StreamLimit(_))
    }

    /// Errors that affect every further episode, so that continuing is pointless.
    pub fn aborts_batch(&self) -> bool {
        self.is_rate_limit()
            || matches!(
                self,
                CrdlError::Auth(_) | CrdlError::Config(_) | CrdlError::Io(_) | CrdlError::Cancelled
            )
    }

    pub fn rate_limit_message(&self) -> Option<&str> {
        match self {
            CrdlError::RateLimited(msg, _) | CrdlError::StreamLimit(msg) => Some(msg),
            _ => None,
        }
    }

    /// HTTP 429 without a known server-requested wait time.
    pub fn rate_limited(msg: impl Into<String>) -> Self {
        CrdlError::RateLimited(msg.into(), None)
    }

    /// Wait time requested by the server (`Retry-After`) for a rate limit.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            CrdlError::RateLimited(_, retry_after) => *retry_after,
            _ => None,
        }
    }

    pub fn other(msg: impl Into<String>) -> Self {
        CrdlError::Message(msg.into())
    }
}

impl From<serde_json::Error> for CrdlError {
    fn from(value: serde_json::Error) -> Self {
        CrdlError::Message(format!("JSON error: {value}"))
    }
}
