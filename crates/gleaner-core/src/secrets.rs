//! Secret storage.
//!
//! Passwords, tokens and API keys live only in the OS keyring (Windows Credential Manager,
//! macOS Keychain, Secret Service on Linux). They are never written to the config file, the
//! database or the logs. Tests use the in-memory backend.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};

/// Keyring service name all Gleaner entries are filed under.
pub const KEYRING_SERVICE: &str = "gleaner";

/// A place secrets can be stored. Values are opaque strings.
pub trait SecretBackend: Send + Sync {
    /// Stores `value` under `key`, replacing any previous value.
    fn set(&self, key: &str, value: &str) -> Result<()>;
    /// Returns the value under `key`, or `None` when nothing is stored.
    fn get(&self, key: &str) -> Result<Option<String>>;
    /// Removes `key`. Removing an absent key is not an error.
    fn delete(&self, key: &str) -> Result<()>;
}

/// Cheaply cloneable handle to a secret backend.
#[derive(Clone)]
pub struct Secrets {
    backend: Arc<dyn SecretBackend>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets").finish_non_exhaustive()
    }
}

impl Secrets {
    /// Uses the OS keyring.
    pub fn keyring() -> Self {
        Self::with_backend(Arc::new(KeyringBackend))
    }

    /// Uses a process-local in-memory store (tests, QA).
    pub fn in_memory() -> Self {
        Self::with_backend(Arc::new(MemoryBackend::default()))
    }

    /// Uses a custom backend.
    pub fn with_backend(backend: Arc<dyn SecretBackend>) -> Self {
        Self { backend }
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.backend.set(key, value)
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        self.backend.get(key)
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        self.backend.delete(key)
    }
}

/// Key names for the secrets Gleaner stores.
pub mod keys {
    /// IMAP/app password of a mail account.
    pub fn account_password(account_id: i64) -> String {
        format!("account:{account_id}:password")
    }

    /// OAuth refresh token of a mail account.
    pub fn account_refresh_token(account_id: i64) -> String {
        format!("account:{account_id}:refresh_token")
    }

    /// API key of a named AI provider.
    pub fn provider_api_key(provider: &str) -> String {
        format!("provider:{provider}:api_key")
    }
}

struct KeyringBackend;

impl KeyringBackend {
    fn entry(key: &str) -> Result<keyring::Entry> {
        keyring::Entry::new(KEYRING_SERVICE, key).map_err(secret_error)
    }
}

impl SecretBackend for KeyringBackend {
    fn set(&self, key: &str, value: &str) -> Result<()> {
        Self::entry(key)?.set_password(value).map_err(secret_error)
    }

    fn get(&self, key: &str) -> Result<Option<String>> {
        match Self::entry(key)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(secret_error(err)),
        }
    }

    fn delete(&self, key: &str) -> Result<()> {
        match Self::entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(secret_error(err)),
        }
    }
}

/// Keyring errors describe the failure, not the stored value.
fn secret_error(err: keyring::Error) -> Error {
    Error::Secrets(err.to_string())
}

#[derive(Default)]
struct MemoryBackend {
    values: Mutex<HashMap<String, String>>,
}

impl MemoryBackend {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, String>>> {
        self.values
            .lock()
            .map_err(|_| Error::Secrets("in-memory secret store poisoned".to_owned()))
    }
}

impl SecretBackend for MemoryBackend {
    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.lock()?.insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.lock()?.get(key).cloned())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.lock()?.remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_backend_round_trips() {
        let secrets = Secrets::in_memory();
        let key = keys::account_password(7);

        assert_eq!(secrets.get(&key).expect("get"), None);
        secrets.set(&key, "hunter2").expect("set");
        assert_eq!(secrets.get(&key).expect("get").as_deref(), Some("hunter2"));

        secrets.set(&key, "hunter3").expect("overwrite");
        assert_eq!(secrets.get(&key).expect("get").as_deref(), Some("hunter3"));

        secrets.delete(&key).expect("delete");
        assert_eq!(secrets.get(&key).expect("get"), None);
        secrets
            .delete(&key)
            .expect("deleting an absent key is fine");
    }

    /// Needs a real, unlocked OS keyring (not available on headless CI), so it is opt-in:
    /// `cargo test -p gleaner-core -- --ignored os_keyring`.
    #[test]
    #[ignore = "touches the real OS keyring"]
    fn os_keyring_round_trips() {
        let secrets = Secrets::keyring();
        let key = "test:os-keyring-round-trip";

        secrets.set(key, "value-1").expect("set");
        assert_eq!(secrets.get(key).expect("get").as_deref(), Some("value-1"));
        secrets.delete(key).expect("delete");
        assert_eq!(secrets.get(key).expect("get"), None);
        secrets.delete(key).expect("deleting an absent key is fine");
    }

    #[test]
    fn clones_share_the_same_store() {
        let a = Secrets::in_memory();
        let b = a.clone();
        a.set(&keys::provider_api_key("cloud"), "sk-test")
            .expect("set");
        assert_eq!(
            b.get(&keys::provider_api_key("cloud"))
                .expect("get")
                .as_deref(),
            Some("sk-test")
        );
    }

    #[test]
    fn debug_output_does_not_leak_values() {
        let secrets = Secrets::in_memory();
        secrets.set("k", "super-secret-value").expect("set");
        assert!(!format!("{secrets:?}").contains("super-secret-value"));
    }
}
