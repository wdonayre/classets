//! Classets sync engine.
//!
//! Modules: [`crypto`] (device key, request signing), [`secrets`] (where keys and tokens
//! live), [`api`] (signed client for `docs/api.md`), [`index`] (SQLite), [`scan`] (walk +
//! hash), [`engine`] (pairing, sync passes, watch loop), [`rules`] (skip patterns).
//! [`relocate`] checks and moves the sync folder; [`roots`] maps folders linked from elsewhere.
//! [`direct`] moves files device to device over QUIC (`docs/direct-sync.md`).
//! The engine never holds R2 keys; it only ever receives one-file presigned URLs.

pub mod api;
pub mod crypto;
pub mod direct;
pub mod engine;
pub mod index;
pub mod relocate;
pub mod roots;
pub mod rules;
pub mod scan;
pub mod secrets;

pub use api::{ApiClient, ApiError};
pub use engine::{
    ActivityItem, Engine, EngineConfig, EngineError, EngineStatus, LocalFolder, NotSynced, PairStart,
    PairStatus, SyncProgress, SyncReport,
};
#[cfg(feature = "keyring")]
pub use secrets::KeyringStore;
pub use secrets::{FileStore, SecretStore};

/// Version of the engine crate.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// `2 * bytes` random lowercase hex characters (temp file names).
pub(crate) fn random_hex(bytes: usize) -> String {
    use rand_core::{OsRng, RngCore};
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}
