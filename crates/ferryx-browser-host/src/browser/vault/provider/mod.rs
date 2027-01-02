//! Browser password manager providers: Ferryx native vault plus hardened 1Password (`op`) and
//! Bitwarden (`bw`) CLI adapters behind explicit provider selection.
//!
//! Confidentiality boundary:
//! - Provider discovery and `list_for_origin` never return passwords or TOTP seeds.
//! - Secret material returned by external CLIs is held in [`Zeroizing`] buffers, immediately
//!   converted into an origin-bound isolated-world fill script (`fill_for_page` /
//!   `fill_totp_for_page`), and never included in errors, logs, or `Debug` output.

pub mod bitwarden;
pub mod onepassword;

pub use bitwarden::{Bitwarden, BitwardenProvider};
pub use onepassword::{OnePassword, OnePasswordProvider};

use std::fmt;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use zeroize::Zeroizing;

use super::{fill_for_page, CredentialOrigin, VaultStore};
use crate::browser_cli::VaultCredentialHandle;
use ferryx_browser::browser::vault::origin::origin_of_page;
use ferryx_browser::browser::vault::totp::{
    generate_totp, generate_totp_base32, parse_otpauth_uri, TotpAlgorithm,
};

const CLI_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_STDOUT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_STDERR_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EffectivePasswordProvider {
    Disabled,
    FerryxNative,
    Bitwarden,
    OnePassword,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum EffectivePasswordProviderDisabledReason {
    NotInstalled,
    Locked,
    Unsupported { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAvailability {
    pub provider: EffectivePasswordProvider,
    pub installed: bool,
    pub disabled_reason: Option<EffectivePasswordProviderDisabledReason>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("password provider unavailable: {0:?}")]
    Unavailable(EffectivePasswordProviderDisabledReason),
    #[error("{detail}")]
    Unsupported { detail: String },
    #[error(transparent)]
    Vault(#[from] super::VaultError),
    #[error("provider discovery failed: {0}")]
    Discovery(String),
}

/// Captured output of a provider CLI invocation. `stdout` and `stderr` are zeroized on drop and
/// redacted in `Debug` so secrets can never leak through diagnostics.
pub struct CommandOutput {
    pub success: bool,
    pub status_code: Option<i32>,
    pub stdout: Zeroizing<Vec<u8>>,
    pub stderr: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for CommandOutput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CommandOutput")
            .field("success", &self.success)
            .field("status_code", &self.status_code)
            .field("stdout_len", &self.stdout.len())
            .field("stderr_len", &self.stderr.len())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandExecError {
    NotFound,
    Timeout,
    Io(String),
}

/// Injectable command runner seam for provider CLI adapters (`op`, `bw`).
#[async_trait::async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, Zeroizing<String>)],
    ) -> Result<CommandOutput, CommandExecError>;
}

/// Production [`CommandRunner`] backed by `tokio::process::Command` with bounded pipe reads,
/// zeroized buffers, `stdin(Stdio::null())`, and `kill_on_drop(true)`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessCommandRunner;

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    limit: u64,
) -> Result<Zeroizing<Vec<u8>>, CommandExecError> {
    let mut buf = Zeroizing::new(Vec::new());
    reader
        .take(limit + 1)
        .read_to_end(&mut buf)
        .await
        .map_err(|err| CommandExecError::Io(err.to_string()))?;
    if buf.len() as u64 > limit {
        return Err(CommandExecError::Io(
            "provider CLI output exceeded safety limit".into(),
        ));
    }
    Ok(buf)
}

#[async_trait::async_trait]
impl CommandRunner for ProcessCommandRunner {
    async fn run(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, Zeroizing<String>)],
    ) -> Result<CommandOutput, CommandExecError> {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in env {
            command.env(key, value.as_str());
        }
        let mut child = command.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                CommandExecError::NotFound
            } else {
                CommandExecError::Io(err.to_string())
            }
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CommandExecError::Io("provider CLI stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| CommandExecError::Io("provider CLI stderr unavailable".into()))?;

        let exchange = async {
            let (out_res, err_res) = tokio::join!(
                read_bounded(stdout, MAX_STDOUT_BYTES),
                read_bounded(stderr, MAX_STDERR_BYTES)
            );
            let out_bytes = out_res?;
            let err_bytes = err_res?;
            let status = child
                .wait()
                .await
                .map_err(|err| CommandExecError::Io(err.to_string()))?;
            Ok(CommandOutput {
                success: status.success(),
                status_code: status.code(),
                stdout: out_bytes,
                stderr: err_bytes,
            })
        };

        tokio::time::timeout(CLI_TIMEOUT, exchange)
            .await
            .map_err(|_| CommandExecError::Timeout)?
    }
}

pub(crate) fn default_runner() -> Arc<dyn CommandRunner> {
    Arc::new(ProcessCommandRunner)
}

