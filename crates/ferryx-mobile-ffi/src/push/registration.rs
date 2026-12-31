//! The phone's push token and the alert permission. The token is kept on disk so a rotation that
//! happens without the app (FCM `onNewToken`) is still registered with the relay later.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::mail::keystore::MailPlatform;

static GATE: Mutex<()> = Mutex::new(());

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushToken {
    pub token: String,
    /// APNs sandbox token; always false for FCM.
    pub sandbox: bool,
    /// Whether the relay has this token.
    pub registered: bool,
}

impl std::fmt::Debug for PushToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PushToken")
            .field("sandbox", &self.sandbox)
            .field("registered", &self.registered)
            .finish_non_exhaustive()
    }
}

pub struct TokenStore {
    path: PathBuf,
}

fn gate() -> MutexGuard<'static, ()> {
    GATE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
impl TokenStore {
    /// The store under the app's data directory, kept out of backups. Blocking.
    pub fn open(platform: &dyn MailPlatform) -> Result<Self, String> {
        let dir = platform
            .data_dir()
            .map_err(|error| format!("{error:?}"))?
            .join("push");
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        platform
            .exclude_from_backup(&dir)
            .map_err(|error| format!("{error:?}"))?;
        Ok(Self {
            path: dir.join("token.json"),
        })
    }

    pub fn load(&self) -> Option<PushToken> {
        serde_json::from_slice(&std::fs::read(&self.path).ok()?).ok()
    }

    fn write(&self, token: &PushToken) -> Result<(), String> {
        let bytes = serde_json::to_vec(token).map_err(|error| error.to_string())?;
        let staging = self.path.with_extension("tmp");
        std::fs::write(&staging, bytes)
            .and_then(|()| std::fs::rename(&staging, &self.path))
            .map_err(|error| error.to_string())
    }

    /// Keeps a token the OS handed out. Returns whether it changed and so needs registering.
    pub fn save(&self, token: &str, sandbox: bool) -> Result<bool, String> {
        if token.is_empty() {
            return Err("empty push token".to_string());
        }
        let _gate = gate();
        if self
            .load()
            .is_some_and(|kept| kept.token == token && kept.sandbox == sandbox)
        {
            return Ok(false);
        }
        self.write(&PushToken {
            token: token.to_string(),
            sandbox,
            registered: false,
        })?;
        Ok(true)
    }

    /// The token the relay does not have yet.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn pending(&self) -> Option<PushToken> {
        self.load().filter(|token| !token.registered)
    }

    /// Records that the relay accepted `token`; false when it has rotated meanwhile.
    pub fn mark_registered(&self, token: &str) -> Result<bool, String> {
        let _gate = gate();
        let Some(mut kept) = self.load().filter(|kept| kept.token == token) else {
            return Ok(false);
        };
        kept.registered = true;
        self.write(&kept)?;
        Ok(true)
    }
}

/// The OS calls behind enabling alerts.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
pub trait PushSystem {
    /// Shows the OS prompt when needed; only call it from a user action.
    fn request_permission(&self) -> Result<bool, String>;
    /// The current token and whether it is a sandbox one; `None` without a push service.
    fn token(&self) -> Result<Option<(String, bool)>, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct PushEnableResult {
    pub granted: bool,
    pub token_stored: bool,
}

/// A denied permission obtains and stores no token. Blocking.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
pub fn enable(system: &dyn PushSystem, store: &TokenStore) -> Result<PushEnableResult, String> {
    if !system.request_permission()? {
        return Ok(PushEnableResult {
            granted: false,
            token_stored: false,
        });
    }
    let token = system.token()?;
    if let Some((token, sandbox)) = &token {
        store.save(token, *sandbox)?;
    }
    Ok(PushEnableResult {
        granted: true,
        token_stored: token.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::keystore::KeystoreError;
    use std::path::Path;
    use zeroize::Zeroizing;

    struct Dir(tempfile::TempDir);

    impl MailPlatform for Dir {
        fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
            Ok(self.0.path().to_path_buf())
        }
        fn exclude_from_backup(&self, _: &Path) -> Result<(), KeystoreError> {
            Ok(())
        }
        fn load(&self, _: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError> {
            Ok(None)
        }
        fn store(&self, _: &str, _: &[u8; 32]) -> Result<(), KeystoreError> {
            Ok(())
        }
        fn delete(&self, _: &str) -> Result<(), KeystoreError> {
            Ok(())
        }
    }

    struct System {
        granted: bool,
    }

    impl PushSystem for System {
        fn request_permission(&self) -> Result<bool, String> {
            Ok(self.granted)
        }
        fn token(&self) -> Result<Option<(String, bool)>, String> {
            assert!(self.granted, "no token is asked for after a denial");
            Ok(Some(("first".into(), false)))
        }
    }

    fn store() -> (Dir, TokenStore) {
        let dir = Dir(tempfile::tempdir().expect("tempdir"));
        let store = TokenStore::open(&dir).expect("store");
        (dir, store)
    }

    #[test]
    fn a_rotated_token_needs_registering_again() {
        let (_dir, store) = store();
        assert_eq!(store.save("first", false), Ok(true));
        assert_eq!(store.mark_registered("first"), Ok(true));
        assert_eq!(store.save("first", false), Ok(false));
        assert_eq!(store.pending(), None);
        assert_eq!(store.save("second", false), Ok(true));
        assert_eq!(
            store.mark_registered("first"),
            Ok(false),
            "a stale acknowledgement"
        );
        assert_eq!(store.pending().expect("pending").token, "second");
        assert!(store.save("", false).is_err());
    }

    #[test]
    fn a_denied_permission_stores_nothing() {
        let (_dir, store) = store();
        let denied = enable(&System { granted: false }, &store).expect("denied");
        assert!(!denied.granted && !denied.token_stored);
        assert_eq!(store.load(), None);
        let granted = enable(&System { granted: true }, &store).expect("granted");
        assert!(granted.granted && granted.token_stored);
        assert_eq!(store.pending().expect("pending").token, "first");
    }
}
