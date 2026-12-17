use crate::types::ModuleId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleUnavailableReason {
    Disabled,
    NotCompiled,
}

impl ModuleUnavailableReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NotCompiled => "not_compiled",
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            Self::Disabled => "module_disabled",
            Self::NotCompiled => "module_not_compiled",
        }
    }
}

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

    #[error("module '{0}' is disabled")]
    ModuleDisabled(ModuleId),

    #[error("module '{0}' is not compiled in this binary")]
    ModuleNotCompiled(ModuleId),

    #[error("module '{0}' is disabled or unavailable")]
    ModuleUnavailable(String),

    #[error("rate limited: retry after {retry_after_ms}ms")]
    RateLimited { retry_after_ms: u64 },

    #[error("insufficient independent PAR2 recovery blocks")]
    InsufficientPar2Recovery,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("internal error: {0}")]
    Internal(String),
}

impl MonarrError {
    pub fn module_unavailable_info(&self) -> Option<(Option<ModuleId>, ModuleUnavailableReason)> {
        match self {
            Self::ModuleDisabled(id) => Some((Some(*id), ModuleUnavailableReason::Disabled)),
            Self::ModuleNotCompiled(id) => Some((Some(*id), ModuleUnavailableReason::NotCompiled)),
            Self::ModuleUnavailable(msg) => {
                let lower = msg.to_ascii_lowercase();
                let reason = if lower.contains("not compiled") {
                    ModuleUnavailableReason::NotCompiled
                } else {
                    ModuleUnavailableReason::Disabled
                };
                let parsed_id = ModuleId::parse(msg)
                    .or_else(|| msg.split_whitespace().next().and_then(ModuleId::parse));
                Some((parsed_id, reason))
            }
            _ => None,
        }
    }

    pub fn is_module_unavailable(&self) -> bool {
        self.module_unavailable_info().is_some()
    }
}

pub type Result<T> = std::result::Result<T, MonarrError>;
