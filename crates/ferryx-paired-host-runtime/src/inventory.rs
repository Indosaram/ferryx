//! Synchronous, single-owner local daemon store. The daemon must share one instance
//! (under its mutation gate) and offload disk operations to a blocking worker.
//! No network calls, renderer state, or implicit process-global path resolution.
pub use ferryx_daemon_client::paired_host::inventory::{
    AuthStatus, GrantScope, HostView, InventoryError, MigrationReceipt,
};
use ferryx_foundation::scoped_contracts::Epoch;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tokio::sync::watch;

const FILE_NAME: &str = "paired-hosts.v1.json";
/// Further saved SSH hosts of each row, beside its `ssh_host_id`. A file of its own: older builds
/// reject unknown fields in the inventory and in [`HostView`], and ignore this one.
const SSH_ALIASES_FILE: &str = "paired-host-ssh-aliases.v1.json";

/// Paired host id to the further SSH host ids that reach its machine.
pub type SshAliases = BTreeMap<String, std::collections::BTreeSet<String>>;

/// Whether the saved SSH host `ssh_host_id` reaches the machine of `host`.
pub fn reaches_by_ssh(host: &HostView, aliases: &SshAliases, ssh_host_id: &str) -> bool {
    host.ssh_host_id.as_deref() == Some(ssh_host_id)
        || aliases
            .get(&host.host_id)
            .is_some_and(|ids| ids.contains(ssh_host_id))
}

/// For a process that lists hosts through the daemon and reads the aliases beside its inventory.
pub fn ssh_aliases_in(private_data_dir: &Path) -> Result<SshAliases> {
    read_ssh_aliases(&private_data_dir.join(SSH_ALIASES_FILE))
}

fn read_ssh_aliases(path: &Path) -> Result<SshAliases> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| InventoryError::Unavailable),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SshAliases::new()),
        Err(_) => Err(InventoryError::Unavailable),
    }
}

/// Shown on a saved loopback `http` host when the insecure-relay opt-in is off.
pub const INSECURE_LOOPBACK_RELAY: &str =
    "loopback http relay requires FERRYX_ALLOW_INSECURE_RELAY";
type Result<T> = std::result::Result<T, InventoryError>;

pub use ferryx_paired_host::{PublishedOrigin, PublishedOriginKind};

// Deliberately no Debug or outward Serialize on inputs or credential leases.
pub struct Pairing {
    pub relay_origin: String,
    pub machine_id: String,
    pub display_label: String,
    pub grant_scope: GrantScope,
    pub device_token: String,
}

/// What a client needs to end-to-end encrypt to this host through the relay: the
/// machine's static attach key and the enrollment epoch bound into the handshake prologue.
/// Public material only; the client's own private attach key never lives here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostAttach {
    pub machine_attach_public_key: String,
    #[serde(with = "stored_epoch")]
    pub enrollment_epoch: String,
}

/// What the inventory file holds in place of the empty epoch of an SSH login grant from a target
/// that is not enrolled. Builds before 7c945070b reject an empty epoch, and with it the whole
/// inventory, so the empty epoch is never written; it is mapped back on load, so the handshake
/// prologue still binds the empty epoch. Never a real epoch: those are decimal enrollment counters,
/// and both validity checks refuse it as input.
pub(super) const UNENROLLED_EPOCH_ON_DISK: &str = "ferryx-ssh-grant:unenrolled";

mod stored_epoch {
    use super::UNENROLLED_EPOCH_ON_DISK;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(epoch: &str, s: S) -> std::result::Result<S::Ok, S::Error> {
        if epoch.is_empty() {
            s.serialize_str(UNENROLLED_EPOCH_ON_DISK)
        } else {
            s.serialize_str(epoch)
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
        let epoch = String::deserialize(d)?;
        if epoch == UNENROLLED_EPOCH_ON_DISK {
            return Ok(String::new());
        }
        Ok(epoch)
    }
}

impl HostAttach {
    /// Non-empty, control-free, and the key is base64 of exactly 32 bytes.
    pub fn is_valid(&self) -> bool {
        self.epoch_is_valid() && self.key_is_valid()
    }
    /// [`Self::is_valid`], except the epoch may be empty: an SSH login grant from a target that is
    /// not enrolled with an account carries the empty epoch its attach router binds into the
    /// handshake prologue. Only rows linked to an SSH host may hold such an attach.
    pub fn is_valid_ssh_grant(&self) -> bool {
        (self.enrollment_epoch.is_empty() || self.epoch_is_valid()) && self.key_is_valid()
    }
    fn epoch_is_valid(&self) -> bool {
        valid_text(&self.enrollment_epoch, 256) && self.enrollment_epoch != UNENROLLED_EPOCH_ON_DISK
    }
    fn key_is_valid(&self) -> bool {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        valid_text(&self.machine_attach_public_key, 256)
            && STANDARD
                .decode(&self.machine_attach_public_key)
                .is_ok_and(|key| key.len() == 32)
    }
}

/// Caller must supply the exact explicitly host-scoped legacy key. An origin-wide
/// key or an absent machine association cannot be converted into this proof.
pub struct LegacyCredential {
    pub host_id: String,
    pub pairing: Pairing,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    relay_origin: String,
    machine_id: String,
    display_label: String,
    grant_scope: GrantScope,
    device_token: Option<String>,
    generation: Epoch,
    auth_status: AuthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh_host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_id: Option<String>,
    /// Present only for a host paired through an account grant with its attach key.
    /// Absent on every older row, which keeps loading unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attach: Option<HostAttach>,
    /// Origins this host reported for itself, newest observation per origin.
    ///
    /// A routing hint only: a stale or wrong entry costs a failed connect, never trust. Absent
    /// on every row written before publication existed, which keeps older stores loading.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    published_origins: Vec<PublishedOrigin>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Disk {
    version: u32,
    hosts: BTreeMap<String, Record>,
    // Only host identity/generation survives Forget; never labels or credentials.
    generations: BTreeMap<String, Epoch>,
}
impl Default for Disk {
    fn default() -> Self {
        Self {
            version: 1,
            hosts: BTreeMap::new(),
            generations: BTreeMap::new(),
        }
    }
}

pub struct CredentialLease {
    host_id: String,
    generation: Epoch,
    token: String,
    attach: Option<HostAttach>,
    cancelled: watch::Receiver<bool>,
}
impl std::fmt::Debug for CredentialLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CredentialLease([REDACTED])")
    }
}
impl CredentialLease {
    /// Subscribe before starting IO; consumers must select cancellation against
    /// requests/sockets and validate the captured generation before adopting data.
    pub fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancelled.clone()
    }
    pub fn generation(&self) -> Epoch {
        self.generation
    }
    pub fn host_id(&self) -> &str {
        &self.host_id
    }
    /// The machine attach key and epoch this generation was paired with, if any.
    pub fn attach(&self) -> Option<&HostAttach> {
        self.attach.as_ref()
    }
    /// Native HTTP code alone receives the token. Never return it through IPC.
    pub fn token(&self) -> Result<&str> {
        if *self.cancelled.borrow() || self.cancelled.has_changed().is_err() {
            return Err(InventoryError::StaleGeneration);
        }
        Ok(&self.token)
    }
}

