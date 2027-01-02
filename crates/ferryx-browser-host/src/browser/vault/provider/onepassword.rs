//! Hardened 1Password CLI (`op`) adapter implementing [`CredentialSource`].
//!
//! - `list_for_origin`: runs `op item list --categories Login --format json` (metadata only),
//!   filters strictly by exact canonical origin against `urls[].href`, and issues opaque
//!   single-use handles (never returning passwords or TOTP secrets).
//! - `fill_script`: runs `op item get <id> --format json`, re-verifies exact origin, extracts
//!   username and password into [`Zeroizing`] buffers, and returns an isolated-world
//!   `fill_for_page` script (never the raw secret).
//! - `totp_fill_script`: extracts an optional OTP/TOTP field into [`Zeroizing`] and returns an
//!   isolated-world `fill_totp_for_page` script.

use std::fmt;
use std::sync::Arc;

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

const DEFAULT_OP_BINARY: &str = "op";

/// Backwards-compatible alias for [`OnePasswordProvider`].
pub type OnePassword = OnePasswordProvider;

/// Hardened 1Password CLI (`op`) credential source.
pub struct OnePasswordProvider {
    binary: String,
    runner: Arc<dyn CommandRunner>,
    handles: Arc<CredentialGrants>,
}

impl fmt::Debug for OnePasswordProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OnePasswordProvider")
            .field("binary", &self.binary)
            .finish()
    }
}

impl Default for OnePasswordProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl OnePasswordProvider {
    pub fn new() -> Self {
        Self::with_runner(DEFAULT_OP_BINARY, default_runner())
    }

    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self::with_runner(binary, default_runner())
    }

    pub fn with_runner(binary: impl Into<String>, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            binary: binary.into(),
            runner,
            handles: Default::default(),
        }
    }

    /// Checks whether `op` is installed and signed in / unlocked.
    pub async fn check_availability(&self) -> Result<ProviderAvailability, ProviderError> {
        let version_args = vec!["--version".to_string()];
        match self.runner.run(&self.binary, &version_args, &[]).await {
            Ok(out) if out.success => {}
            Ok(_) => {
                return Err(ProviderError::Discovery(
                    "1Password CLI version check failed".into(),
                ));
            }
            Err(CommandExecError::NotFound) => {
                return Ok(ProviderAvailability {
                    provider: EffectivePasswordProvider::OnePassword,
                    installed: false,
                    disabled_reason: Some(EffectivePasswordProviderDisabledReason::NotInstalled),
                });
            }
            Err(CommandExecError::Timeout) => {
                return Err(ProviderError::Discovery(
                    "1Password CLI version check timed out".into(),
                ));
            }
            Err(CommandExecError::Io(reason)) => {
                return Err(ProviderError::Discovery(format!(
                    "could not run 1Password CLI: {reason}"
                )));
            }
        }

        let whoami_args = vec![
            "whoami".to_string(),
            "--format".to_string(),
            "json".to_string(),
        ];
        match self.runner.run(&self.binary, &whoami_args, &[]).await {
            Ok(out) if out.success => Ok(ProviderAvailability {
                provider: EffectivePasswordProvider::OnePassword,
                installed: true,
                disabled_reason: None,
            }),
            Ok(_) => Ok(ProviderAvailability {
                provider: EffectivePasswordProvider::OnePassword,
                installed: true,
                disabled_reason: Some(EffectivePasswordProviderDisabledReason::Locked),
            }),
            Err(CommandExecError::NotFound) => Ok(ProviderAvailability {
                provider: EffectivePasswordProvider::OnePassword,
                installed: false,
                disabled_reason: Some(EffectivePasswordProviderDisabledReason::NotInstalled),
            }),
            Err(CommandExecError::Timeout) => Ok(ProviderAvailability {
                provider: EffectivePasswordProvider::OnePassword,
                installed: true,
                disabled_reason: Some(EffectivePasswordProviderDisabledReason::Locked),
            }),
            Err(CommandExecError::Io(reason)) => Err(ProviderError::Discovery(format!(
                "could not check 1Password sign-in status: {reason}"
            ))),
        }
    }

    async fn run_op(&self, args: &[&str]) -> Result<Zeroizing<Vec<u8>>, ProviderError> {
        let owned_args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let output = self
            .runner
            .run(&self.binary, &owned_args, &[])
            .await
            .map_err(map_exec_error)?;
        if output.success {
            return Ok(output.stdout);
        }
        Err(classify_op_failure(&output.stderr))
    }

    async fn fetch_item(&self, item_id: &str) -> Result<OpItemDetail, ProviderError> {
        validate_cli_item_id(item_id)?;
        let stdout = self
            .run_op(&["item", "get", item_id, "--format", "json"])
            .await?;
        serde_json::from_slice::<OpItemDetail>(&stdout).map_err(|_| {
            ProviderError::Discovery("1Password CLI returned unexpected item JSON".into())
        })
    }
}

