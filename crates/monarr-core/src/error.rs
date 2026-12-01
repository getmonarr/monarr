use thiserror::Error;

#[derive(Debug, Error)]
pub enum MonarrError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("protocol/policy violation: {0}")]
    Policy(String),

    #[error("indexer error ({indexer}): {message}")]
    Indexer { indexer: String, message: String },

    #[error("transfer backend error ({backend}): {message}")]
    Transfer { backend: String, message: String },

    #[error("network error: {0}")]
    Network(String),

    #[error("parse error: {0}")]
    Parse(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("module '{0}' is disabled or unavailable")]
    ModuleUnavailable(String),

    #[error("rate limited: retry after {retry_after_ms}ms")]
    RateLimited { retry_after_ms: u64 },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("internal error: {0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, MonarrError>;
