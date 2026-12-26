//! Owner-authored pins for remote exec leases.
//!
//! A remote lease may only run a program the vault owner pinned in advance. The pin fixes the
//! canonical program path, its SHA-256 digest, the argv template and the environment variable that
//! carries the secret, and may declare named parameters the requester can fill only within
//! patterns the owner wrote. A lease request names a pin instead of describing a program, so the
//! requesting agent never chooses what runs or which bytes were approved.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use uuid::Uuid;

use hmac::{Hmac, Mac};
use keyferryx_core::lease::{hash_executable, is_interpreter, ArgSlot};
use keyferryx_core::presence::Presence;
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use super::RemoteLeaseError;

pub const REMOTE_EXEC_PINS_FILE: &str = "remote-exec-pins.toml";
pub const MAX_REMOTE_EXEC_PINS: usize = 64;
pub const PIN_PRESENCE_TIMEOUT: Duration = Duration::from_secs(120);
const PIN_KEY_ACCOUNT: &str = "remote-exec-pins";
const PIN_MAC_DOMAIN: &[u8] = b"ferryx-remote-exec-pins-v1\0";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteExecPin {
    pub name: String,
    pub program_path: PathBuf,
    pub program_sha256: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub params: Vec<RemotePinParam>,
    pub items: Vec<String>,
    #[serde(default)]
    pub machine: Option<String>,
    pub env_name: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemotePinParam {
    pub name: String,
    pub pattern: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PinFile {
    #[serde(default)]
    pub(super) pin: Vec<RemoteExecPin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mac: Option<String>,
}

fn pin_mac_key(home: &Path, create: bool) -> Result<Option<Vec<u8>>, RemoteLeaseError> {
    if file_key_allowed() {
        return file_pin_mac_key(home, create);
    }
    let keystore = ferryx_browser::browser::vault::keystore::platform(home);
    match keystore.load(PIN_KEY_ACCOUNT) {
        Ok(Some(key)) if key.len() == 32 => Ok(Some(key)),
        Ok(Some(_)) | Err(_) => Err(RemoteLeaseError::BrokerUnavailable),
        Ok(None) if !create => Ok(None),
        Ok(None) => {
            let mut key = [0_u8; 32];
            rand::rngs::OsRng.fill_bytes(&mut key);
            keystore
                .store(PIN_KEY_ACCOUNT, &key)
                .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
            Ok(Some(key.to_vec()))
        }
    }
}

/// Same opt-in keyferryx uses for its file identity (`KEYFERRYX_ALLOW_FILE_IDENTITY=1`, Linux
/// only): a headless Linux host has no Secret Service, and without this the pin file key can't
/// be created there at all. The vault home already holds the file identity under the same
/// opt-in, so the pin key adds no weaker boundary than the one the operator chose.
fn file_key_allowed() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("KEYFERRYX_ALLOW_FILE_IDENTITY").as_deref()
            == Some(std::ffi::OsStr::new("1"))
}

const PIN_KEY_FILE: &str = "remote-exec-pins.key";

fn file_pin_mac_key(home: &Path, create: bool) -> Result<Option<Vec<u8>>, RemoteLeaseError> {
    let path = home.join(PIN_KEY_FILE);
    match std::fs::read(&path) {
        Ok(key) if key.len() == 32 => return Ok(Some(key)),
        Ok(_) => return Err(RemoteLeaseError::BrokerUnavailable),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(RemoteLeaseError::BrokerUnavailable),
    }
    if !create {
        return Ok(None);
    }
    let mut key = [0_u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut key);
    // Written to a private temp file first and published with a hard link, which fails if the
    // key already exists: a crash never leaves a short key behind, and of two first-time
    // creators the loser reads the winner's key instead of failing.
    let staged = home.join(format!(".{PIN_KEY_FILE}.{}.tmp", Uuid::new_v4().simple()));
    let published = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&staged)?;
        std::io::Write::write_all(&mut file, &key)?;
        file.sync_all()?;
        std::fs::hard_link(&staged, &path)
    })();
    let _ = std::fs::remove_file(&staged);
    match published {
        Ok(()) => Ok(Some(key.to_vec())),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            match std::fs::read(&path) {
                Ok(winner) if winner.len() == 32 => Ok(Some(winner)),
                _ => Err(RemoteLeaseError::BrokerUnavailable),
            }
        }
        Err(_) => Err(RemoteLeaseError::BrokerUnavailable),
    }
}