/// What re-reading the file changed since the store last looked, for its owner to announce.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExternalChange {
    /// Hosts another process forgot, re-paired or revoked, with the generation they had here.
    pub(crate) superseded: Vec<(String, Epoch)>,
    /// The rows or the fence changed, so listeners should read the list again.
    pub(crate) refreshed: bool,
}

pub struct Inventory {
    path: PathBuf,
    disk: Disk,
    online: BTreeMap<String, bool>,
    cancellations: BTreeMap<String, watch::Sender<bool>>,
    /// Why memory is not trusted, while the file is invalid or a write left it ambiguous.
    /// [`Self::sync_with_disk`] lifts it as soon as the file reads back valid.
    fenced: Option<&'static str>,
    external: ExternalChange,
    loopback_http: bool,
    /// Saved loopback http rows kept on disk but not usable without the opt-in.
    insecure: BTreeMap<String, String>,
}
impl std::fmt::Debug for Inventory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Inventory([REDACTED])")
    }
}

pub fn normalize_origin(input: &str) -> Result<String> {
    // A self-hosted relay on this machine without TLS is the same opt-in the daemon's own
    // relay client honours (`FERRYX_ALLOW_INSECURE_RELAY`); without it, pairing is HTTPS only.
    normalize_origin_policy(
        input,
        ferryx_remote_core::relay_url::is_insecure_relay_allowed(),
    )
}
fn normalize_origin_policy(input: &str, loopback_http: bool) -> Result<String> {
    if input.trim() != input || input.chars().any(char::is_control) {
        return Err(InventoryError::InvalidInput);
    }
    let url = reqwest::Url::parse(input).map_err(|_| InventoryError::InvalidInput)?;
    // Reject even empty userinfo rather than letting URL canonicalization erase it.
    let authority = input
        .split_once("://")
        .ok_or(InventoryError::InvalidInput)?
        .1
        .split(['/', '?', '#'])
        .next()
        .ok_or(InventoryError::InvalidInput)?;
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if authority.contains('@')
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
        || !(url.scheme() == "https" || (loopback_http && loopback && url.scheme() == "http"))
    {
        return Err(InventoryError::InvalidInput);
    }
    Ok(url.origin().ascii_serialization())
}

/// A stored origin that is a loopback `http` relay and nothing else wrong with the URL.
fn saved_loopback_http_origin(origin: &str) -> bool {
    normalize_origin_policy(origin, true).ok().as_deref() == Some(origin)
        && normalize_origin_policy(origin, false).is_err()
}

/// Freshest record per origin wins; a host that moved keeps one entry per origin.
fn merge_origins(origins: Vec<PublishedOrigin>) -> Vec<PublishedOrigin> {
    let mut merged: Vec<PublishedOrigin> = Vec::with_capacity(origins.len());
    for origin in origins {
        if origin.origin.trim().is_empty() {
            continue;
        }
        match merged.iter_mut().find(|kept| kept.origin == origin.origin) {
            Some(kept) if kept.observed_at <= origin.observed_at => *kept = origin,
            Some(_) => {}
            None => merged.push(origin),
        }
    }
    merged
}