/// Restricts external provider item IDs to non-empty ASCII `[A-Za-z0-9._-]` (max 256 bytes,
/// never starting with `-`) before passing them to an external password manager CLI.
pub(crate) fn validate_cli_item_id(id: &str) -> Result<(), ProviderError> {
    if id.is_empty()
        || id.len() > 256
        || id.starts_with('-')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ProviderError::Vault(super::VaultError::InvalidArgument(
            "invalid external credential identifier".into(),
        )));
    }
    Ok(())
}

/// Exact-origin match against a list of candidate URLs from an external provider item.
pub(crate) fn any_url_matches_exact_origin<'a>(
    origin: &CredentialOrigin,
    urls: impl IntoIterator<Item = &'a str>,
) -> bool {
    urls.into_iter().any(|candidate| {
        origin_of_page(candidate)
            .map(|parsed| &parsed == origin)
            .unwrap_or(false)
    })
}

/// Turns a provider TOTP value (pre-computed 6..=8 digit code, `otpauth://totp/...` URI, or
/// Base32 seed) into a zeroized current TOTP code.
pub(crate) fn resolve_totp_code(raw: &str) -> Result<Zeroizing<String>, ProviderError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProviderError::Unsupported {
            detail: "this credential has no TOTP authenticator configured".into(),
        });
    }
    if (6..=8).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Zeroizing::new(trimmed.to_string()));
    }
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    if trimmed.to_ascii_lowercase().starts_with("otpauth://") {
        let parsed = parse_otpauth_uri(trimmed).map_err(|_| ProviderError::Unsupported {
            detail: "external provider returned an unsupported TOTP URI".into(),
        })?;
        return generate_totp(
            &parsed.secret,
            unix_secs,
            parsed.period,
            parsed.digits,
            parsed.algorithm,
        )
        .map_err(|_| ProviderError::Unsupported {
            detail: "could not compute TOTP code from provider seed".into(),
        });
    }
    generate_totp_base32(trimmed, unix_secs, 30, 6, TotpAlgorithm::Sha1).map_err(|_| {
        ProviderError::Unsupported {
            detail: "could not compute TOTP code from provider seed".into(),
        }
    })
}

/// Detects installation and lock status for the explicitly selected password provider.
pub async fn detect_provider(
    provider: EffectivePasswordProvider,
) -> Result<ProviderAvailability, ProviderError> {
    match provider {
        EffectivePasswordProvider::Disabled => Ok(ProviderAvailability {
            provider,
            installed: false,
            disabled_reason: Some(EffectivePasswordProviderDisabledReason::Unsupported {
                detail: "password provider is disabled".into(),
            }),
        }),
        EffectivePasswordProvider::FerryxNative => Ok(ProviderAvailability {
            provider,
            installed: true,
            disabled_reason: None,
        }),
        EffectivePasswordProvider::OnePassword => onepassword::detect().await,
        EffectivePasswordProvider::Bitwarden => bitwarden::detect().await,
    }
}

/// Constructs a [`CredentialSource`] for an explicitly selected provider.
pub fn build_provider(
    provider: EffectivePasswordProvider,
    native_store: Option<VaultStore>,
) -> Result<Box<dyn CredentialSource>, ProviderError> {
    match provider {
        EffectivePasswordProvider::Disabled => Err(ProviderError::Unsupported {
            detail: "password provider is disabled".into(),
        }),
        EffectivePasswordProvider::FerryxNative => {
            let store = native_store.ok_or_else(|| {
                ProviderError::Unavailable(EffectivePasswordProviderDisabledReason::Locked)
            })?;
            Ok(Box::new(NativeCredentialSource::new(store)))
        }
        EffectivePasswordProvider::OnePassword => Ok(Box::new(OnePasswordProvider::new())),
        EffectivePasswordProvider::Bitwarden => Ok(Box::new(BitwardenProvider::new())),
    }
}

#[async_trait::async_trait]
pub trait CredentialSource: Send + Sync {
    async fn list_for_origin(
        &self,
        origin: &str,
    ) -> Result<Vec<VaultCredentialHandle>, ProviderError>;
    async fn fill_script(
        &self,
        handle: &str,
        origin: &str,
    ) -> Result<Zeroizing<String>, ProviderError>;
    async fn totp_fill_script(
        &self,
        _handle: &str,
        _origin: &str,
    ) -> Result<Zeroizing<String>, ProviderError> {
        Err(ProviderError::Unsupported {
            detail: "TOTP autofill is not supported by this provider".into(),
        })
    }
}

/// Separate from the agent service: callers still need a human-approved capability before
/// executing any script. Store access stays on blocking threads, just like the app vault.
pub struct NativeCredentialSource {
    store: std::sync::Arc<parking_lot::Mutex<VaultStore>>,
    handles: std::sync::Arc<super::grants::CredentialGrants>,
}

