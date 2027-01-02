//! Hardened Bitwarden CLI (`bw`) adapter implementing [`CredentialSource`].
//!
//! - Verifies unlocked status via `bw status --nointeraction` and passes `BW_SESSION` strictly
//!   through the child environment (never in CLI arguments).
//! - `list_for_origin`: runs `bw list items --url <origin> --nointeraction`, enforces strict
//!   exact-origin matching against `login.uris[].uri`, zeroizes any secret fields parsed from the
//!   JSON response, and returns opaque metadata-only handles.
//! - `fill_script` / `totp_fill_script`: fetches the single item (`bw get item <id>
//!   --nointeraction`), re-verifies exact origin, extracts secrets into [`Zeroizing`] buffers, and
//!   produces an isolated-world fill script without ever returning raw secrets.

use std::fmt;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::Deserialize;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::{
    any_url_matches_exact_origin, default_runner, resolve_totp_code, validate_cli_item_id,
    CommandExecError, CommandRunner, CredentialSource, EffectivePasswordProvider,
    EffectivePasswordProviderDisabledReason, ProviderAvailability, ProviderError,
};
use crate::browser::agent::VaultAction;
use crate::browser::vault::autofill::{fill_for_page, fill_totp_for_page};
use crate::browser::vault::grants::CredentialGrants;
use crate::browser::vault::origin::{CredentialOrigin, InvalidOrigin};
use crate::browser::vault::store::{VaultCredential, VaultError};
use crate::browser_cli::VaultCredentialHandle;

const DEFAULT_BW_BINARY: &str = "bw";
const BW_SESSION_ENV: &str = "BW_SESSION";
/// Bitwarden item type `1` is Login.
const BW_ITEM_TYPE_LOGIN: u32 = 1;

/// Backwards-compatible alias for [`BitwardenProvider`].
pub type Bitwarden = BitwardenProvider;

/// Hardened Bitwarden CLI (`bw`) credential source.
pub struct BitwardenProvider {
    binary: String,
    runner: Arc<dyn CommandRunner>,
    session: Arc<Mutex<Option<Zeroizing<String>>>>,
    read_env_session: bool,
    handles: Arc<CredentialGrants>,
}

impl fmt::Debug for BitwardenProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BitwardenProvider")
            .field("binary", &self.binary)
            .field("has_session", &self.session.lock().is_some())
            .finish()
    }
}