fn insecure_entries(disk: &Disk, loopback_http: bool) -> BTreeMap<String, String> {
    let mut marked = BTreeMap::new();
    if loopback_http {
        return marked;
    }
    for (id, row) in &disk.hosts {
        if saved_loopback_http_origin(&row.relay_origin) {
            marked.insert(id.clone(), INSECURE_LOOPBACK_RELAY.to_string());
        }
    }
    marked
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn normalize_test_loopback_origin(input: &str) -> Result<String> {
    normalize_origin_policy(input, true)
}

fn valid_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}
pub fn host_key(origin: &str, machine: &str) -> Result<String> {
    if !valid_text(machine, 256) {
        return Err(InventoryError::InvalidInput);
    }
    // Match JavaScript encodeURIComponent, including its unescaped !'()* set.
    let mut encoded = String::new();
    for byte in machine.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write;
            write!(encoded, "%{byte:02X}").map_err(|_| InventoryError::InvalidInput)?;
        }
    }
    Ok(format!("{origin}/host/{encoded}"))
}
fn pairing_record(
    pairing: &Pairing,
    generation: Epoch,
    loopback_http: bool,
) -> Result<(String, Record)> {
    let origin = normalize_origin_policy(&pairing.relay_origin, loopback_http)?;
    if !valid_text(&pairing.display_label, 256)
        || !valid_text(&pairing.device_token, 8192)
        || !pairing
            .device_token
            .bytes()
            .all(|b| (33..=126).contains(&b))
    {
        return Err(InventoryError::InvalidInput);
    }
    let id = host_key(&origin, &pairing.machine_id)?;
    Ok((
        id,
        Record {
            relay_origin: origin,
            machine_id: pairing.machine_id.clone(),
            display_label: pairing.display_label.clone(),
            grant_scope: pairing.grant_scope,
            device_token: Some(pairing.device_token.clone()),
            generation,
            auth_status: match pairing.grant_scope {
                GrantScope::Machine => AuthStatus::Paired,
                GrantScope::Mirror => AuthStatus::NeedsMachineGrant,
            },
            ssh_host_id: None,
            device_id: None,
            attach: None,
            // Pairing learns no reachability: the host publishes its own origins later.
            published_origins: Vec::new(),
        },
    ))
}
fn load(path: &Path, loopback_http: bool) -> Result<Disk> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Disk::default()),
        Err(_) => return Err(InventoryError::Unavailable),
    };
    // Never include serde errors: malformed string values can contain credentials.
    let disk: Disk = serde_json::from_slice(&bytes).map_err(|_| InventoryError::Unavailable)?;
    if disk.version != 1 {
        return Err(InventoryError::Unavailable);
    }
    for (id, generation) in &disk.generations {
        if generation.0 == 0 || !valid_text(id, 4096) {
            return Err(InventoryError::Unavailable);
        }
    }
    for (id, row) in &disk.hosts {
        let origin_matches = normalize_origin_policy(&row.relay_origin, loopback_http)
            .ok()
            .as_ref()
            == Some(&row.relay_origin);
        // Turning the opt-in off must not reject the file. The row stays; list marks it.
        let tolerated_loopback =
            !origin_matches && !loopback_http && saved_loopback_http_origin(&row.relay_origin);
        if (!origin_matches && !tolerated_loopback)
            || host_key(&row.relay_origin, &row.machine_id).ok().as_ref() != Some(id)
            || !valid_text(&row.display_label, 256)
            || disk.generations.get(id) != Some(&row.generation)
        {
            return Err(InventoryError::Unavailable);
        }
        if let Some(device_id) = &row.device_id {
            if !valid_text(device_id, 256) {
                return Err(InventoryError::Unavailable);
            }
        }
        if row
            .attach
            .as_ref()
            .is_some_and(|attach| !attach.is_valid_ssh_grant())
        {
            return Err(InventoryError::Unavailable);
        }
        match (&row.device_token, row.auth_status, row.grant_scope) {
            (Some(token), AuthStatus::Paired, GrantScope::Machine)
            | (Some(token), AuthStatus::NeedsMachineGrant, GrantScope::Mirror)
                if valid_text(token, 8192) && token.bytes().all(|b| (33..=126).contains(&b)) => {}
            (None, AuthStatus::Revoked | AuthStatus::Unknown, _) => {}
            _ => return Err(InventoryError::Unavailable),
        }
    }
    Ok(disk)
}

/// Whether `new` keeps the authority `old` granted. Routing hints (published origins, the SSH
/// link) and a same-generation token rotation leave live leases running, as they do in-process.
fn same_authority(old: &Record, new: &Record) -> bool {
    let authority = |row: &Record| Record {
        device_token: None,
        ssh_host_id: None,
        published_origins: Vec::new(),
        ..row.clone()
    };
    authority(old) == authority(new)
}