/// Detects default `op` CLI availability.
pub async fn detect() -> Result<ProviderAvailability, ProviderError> {
    OnePasswordProvider::new().check_availability().await
}

fn map_exec_error(err: CommandExecError) -> ProviderError {
    match err {
        CommandExecError::NotFound => {
            ProviderError::Unavailable(EffectivePasswordProviderDisabledReason::NotInstalled)
        }
        CommandExecError::Timeout => {
            ProviderError::Discovery("1Password CLI timed out waiting for response".into())
        }
        CommandExecError::Io(detail) => {
            ProviderError::Discovery(format!("1Password CLI execution failed: {detail}"))
        }
    }
}

/// Classifies `op` non-zero stderr without ever quoting stderr into the returned error.
fn classify_op_failure(stderr: &[u8]) -> ProviderError {
    let lower = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let is_locked = [
        "not signed in",
        "sign in",
        "signin",
        "session expired",
        "locked",
        "biometric",
        "authorization",
        "authenticate",
        "no accounts",
        "account is not",
        "not currently signed in",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if is_locked {
        ProviderError::Unavailable(EffectivePasswordProviderDisabledReason::Locked)
    } else {
        ProviderError::Discovery("1Password CLI request failed".into())
    }
}

#[derive(Deserialize)]
struct OpUrl {
    href: Option<String>,
}

#[derive(Deserialize)]
struct OpListItem {
    id: String,
    #[serde(default)]
    additional_information: Option<String>,
    #[serde(default)]
    urls: Vec<OpUrl>,
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct OpField {
    #[serde(default)]
    #[zeroize(skip)]
    id: Option<String>,
    #[serde(default)]
    #[zeroize(skip)]
    label: Option<String>,
    #[serde(default)]
    #[zeroize(skip)]
    purpose: Option<String>,
    #[serde(default, rename = "type")]
    #[zeroize(skip)]
    field_type: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    totp: Option<String>,
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct OpItemDetail {
    #[zeroize(skip)]
    id: String,
    #[serde(default)]
    #[zeroize(skip)]
    urls: Vec<OpUrl>,
    #[serde(default)]
    fields: Vec<OpField>,
}

impl OpItemDetail {
    fn matches_origin(&self, origin: &CredentialOrigin) -> bool {
        any_url_matches_exact_origin(
            origin,
            self.urls.iter().filter_map(|u| u.href.as_deref()),
        )
    }

    fn extract_username_password(&self) -> (Zeroizing<String>, Zeroizing<String>) {
        let mut username: Option<Zeroizing<String>> = None;
        let mut password: Option<Zeroizing<String>> = None;

        for field in &self.fields {
            let purpose = field
                .purpose
                .as_deref()
                .map(str::to_ascii_uppercase)
                .unwrap_or_default();
            let id = field
                .id
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let label = field
                .label
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let ftype = field
                .field_type
                .as_deref()
                .map(str::to_ascii_uppercase)
                .unwrap_or_default();

            if username.is_none()
                && (purpose == "USERNAME" || id == "username" || label == "username")
            {
                if let Some(val) = field.value.as_ref().filter(|v| !v.is_empty()) {
                    username = Some(Zeroizing::new(val.clone()));
                }
            }
            if password.is_none()
                && (purpose == "PASSWORD"
                    || id == "password"
                    || (ftype == "CONCEALED" && label.contains("password")))
            {
                if let Some(val) = field.value.as_ref().filter(|v| !v.is_empty()) {
                    password = Some(Zeroizing::new(val.clone()));
                }
            }
        }

        (
            username.unwrap_or_else(|| Zeroizing::new(String::new())),
            password.unwrap_or_else(|| Zeroizing::new(String::new())),
        )
    }

    fn extract_totp_source(&self) -> Option<Zeroizing<String>> {
        for field in &self.fields {
            let ftype = field
                .field_type
                .as_deref()
                .map(str::to_ascii_uppercase)
                .unwrap_or_default();
            let purpose = field
                .purpose
                .as_deref()
                .map(str::to_ascii_uppercase)
                .unwrap_or_default();
            if ftype == "OTP" || purpose == "TOTP" || field.totp.is_some() {
                if let Some(code) = field.totp.as_ref().filter(|v| !v.trim().is_empty()) {
                    return Some(Zeroizing::new(code.clone()));
                }
                if let Some(val) = field.value.as_ref().filter(|v| !v.trim().is_empty()) {
                    return Some(Zeroizing::new(val.clone()));
                }
            }
        }
        None
    }
}

#[async_trait::async_trait]
impl CredentialSource for OnePasswordProvider {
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

        let stdout = self
            .run_op(&["item", "list", "--categories", "Login", "--format", "json"])
            .await?;
        let items: Vec<OpListItem> = serde_json::from_slice(&stdout).map_err(|_| {
            ProviderError::Discovery("1Password CLI returned unexpected list JSON".into())
        })?;

        let mut handles = Vec::new();
        for item in items {
            if validate_cli_item_id(&item.id).is_err() {
                continue;
            }
            if !any_url_matches_exact_origin(
                &origin,
                item.urls.iter().filter_map(|u| u.href.as_deref()),
            ) {
                continue;
            }
            let handle =
                self.handles
                    .issue("", &item.id, origin.clone(), VaultAction::Fill);
            handles.push(VaultCredentialHandle {
                handle,
                origin: origin.as_str().to_string(),
                username: item.additional_information.unwrap_or_default(),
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

        let item = self.fetch_item(&item_id).await?;
        if item.id != item_id || !item.matches_origin(&origin) {
            return Err(ProviderError::Vault(VaultError::InvalidArgument(
                "this login is for another site".into(),
            )));
        }
        let (username, password) = item.extract_username_password();
        if password.is_empty() {
            return Err(ProviderError::Vault(VaultError::InvalidArgument(
                "1Password item has no password".into(),
            )));
        }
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

        let item = self.fetch_item(&item_id).await?;
        if item.id != item_id || !item.matches_origin(&origin) {
            return Err(ProviderError::Vault(VaultError::InvalidArgument(
                "this login is for another site".into(),
            )));
        }
        let raw_totp = item
            .extract_totp_source()
            .ok_or_else(|| ProviderError::Unsupported {
                detail: "1Password item has no TOTP field".into(),
            })?;
        let code = resolve_totp_code(&raw_totp)?;
        Ok(fill_totp_for_page(&code, origin.as_str())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::vault::provider::CommandOutput;
    use parking_lot::Mutex;

    struct FakeOpRunner {
        handler: Box<
            dyn Fn(&str, &[String], &[(String, Zeroizing<String>)]) -> Result<CommandOutput, CommandExecError>
                + Send
                + Sync,
        >,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl FakeOpRunner {
        fn new(
            handler: impl Fn(&str, &[String], &[(String, Zeroizing<String>)]) -> Result<CommandOutput, CommandExecError>
                + Send
                + Sync
                + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Box::new(handler),
                calls: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait::async_trait]
    impl CommandRunner for FakeOpRunner {
        async fn run(
            &self,
            program: &str,
            args: &[String],
            env: &[(String, Zeroizing<String>)],
        ) -> Result<CommandOutput, CommandExecError> {
            self.calls.lock().push(args.to_vec());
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
    async fn lists_only_exact_origin_without_secrets_and_fills_via_isolated_script() {
        let list_json = r#"[
            {
                "id": "op-item-1",
                "additional_information": "ada@example.com",
                "urls": [{"href": "https://example.com/login"}]
            },
            {
                "id": "op-item-sub",
                "additional_information": "sub@example.com",
                "urls": [{"href": "https://sub.example.com/login"}]
            },
            {
                "id": "op-item-http",
                "additional_information": "http@example.com",
                "urls": [{"href": "http://example.com/login"}]
            }
        ]"#;
        let get_json = r#"{
            "id": "op-item-1",
            "urls": [{"href": "https://example.com/login"}],
            "fields": [
                {"id": "username", "purpose": "USERNAME", "value": "ada@example.com"},
                {"id": "password", "purpose": "PASSWORD", "value": "OP-S3CRET-991"},
                {"id": "otp", "type": "OTP", "totp": "482910", "value": "otpauth://totp/Ex:ada?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"}
            ]
        }"#;

        let runner = FakeOpRunner::new(move |_prog, args, _env| match args.first().map(String::as_str) {
            Some("item") if args.get(1).map(String::as_str) == Some("list") => ok_json(list_json),
            Some("item") if args.get(1).map(String::as_str) == Some("get") => ok_json(get_json),
            _ => Err(CommandExecError::NotFound),
        });

        let provider = OnePasswordProvider::with_runner("op", runner.clone());
        let handles = provider
            .list_for_origin("https://example.com")
            .await
            .unwrap();
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].origin, "https://example.com");
        assert_eq!(handles[0].username, "ada@example.com");
        assert!(!handles[0].handle.contains("OP-S3CRET"));

        // Wrong origin is refused and consumes the single-use handle.
        assert!(provider
            .fill_script(&handles[0].handle, "https://evil.test")
            .await
            .is_err());
        assert!(provider
            .fill_script(&handles[0].handle, "https://example.com")
            .await
            .is_err());

        // Re-list and fill on the exact origin -> returns isolated-world fill script.
        let handles = provider
            .list_for_origin("https://example.com")
            .await
            .unwrap();
        let script = provider
            .fill_script(&handles[0].handle, "https://example.com")
            .await
            .unwrap();
        assert!(script.contains(r#""origin":"https://example.com""#));
        assert!(script.contains("OP-S3CRET-991"));
        assert!(script.contains("location.origin !== fill.origin"));

        // Re-list and fill TOTP -> returns isolated-world TOTP fill script.
        let handles = provider
            .list_for_origin("https://example.com")
            .await
            .unwrap();
        let totp_script = provider
            .totp_fill_script(&handles[0].handle, "https://example.com")
            .await
            .unwrap();
        assert!(totp_script.contains("482910"));
        assert!(totp_script.contains("one-time-code"));
    }

    #[tokio::test]
    async fn reports_not_installed_and_locked_honestly_without_leaking_stderr() {
        let missing_runner = FakeOpRunner::new(|_, _, _| Err(CommandExecError::NotFound));
        let missing = OnePasswordProvider::with_runner("op", missing_runner);
        let avail = missing.check_availability().await.unwrap();
        assert!(!avail.installed);
        assert_eq!(
            avail.disabled_reason,
            Some(EffectivePasswordProviderDisabledReason::NotInstalled)
        );
        assert!(matches!(
            missing.list_for_origin("https://example.com").await,
            Err(ProviderError::Unavailable(
                EffectivePasswordProviderDisabledReason::NotInstalled
            ))
        ));

        let locked_runner = FakeOpRunner::new(|_, args, _| {
            if args.first().map(String::as_str) == Some("--version") {
                return ok_json("2.30.0\n");
            }
            Ok(CommandOutput {
                success: false,
                status_code: Some(1),
                stdout: Zeroizing::new(Vec::new()),
                stderr: Zeroizing::new(
                    b"[ERROR] You are not currently signed in. SECRET_LEAK_CANARY".to_vec(),
                ),
            })
        });
        let locked = OnePasswordProvider::with_runner("op", locked_runner);
        let avail = locked.check_availability().await.unwrap();
        assert!(avail.installed);
        assert_eq!(
            avail.disabled_reason,
            Some(EffectivePasswordProviderDisabledReason::Locked)
        );
        let err = locked.list_for_origin("https://example.com").await.unwrap_err();
        assert!(matches!(
            err,
            ProviderError::Unavailable(EffectivePasswordProviderDisabledReason::Locked)
        ));
        assert!(!err.to_string().contains("SECRET_LEAK_CANARY"));
    }
}
