//! Connection profiles, their on-disk store, and secret storage.
//!
//! A [`Profile`] describes one remote server and appears as one root folder of
//! the mounted drive. Profiles live in a TOML file managed by [`ConfigStore`];
//! passwords and passphrases never go in that file and are kept behind the
//! [`SecretStore`] trait instead.

mod error;
mod model;
mod secrets;
mod store;

pub use error::ConfigError;
pub use model::{
    FtpSecurity, FtpSettings, Profile, Protocol, SftpAuth, SftpSettings, validate_folder_name,
};
pub use secrets::{KeyringSecretStore, MemorySecretStore, SecretKind, SecretStore};
pub use store::ConfigStore;