impl Inventory {
    /// The private directory holding the inventory file.
    pub(crate) fn directory(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new(""))
    }
    pub fn open(private_data_dir: &Path) -> Result<Self> {
        Self::open_policy(
            private_data_dir,
            ferryx_remote_core::relay_url::is_insecure_relay_allowed(),
        )
    }
    /// Isolated native fixtures only; not compiled into production binaries.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_test_loopback(private_data_dir: &Path) -> Result<Self> {
        Self::open_policy(private_data_dir, true)
    }
    fn open_policy(private_data_dir: &Path, loopback_http: bool) -> Result<Self> {
        let path = private_data_dir.join(FILE_NAME);
        let disk = load(&path, loopback_http)?;
        let insecure = insecure_entries(&disk, loopback_http);
        Ok(Self {
            path,
            disk,
            online: BTreeMap::new(),
            cancellations: BTreeMap::new(),
            fenced: None,
            external: ExternalChange::default(),
            loopback_http,
            insecure,
        })
    }
    pub fn list(&self) -> Vec<HostView> {
        self.disk
            .hosts
            .iter()
            .map(|(id, row)| {
                let unavailable_reason = self.insecure.get(id).cloned();
                let blocked = self.fenced.is_some() || unavailable_reason.is_some();
                HostView {
                    host_id: id.clone(),
                    relay_origin: row.relay_origin.clone(),
                    machine_id: row.machine_id.clone(),
                    display_label: row.display_label.clone(),
                    grant_scope: row.grant_scope,
                    generation: row.generation,
                    auth_status: if blocked {
                        AuthStatus::Unknown
                    } else {
                        row.auth_status
                    },
                    online: !blocked && self.online.get(id).copied().unwrap_or(false),
                    ssh_host_id: row.ssh_host_id.clone(),
                    device_id: row.device_id.clone(),
                    unavailable_reason,
                    // A routing hint carried through from the host's own publication. Empty
                    // means relay only, which is exactly how this projection behaved before
                    // the field existed.
                    published_origins: row.published_origins.clone(),
                }
            })
            .collect()
    }
    /// Machine id to enrollment epoch for hosts paired end-to-end at machine scope.
    ///
    /// Internal only: the outward projection deliberately keeps its shape so a client built
    /// before this accessor existed still decodes it.
    pub fn paired_machine_epochs(&self) -> BTreeMap<String, String> {
        self.disk
            .hosts
            .values()
            .filter(|row| {
                row.auth_status == AuthStatus::Paired && row.grant_scope == GrantScope::Machine
            })
            .filter_map(|row| {
                row.attach
                    .as_ref()
                    .map(|attach| (row.machine_id.clone(), attach.enrollment_epoch.clone()))
            })
            .collect()
    }
    /// The host ids whose row came from an account grant rather than an SSH link. Only those
    /// may be forgotten by account reconcile or account sign-out: an SSH-linked host keeps its
    /// SSH-granted pairing even when the target still carries an old enrollment epoch.
    pub fn account_sourced_host_ids(&self) -> Vec<String> {
        self.disk
            .hosts
            .iter()
            .filter(|(_, row)| {
                row.ssh_host_id.is_none() && row.attach.as_ref().is_some_and(HostAttach::is_valid)
            })
            .map(|(host_id, _)| host_id.clone())
            .collect()
    }
    /// Durable exact-generation verification before desktop removes its legacy copy.
    pub fn read_verified(&mut self, id: &str, generation: Epoch) -> Result<HostView> {
        // Another process may have re-paired, forgotten or revoked this host since memory was
        // last read; the generation is checked against what the file says now.
        self.sync_with_disk()?;
        self.validate_generation(id, generation)?;
        self.list()
            .into_iter()
            .find(|row| row.host_id == id)
            .ok_or(InventoryError::StaleGeneration)
    }
    /// Capture live and forgotten identities before a grant is redeemed.
    pub fn generation_snapshot(&self) -> Result<BTreeMap<String, Epoch>> {
        if self.fenced.is_some() {
            return Err(InventoryError::Unavailable);
        }
        Ok(self.disk.generations.clone())
    }
    pub fn validate_generation(&self, id: &str, generation: Epoch) -> Result<()> {
        if self.fenced.is_some() {
            return Err(InventoryError::Unavailable);
        }
        if self
            .disk
            .hosts
            .get(id)
            .is_none_or(|row| row.generation != generation)
        {
            return Err(InventoryError::StaleGeneration);
        }
        Ok(())
    }
    pub fn set_online(&mut self, id: &str, generation: Epoch, online: bool) -> Result<()> {
        self.validate_generation(id, generation)?;
        self.online.insert(id.to_owned(), online);
        Ok(())
    }
    /// Read from disk each time: another Ferryx process may have linked a host.
    pub fn ssh_aliases(&self) -> Result<SshAliases> {
        read_ssh_aliases(&self.directory().join(SSH_ALIASES_FILE))
    }
    /// Links a further saved SSH host to a row whose `ssh_host_id` names another one. As for
    /// that field, only a caller that proved the host reaches this machine may call it.
    pub fn link_ssh_alias(
        &mut self,
        id: &str,
        generation: Epoch,
        ssh_host_id: String,
    ) -> Result<()> {
        self.validate_generation(id, generation)?;
        self.update_ssh_aliases(|aliases| {
            // It reaches this machine now, so no longer the one it was an alias of.
            for (host_id, ids) in aliases.iter_mut() {
                if host_id != id {
                    ids.remove(&ssh_host_id);
                }
            }
            aliases
                .entry(id.to_owned())
                .or_default()
                .insert(ssh_host_id)
        })
    }
    fn update_ssh_aliases(&self, change: impl FnOnce(&mut SshAliases) -> bool) -> Result<()> {
        let path = self.directory().join(SSH_ALIASES_FILE);
        let lock = ferryx_remote_core::auth::lock_private_json(&path)
            .map_err(|_| InventoryError::Unavailable)?;
        let mut aliases = read_ssh_aliases(&path)?;
        if !change(&mut aliases) {
            return Ok(());
        }
        ferryx_remote_core::auth::write_private_json_locked(&path, &aliases, &lock)
            .map_err(|_| InventoryError::Unavailable)
    }
    /// Links or unlinks a saved SSH host for this machine. Nothing infers an SSH target from a
    /// hostname: the link is set by an explicit caller action or adopted from an SSH forward whose
    /// attach handshake proved it reaches this machine. A link is a routing hint, not authority,
    /// so live leases keep running.
    pub fn set_ssh_host_id(
        &mut self,
        id: &str,
        generation: Epoch,
        ssh_host_id: Option<String>,
    ) -> Result<()> {
        self.validate_generation(id, generation)?;
        let mut candidate = self.disk.clone();
        let row = candidate
            .hosts
            .get_mut(id)
            .ok_or(InventoryError::StaleGeneration)?;
        if ssh_host_id.is_none() {
            self.update_ssh_aliases(|aliases| aliases.remove(id).is_some())?;
        }
        row.ssh_host_id = ssh_host_id;
        self.write_disk(candidate)
    }
    pub fn capture(&mut self, id: &str, generation: Epoch) -> Result<CredentialLease> {
        self.validate_generation(id, generation)?;
        if self.insecure.contains_key(id) {
            return Err(InventoryError::InsecureRelay);
        }
        let row = &self.disk.hosts[id];
        if row.auth_status != AuthStatus::Paired {
            return Err(InventoryError::Unauthorized);
        }
        let token = row
            .device_token
            .clone()
            .ok_or(InventoryError::Unauthorized)?;
        let sender = self
            .cancellations
            .entry(id.to_owned())
            .or_insert_with(|| watch::channel(false).0);
        Ok(CredentialLease {
            host_id: id.to_owned(),
            generation,
            token,
            attach: row.attach.clone(),
            cancelled: sender.subscribe(),
        })
    }
    fn invalidate(&mut self, id: &str) {
        if let Some(sender) = self.cancellations.remove(id) {
            sender.send_replace(true);
        }
        self.online.remove(id);
    }
    /// Stops trusting memory: every lease is cancelled and every operation refused until
    /// [`Self::sync_with_disk`] finds a valid file again.
    fn fence(&mut self, reason: &'static str) {
        if self.fenced.is_none() {
            tracing::warn!(
                reason,
                "paired host inventory fenced until its file reads back valid"
            );
            self.external.refreshed = true;
        }
        self.fenced = Some(reason);
        for (_, sender) in std::mem::take(&mut self.cancellations) {
            sender.send_replace(true);
        }
    }
    /// Re-reads the file and makes memory match it; returns whether memory changed.
    ///
    /// The file, not this copy, is the authority: another Ferryx process (`ferryx-cli cloud`, a
    /// handover peer) legitimately rewrites it. Content that passes [`load`] is adopted, and
    /// leases of every host whose authority it changed are cancelled. Invalid content fences the
    /// store, and the next call re-reads it, so a later valid write lifts the fence.
    pub(crate) fn sync_with_disk(&mut self) -> Result<bool> {
        let Ok(disk) = load(&self.path, self.loopback_http) else {
            self.fence("the inventory file is unreadable or fails validation");
            return Err(InventoryError::Unavailable);
        };
        let lifted = self.fenced.take();
        if disk == self.disk {
            if let Some(reason) = lifted {
                tracing::info!(
                    reason,
                    "paired host inventory fence lifted; the file matches memory"
                );
                self.external.refreshed = true;
            }
            return Ok(false);
        }
        let superseded: Vec<(String, Epoch)> = self
            .disk
            .hosts
            .iter()
            .filter(|(id, old)| {
                disk.hosts
                    .get(*id)
                    .is_none_or(|new| !same_authority(old, new))
            })
            .map(|(id, old)| (id.clone(), old.generation))
            .collect();
        for (id, _) in &superseded {
            self.invalidate(id);
        }
        tracing::info!(
            hosts = disk.hosts.len(),
            superseded = superseded.len(),
            fence_lifted = lifted.is_some(),
            "paired host inventory adopted a change another process wrote"
        );
        self.insecure = insecure_entries(&disk, self.loopback_http);
        self.disk = disk;
        self.external.superseded.extend(superseded);
        self.external.refreshed = true;
        Ok(true)
    }
    /// Drains what [`Self::sync_with_disk`] and [`Self::fence`] changed since the last call.
    pub(crate) fn take_external_change(&mut self) -> ExternalChange {
        std::mem::take(&mut self.external)
    }
    /// The reason the store is fenced (the one its warning logs), or `None` when it is not.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fence_reason(&self) -> Option<&'static str> {
        self.fenced
    }
    fn commit(&mut self, candidate: Disk, id: &str) -> Result<()> {
        self.write_disk(candidate)?;
        self.invalidate(id);
        Ok(())
    }
    /// Persists `candidate` with the same external-change and read-back checks as [`Self::commit`]
    /// but leaves live leases running: for changes that do not alter a host's authority.
    fn write_disk(&mut self, candidate: Disk) -> Result<()> {
        if self.fenced.is_some() {
            return Err(InventoryError::Unavailable);
        }
        // Held from the compare to the read-back, so another Ferryx process cannot rename its
        // own change in between and have it overwritten by this one.
        let lock = ferryx_remote_core::auth::lock_private_json(&self.path)
            .map_err(|_| InventoryError::Unavailable)?;
        // Never overwrite a file this store did not write: the candidate was built from memory,
        // so a file that moved on is adopted (or fences, when invalid) and the write refused.
        if self.sync_with_disk()? {
            return Err(InventoryError::AuthorityChanged);
        }
        if ferryx_remote_core::auth::write_private_json_locked(&self.path, &candidate, &lock)
            .is_err()
        {
            // The shared writer may have reached rename: ambiguity must fail closed.
            self.fence("a write of the inventory file failed and may have reached the disk");
            return Err(InventoryError::Unavailable);
        }
        if load(&self.path, self.loopback_http).ok().as_ref() != Some(&candidate) {
            self.fence("the inventory file did not read back as written");
            return Err(InventoryError::Unavailable);
        }
        self.disk = candidate;
        Ok(())
    }
    /// Adopts the bearer token the host rotated for this exact credential. Same device, same
    /// authority: the generation is kept and live leases continue on the previous token, which the
    /// host still honours until its own expiry. A re-pair or a different stored token wins.
    pub fn replace_rotated_token(
        &mut self,
        id: &str,
        generation: Epoch,
        previous: &str,
        fresh: &str,
    ) -> Result<()> {
        self.validate_generation(id, generation)?;
        if !valid_text(fresh, 8192) || !fresh.bytes().all(|b| (33..=126).contains(&b)) {
            return Err(InventoryError::InvalidInput);
        }
        let mut candidate = self.disk.clone();
        let row = candidate
            .hosts
            .get_mut(id)
            .ok_or(InventoryError::StaleGeneration)?;
        if row.device_token.as_deref() != Some(previous) {
            return Err(InventoryError::StaleGeneration);
        }
        row.device_token = Some(fresh.to_owned());
        self.write_disk(candidate)
    }
    fn next_generation(&self, id: &str) -> Result<Epoch> {
        self.disk
            .generations
            .get(id)
            .map_or(0, |v| v.0)
            .checked_add(1)
            .map(Epoch)
            .ok_or(InventoryError::GenerationExhausted)
    }
    /// Accept only an issuer-verified pairing result with optional authenticated device identity.
    pub fn pair_with_device(
        &mut self,
        pairing: &Pairing,
        device_id: Option<String>,
    ) -> Result<HostView> {
        self.pair_record(pairing, device_id, None, None)
    }
    /// Like [`Self::pair_with_device`], also recording the machine attach key and epoch the
    /// pairing was verified against, so relay traffic to this host can be end-to-end encrypted.
    /// Accepts both enrolled epochs and an empty epoch for standalone (unenrolled) machines reached over SSH.
    pub fn pair_attached(
        &mut self,
        pairing: &Pairing,
        device_id: Option<String>,
        attach: HostAttach,
    ) -> Result<HostView> {
        if !attach.is_valid_ssh_grant() {
            return Err(InventoryError::InvalidInput);
        }
        self.pair_record(pairing, device_id, Some(attach), None)
    }
    /// Like [`Self::pair_attached`] for an SSH login grant: the attach may carry an empty epoch
    /// ([`HostAttach::is_valid_ssh_grant`]), so the row is written already linked to `ssh_host_id`.
    pub fn pair_ssh_attached(
        &mut self,
        pairing: &Pairing,
        device_id: Option<String>,
        attach: HostAttach,
        ssh_host_id: String,
    ) -> Result<HostView> {
        if !attach.is_valid_ssh_grant() {
            return Err(InventoryError::InvalidInput);
        }
        self.pair_record(pairing, device_id, Some(attach), Some(ssh_host_id))
    }
    fn pair_record(
        &mut self,
        pairing: &Pairing,
        device_id: Option<String>,
        attach: Option<HostAttach>,
        ssh_host_id: Option<String>,
    ) -> Result<HostView> {
        let (id, mut row) = pairing_record(pairing, Epoch(1), self.loopback_http)?;
        if let Some(dev_id) = &device_id {
            if !valid_text(dev_id, 256) {
                return Err(InventoryError::InvalidInput);
            }
        }
        row.generation = self.next_generation(&id)?;
        row.device_id = device_id;
        row.attach = attach;
        // Re-pairing an existing row through account reconcile passes `ssh_host_id: None`;
        // keep any previously linked/adopted SSH host id unless explicitly unlinked via
        // `set_ssh_host_id(..., None)` or forgotten.
        let linked = self
            .disk
            .hosts
            .get(&id)
            .and_then(|existing| existing.ssh_host_id.clone());
        // A second saved host that pairs takes the field; the first one stays linked.
        let displaced = linked
            .clone()
            .filter(|first| ssh_host_id.as_ref().is_some_and(|new| new != first));
        row.ssh_host_id = ssh_host_id.or(linked);
        let mut candidate = self.disk.clone();
        candidate.generations.insert(id.clone(), row.generation);
        candidate.hosts.insert(id.clone(), row);
        self.commit(candidate, &id)?;
        if let Some(first) = displaced {
            self.update_ssh_aliases(|aliases| {
                aliases.entry(id.clone()).or_default().insert(first)
            })?;
        }
        self.list()
            .into_iter()
            .find(|row| row.host_id == id)
            .ok_or(InventoryError::Unavailable)
    }

    /// Accept only an issuer-verified pairing result, not a renderer-supplied scope.
    pub fn pair(&mut self, pairing: &Pairing) -> Result<HostView> {
        self.pair_with_device(pairing, None)
    }
    pub fn forget(&mut self, id: &str, generation: Epoch) -> Result<()> {
        self.validate_generation(id, generation)?;
        let mut candidate = self.disk.clone();
        self.update_ssh_aliases(|aliases| aliases.remove(id).is_some())?;
        candidate.hosts.remove(id);
        candidate
            .generations
            .insert(id.to_owned(), self.next_generation(id)?);
        self.commit(candidate, id)
    }

    /// Forgets multiple hosts in one atomic inventory commit and one SSH-alias update, skipping
    /// any target whose generation went stale since the caller's snapshot. Returns the
    /// `(host_id, expected_generation)` pairs that were actually forgotten.
    pub fn forget_many(&mut self, targets: &[(String, Epoch)]) -> Result<Vec<(String, Epoch)>> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        if self.fenced.is_some() {
            return Err(InventoryError::Unavailable);
        }
        let mut candidate = self.disk.clone();
        let mut forgotten: Vec<(String, Epoch)> = Vec::new();
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (id, generation) in targets {
            if !seen.insert(id.as_str()) {
                continue;
            }
            match self.validate_generation(id, *generation) {
                Ok(()) => {}
                Err(InventoryError::StaleGeneration) => continue,
                Err(error) => return Err(error),
            }
            let next_gen = self.next_generation(id)?;
            candidate.hosts.remove(id);
            candidate.generations.insert(id.clone(), next_gen);
            forgotten.push((id.clone(), *generation));
        }
        if forgotten.is_empty() {
            return Ok(Vec::new());
        }
        self.update_ssh_aliases(|aliases| {
            let mut changed = false;
            for (id, _) in &forgotten {
                if aliases.remove(id).is_some() {
                    changed = true;
                }
            }
            changed
        })?;
        self.write_disk(candidate)?;
        for (id, _) in &forgotten {
            self.invalidate(id);
        }
        Ok(forgotten)
    }
    /// Records the origins a host reported for itself, replacing whatever it reported before.
    ///
    /// Bound to the generation the publisher held when it observed them: once a host is
    /// forgotten or re-paired, its old generation stops matching and the publication is
    /// refused rather than reviving reachability for an identity that no longer exists.
    /// Only an authenticated machine may call this, and the entries stay a routing hint -
    /// attach still proves identity through the handshake before anything is trusted.
    pub fn publish_origins(
        &mut self,
        id: &str,
        generation: Epoch,
        origins: Vec<PublishedOrigin>,
    ) -> Result<()> {
        self.validate_generation(id, generation)?;
        let merged = merge_origins(origins);
        // Short-circuit when the merged (kind, origin) list is unchanged and no observation
        // timestamp needs a freshness refresh (origins expire at 10m; refreshing at >=5m keeps
        // them live while avoiding disk rewrites on every probe).
        const ORIGIN_REFRESH_WINDOW_MS: u64 = 5 * 60 * 1000;
        let current = &self
            .disk
            .hosts
            .get(id)
            .ok_or(InventoryError::StaleGeneration)?
            .published_origins;
        let unchanged = current.len() == merged.len()
            && current.iter().zip(merged.iter()).all(|(cur, next)| {
                cur.kind == next.kind
                    && cur.origin == next.origin
                    && next.observed_at.saturating_sub(cur.observed_at) < ORIGIN_REFRESH_WINDOW_MS
            });
        if unchanged {
            return Ok(());
        }
        let mut candidate = self.disk.clone();
        candidate
            .hosts
            .get_mut(id)
            .ok_or(InventoryError::StaleGeneration)?
            .published_origins = merged;
        // Persist without invalidating: origins carry no authority, so a live lease must
        // survive a host moving between networks.
        self.write_disk(candidate)
    }
    /// Auth failure must name a captured generation; an old 401 cannot revoke a re-pair.
    pub fn mark_auth_unavailable(
        &mut self,
        id: &str,
        generation: Epoch,
        revoked: bool,
    ) -> Result<()> {
        self.validate_generation(id, generation)?;
        let mut candidate = self.disk.clone();
        let next = self.next_generation(id)?;
        let row = candidate
            .hosts
            .get_mut(id)
            .ok_or(InventoryError::StaleGeneration)?;
        row.generation = next;
        row.device_token = None;
        row.auth_status = if revoked {
            AuthStatus::Revoked
        } else {
            AuthStatus::Unknown
        };
        candidate.generations.insert(id.to_owned(), next);
        self.commit(candidate, id)
    }
    /// Copy only. Receipt permits a later desktop lane to delete its exact legacy key.
    /// Never overwrites a different native credential or infers origin-wide ownership.
    pub fn migrate_copy(&mut self, legacy: &LegacyCredential) -> Result<MigrationReceipt> {
        let (id, mut record) = pairing_record(&legacy.pairing, Epoch(1), self.loopback_http)
            .map_err(|_| InventoryError::MigrationPending)?;
        if legacy.host_id != id || self.fenced.is_some() {
            return Err(InventoryError::MigrationPending);
        }
        if let Some(existing) = self.disk.hosts.get(&id) {
            record.generation = existing.generation;
            // A legacy credential carries no device identity; compare authority fields only,
            // keeping the authenticated device id recorded by the native pairing.
            record.device_id = existing.device_id.clone();
            // Likewise the attach key recorded by an account-grant pairing.
            record.attach = existing.attach.clone();
            if existing != &record {
                return Err(InventoryError::MigrationPending);
            }
        } else {
            // A forgotten native identity must not be resurrected from old browser data.
            if self.disk.generations.contains_key(&id) {
                return Err(InventoryError::MigrationPending);
            }
            self.pair(&legacy.pairing)
                .map_err(|_| InventoryError::MigrationPending)?;
        }
        let verified =
            load(&self.path, self.loopback_http).map_err(|_| InventoryError::MigrationPending)?;
        if verified != self.disk {
            self.fence("the inventory file changed during a legacy migration");
            return Err(InventoryError::MigrationPending);
        }
        Ok(MigrationReceipt {
            host_id: id.clone(),
            generation: self.disk.hosts[&id].generation,
        })
    }
}

