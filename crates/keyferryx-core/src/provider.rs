//! Resolves the value behind an item: stored here, or linked to another password manager.
//!
//! A linked item keeps only a reference in its encrypted `fields`. The value is read when it is
//! used and is never written back. See `docs/use-layer.md`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use tokio::{io::AsyncReadExt, process::Command};
use zeroize::Zeroizing;

use crate::{
    lease::hash_executable,
    store::{Item, SecretString},
};

/// Field naming the manager that holds the value; absent for a built-in item.
pub const FIELD_PROVIDER: &str = "kfx.provider";
/// Field holding the manager's own reference to the value.
pub const FIELD_REF: &str = "kfx.ref";
/// Field naming which part of a Bitwarden item to read.
pub const FIELD_REF_FIELD: &str = "kfx.ref.field";

/// Long enough for the owner to answer a 1Password desktop prompt.
const READ_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_OUTPUT: u64 = 1024 * 1024;

/// Password manager a linked item can point at.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ProviderKind {
    /// 1Password, read through `op`.
    OnePassword,
    /// Bitwarden, read through `bw`.
    Bitwarden,
}

impl ProviderKind {
    /// Every supported manager.
    pub const ALL: [Self; 2] = [Self::OnePassword, Self::Bitwarden];

    /// Name used in item links and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnePassword => "onepassword",
            Self::Bitwarden => "bitwarden",
        }
    }

    /// Parses [`Self::as_str`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }

    /// Command-line program of this manager.
    #[must_use]
    pub const fn program_name(self) -> &'static str {
        match self {
            Self::OnePassword => "op",
            Self::Bitwarden => "bw",
        }
    }
}

/// Where one item's value lives.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecretSource {
    /// The value is in this store.
    BuiltIn,
    /// A 1Password secret reference.
    OnePassword {
        /// `op://vault/item/field`.
        reference: String,
    },
    /// One field of a Bitwarden item.
    Bitwarden {
        /// Bitwarden item id.
        item: uuid::Uuid,
        /// Field to read.
        field: BitwardenField,
    },
}

/// Readable part of a Bitwarden item.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BitwardenField {
    /// Login password.
    Password,
    /// Login name.
    Username,
    /// Item notes.
    Notes,
    /// Custom field, by exact name.
    Custom(String),
}

/// Typed provider failure. No variant carries provider output, which can quote a value.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ProviderError {
    /// The link fields are incomplete or malformed.
    #[error("item link is invalid: {0}")]
    InvalidLink(&'static str),
    /// The owner has not connected this manager.
    #[error("password manager is not connected")]
    NotConnected,
    /// The executable changed since the owner connected it.
    #[error("password manager program changed since it was connected")]
    ProgramChanged,
    /// The manager is locked or signed out.
    #[error("password manager is locked")]
    Locked,
    /// The program could not be started.
    #[error("password manager could not be started")]
    Spawn,
    /// No answer arrived in time.
    #[error("password manager did not answer in time")]
    Timeout,
    /// The manager refused the read.
    #[error("password manager refused the read")]
    Refused,
    /// The referenced value is missing or empty.
    #[error("linked value was not found")]
    NotFound,
    /// The manager's answer was not in the documented shape.
    #[error("password manager returned an unexpected answer")]
    BadOutput,
}

impl ProviderError {
    /// Stable wire code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidLink(_) => "PROVIDER_LINK_INVALID",
            Self::NotConnected => "PROVIDER_NOT_CONNECTED",
            Self::ProgramChanged => "PROVIDER_PROGRAM_CHANGED",
            Self::Locked => "PROVIDER_LOCKED",
            Self::Spawn => "PROVIDER_UNAVAILABLE",
            Self::Timeout => "PROVIDER_TIMEOUT",
            Self::Refused => "PROVIDER_REFUSED",
            Self::NotFound => "PROVIDER_VALUE_NOT_FOUND",
            Self::BadOutput => "PROVIDER_BAD_OUTPUT",
        }
    }
}

