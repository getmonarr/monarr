pub mod arr;
pub mod config;
pub mod error;
pub mod events;
pub mod secret;
pub mod traits;
pub mod types;
pub mod vault;

pub use arr::*;
pub use config::MonarrConfig;
pub use error::{MonarrError, Result};
pub use events::{EventBus, MonarrEvent};
pub use secret::{redact_url_secrets, SecretString};
pub use traits::{
    ArrCatalogDomain, IndexerClient, LifecycleCoordinator, Module, PolicySyncProvider,
    PostImportProcessor, TransferBackend,
};
pub use types::*;
pub use vault::{
    lookup_known_secret, mask_secret_hint, validate_secret_key, KnownSecretSpec,
    SecretCatalogEntry, SecretVault, KNOWN_SECRETS,
};