#[cfg(test)]
mod publish_origins_perf_tests {
    use super::*;

    #[test]
    fn republishing_identical_origins_skips_disk_and_preserves_live_leases() {
        let root = tempfile::Builder::new()
            .prefix("perf-inventory-")
            .tempdir()
            .unwrap();
        let mut store = Inventory::open(root.path()).unwrap();
        let pairing = Pairing {
            relay_origin: "https://relay.example".into(),
            machine_id: "machine-idempotent".into(),
            display_label: "Machine idempotent".into(),
            grant_scope: GrantScope::Machine,
            device_token: "fixture-token-idempotent".into(),
        };
        let saved = store.pair(&pairing).unwrap();
        store
            .set_online(&saved.host_id, saved.generation, true)
            .unwrap();
        let origins = vec![
            PublishedOrigin {
                kind: PublishedOriginKind::Tailscale,
                origin: "https://100.64.0.9:43821".into(),
                observed_at: 1_000,
            },
            PublishedOrigin {
                kind: PublishedOriginKind::Lan,
                origin: "https://192.168.1.9:43821".into(),
                observed_at: 1_000,
            },
        ];
        store
            .publish_origins(&saved.host_id, saved.generation, origins.clone())
            .unwrap();
        let lease = store.capture(&saved.host_id, saved.generation).unwrap();
        let cancelled = lease.cancellation();
        let file = root.path().join(FILE_NAME);
        let before = std::fs::read(&file).unwrap();
        // Blocking the temp staging path guarantees any disk write attempt would fail and fence.
        let temp = file.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        // Same (kind, origin) with same or newer observed_at must short-circuit cleanly.
        store
            .publish_origins(&saved.host_id, saved.generation, origins)
            .unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert!(
            !*cancelled.borrow(),
            "identical publication must not cancel live lease"
        );
        assert_eq!(lease.token().unwrap(), pairing.device_token);
        assert!(
            store.list()[0].online,
            "identical publication must keep online state"
        );
        std::fs::remove_dir(&temp).unwrap();

        // A real origin change persists via write_disk without cancelling live leases.
        let updated = vec![PublishedOrigin {
            kind: PublishedOriginKind::Lan,
            origin: "https://192.168.1.10:43821".into(),
            observed_at: 2_000,
        }];
        store
            .publish_origins(&saved.host_id, saved.generation, updated.clone())
            .unwrap();
        assert!(
            !*cancelled.borrow(),
            "changed origins must not cancel live lease"
        );
        assert!(lease.token().is_ok());
        assert!(store.list()[0].online);
        drop(store);
        let reopened = Inventory::open(root.path()).unwrap();
        assert_eq!(reopened.list()[0].published_origins, updated);
        root.close().unwrap();
    }