/// Reads where an item's value lives.
///
/// # Errors
/// Returns [`ProviderError::InvalidLink`] for an unknown provider or malformed reference.
pub fn source_of(item: &Item) -> Result<SecretSource, ProviderError> {
    let field = |name: &str| item.fields.get(name).map(SecretString::expose_secret);
    let Some(provider) = field(FIELD_PROVIDER) else {
        return Ok(SecretSource::BuiltIn);
    };
    let reference = field(FIELD_REF).ok_or(ProviderError::InvalidLink("reference is missing"))?;
    match ProviderKind::parse(provider) {
        Some(ProviderKind::OnePassword) => {
            let path = reference
                .strip_prefix("op://")
                .ok_or(ProviderError::InvalidLink(
                    "reference must start with op://",
                ))?;
            if path.split('/').count() < 3
                || path.split('/').any(str::is_empty)
                || reference.chars().any(char::is_control)
            {
                return Err(ProviderError::InvalidLink(
                    "reference must name a vault, item and field",
                ));
            }
            Ok(SecretSource::OnePassword {
                reference: reference.to_owned(),
            })
        }
        Some(ProviderKind::Bitwarden) => {
            let id = uuid::Uuid::parse_str(reference)
                .map_err(|_| ProviderError::InvalidLink("reference must be an item id"))?;
            let field = match field(FIELD_REF_FIELD).unwrap_or("password") {
                "password" => BitwardenField::Password,
                "username" => BitwardenField::Username,
                "notes" => BitwardenField::Notes,
                other => match other.strip_prefix("field:") {
                    Some(name) if !name.is_empty() => BitwardenField::Custom(name.to_owned()),
                    _ => return Err(ProviderError::InvalidLink("unknown item field")),
                },
            };
            Ok(SecretSource::Bitwarden { item: id, field })
        }
        None => Err(ProviderError::InvalidLink("unknown provider")),
    }
}

/// Returns the value of a built-in item, for callers that cannot wait on a provider.
///
/// # Errors
/// Returns [`ProviderError::NotConnected`] for a linked item, never its empty placeholder.
pub fn built_in_secret(item: Item) -> Result<Zeroizing<String>, ProviderError> {
    match source_of(&item)? {
        SecretSource::BuiltIn => Ok(Zeroizing::new(item.secret.expose_secret().to_owned())),
        SecretSource::OnePassword { .. } | SecretSource::Bitwarden { .. } => {
            Err(ProviderError::NotConnected)
        }
    }
}

/// Provider executable the owner approved, pinned by content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderProgram {
    path: PathBuf,
    sha256: [u8; 32],
}

impl ProviderProgram {
    /// Pins the executable currently at `path`.
    ///
    /// # Errors
    /// Returns [`ProviderError::Spawn`] when the file cannot be resolved or read.
    pub fn pin(path: &Path) -> Result<Self, ProviderError> {
        let path = std::fs::canonicalize(path).map_err(|_| ProviderError::Spawn)?;
        let sha256 = hash_executable(&path).map_err(|_| ProviderError::Spawn)?;
        Ok(Self { path, sha256 })
    }

    pub(crate) fn from_parts(path: PathBuf, sha256: [u8; 32]) -> Self {
        Self { path, sha256 }
    }

    /// Resolved executable path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn sha256(&self) -> &[u8; 32] {
        &self.sha256
    }

    fn verified(&self) -> Result<&Path, ProviderError> {
        match hash_executable(&self.path) {
            Ok(actual) if actual == self.sha256 => Ok(&self.path),
            _ => Err(ProviderError::ProgramChanged),
        }
    }
}

/// Connected password managers and the session material held for them.
#[derive(Clone, Default)]
pub struct Providers {
    programs: BTreeMap<ProviderKind, ProviderProgram>,
    bitwarden_session: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for Providers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Providers")
            .field("programs", &self.programs)
            .field("bitwarden_unlocked", &self.bitwarden_session.is_some())
            .finish()
    }
}

impl Providers {
    /// Connects one manager, forgetting any session of the program it replaces.
    pub fn connect(&mut self, kind: ProviderKind, program: ProviderProgram) {
        self.disconnect(kind);
        self.programs.insert(kind, program);
    }

    /// Disconnects one manager and wipes its session.
    pub fn disconnect(&mut self, kind: ProviderKind) {
        self.programs.remove(&kind);
        if kind == ProviderKind::Bitwarden {
            self.lock_bitwarden();
        }
    }

    /// Holds a Bitwarden session key in memory only.
    pub fn set_bitwarden_session(&mut self, session: Zeroizing<String>) {
        self.bitwarden_session = Some(session);
    }

    /// Wipes the Bitwarden session key.
    pub fn lock_bitwarden(&mut self) {
        self.bitwarden_session = None;
    }

    pub(crate) fn programs(&self) -> impl Iterator<Item = (ProviderKind, &ProviderProgram)> {
        self.programs.iter().map(|(kind, program)| (*kind, program))
    }

    pub(crate) fn bitwarden_unlocked(&self) -> bool {
        self.bitwarden_session.is_some()
    }

