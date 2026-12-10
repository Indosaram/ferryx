//! Where connection secrets (OAuth tokens, CalDAV passwords) live. Production injects the OS
//! keystore; nothing here ever writes a secret to a file or the environment.
use std::collections::HashMap;
use std::sync::Mutex;

use crate::model::Result;

pub trait SecretStore: Send + Sync {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>>;
    fn store(&self, account: &str, secret: &[u8]) -> Result<()>;
    fn delete(&self, account: &str) -> Result<()>;
}

/// The keystore account of a connection's secret.
pub fn secret_account(connection_id: &str) -> String {
    format!("calendar:{connection_id}")
}

/// An in-process store for tests and for callers that keep nothing.
#[derive(Default)]
pub struct MemorySecretStore {
    slots: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemorySecretStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(account)
            .cloned())
    }

    fn store(&self, account: &str, secret: &[u8]) -> Result<()> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(account.to_owned(), secret.to_vec());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<()> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(account);
        Ok(())
    }
}
