use http::StatusCode;
use thiserror::Error;

/// Error type produced by `monarr-edge` startup, config validation, and request handling.
#[derive(Debug, Error)]
pub enum EdgeError {
    #[error("edge configuration error: {0}")]
    Config(String),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("CAPMail authentication error: {0}")]
    Auth(String),
    #[error("upstream error: {0}")]
    Upstream(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("HTTP error: {0}")]
    Http(#[from] http::Error),
}

impl From<monarr_core::MonarrError> for EdgeError {
    fn from(err: monarr_core::MonarrError) -> Self {
        Self::Config(err.to_string())
    }
}

impl EdgeError {
    /// Map runtime errors to an appropriate HTTP status code.
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::Config(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Tls(_) => StatusCode::BAD_GATEWAY,
            Self::Auth(_) => StatusCode::UNAUTHORIZED,
            Self::Upstream(_) => StatusCode::BAD_GATEWAY,
            Self::Io(_) => StatusCode::BAD_GATEWAY,
            Self::Http(_) => StatusCode::BAD_REQUEST,
        }
    }
}

pub type Result<T> = std::result::Result<T, EdgeError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_variants_to_expected_http_status_codes() {
        assert_eq!(
            EdgeError::Config("bad".into()).status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            EdgeError::Tls("mismatch".into()).status_code(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            EdgeError::Auth("denied".into()).status_code(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            EdgeError::Upstream("timeout".into()).status_code(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            EdgeError::Io(std::io::Error::other("broken")).status_code(),
            StatusCode::BAD_GATEWAY
        );
    }
}