    fn program(&self, kind: ProviderKind) -> Result<&Path, ProviderError> {
        self.programs
            .get(&kind)
            .ok_or(ProviderError::NotConnected)?
            .verified()
    }

    /// Exchanges the Bitwarden master password for a session key.
    ///
    /// # Errors
    /// Returns a typed provider failure; a wrong password is [`ProviderError::Refused`].
    pub async fn unlock_bitwarden(
        &self,
        password: &Zeroizing<String>,
    ) -> Result<Zeroizing<String>, ProviderError> {
        const PASSWORD_ENV: &str = "KEYFERRYX_BW_PASSWORD";
        let mut command = Command::new(self.program(ProviderKind::Bitwarden)?);
        command
            .args([
                "unlock",
                "--raw",
                "--nointeraction",
                "--passwordenv",
                PASSWORD_ENV,
            ])
            .env_remove("BW_SESSION")
            .env(PASSWORD_ENV, password.as_str());
        let session = text(read(command).await?)?;
        let session = session.trim();
        if session.is_empty() {
            return Err(ProviderError::BadOutput);
        }
        Ok(Zeroizing::new(session.to_owned()))
    }

    /// Resolves one item's value.
    ///
    /// # Errors
    /// Returns a typed provider failure. A linked item never yields an empty value.
    pub async fn resolve(&self, item: Item) -> Result<Zeroizing<String>, ProviderError> {
        match source_of(&item)? {
            SecretSource::BuiltIn => built_in_secret(item),
            SecretSource::OnePassword { reference } => {
                let mut command = Command::new(self.program(ProviderKind::OnePassword)?);
                command.args(["read", "--no-newline", &reference]);
                non_empty(text(read(command).await?)?)
            }
            SecretSource::Bitwarden { item, field } => {
                let program = self.program(ProviderKind::Bitwarden)?;
                let session = self
                    .bitwarden_session
                    .as_ref()
                    .ok_or(ProviderError::Locked)?;
                let mut command = Command::new(program);
                command
                    .args(["get", "item", &item.to_string(), "--nointeraction"])
                    .env("BW_SESSION", session.as_str());
                let output = read(command).await?;
                let parsed: BitwardenItem =
                    serde_json::from_slice(&output).map_err(|_| ProviderError::BadOutput)?;
                if parsed.id != item {
                    return Err(ProviderError::BadOutput);
                }
                parsed.value(&field)
            }
        }
    }
}

#[derive(Deserialize)]
struct BitwardenItem {
    id: uuid::Uuid,
    login: Option<BitwardenLogin>,
    notes: Option<SecretString>,
    #[serde(default)]
    fields: Vec<BitwardenCustomField>,
}

#[derive(Deserialize)]
struct BitwardenLogin {
    username: Option<SecretString>,
    password: Option<SecretString>,
}

#[derive(Deserialize)]
struct BitwardenCustomField {
    name: Option<String>,
    value: Option<SecretString>,
}

impl BitwardenItem {
    fn value(self, field: &BitwardenField) -> Result<Zeroizing<String>, ProviderError> {
        let value = match field {
            BitwardenField::Password => self.login.and_then(|login| login.password),
            BitwardenField::Username => self.login.and_then(|login| login.username),
            BitwardenField::Notes => self.notes,
            BitwardenField::Custom(name) => {
                let mut matches = self
                    .fields
                    .into_iter()
                    .filter(|entry| entry.name.as_deref() == Some(name));
                let first = matches.next();
                if matches.next().is_some() {
                    return Err(ProviderError::InvalidLink("item has several such fields"));
                }
                first.and_then(|entry| entry.value)
            }
        };
        let value = value.ok_or(ProviderError::NotFound)?;
        non_empty(Zeroizing::new(value.expose_secret().to_owned()))
    }
}

fn non_empty(value: Zeroizing<String>) -> Result<Zeroizing<String>, ProviderError> {
    if value.is_empty() {
        return Err(ProviderError::NotFound);
    }
    Ok(value)
}

fn text(output: Zeroizing<Vec<u8>>) -> Result<Zeroizing<String>, ProviderError> {
    std::str::from_utf8(&output)
        .map(|value| Zeroizing::new(value.to_owned()))
        .map_err(|_| ProviderError::BadOutput)
}