    #[test]
    fn forget_many_commits_once_skips_stale_and_invalidates_forgotten_leases() {
        let root = tempfile::Builder::new()
            .prefix("perf-forget-many-")
            .tempdir()
            .unwrap();
        let mut store = Inventory::open(root.path()).unwrap();
        let mut views = Vec::new();
        for idx in 0..5usize {
            let saved = store
                .pair(&Pairing {
                    relay_origin: "https://relay.example".into(),
                    machine_id: format!("machine-{idx}"),
                    display_label: format!("Machine {idx}"),
                    grant_scope: GrantScope::Machine,
                    device_token: format!("token-{idx}"),
                })
                .unwrap();
            views.push(saved);
        }
        let lease_forgotten = store
            .capture(&views[0].host_id, views[0].generation)
            .unwrap();
        let lease_stale = store
            .capture(&views[2].host_id, views[2].generation)
            .unwrap();
        let lease_kept = store
            .capture(&views[4].host_id, views[4].generation)
            .unwrap();
        let c_forgotten = lease_forgotten.cancellation();
        let c_stale = lease_stale.cancellation();
        let c_kept = lease_kept.cancellation();

        // Forget 0, 1, 2 (with stale generation), 3, plus duplicate of 0.
        let targets = vec![
            (views[0].host_id.clone(), views[0].generation),
            (views[0].host_id.clone(), views[0].generation),
            (views[1].host_id.clone(), views[1].generation),
            (views[2].host_id.clone(), Epoch(views[2].generation.0 + 99)),
            (views[3].host_id.clone(), views[3].generation),
        ];
        let forgotten = store.forget_many(&targets).unwrap();
        assert_eq!(forgotten.len(), 3);
        assert_eq!(forgotten[0].0, views[0].host_id);
        assert_eq!(forgotten[1].0, views[1].host_id);
        assert_eq!(forgotten[2].0, views[3].host_id);
        assert!(*c_forgotten.borrow(), "forgotten lease must be cancelled");
        assert!(!*c_stale.borrow(), "stale-generation host must stay live");
        assert!(!*c_kept.borrow(), "untargeted host must stay live");

        // All-stale batch must be a clean no-op with zero disk writes.
        let file = root.path().join(FILE_NAME);
        let temp = file.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        let noop = store
            .forget_many(&[(views[2].host_id.clone(), Epoch(999))])
            .unwrap();
        assert!(noop.is_empty());
        std::fs::remove_dir(&temp).unwrap();

        drop(store);
        let reopened = Inventory::open(root.path()).unwrap();
        let remaining: Vec<String> = reopened.list().into_iter().map(|row| row.host_id).collect();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.contains(&views[2].host_id));
        assert!(remaining.contains(&views[4].host_id));
        root.close().unwrap();
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_inventory_forget_many_100_hosts() {
        let root = tempfile::Builder::new()
            .prefix("bench-forget-many-")
            .tempdir()
            .unwrap();
        let mut store = Inventory::open(root.path()).unwrap();
        let mut targets = Vec::with_capacity(100);
        for idx in 0..100usize {
            let saved = store
                .pair(&Pairing {
                    relay_origin: "https://relay.example".into(),
                    machine_id: format!("bench-machine-{idx:03}"),
                    display_label: format!("Bench {idx:03}"),
                    grant_scope: GrantScope::Machine,
                    device_token: format!("bench-token-{idx:03}"),
                })
                .unwrap();
            targets.push((saved.host_id, saved.generation));
        }
        let started = std::time::Instant::now();
        let forgotten = store.forget_many(&targets).unwrap();
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(forgotten.len(), 100);
        assert!(store.list().is_empty());
        println!("10WH_BENCH inventory::forget_many hosts=100 elapsed_ms={elapsed_ms:.3}");
        root.close().unwrap();
    }
}