impl Default for BitwardenProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl BitwardenProvider {
    pub fn new() -> Self {
        Self {
            binary: DEFAULT_BW_BINARY.to_string(),
            runner: default_runner(),
            session: Arc::new(Mutex::new(None)),
            read_env_session: true,
            handles: Default::default(),
        }
    }

    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            runner: default_runner(),
            session: Arc::new(Mutex::new(None)),
            read_env_session: true,
            handles: Default::default(),
        }
    }

    /// Creates a provider with an injectable [`CommandRunner`] (does not read host `BW_SESSION`
    /// env unless explicitly configured via [`Self::set_session`]).
    pub fn with_runner(binary: impl Into<String>, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            binary: binary.into(),
            runner,
            session: Arc::new(Mutex::new(None)),
            read_env_session: false,
            handles: Default::default(),
        }
    }

    /// Stores an in-memory Bitwarden session key (zeroized on drop/clear).
    pub fn set_session(&self, session: Zeroizing<String>) {
        *self.session.lock() = (!session.trim().is_empty()).then_some(session);
    }

    /// Clears and zeroizes any stored in-memory Bitwarden session key.
    pub fn clear_session(&self) {
        *self.session.lock() = None;
    }

    fn effective_session(&self) -> Option<Zeroizing<String>> {
        if let Some(stored) = self.session.lock().as_ref() {
            return Some(stored.clone());
        }
        if self.read_env_session {
            if let Ok(value) = std::env::var(BW_SESSION_ENV) {
                if !value.trim().is_empty() {
                    return Some(Zeroizing::new(value));
                }
            }
        }
        None
    }

    fn env_with_session(&self) -> Vec<(String, Zeroizing<String>)> {
        match self.effective_session() {
            Some(session) => vec![(BW_SESSION_ENV.to_string(), session)],
            None => Vec::new(),
        }
    }

    /// Checks whether `bw` is installed and unlocked.
    pub async fn check_availability(&self) -> Result<ProviderAvailability, ProviderError> {
        let args = vec!["status".to_string(), "--nointeraction".to_string()];
        let env = self.env_with_session();
        match self.runner.run(&self.binary, &args, &env).await {
            Ok(out) if out.success => {
                let parsed: BwStatus = serde_json::from_slice(&out.stdout).map_err(|_| {
                    ProviderError::Discovery("Bitwarden CLI returned unexpected status JSON".into())
                })?;
                if parsed.status.eq_ignore_ascii_case("unlocked") {
                    Ok(ProviderAvailability {
                        provider: EffectivePasswordProvider::Bitwarden,
                        installed: true,
                        disabled_reason: None,
                    })
                } else {
                    Ok(ProviderAvailability {
                        provider: EffectivePasswordProvider::Bitwarden,
                        installed: true,
                        disabled_reason: Some(EffectivePasswordProviderDisabledReason::Locked),
                    })
                }
            }
            Ok(_) => Ok(ProviderAvailability {
                provider: EffectivePasswordProvider::Bitwarden,
                installed: true,
                disabled_reason: Some(EffectivePasswordProviderDisabledReason::Locked),
            }),
            Err(CommandExecError::NotFound) => Ok(ProviderAvailability {
                provider: EffectivePasswordProvider::Bitwarden,
                installed: false,
                disabled_reason: Some(EffectivePasswordProviderDisabledReason::NotInstalled),
            }),
            Err(CommandExecError::Timeout) => Err(ProviderError::Discovery(
                "Bitwarden CLI status check timed out".into(),
            )),
            Err(CommandExecError::Io(reason)) => Err(ProviderError::Discovery(format!(
                "could not run Bitwarden CLI: {reason}"
            ))),
        }
    }

    async fn ensure_unlocked(&self) -> Result<(), ProviderError> {
        let avail = self.check_availability().await?;
        if !avail.installed {
            return Err(ProviderError::Unavailable(
                EffectivePasswordProviderDisabledReason::NotInstalled,
            ));
        }
        if let Some(reason) = avail.disabled_reason {
            return Err(ProviderError::Unavailable(reason));
        }
        Ok(())
    }

    async fn run_bw(&self, args: &[&str]) -> Result<Zeroizing<Vec<u8>>, ProviderError> {
        let owned_args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let env = self.env_with_session();
        let output = self
            .runner
            .run(&self.binary, &owned_args, &env)
            .await
            .map_err(map_exec_error)?;
        if output.success {
            return Ok(output.stdout);
        }
        Err(classify_bw_failure(&output.stderr))
    }

    async fn fetch_item(&self, item_id: &str) -> Result<BwItem, ProviderError> {
        validate_cli_item_id(item_id)?;
        let stdout = self
            .run_bw(&["get", "item", item_id, "--nointeraction"])
            .await?;
        serde_json::from_slice::<BwItem>(&stdout).map_err(|_| {
            ProviderError::Discovery("Bitwarden CLI returned unexpected item JSON".into())
        })
    }
}

/// Detects default `bw` CLI availability.
pub async fn detect() -> Result<ProviderAvailability, ProviderError> {
    BitwardenProvider::new().check_availability().await
}

fn map_exec_error(err: CommandExecError) -> ProviderError {
    match err {
        CommandExecError::NotFound => {
            ProviderError::Unavailable(EffectivePasswordProviderDisabledReason::NotInstalled)
        }
        CommandExecError::Timeout => {
            ProviderError::Discovery("Bitwarden CLI timed out waiting for response".into())
        }
        CommandExecError::Io(detail) => {
            ProviderError::Discovery(format!("Bitwarden CLI execution failed: {detail}"))
        }
    }
}