/// Runs one provider command and returns its bounded stdout. Stderr is discarded because a
/// provider may quote its input there.
async fn read(mut command: Command) -> Result<Zeroizing<Vec<u8>>, ProviderError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| ProviderError::Spawn)?;
    let stdout = child.stdout.take().ok_or(ProviderError::Spawn)?;
    let exchange = async {
        let mut output = Zeroizing::new(Vec::new());
        stdout
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut output)
            .await
            .map_err(|_| ProviderError::BadOutput)?;
        if output.len() as u64 > MAX_OUTPUT {
            return Err(ProviderError::BadOutput);
        }
        let status = child.wait().await.map_err(|_| ProviderError::Spawn)?;
        if status.success() {
            Ok(output)
        } else {
            Err(ProviderError::Refused)
        }
    };
    tokio::time::timeout(READ_TIMEOUT, exchange)
        .await
        .map_err(|_| ProviderError::Timeout)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ItemId, ItemKind};

    const BW_ID: &str = "99ee88d2-6046-4ea7-92c2-acac464b1412";

    fn item(fields: &[(&str, &str)]) -> Item {
        Item {
            id: ItemId::new(),
            kind: ItemKind::ApiKey,
            title: "key".into(),
            username: None,
            secret: SecretString::new(String::new()),
            origin: None,
            fields: fields
                .iter()
                .map(|(name, value)| ((*name).to_owned(), SecretString::new((*value).to_owned())))
                .collect(),
            tags: Vec::new(),
            totp: None,
        }
    }

    #[test]
    fn a_reference_that_could_be_read_as_a_flag_is_refused() {
        for reference in ["--help", "op://vault/item", "op://vault//field"] {
            let linked = item(&[(FIELD_PROVIDER, "onepassword"), (FIELD_REF, reference)]);
            assert!(matches!(
                source_of(&linked),
                Err(ProviderError::InvalidLink(_))
            ));
        }
    }

    #[test]
    fn a_linked_item_never_yields_its_empty_placeholder() {
        let linked = item(&[(FIELD_PROVIDER, "bitwarden"), (FIELD_REF, BW_ID)]);
        assert_eq!(built_in_secret(linked), Err(ProviderError::NotConnected));
    }

    #[cfg(unix)]
    mod programs {
        use super::*;
        use std::os::unix::fs::PermissionsExt as _;

        fn script(dir: &Path, body: &str) -> PathBuf {
            let path = dir.join("provider");
            let source = dir.join("provider.src");
            std::fs::write(&source, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o700)).unwrap();
            // `cp` writes the program, so no parallel test can fork while this process holds it
            // open for writing, which would make running it fail with ETXTBSY.
            let copied = std::process::Command::new("cp")
                .args([&source, &path])
                .status()
                .unwrap();
            assert!(copied.success());
            path
        }

        #[tokio::test]
        async fn bitwarden_reads_the_named_field_with_the_session_in_env_only() {
            let dir = tempfile::tempdir().unwrap();
            let body = format!(
                r#"[ "$BW_SESSION" = "session-1" ] || exit 1
case "$*" in *session-1*) exit 2;; esac
printf '%s' '{{"id":"{BW_ID}","login":{{"username":"u","password":"p"}},"notes":null,"fields":[{{"name":"token","value":"canary"}}]}}'"#
            );
            let mut providers = Providers::default();
            providers.connect(
                ProviderKind::Bitwarden,
                ProviderProgram::pin(&script(dir.path(), &body)).unwrap(),
            );
            let linked = item(&[
                (FIELD_PROVIDER, "bitwarden"),
                (FIELD_REF, BW_ID),
                (FIELD_REF_FIELD, "field:token"),
            ]);
            assert_eq!(
                providers.resolve(linked.clone()).await,
                Err(ProviderError::Locked)
            );
            providers.set_bitwarden_session(Zeroizing::new("session-1".into()));
            assert_eq!(providers.resolve(linked).await.unwrap().as_str(), "canary");
        }

        #[tokio::test]
        async fn a_replaced_program_is_refused_before_it_runs() {
            let dir = tempfile::tempdir().unwrap();
            let path = script(dir.path(), "printf first");
            let mut providers = Providers::default();
            providers.connect(
                ProviderKind::OnePassword,
                ProviderProgram::pin(&path).unwrap(),
            );
            let linked = item(&[
                (FIELD_PROVIDER, "onepassword"),
                (FIELD_REF, "op://vault/item/field"),
            ]);
            assert_eq!(
                providers.resolve(linked.clone()).await.unwrap().as_str(),
                "first"
            );
            let marker = dir.path().join("ran");
            script(dir.path(), &format!("touch '{}'", marker.display()));
            assert_eq!(
                providers.resolve(linked).await,
                Err(ProviderError::ProgramChanged)
            );
            assert!(!marker.exists());
        }
    }
}
