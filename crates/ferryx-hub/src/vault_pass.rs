//! Vault identity of the agents the supervisor starts.
//!
//! An agent holding a pass can ask the vault to use a secret as `ferryx-supervisor:<bot>:<run>`,
//! which is what the owner sees and can approve ahead of time. The pass is a token, never a
//! secret from the vault, and it ends with the work it was issued for. A turn somebody other than
//! the owner started gets none, so it cannot use up an approval the owner gave the supervisor.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;

/// The variable `ferryx-cli vault` reads the token from. The socket is not handed over: the CLI
/// finds the daemon's own, and a value the prompt may mention would make fap refuse the call.
const TOKEN_ENV: &str = "KEYFERRYX_SESSION_TOKEN";
/// The folder under the host's state directory naming the principal of each thread, never a token.
const THREADS_DIR: &str = "vault-principals";

/// The vault broker, as the hub needs it.
#[async_trait]
pub trait PassIssuer: Send + Sync {
    /// A new token for `principal`; `None` while there is no vault to ask.
    async fn issue(&self, principal: &str) -> Option<String>;
    /// Ends every token, lease and approval of `principal`.
    fn retire(&self, principal: String);
}

static ISSUER: OnceLock<Arc<dyn PassIssuer>> = OnceLock::new();

/// Connects the vault of the daemon hosting this hub. The first call wins.
pub fn install(issuer: Arc<dyn PassIssuer>) {
    let _ = ISSUER.set(issuer);
}

fn principal_of(run: &str) -> String {
    let bot = crate::hub_env::active_bot();
    // The vault accepts printable ASCII, and `*` marks a scope there.
    let run: String = run
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("ferryx-supervisor:{}:{run}", bot.as_str())
}

/// The pass of one process, ended when this is dropped.
pub(crate) struct Pass {
    issuer: Arc<dyn PassIssuer>,
    principal: String,
    token: String,
}

impl Pass {
    pub(crate) async fn issue(run: &str) -> Option<Self> {
        let issuer = Arc::clone(ISSUER.get()?);
        let principal = principal_of(run);
        let token = issuer.issue(&principal).await?;
        Some(Self {
            issuer,
            principal,
            token,
        })
    }

    pub(crate) fn env(&self) -> (&'static str, &str) {
        (TOKEN_ENV, &self.token)
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        self.issuer.retire(std::mem::take(&mut self.principal));
    }
}

/// The passes of agent threads. A thread keeps one principal for its whole life, across turns and
/// daemon restarts, so an approval given to it still fits on its next turn.
pub(crate) struct ThreadPasses {
    issuer: Option<Arc<dyn PassIssuer>>,
    dir: PathBuf,
    tokens: Mutex<HashMap<String, String>>,
}

/// A pass handed to a run whose thread may not exist yet.
pub(crate) struct RunPass {
    principal: String,
    token: String,
}

impl RunPass {
    pub(crate) fn env(&self) -> (String, String) {
        (TOKEN_ENV.to_owned(), self.token.clone())
    }
}

impl ThreadPasses {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self::with_issuer(state_dir, ISSUER.get().cloned())
    }

    fn with_issuer(state_dir: &Path, issuer: Option<Arc<dyn PassIssuer>>) -> Self {
        Self {
            issuer,
            dir: state_dir.join(THREADS_DIR),
            tokens: Mutex::default(),
        }
    }

    fn tokens(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.tokens.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The pass for a run: its thread's own when it continues one, else a new one.
    pub(crate) async fn take(&self, thread: Option<&str>, run: &str) -> Option<RunPass> {
        let issuer = self.issuer.as_ref()?;
        let kept = match thread {
            Some(thread) => tokio::fs::read_to_string(self.dir.join(thread)).await.ok(),
            None => None,
        };
        let held = thread.and_then(|thread| self.tokens().get(thread).cloned());
        let principal = kept.unwrap_or_else(|| principal_of(run));
        let token = match held {
            Some(token) => token,
            None => issuer.issue(&principal).await?,
        };
        Some(RunPass { principal, token })
    }

    /// Ties `pass` to the thread its run started or continued.
    pub(crate) async fn keep(&self, thread: &str, pass: RunPass) {
        let kept = async {
            tokio::fs::create_dir_all(&self.dir).await?;
            tokio::fs::write(self.dir.join(thread), &pass.principal).await
        }
        .await;
        if let Err(error) = kept {
            tracing::warn!(%error, thread, "the vault identity of a thread was not recorded");
        }
        self.tokens().insert(thread.to_owned(), pass.token);
    }

    /// Ends a pass whose run did not start.
    pub(crate) fn discard(&self, pass: RunPass) {
        if let Some(issuer) = &self.issuer {
            issuer.retire(pass.principal);
        }
    }

    /// Ends the pass of a closed thread.
    pub(crate) async fn close(&self, thread: &str) {
        self.tokens().remove(thread);
        let path = self.dir.join(thread);
        let Ok(principal) = tokio::fs::read_to_string(&path).await else {
            return;
        };
        if let Some(issuer) = &self.issuer {
            issuer.retire(principal);
            if let Err(error) = tokio::fs::remove_file(&path).await {
                tracing::warn!(%error, thread, "the vault identity of a closed thread remains");
            }
        }
    }
}

/// Takes the daemon's own vault settings out of a child's environment: which vault it opens, and
/// a token some other process was given.
pub fn withhold(command: &mut Command) {
    let inherited = std::env::vars_os().map(|(key, _)| key).filter(|key| {
        key.to_str().is_some_and(|key| {
            let key = key.to_ascii_uppercase();
            key.starts_with("KEYFERRYX_") || key.starts_with("FERRYX_VAULT_")
        })
    });
    for key in inherited {
        command.env_remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Vault {
        issued: Mutex<Vec<String>>,
        retired: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl PassIssuer for Vault {
        async fn issue(&self, principal: &str) -> Option<String> {
            let mut issued = self.issued.lock().unwrap();
            issued.push(principal.to_owned());
            Some(format!("token-{}", issued.len()))
        }

        fn retire(&self, principal: String) {
            self.retired.lock().unwrap().push(principal);
        }
    }

    #[tokio::test]
    async fn a_thread_keeps_its_identity_until_it_is_closed() {
        let dir = std::env::temp_dir().join(format!("vault-pass-{}", uuid::Uuid::new_v4()));
        let vault = Arc::new(Vault::default());
        let start = || ThreadPasses::with_issuer(&dir, Some(vault.clone() as Arc<dyn PassIssuer>));

        let passes = start();
        let first = passes.take(None, "run 1").await.expect("pass");
        assert_eq!(first.principal, "ferryx-supervisor:default:run-1");
        assert_eq!(first.env(), (TOKEN_ENV.to_owned(), "token-1".to_owned()));
        passes.keep("th", first).await;
        let next = passes.take(Some("th"), "run-2").await.expect("pass");
        assert_eq!(next.token, "token-1");

        // After a restart the token is new and the identity is the same.
        let restarted = start();
        let resumed = restarted.take(Some("th"), "run-3").await.expect("pass");
        assert_eq!(resumed.principal, "ferryx-supervisor:default:run-1");
        assert_eq!(resumed.token, "token-2");
        assert!(vault.retired.lock().unwrap().is_empty());

        restarted.close("th").await;
        restarted.close("th").await;
        assert_eq!(
            *vault.retired.lock().unwrap(),
            ["ferryx-supervisor:default:run-1"]
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