fn classify_bw_failure(stderr: &[u8]) -> ProviderError {
    let lower = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let is_locked = [
        "vault is locked",
        "not logged in",
        "unauthenticated",
        "session key",
        "bw_session",
        "locked",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if is_locked {
        ProviderError::Unavailable(EffectivePasswordProviderDisabledReason::Locked)
    } else {
        ProviderError::Discovery("Bitwarden CLI request failed".into())
    }
}

#[derive(Deserialize)]
struct BwStatus {
    status: String,
}

#[derive(Deserialize)]
struct BwUri {
    uri: Option<String>,
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct BwLogin {
    #[serde(default)]
    #[zeroize(skip)]
    uris: Vec<BwUri>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    totp: Option<String>,
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct BwItem {
    #[zeroize(skip)]
    id: String,
    #[serde(default, rename = "type")]
    #[zeroize(skip)]
    item_type: u32,
    #[serde(default)]
    login: Option<BwLogin>,
}

impl BwItem {
    fn matches_origin(&self, origin: &CredentialOrigin) -> bool {
        let Some(login) = self.login.as_ref() else {
            return false;
        };
        any_url_matches_exact_origin(
            origin,
            login.uris.iter().filter_map(|u| u.uri.as_deref()),
        )
    }
}

#[async_trait::async_trait]
impl CredentialSource for BitwardenProvider {
    async fn list_for_origin(
        &self,
        origin: &str,
    ) -> Result<Vec<VaultCredentialHandle>, ProviderError> {
        let origin: CredentialOrigin = origin
            .to_string()
            .try_into()
            .map_err(|error: InvalidOrigin| {
                ProviderError::Vault(VaultError::InvalidArgument(error.to_string()))
            })?;
        self.ensure_unlocked().await?;

        let stdout = self
            .run_bw(&["list", "items", "--url", origin.as_str(), "--nointeraction"])
            .await?;
        let items: Vec<BwItem> = serde_json::from_slice(&stdout).map_err(|_| {
            ProviderError::Discovery("Bitwarden CLI returned unexpected list JSON".into())
        })?;

        let mut handles = Vec::new();
        for item in items {
            if item.item_type != BW_ITEM_TYPE_LOGIN || validate_cli_item_id(&item.id).is_err() {
                continue;
            }
            if !item.matches_origin(&origin) {
                continue;
            }
            let username = item
                .login
                .as_ref()
                .and_then(|login| login.username.clone())
                .unwrap_or_default();
            let handle =
                self.handles
                    .issue("", &item.id, origin.clone(), VaultAction::Fill);
            handles.push(VaultCredentialHandle {
                handle,
                origin: origin.as_str().to_string(),
                username,
            });
        }
        Ok(handles)
    }

    async fn fill_script(
        &self,
        handle: &str,
        origin: &str,
    ) -> Result<Zeroizing<String>, ProviderError> {
        let origin: CredentialOrigin = origin
            .to_string()
            .try_into()
            .map_err(|error: InvalidOrigin| {
                ProviderError::Vault(VaultError::InvalidArgument(error.to_string()))
            })?;
        let item_id = self
            .handles
            .take(handle, handle, VaultAction::Fill, &origin)
            .ok_or_else(|| ProviderError::Unsupported {
                detail: "credential handle expired or origin mismatch".into(),
            })?;
        self.ensure_unlocked().await?;

        let item = self.fetch_item(&item_id).await?;
        if item.id != item_id
            || item.item_type != BW_ITEM_TYPE_LOGIN
            || !item.matches_origin(&origin)
        {
            return Err(ProviderError::Vault(VaultError::InvalidArgument(
                "this login is for another site".into(),
            )));
        }
        let login = item.login.as_ref().ok_or_else(|| {
            ProviderError::Vault(VaultError::InvalidArgument(
                "Bitwarden item has no login fields".into(),
            ))
        })?;
        let password = Zeroizing::new(login.password.clone().unwrap_or_default());
        if password.is_empty() {
            return Err(ProviderError::Vault(VaultError::InvalidArgument(
                "Bitwarden item has no password".into(),
            )));
        }
        let username = Zeroizing::new(login.username.clone().unwrap_or_default());
        let credential = VaultCredential {
            origin: origin.clone(),
            username,
            password,
        };
        Ok(fill_for_page(&credential, origin.as_str())?)
    }

    async fn totp_fill_script(
        &self,
        handle: &str,
        origin: &str,
    ) -> Result<Zeroizing<String>, ProviderError> {
        let origin: CredentialOrigin = origin
            .to_string()
            .try_into()
            .map_err(|error: InvalidOrigin| {
                ProviderError::Vault(VaultError::InvalidArgument(error.to_string()))
            })?;
        let item_id = self
            .handles
            .take(handle, handle, VaultAction::Fill, &origin)
            .ok_or_else(|| ProviderError::Unsupported {
                detail: "credential handle expired or origin mismatch".into(),
            })?;
        self.ensure_unlocked().await?;

        let item = self.fetch_item(&item_id).await?;
        if item.id != item_id
            || item.item_type != BW_ITEM_TYPE_LOGIN
            || !item.matches_origin(&origin)
        {
            return Err(ProviderError::Vault(VaultError::InvalidArgument(
                "this login is for another site".into(),
            )));
        }
        let raw_totp = Zeroizing::new(
            item.login
                .as_ref()
                .and_then(|login| login.totp.clone())
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| ProviderError::Unsupported {
                    detail: "Bitwarden item has no TOTP configured".into(),
                })?,
        );
        let code = resolve_totp_code(&raw_totp)?;
        Ok(fill_totp_for_page(&code, origin.as_str())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::vault::provider::CommandOutput;

    struct FakeBwRunner {
        handler: Box<
            dyn Fn(&str, &[String], &[(String, Zeroizing<String>)]) -> Result<CommandOutput, CommandExecError>
                + Send
                + Sync,
        >,
        recorded_args: Mutex<Vec<Vec<String>>>,
    }

    impl FakeBwRunner {
        fn new(
            handler: impl Fn(&str, &[String], &[(String, Zeroizing<String>)]) -> Result<CommandOutput, CommandExecError>
                + Send
                + Sync
                + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Box::new(handler),
                recorded_args: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait::async_trait]
    impl CommandRunner for FakeBwRunner {
        async fn run(
            &self,
            program: &str,
            args: &[String],
            env: &[(String, Zeroizing<String>)],
        ) -> Result<CommandOutput, CommandExecError> {
            self.recorded_args.lock().push(args.to_vec());
            (self.handler)(program, args, env)
        }
    }

    fn ok_json(body: &str) -> Result<CommandOutput, CommandExecError> {
        Ok(CommandOutput {
            success: true,
            status_code: Some(0),
            stdout: Zeroizing::new(body.as_bytes().to_vec()),
            stderr: Zeroizing::new(Vec::new()),
        })
    }

    #[tokio::test]
    async fn enforces_unlocked_session_in_env_exact_origin_and_isolated_fill() {
        let list_json = r#"[
            {
                "id": "bw-1",
                "type": 1,
                "login": {
                    "uris": [{"uri": "https://app.example.com/signin"}],
                    "username": "grace@example.com",
                    "password": "BW-SECRET-VALUE",
                    "totp": "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"
                }
            },
            {
                "id": "bw-loose-sub",
                "type": 1,
                "login": {
                    "uris": [{"uri": "https://other.example.com/signin"}],
                    "username": "other@example.com",
                    "password": "OTHER-PASSWORD"
                }
            },
            {
                "id": "bw-note",
                "type": 2,
                "login": null
            }
        ]"#;
        let item_json = r#"{
            "id": "bw-1",
            "type": 1,
            "login": {
                "uris": [{"uri": "https://app.example.com/signin"}],
                "username": "grace@example.com",
                "password": "BW-SECRET-VALUE",
                "totp": "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"
            }
        }"#;

        let runner = FakeBwRunner::new(move |_prog, args, env| {
            // Session must NEVER appear in argv.
            assert!(!args.iter().any(|a| a.contains("sess-token-xyz")));
            let has_session = env
                .iter()
                .any(|(k, v)| k == "BW_SESSION" && v.as_str() == "sess-token-xyz");
            if !has_session {
                return ok_json(r#"{"status":"locked"}"#);
            }
            match args.first().map(String::as_str) {
                Some("status") => ok_json(r#"{"status":"unlocked"}"#),
                Some("list") => ok_json(list_json),
                Some("get") => ok_json(item_json),
                _ => Err(CommandExecError::NotFound),
            }
        });

        let provider = BitwardenProvider::with_runner("bw", runner.clone());
        // Locked before session is set.
        assert!(matches!(
            provider.list_for_origin("https://app.example.com").await,
            Err(ProviderError::Unavailable(
                EffectivePasswordProviderDisabledReason::Locked
            ))
        ));
        let avail = provider.check_availability().await.unwrap();
        assert!(avail.installed);
        assert_eq!(
            avail.disabled_reason,
            Some(EffectivePasswordProviderDisabledReason::Locked)
        );

        // Unlock via in-memory session -> Debug still hides session token.
        provider.set_session(Zeroizing::new("sess-token-xyz".into()));
        assert!(!format!("{provider:?}").contains("sess-token-xyz"));

        let handles = provider
            .list_for_origin("https://app.example.com")
            .await
            .unwrap();
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].username, "grace@example.com");
        assert_eq!(handles[0].origin, "https://app.example.com");
        assert!(!handles[0].handle.contains("BW-SECRET-VALUE"));

        // Origin mismatch refuses fill.
        assert!(provider
            .fill_script(&handles[0].handle, "http://app.example.com")
            .await
            .is_err());

        // Exact-origin login fill returns isolated-world script.
        let handles = provider
            .list_for_origin("https://app.example.com")
            .await
            .unwrap();
        let script = provider
            .fill_script(&handles[0].handle, "https://app.example.com")
            .await
            .unwrap();
        assert!(script.contains(r#""origin":"https://app.example.com""#));
        assert!(script.contains("BW-SECRET-VALUE"));
        assert!(script.contains("window.top === window"));

        // TOTP fill computes a 6-digit code into isolated-world script.
        let handles = provider
            .list_for_origin("https://app.example.com")
            .await
            .unwrap();
        let totp_script = provider
            .totp_fill_script(&handles[0].handle, "https://app.example.com")
            .await
            .unwrap();
        assert!(totp_script.contains("one-time-code"));
        assert!(!totp_script.contains("GEZDGNBVGY3TQOJQ"));

        // Clearing session locks again.
        provider.clear_session();
        assert!(matches!(
            provider.list_for_origin("https://app.example.com").await,
            Err(ProviderError::Unavailable(
                EffectivePasswordProviderDisabledReason::Locked
            ))
        ));
    }

    #[tokio::test]
    async fn reports_not_installed_when_bw_binary_missing() {
        let runner = FakeBwRunner::new(|_, _, _| Err(CommandExecError::NotFound));
        let provider = BitwardenProvider::with_runner("bw", runner);
        let avail = provider.check_availability().await.unwrap();
        assert!(!avail.installed);
        assert_eq!(
            avail.disabled_reason,
            Some(EffectivePasswordProviderDisabledReason::NotInstalled)
        );
        assert!(matches!(
            provider.list_for_origin("https://example.com").await,
            Err(ProviderError::Unavailable(
                EffectivePasswordProviderDisabledReason::NotInstalled
            ))
        ));
    }
}