pub fn existing_pin_file_key(home: &Path) -> Result<Option<Vec<u8>>, RemoteLeaseError> {
    pin_mac_key(home, false)
}

pub(super) fn pin_mac(key: &[u8], pins: &[RemoteExecPin]) -> Result<String, RemoteLeaseError> {
    let encoded = toml::to_string(&PinFile {
        pin: pins.to_vec(),
        mac: None,
    })
    .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    mac.update(PIN_MAC_DOMAIN);
    mac.update(encoded.as_bytes());
    Ok(hex(&mac.finalize().into_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl RemoteExecPin {
    #[must_use]
    pub fn approval_description(&self) -> String {
        format!(
            "Allow remote leases to run this pinned program?\n\
             pin: {}\n\
             program: {}\n\
             sha256: {}\n\
             argv: {:?}\n\
             requester-fillable params: {:?}\n\
             may lease items: {}\n\
             may lease on machine: {}\n\
             secret goes into: {}\n\
             interpreter/shell: {}",
            self.name,
            self.program_path.display(),
            self.program_sha256,
            self.argv,
            self.params
                .iter()
                .map(|param| format!("{} =~ /{}/", param.name, param.pattern))
                .collect::<Vec<_>>(),
            self.items.join(", "),
            self.machine.as_deref().unwrap_or("any paired machine"),
            self.env_name,
            if is_interpreter(&self.program_path) {
                "yes (will be refused)"
            } else {
                "no"
            },
        )
    }

    pub fn validate(&self) -> Result<(), RemoteLeaseError> {
        if self.name.trim().is_empty() || self.name.len() > 128 {
            return Err(RemoteLeaseError::InvalidRequest(
                "pin name is required".to_owned(),
            ));
        }
        if !self.program_path.is_absolute()
            || self
                .program_path
                .components()
                .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
        {
            return Err(RemoteLeaseError::InvalidRequest(
                "pinned program_path must be absolute".to_owned(),
            ));
        }
        if is_interpreter(&self.program_path) {
            return Err(RemoteLeaseError::InterpreterNotApproved);
        }
        if self.env_name.is_empty()
            || !self
                .env_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(RemoteLeaseError::InvalidRequest(
                "invalid pinned env_name".to_owned(),
            ));
        }
        if self.program_sha256.len() != 64
            || !self
                .program_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(RemoteLeaseError::InvalidRequest(
                "pinned program_sha256 must be lowercase hex".to_owned(),
            ));
        }
        if self.items.is_empty() {
            return Err(RemoteLeaseError::InvalidRequest(
                "a pin must name at least one item it may lease".to_owned(),
            ));
        }
        for item in &self.items {
            Uuid::parse_str(item).map_err(|_| {
                RemoteLeaseError::InvalidRequest(format!("pinned item {item} is not a UUID"))
            })?;
        }
        if self
            .machine
            .as_deref()
            .is_some_and(|machine| machine.trim().is_empty())
        {
            return Err(RemoteLeaseError::InvalidRequest(
                "pinned machine must be absent or non-empty".to_owned(),
            ));
        }
        for param in &self.params {
            if param.name.is_empty()
                || !param
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(RemoteLeaseError::InvalidRequest(
                    "pinned param name must be an identifier".to_owned(),
                ));
            }
            Regex::new(&format!("^(?:{})$", param.pattern)).map_err(|_| {
                RemoteLeaseError::InvalidRequest(format!(
                    "pinned param {} has an invalid pattern",
                    param.name
                ))
            })?;
        }
        for element in &self.argv {
            if element.starts_with('{')
                && element.ends_with('}')
                && self.param_for_slot(element).is_none()
            {
                return Err(RemoteLeaseError::InvalidRequest(format!(
                    "argv slot {element} names no declared param"
                )));
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn argv_template(&self) -> Vec<ArgSlot> {
        self.argv
            .iter()
            .map(|element| match self.param_for_slot(element) {
                Some(param) => ArgSlot::Param {
                    name: param.name.clone(),
                    pattern: param.pattern.clone(),
                },
                None => ArgSlot::Literal(element.clone()),
            })
            .collect()
    }

    fn param_for_slot(&self, element: &str) -> Option<&RemotePinParam> {
        let name = element.strip_prefix('{')?.strip_suffix('}')?;
        self.params.iter().find(|param| param.name == name)
    }

    pub fn digest(&self) -> Result<[u8; 32], RemoteLeaseError> {
        let mut digest = [0_u8; 32];
        for (index, byte) in digest.iter_mut().enumerate() {
            let pair = self
                .program_sha256
                .get(index * 2..index * 2 + 2)
                .ok_or_else(|| {
                    RemoteLeaseError::InvalidRequest("pinned digest is malformed".to_owned())
                })?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| {
                RemoteLeaseError::InvalidRequest("pinned digest is malformed".to_owned())
            })?;
        }
        Ok(digest)
    }
}

pub fn load_pins(home: &Path, key: &[u8]) -> Result<Vec<RemoteExecPin>, RemoteLeaseError> {
    let path = home.join(REMOTE_EXEC_PINS_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(RemoteLeaseError::BrokerUnavailable),
    };
    let text = String::from_utf8(bytes).map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    let parsed: PinFile = toml::from_str(&text).map_err(|error| {
        tracing::warn!(%error, "Remote exec pin file could not be parsed");
        RemoteLeaseError::BrokerUnavailable
    })?;
    if parsed.pin.is_empty() {
        return Ok(Vec::new());
    }
    let expected = pin_mac(key, &parsed.pin)?;
    if parsed.mac.as_deref() != Some(expected.as_str()) {
        tracing::warn!("Remote exec pin file failed its integrity check; ignoring it");
        return Err(RemoteLeaseError::BrokerUnavailable);
    }
    if parsed.pin.len() > MAX_REMOTE_EXEC_PINS {
        return Err(RemoteLeaseError::BrokerUnavailable);
    }
    for pin in &parsed.pin {
        pin.validate()?;
    }
    Ok(parsed.pin)
}

pub struct RemoteExecPinStore {
    home: PathBuf,
    key: Option<Vec<u8>>,
}

impl RemoteExecPinStore {
    #[must_use]
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            key: None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn with_key(home: impl Into<PathBuf>, key: Vec<u8>) -> Self {
        Self {
            home: home.into(),
            key: Some(key),
        }
    }

    pub fn list(&self) -> Result<Vec<RemoteExecPin>, RemoteLeaseError> {
        if !self.home.join(REMOTE_EXEC_PINS_FILE).exists() {
            return Ok(Vec::new());
        }
        let key = match &self.key {
            Some(key) => key.clone(),
            None => {
                existing_pin_file_key(&self.home)?.ok_or(RemoteLeaseError::BrokerUnavailable)?
            }
        };
        load_pins(&self.home, &key)
    }

    pub fn upsert(
        &self,
        presence: &dyn Presence,
        pin: RemoteExecPin,
    ) -> Result<(), RemoteLeaseError> {
        pin.validate()?;
        verify_pinned_bytes(&pin)?;
        confirm_pin_presence(presence, &pin.approval_description())?;
        let key = self.key()?;
        // Read-modify-write under the file lock, so a concurrent change is never lost.
        let _lock = self.lock()?;
        let mut pins = load_pins(&self.home, &key)?;
        match pins.iter_mut().find(|existing| existing.name == pin.name) {
            Some(existing) => *existing = pin,
            None => {
                if pins.len() >= MAX_REMOTE_EXEC_PINS {
                    return Err(RemoteLeaseError::InvalidRequest(
                        "too many remote exec pins".to_owned(),
                    ));
                }
                pins.push(pin);
            }
        }
        self.write_locked(&key, &pins)
    }

    pub fn remove(&self, presence: &dyn Presence, name: &str) -> Result<bool, RemoteLeaseError> {
        let key = self.key()?;
        let exists = load_pins(&self.home, &key)?
            .iter()
            .any(|pin| pin.name == name);
        confirm_pin_presence(
            presence,
            &format!("Stop allowing remote leases to run the pinned program {name}?"),
        )?;
        if !exists {
            return Err(RemoteLeaseError::InvalidRequest(format!(
                "no remote exec pin named {name}"
            )));
        }
        let _lock = self.lock()?;
        let mut pins = load_pins(&self.home, &key)?;
        pins.retain(|pin| pin.name != name);
        self.write_locked(&key, &pins)?;
        Ok(true)
    }

    fn key(&self) -> Result<Vec<u8>, RemoteLeaseError> {
        match &self.key {
            Some(key) => Ok(key.clone()),
            None => pin_mac_key(&self.home, true)?.ok_or(RemoteLeaseError::BrokerUnavailable),
        }
    }

    /// Holds the pins file lock until the guard drops.
    fn lock(&self) -> Result<PinsLock, RemoteLeaseError> {
        std::fs::create_dir_all(&self.home).map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
        let lock_path = self.home.join(format!(".{REMOTE_EXEC_PINS_FILE}.lock"));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
        lock_file_exclusive(&file)?;
        Ok(PinsLock(file))
    }

    /// Replaces the pins file. The caller holds [`Self::lock`].
    fn write_locked(&self, key: &[u8], pins: &[RemoteExecPin]) -> Result<(), RemoteLeaseError> {
        let document = PinFile {
            pin: pins.to_vec(),
            mac: Some(pin_mac(key, pins)?),
        };
        let text =
            toml::to_string_pretty(&document).map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
        let path = self.home.join(REMOTE_EXEC_PINS_FILE);
        let staged = self.home.join(format!(
            ".{REMOTE_EXEC_PINS_FILE}.{}.tmp",
            Uuid::new_v4().simple()
        ));
        let write_result = (|| {
            use std::io::Write as _;
            let mut file =
                std::fs::File::create(&staged).map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
            restrict_to_owner(&file)?;
            file.write_all(text.as_bytes())
                .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
            file.sync_all()
                .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
            std::fs::rename(&staged, &path).map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
            restrict_path_owner_only(&path)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = std::fs::remove_file(&staged);
        }
        write_result
    }
}

/// The pins file lock; released on drop.
struct PinsLock(std::fs::File);

impl Drop for PinsLock {
    fn drop(&mut self) {
        let _ = unlock_file(&self.0);
    }
}

fn confirm_pin_presence(presence: &dyn Presence, reason: &str) -> Result<(), RemoteLeaseError> {
    presence
        .confirm(reason, PIN_PRESENCE_TIMEOUT)
        .map(|_| ())
        .map_err(|error| {
            tracing::warn!(%error, "Remote exec pin change was not confirmed");
            RemoteLeaseError::Rejected
        })
}

#[cfg(unix)]
fn restrict_to_owner(file: &std::fs::File) -> Result<(), RemoteLeaseError> {
    use std::os::unix::fs::PermissionsExt as _;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)
}

#[cfg(not(unix))]
fn restrict_to_owner(_file: &std::fs::File) -> Result<(), RemoteLeaseError> {
    Ok(())
}

fn restrict_path_owner_only(path: &Path) -> Result<(), RemoteLeaseError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    }
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME").map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
        let grant = format!("{user}:(F)");
        let status = std::process::Command::new("icacls")
            .arg(path)
            .args(["/inheritance:r", "/grant:r", &grant])
            .output()
            .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
        if !status.status.success() {
            return Err(RemoteLeaseError::BrokerUnavailable);
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
    Ok(())
}

fn lock_file_exclusive(file: &std::fs::File) -> Result<(), RemoteLeaseError> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd as _;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(RemoteLeaseError::BrokerUnavailable);
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

fn unlock_file(file: &std::fs::File) -> Result<(), RemoteLeaseError> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd as _;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        if rc != 0 {
            return Err(RemoteLeaseError::BrokerUnavailable);
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

pub fn sha256_hex(path: &Path) -> Result<String, RemoteLeaseError> {
    let digest = hash_executable(path).map_err(|error| {
        RemoteLeaseError::InvalidRequest(format!("cannot hash {}: {error}", path.display()))
    })?;
    Ok(hex(&digest))
}

pub fn resolve_pin<'a>(
    pins: &'a [RemoteExecPin],
    name: &str,
    item: &str,
    machine: &str,
) -> Result<&'a RemoteExecPin, RemoteLeaseError> {
    let pin = pins
        .iter()
        .find(|pin| pin.name == name)
        .ok_or(RemoteLeaseError::Denied)?;
    if !pin.items.iter().any(|allowed| allowed == item) {
        return Err(RemoteLeaseError::Denied);
    }
    if pin
        .machine
        .as_deref()
        .is_some_and(|allowed| allowed != machine)
    {
        return Err(RemoteLeaseError::Denied);
    }
    Ok(pin)
}

pub fn verify_pinned_bytes(pin: &RemoteExecPin) -> Result<(), RemoteLeaseError> {
    let actual =
        hash_executable(&pin.program_path).map_err(|_| RemoteLeaseError::ProgramChanged)?;
    let expected = pin.digest()?;
    if actual != expected {
        return Err(RemoteLeaseError::ProgramChanged);
    }
    Ok(())
}
