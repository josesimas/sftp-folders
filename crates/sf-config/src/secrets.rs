use std::collections::HashMap;
use std::sync::Mutex;

use crate::ConfigError;

/// Which secret of a profile is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretKind {
    /// Login password (SFTP password auth, FTP).
    Password,
    /// Passphrase protecting a private key file.
    Passphrase,
}

impl SecretKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SecretKind::Password => "password",
            SecretKind::Passphrase => "passphrase",
        }
    }
}

/// Where passwords and passphrases are kept. Keyed on the profile id, not its
/// name, so renaming a folder does not orphan its secret.
pub trait SecretStore: Send + Sync {
    fn get(&self, profile_id: &str, kind: SecretKind) -> Result<Option<String>, ConfigError>;
    fn set(&self, profile_id: &str, kind: SecretKind, secret: &str) -> Result<(), ConfigError>;
    /// Deleting a secret that does not exist succeeds.
    fn delete(&self, profile_id: &str, kind: SecretKind) -> Result<(), ConfigError>;

    /// Removes everything stored for a profile, e.g. when it is deleted.
    fn delete_all(&self, profile_id: &str) -> Result<(), ConfigError> {
        self.delete(profile_id, SecretKind::Password)?;
        self.delete(profile_id, SecretKind::Passphrase)
    }
}

/// Keeps secrets in memory only: for tests, and for sessions where the user
/// chose not to save a password.
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    secrets: Mutex<HashMap<(String, SecretKind), String>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemorySecretStore {
    fn get(&self, profile_id: &str, kind: SecretKind) -> Result<Option<String>, ConfigError> {
        let secrets = self.secrets.lock().unwrap();
        Ok(secrets.get(&(profile_id.to_owned(), kind)).cloned())
    }

    fn set(&self, profile_id: &str, kind: SecretKind, secret: &str) -> Result<(), ConfigError> {
        let mut secrets = self.secrets.lock().unwrap();
        secrets.insert((profile_id.to_owned(), kind), secret.to_owned());
        Ok(())
    }

    fn delete(&self, profile_id: &str, kind: SecretKind) -> Result<(), ConfigError> {
        let mut secrets = self.secrets.lock().unwrap();
        secrets.remove(&(profile_id.to_owned(), kind));
        Ok(())
    }
}

/// Keeps secrets in the OS keychain: Credential Manager on Windows, Keychain
/// on macOS, the Secret Service on Linux.
#[derive(Debug, Default)]
pub struct KeyringSecretStore;

const SERVICE: &str = "sftp-folders";

impl KeyringSecretStore {
    pub fn new() -> Self {
        Self
    }

    fn entry(profile_id: &str, kind: SecretKind) -> Result<keyring::Entry, ConfigError> {
        keyring::Entry::new(SERVICE, &format!("{profile_id}:{}", kind.as_str())).map_err(secret_err)
    }
}

fn secret_err(e: keyring::Error) -> ConfigError {
    ConfigError::Secret(e.to_string())
}

impl SecretStore for KeyringSecretStore {
    fn get(&self, profile_id: &str, kind: SecretKind) -> Result<Option<String>, ConfigError> {
        match Self::entry(profile_id, kind)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(secret_err(e)),
        }
    }

    fn set(&self, profile_id: &str, kind: SecretKind, secret: &str) -> Result<(), ConfigError> {
        Self::entry(profile_id, kind)?
            .set_password(secret)
            .map_err(secret_err)
    }

    fn delete(&self, profile_id: &str, kind: SecretKind) -> Result<(), ConfigError> {
        match Self::entry(profile_id, kind)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(secret_err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Touches the real OS keychain, so it only runs on request:
    /// `cargo test -p sf-config -- --ignored`.
    #[test]
    #[ignore = "writes to the real OS keychain"]
    fn keyring_store_round_trip() {
        let store = KeyringSecretStore::new();
        let id = format!("test-{}", uuid::Uuid::new_v4());
        assert_eq!(store.get(&id, SecretKind::Password).unwrap(), None);
        store.set(&id, SecretKind::Password, "s3cret").unwrap();
        assert_eq!(
            store.get(&id, SecretKind::Password).unwrap().as_deref(),
            Some("s3cret")
        );
        store.delete_all(&id).unwrap();
        assert_eq!(store.get(&id, SecretKind::Password).unwrap(), None);
    }

    #[test]
    fn memory_store_set_get_delete() {
        let store = MemorySecretStore::new();
        assert_eq!(store.get("id", SecretKind::Password).unwrap(), None);

        store.set("id", SecretKind::Password, "hunter2").unwrap();
        store.set("id", SecretKind::Passphrase, "phrase").unwrap();
        assert_eq!(
            store.get("id", SecretKind::Password).unwrap().as_deref(),
            Some("hunter2")
        );
        assert_eq!(store.get("other", SecretKind::Password).unwrap(), None);

        store.delete_all("id").unwrap();
        assert_eq!(store.get("id", SecretKind::Password).unwrap(), None);
        assert_eq!(store.get("id", SecretKind::Passphrase).unwrap(), None);
        store.delete("id", SecretKind::Password).unwrap();
    }
}