impl NativeCredentialSource {
    pub fn new(store: VaultStore) -> Self {
        Self {
            store: std::sync::Arc::new(parking_lot::Mutex::new(store)),
            handles: Default::default(),
        }
    }
}

#[async_trait::async_trait]
impl CredentialSource for NativeCredentialSource {
    async fn list_for_origin(
        &self,
        origin: &str,
    ) -> Result<Vec<VaultCredentialHandle>, ProviderError> {
        let origin: CredentialOrigin =
            origin
                .to_string()
                .try_into()
                .map_err(|error: super::origin::InvalidOrigin| {
                    ProviderError::Vault(super::VaultError::InvalidArgument(error.to_string()))
                })?;
        let store = self.store.clone();
        let handles = self.handles.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            Ok(store
                .lock()
                .matches(origin.as_str())
                .into_iter()
                .map(|item| VaultCredentialHandle {
                    handle: handles.issue(
                        "",
                        &item.id,
                        origin.clone(),
                        crate::browser::agent::VaultAction::Fill,
                    ),
                    origin: item.origin,
                    username: item.username,
                })
                .collect())
        })
        .await
        .map_err(|error| ProviderError::Discovery(error.to_string()))
    }

    async fn fill_script(
        &self,
        handle: &str,
        origin: &str,
    ) -> Result<Zeroizing<String>, ProviderError> {
        let origin: CredentialOrigin =
            origin
                .to_string()
                .try_into()
                .map_err(|error: super::origin::InvalidOrigin| {
                    ProviderError::Vault(super::VaultError::InvalidArgument(error.to_string()))
                })?;
        let item = self
            .handles
            .take(
                handle,
                handle,
                crate::browser::agent::VaultAction::Fill,
                &origin,
            )
            .ok_or_else(|| ProviderError::Unsupported {
                detail: "credential handle expired or origin mismatch".into(),
            })?;
        let store = self.store.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            let error = |error: super::VaultError| {
                ferryx_foundation::ipc_error::IpcError::internal(error.to_string())
            };
            fill_for_page(
                &store.lock().credential(&item).map_err(error)?,
                origin.as_str(),
            )
            .map_err(error)
        })
        .await
        .map_err(|error| ProviderError::Discovery(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_shape_is_secret_free() {
        let value = serde_json::to_value(ProviderAvailability {
            provider: EffectivePasswordProvider::Bitwarden,
            installed: false,
            disabled_reason: Some(EffectivePasswordProviderDisabledReason::NotInstalled),
        })
        .unwrap();
        assert_eq!(value["provider"], "bitwarden");
        assert_eq!(value["installed"], false);
        assert_eq!(value["disabledReason"]["kind"], "notInstalled");
    }

    #[test]
    fn cli_item_id_rejects_flag_injection_and_control_chars() {
        assert!(validate_cli_item_id("99ee88d2-6046-4ea7-92c2-acac464b1412").is_ok());
        assert!(validate_cli_item_id("abc123_DEF.v2").is_ok());
        assert!(validate_cli_item_id("").is_err());
        assert!(validate_cli_item_id(&"a".repeat(257)).is_err());
        assert!(validate_cli_item_id("--vault=Personal").is_err());
        assert!(validate_cli_item_id("-a").is_err());
        assert!(validate_cli_item_id("id with space").is_err());
        assert!(validate_cli_item_id("id\nnewline").is_err());
        for bad in [
            "id;rm",
            "id|cat",
            "$(whoami)",
            "id`cmd`",
            "a/b",
            "a\\b",
            "id\"quote",
            "id'quote",
            "id=val",
            "café",
        ] {
            assert!(validate_cli_item_id(bad).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn command_output_debug_never_leaks_stdout_or_stderr() {
        let out = CommandOutput {
            success: false,
            status_code: Some(1),
            stdout: Zeroizing::new(b"SUPER-SECRET-PASSWORD".to_vec()),
            stderr: Zeroizing::new(b"SECRET-STDERR-TOKEN".to_vec()),
        };
        let debug = format!("{out:?}");
        assert!(!debug.contains("SUPER-SECRET-PASSWORD"));
        assert!(!debug.contains("SECRET-STDERR-TOKEN"));
    }

    #[test]
    fn resolve_totp_code_supports_digits_otpauth_and_base32() {
        assert_eq!(resolve_totp_code("123456").unwrap().as_str(), "123456");
        let uri_code = resolve_totp_code(
            "otpauth://totp/Test:ada?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&digits=6",
        )
        .unwrap();
        assert_eq!(uri_code.len(), 6);
        assert!(uri_code.bytes().all(|b| b.is_ascii_digit()));
        let b32_code = resolve_totp_code("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ").unwrap();
        assert_eq!(b32_code.len(), 6);
        assert!(resolve_totp_code("").is_err());
    }
}
