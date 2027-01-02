//! `AttachPath::SshForward`: reaches a paired host's `ferryx --daemon` loopback gateway over a
//! single `ssh -W 127.0.0.1:<port>` stream so Direct, SSH, and Relay all talk to the same remote
//! daemon and compete on end-to-end handshake speed.
//!
//! Candidate SSH hosts are never trusted by hostname alone: the Noise IK handshake inside
//! `paired_host::attach` cryptographically binds `machine_id` and `machine_attach_public_key`,
//! and only a verified win records the `ssh_host_id <-> machine_id` link.

use super::client::ClientError;
use super::inventory::{
    AuthStatus, HostAttach, HostView, InventoryError, Pairing, PublishedOrigin,
};
use super::path_select::{AttachPath, CandidatePath};
use super::secure_http::{HttpResponse, SecureHttpSession, ESTABLISH_TIMEOUT};
use super::service::{read_capabilities, read_exchange, PairedHostService, Secret, ServiceError};
use ferryx_foundation::ipc_error::IpcError;
use ferryx_ssh::runtime::RemoteExecutor;
use ferryx_ssh::{SshAuthMethod, SshHost};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};
#[cfg(any(test, feature = "test-support"))]
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::process::Command;

pub const SSH_FORWARD_PROBE_BUDGET: Duration = Duration::from_secs(4);
const MAX_SSH_CANDIDATES: usize = 2;
/// Maximum concurrent `ssh -W` forward streams per host+port so a burst of attach retries
/// cannot saturate SSH masters or spawn unbounded `ssh` subprocesses.
const MAX_CONCURRENT_SSH_FORWARDS_PER_HOST: usize = 16;
const SSH_FORWARD_PERMIT_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ForwardKey {
    host_id: String,
    target: String,
    port: Option<u16>,
    identity_file: Option<String>,
    jump_host: Option<String>,
    remote_port: u16,
}

impl ForwardKey {
    fn of(host: &SshHost, remote_port: u16) -> Self {
        Self {
            host_id: host.id.clone(),
            target: host.target(),
            port: host.port,
            identity_file: host.identity_file.clone(),
            jump_host: host.jump_host.clone(),
            remote_port,
        }
    }
}

struct ForwardHandle {
    origin: String,
    accept_task: tokio::task::AbortHandle,
}

impl Drop for ForwardHandle {
    /// A forward that is no longer recorded must stop listening: an `AbortHandle` alone does
    /// not abort on drop, and a stray loopback listener would keep spawning `ssh -W` with the
    /// user's key for any local process that connects.
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

/// `ssh_hosts.json` as last read, keyed by its mtime so a host saved by the app or `ferryx-cli`
/// after the first read is picked up.
struct HostsCache {
    modified: Option<SystemTime>,
    hosts: Vec<SshHost>,
}

#[derive(Default)]
struct SshLinkState {
    cached_hosts: Option<HostsCache>,
    machine_to_ssh: HashMap<String, String>,
    ssh_to_machine: HashMap<String, String>,
    origin_to_ssh: HashMap<String, String>,
    /// Gateway port each linked machine's probe reported, by machine id.
    linked_gateway_ports: HashMap<String, u16>,
    forwards: HashMap<ForwardKey, ForwardHandle>,
}

static STATE: LazyLock<Mutex<SshLinkState>> = LazyLock::new(|| Mutex::new(SshLinkState::default()));

/// One link at a time per machine id. A project just added is linked by its first shell and by its
/// shared layout together; two first pairings would each refuse or replace the other's record.
static LINK_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

impl SshLinkState {
    /// Records that `ssh_host_id` reaches `machine_id`, replacing either side's previous pair so
    /// the reverse maps never keep a link that a newer verified handshake superseded.
    fn link(&mut self, ssh_host_id: &str, machine_id: &str) {
        if let Some(old_ssh) = self.machine_to_ssh.remove(machine_id) {
            if self.ssh_to_machine.get(&old_ssh).map(String::as_str) == Some(machine_id) {
                self.ssh_to_machine.remove(&old_ssh);
            }
        }
        if let Some(old_machine) = self.ssh_to_machine.remove(ssh_host_id) {
            if self.machine_to_ssh.get(&old_machine).map(String::as_str) == Some(ssh_host_id) {
                self.machine_to_ssh.remove(&old_machine);
            }
        }
        self.machine_to_ssh
            .insert(machine_id.to_owned(), ssh_host_id.to_owned());
        self.ssh_to_machine
            .insert(ssh_host_id.to_owned(), machine_id.to_owned());
    }

    /// Drops the forwards an edit or removal of a saved SSH host made stale: one whose host now
    /// has other connection settings or is disabled, and one whose host was in `previous` but is
    /// gone from `hosts`. A forward for a host no list has named (a probed host being linked) is
    /// left alone.
    fn retain_current_forwards(&mut self, previous: Option<&[SshHost]>, hosts: &[SshHost]) {
        let was_listed = |id: &str| previous.is_some_and(|list| list.iter().any(|h| h.id == id));
        let stale: Vec<ForwardKey> = self
            .forwards
            .keys()
            .filter(|key| match hosts.iter().find(|h| h.id == key.host_id) {
                Some(host) => {
                    host.disabled.unwrap_or(false) || ForwardKey::of(host, key.remote_port) != **key
                }
                None => was_listed(key.host_id.as_str()),
            })
            .cloned()
            .collect();
        for key in stale {
            if let Some(handle) = self.forwards.remove(&key) {
                self.origin_to_ssh.remove(&handle.origin);
            }
        }
    }

    /// Forgets the forward at `origin` once its accept loop has ended, unless a newer forward
    /// already replaced it under `key`.
    fn forget_forward(&mut self, key: &ForwardKey, origin: &str) {
        if self.forwards.get(key).is_some_and(|h| h.origin == origin) {
            self.forwards.remove(key);
        }
        self.origin_to_ssh.remove(origin);
    }
}

pub fn ssh_forward_enabled() -> bool {
    !matches!(
        std::env::var("FERRYX_SSH_FORWARD").as_deref(),
        Ok("0" | "false" | "FALSE")
    )
}

pub fn record_verified_link(ssh_host_id: &str, machine_id: &str) {
    STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .link(ssh_host_id, machine_id);
}

/// Remembers the gateway port the probe read for a machine this SSH link proved, so later
/// operations forward to that port. A loopback-only gateway publishes no origin to take it from.
fn record_linked_gateway_port(machine_id: &str, port: u16) {
    STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .linked_gateway_ports
        .insert(machine_id.to_owned(), port);
}

/// The remote port an SSH forward to `machine_id` targets: the port its probe reported when this
/// process linked it, else the one its published origins carry, else the default.
pub fn forward_gateway_port(machine_id: &str, published_origins: &[PublishedOrigin]) -> u16 {
    let linked = STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .linked_gateway_ports
        .get(machine_id)
        .copied();
    linked.unwrap_or_else(|| remote_gateway_port(published_origins))
}

pub fn record_verified_origin(origin: &str, machine_id: &str) {
    let (ssh_host_id, cached_host) = {
        let state = STATE.lock().unwrap_or_else(|p| p.into_inner());
        let ssh_host_id = state.origin_to_ssh.get(origin).cloned();
        let cached_host = ssh_host_id.as_ref().and_then(|id| {
            state
                .cached_hosts
                .as_ref()
                .and_then(|cache| cache.hosts.iter().find(|h| &h.id == id).cloned())
        });
        (ssh_host_id, cached_host)
    };
    if let Some(ssh_host_id) = ssh_host_id {
        record_verified_link(&ssh_host_id, machine_id);
        #[cfg(not(any(test, feature = "test-support")))]
        if let Some(host) = cached_host {
            crate::daemon_route::trigger_helper_drain(&host);
        }
        #[cfg(any(test, feature = "test-support"))]
        let _ = cached_host;
    }
}

pub fn verified_ssh_host_id(machine_id: &str) -> Option<String> {
    STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .machine_to_ssh
        .get(machine_id)
        .cloned()
}

/// The SSH host a verified handshake proved reaches `machine_id`, when it should replace the
/// `stored` link: none is stored, or the stored one names an SSH host that no longer exists.
/// A stored link to a saved host is never replaced.
pub async fn verified_link_to_adopt(machine_id: &str, stored: Option<&str>) -> Option<String> {
    let verified = verified_ssh_host_id(machine_id)?;
    match stored {
        Some(stored) if stored == verified => None,
        Some(stored) if is_saved_ssh_host(stored).await => None,
        _ => Some(verified),
    }
}

async fn is_saved_ssh_host(ssh_host_id: &str) -> bool {
    load_hosts_snapshot()
        .await
        .iter()
        .any(|host| host.id == ssh_host_id)
}

pub fn verified_machine_id(ssh_host_id: &str) -> Option<String> {
    STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .ssh_to_machine
        .get(ssh_host_id)
        .cloned()
}

pub fn normalize_machine_token(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if let Some(prefix) = trimmed.strip_suffix(".local") {
        return prefix.to_owned();
    }
    if let Some((head, tail)) = trimmed.split_once('.') {
        if tail.ends_with(".ts.net") || tail == "ts.net" {
            return head.to_owned();
        }
    }
    trimmed
}

fn canonical_machine_slug(raw: &str) -> String {
    let token = normalize_machine_token(raw);
    let mut slug = String::with_capacity(token.len());
    let mut prev_dash = false;
    for ch in token.chars() {
        if matches!(ch, '\'' | '\u{2019}') {
            continue;
        }
        if ch.is_whitespace() || matches!(ch, '_' | '-') {
            if !prev_dash && !slug.is_empty() {
                slug.push('-');
                prev_dash = true;
            }
        } else {
            slug.push(ch);
            prev_dash = false;
        }
    }
    slug.trim_matches('-').to_owned()
}

/// True when two machine display names/hostnames refer to the same host, tolerating spaces vs
/// hyphens, apostrophes, and possessive leading owner tokens (`Indo MacBook Air` vs
/// `indos-macbook-air.taila0cef2.ts.net`).
pub fn machine_names_match(left: &str, right: &str) -> bool {
    let l_tok = normalize_machine_token(left);
    let r_tok = normalize_machine_token(right);
    if l_tok.is_empty() || r_tok.is_empty() {
        return false;
    }
    if l_tok == r_tok {
        return true;
    }
    let l_slug = canonical_machine_slug(left);
    let r_slug = canonical_machine_slug(right);
    if l_slug.is_empty() || r_slug.is_empty() {
        return false;
    }
    if l_slug == r_slug {
        return true;
    }
    if let (Some((l_head, l_rest)), Some((r_head, r_rest))) =
        (l_slug.split_once('-'), r_slug.split_once('-'))
    {
        if l_rest == r_rest
            && !l_head.is_empty()
            && !r_head.is_empty()
            && (l_head.strip_suffix('s') == Some(r_head)
                || r_head.strip_suffix('s') == Some(l_head))
        {
            return true;
        }
    }
    false
}

fn origin_host_and_port(origin: &str) -> Option<(String, Option<u16>)> {
    let url = reqwest::Url::parse(origin).ok()?;
    Some((normalize_ssh_hostname(url.host_str()?), url.port()))
}

pub fn remote_gateway_port(published_origins: &[PublishedOrigin]) -> u16 {
    published_origins
        .iter()
        .find_map(|o| origin_host_and_port(&o.origin).and_then(|(_, port)| port))
        .unwrap_or(ferryx_remote_core::state::REMOTE_GATEWAY_PORT)
}

fn normalize_ssh_hostname(raw: &str) -> String {
    let stripped = raw.trim().trim_matches(['[', ']']);
    if let Ok(ip) = stripped.parse::<std::net::IpAddr>() {
        ip.to_string()
    } else {
        stripped.to_ascii_lowercase()
    }
}

pub fn match_ssh_hosts(
    hosts: &[SshHost],
    verified_id: Option<&str>,
    explicit_ssh_host_id: Option<&str>,
    display_label: &str,
    published_origins: &[PublishedOrigin],
) -> Vec<SshHost> {
    // `ssh -W` runs with `BatchMode=yes` (and `ferryx_ssh::master` refuses password hosts), so
    // password-only entries can never authenticate here and must not displace usable candidates.
    let enabled: Vec<&SshHost> = hosts
        .iter()
        .filter(|h| {
            !h.disabled.unwrap_or(false)
                && !h.hostname.trim().is_empty()
                && h.auth_method != SshAuthMethod::Password
        })
        .collect();
    if enabled.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |host: &SshHost| {
        if out.len() < MAX_SSH_CANDIDATES && seen.insert(host.id.clone()) {
            out.push(host.clone());
        }
    };

    if let Some(id) = explicit_ssh_host_id {
        if let Some(host) = enabled.iter().find(|h| h.id == id) {
            push(host);
        }
    }
    if let Some(id) = verified_id {
        if let Some(host) = enabled.iter().find(|h| h.id == id) {
            push(host);
        }
    }

    let published_hosts: HashSet<String> = published_origins
        .iter()
        .filter_map(|o| origin_host_and_port(&o.origin).map(|(h, _)| h))
        .collect();
    if !published_hosts.is_empty() {
        let mut by_origin: Vec<&SshHost> = enabled
            .iter()
            .copied()
            .filter(|h| published_hosts.contains(&normalize_ssh_hostname(&h.hostname)))
            .collect();
        by_origin.sort_by_key(|h| usize::from(h.username.is_none()));
        for host in by_origin {
            push(host);
        }
    }

    if !normalize_machine_token(display_label).is_empty() {
        let mut matched_ips = HashSet::new();
        let mut direct_label_matches = Vec::new();
        for host in &enabled {
            if machine_names_match(display_label, &host.label)
                || machine_names_match(display_label, &host.hostname)
            {
                matched_ips.insert(normalize_ssh_hostname(&host.hostname));
                direct_label_matches.push(*host);
            }
        }
        let mut siblings: Vec<&SshHost> = enabled
            .iter()
            .copied()
            .filter(|h| matched_ips.contains(&normalize_ssh_hostname(&h.hostname)))
            .collect();
        siblings.sort_by_key(|h| {
            (
                usize::from(h.username.is_none()),
                usize::from(h.id.starts_with("tailscale:")),
            )
        });
        for host in siblings.into_iter().chain(direct_label_matches) {
            push(host);
        }
    }

    out
}

pub fn forward_args(host: &SshHost, remote_port: u16) -> Vec<String> {
    forward_args_reusing(host, remote_port, None)
}

/// Argv for one stdio forward, optionally riding the daemon's existing SSH master.
///
/// Reuse is what keeps a retried attach from becoming a redial storm: every cold -W attempt
/// repeats TCP, KEX, authentication and host-key verification, so a caller that retries twice a
/// second pins a core spawning ssh processes. Handing the client the master's control socket
/// turns those retries into channel opens on a connection that already exists. The reuse options
/// come first because OpenSSH honours the earliest -o for a given keyword.
pub fn forward_args_reusing(
    host: &SshHost,
    remote_port: u16,
    master_socket: Option<&std::path::Path>,
) -> Vec<String> {
    let mut args = match master_socket {
        Some(socket) => ferryx_ssh::master::client_reuse_args(socket),
        None => Vec::new(),
    };
    args.extend([
        "-W".to_owned(),
        format!("127.0.0.1:{remote_port}"),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "StrictHostKeyChecking=yes".to_owned(),
        "-o".to_owned(),
        "UpdateHostKeys=no".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=3".to_owned(),
        "-o".to_owned(),
        "ConnectionAttempts=1".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=2".to_owned(),
        "-o".to_owned(),
        "PermitLocalCommand=no".to_owned(),
        "-o".to_owned(),
        "ClearAllForwardings=yes".to_owned(),
    ]);
    if let Some(port) = host.port {
        args.push("-p".to_owned());
        args.push(port.to_string());
    }
    if let Some(identity) = &host.identity_file {
        if !identity.trim().is_empty() {
            args.push("-i".to_owned());
            args.push(identity.clone());
        }
    }
    if let Some(jump) = &host.jump_host {
        if !jump.trim().is_empty() {
            args.push("-J".to_owned());
            args.push(jump.clone());
        }
    }
    args.push(host.target());
    args
}

async fn load_hosts_snapshot() -> Vec<SshHost> {
    let path: PathBuf = ferryx_foundation::runtime_paths::daemon_ssh_store_path();
    ferryx_foundation::blocking::run_blocking(move || {
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if let Some(cache) = STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cached_hosts
            .as_ref()
            .filter(|cache| cache.modified == modified)
        {
            return Ok(cache.hosts.clone());
        }
        let hosts = match modified {
            None => Vec::new(),
            Some(_) => {
                let parsed = std::fs::read(&path).ok().and_then(|bytes| {
                    serde_json::from_slice::<ferryx_daemon_client::ssh::SshHostStore>(&bytes).ok()
                });
                match parsed {
                    Some(store) => store.hosts,
                    // Unreadable mid-write: keep serving the last good list and retry next time.
                    None => {
                        return Ok(STATE
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .cached_hosts
                            .as_ref()
                            .map(|cache| cache.hosts.clone())
                            .unwrap_or_default())
                    }
                }
            }
        };
        // A fresh list: forwards for hosts that were edited, disabled or deleted stop here.
        let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
        let previous = state.cached_hosts.take().map(|cache| cache.hosts);
        state.retain_current_forwards(previous.as_deref(), &hosts);
        state.cached_hosts = Some(HostsCache {
            modified,
            hosts: hosts.clone(),
        });
        Ok(hosts)
    })
    .await
    .unwrap_or_default()
}

async fn acquire_forward_permit(
    permits: &Arc<tokio::sync::Semaphore>,
    wait: Duration,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    tokio::time::timeout(wait, Arc::clone(permits).acquire_owned())
        .await
        .ok()
        .and_then(Result::ok)
}

async fn pump_stdio_forward(
    mut tcp: tokio::net::TcpStream,
    host: SshHost,
    remote_port: u16,
    permits: Arc<tokio::sync::Semaphore>,
) {
    let Some(_permit) = acquire_forward_permit(&permits, SSH_FORWARD_PERMIT_WAIT).await else {
        tracing::warn!(
            host_id = %host.id,
            remote_port,
            "dropping ssh -W forward: per-host concurrent stream cap reached"
        );
        return;
    };
    let program = ferryx_ssh::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_owned());
    // Held for the whole stream: the lease is what keeps this master counted as active, so the
    // idle reaper cannot close the socket while bytes are still flowing through it.
    let lease = ferryx_ssh::master::acquire(&host).await.ok().flatten();
    ferryx_ssh::master::note_path("ssh_forward", lease.is_some());
    let args = forward_args_reusing(&host, remote_port, lease.as_ref().map(|held| held.socket()));
    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let (Some(mut child_in), Some(mut child_out)) = (child.stdin.take(), child.stdout.take())
    else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return;
    };
    let (mut tcp_rx, mut tcp_tx) = tcp.split();
    let to_ssh = tokio::io::copy(&mut tcp_rx, &mut child_in);
    let from_ssh = tokio::io::copy(&mut child_out, &mut tcp_tx);
    let _ = tokio::select! {
        r = to_ssh => r,
        r = from_ssh => r,
    };
    let _ = child.kill().await;
    let _ = child.wait().await;
}

pub async fn ensure_forward_origin(host: &SshHost, remote_port: u16) -> Option<String> {
    let key = ForwardKey::of(host, remote_port);
    if let Some(origin) = STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .forwards
        .get(&key)
        .map(|h| h.origin.clone())
    {
        return Some(origin);
    }
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .ok()?;
    let local_addr = listener.local_addr().ok()?;
    let origin = format!("http://{local_addr}");
    let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = state.forwards.get(&key) {
        return Some(existing.origin.clone());
    }
    // Spawned under the lock, so the record below exists before the accept loop can end and
    // forget it.
    let task = ferryx_foundation::task::spawn(serve_forward(
        listener,
        host.clone(),
        remote_port,
        key.clone(),
        origin.clone(),
    ));
    state.origin_to_ssh.insert(origin.clone(), host.id.clone());
    state.forwards.insert(
        key,
        ForwardHandle {
            origin: origin.clone(),
            accept_task: task.abort_handle(),
        },
    );
    Some(origin)
}

/// Carries every connection to `origin` over its own `ssh -W` stream until the listener is
/// closed, then drops the recorded forward so the next attach rebuilds it instead of probing a
/// dead candidate.
async fn serve_forward(
    listener: TcpListener,
    host: SshHost,
    remote_port: u16,
    key: ForwardKey,
    origin: String,
) {
    let bound = &listener;
    let served = &host;
    let permits = Arc::new(tokio::sync::Semaphore::new(
        MAX_CONCURRENT_SSH_FORWARDS_PER_HOST,
    ));
    super::socket_forward::accept_until_closed(
        "ssh",
        move || async move { bound.accept().await.map(|(tcp, _)| tcp) },
        move |tcp: tokio::net::TcpStream| {
            let _ = tcp.set_nodelay(true);
            ferryx_foundation::task::spawn(pump_stdio_forward(
                tcp,
                served.clone(),
                remote_port,
                Arc::clone(&permits),
            ));
        },
    )
    .await;
    // The listener is still bound here, so no newer forward can hold this origin yet.
    STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .forget_forward(&key, &origin);
}

pub async fn candidates_for_paired(
    machine_id: &str,
    explicit_ssh_host_id: Option<&str>,
    display_label: &str,
    published_origins: &[PublishedOrigin],
    bearer: &str,
) -> Vec<CandidatePath> {
    if !ssh_forward_enabled() {
        return Vec::new();
    }
    let hosts = load_hosts_snapshot().await;
    if hosts.is_empty() {
        return Vec::new();
    }
    let verified = verified_ssh_host_id(machine_id);
    let matched = match_ssh_hosts(
        &hosts,
        verified.as_deref(),
        explicit_ssh_host_id,
        display_label,
        published_origins,
    );
    if matched.is_empty() {
        return Vec::new();
    }
    let remote_port = forward_gateway_port(machine_id, published_origins);
    let mut out = Vec::with_capacity(matched.len());
    for host in matched {
        if let Some(origin) = ensure_forward_origin(&host, remote_port).await {
            let mut candidate = CandidatePath::with_expected_machine_id(
                AttachPath::SshForward,
                origin,
                Some(bearer.to_owned()),
                Some(machine_id.to_owned()),
            );
            candidate.probe_budget = Some(SSH_FORWARD_PROBE_BUDGET);
            out.push(candidate);
        }
    }
    out
}

/// The daemon identity an SSH probe read from an unpaired host: the values the Noise IK handshake
/// over the forwarded gateway must prove before anything is recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshDaemonIdentity {
    pub machine_id: String,
    pub attach_public_key: String,
    pub gateway_port: u16,
}

/// What `ferryx-cli remote ssh-grant` prints on the target: a single-use machine-scope pairing
/// capability addressed to the attach key it read on stdin, plus who issued it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshGrant {
    pub pairing_token: Secret,
    pub machine_id: String,
    pub machine_attach_public_key: String,
    pub enrollment_epoch: String,
    pub gateway_port: u16,
}

const SSH_GRANT_DEVICE_NAME: &str = "Ferryx Desktop";
const TUNNEL_RESPONSE_LIMIT: usize = 64 * 1024;

/// One HTTP conversation with a machine's gateway through an attach that is bound to the machine
/// id and static key it was opened with. Implementations attach lazily on the first request.
#[allow(async_fn_in_trait)]
pub trait AttachTunnel {
    async fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, ClientError>;
}

/// [`AttachTunnel`] over an SSH forward origin; reattaches when the gateway closed the previous
/// connection, so every request is still answered by the proven machine.
struct ForwardTunnel {
    origin: String,
    machine_id: String,
    attach: HostAttach,
    session: Option<SecureHttpSession>,
}

impl AttachTunnel for ForwardTunnel {
    async fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, ClientError> {
        let mut session = match self.session.take() {
            Some(session) => session,
            None => {
                SecureHttpSession::establish_forward(&self.origin, &self.machine_id, &self.attach)
                    .await?
            }
        };
        // Other links to this machine wait for this one, so a host that stops answering must end it.
        let (response, reusable) = tokio::time::timeout(
            ESTABLISH_TIMEOUT,
            session.request(method, path, headers, body, TUNNEL_RESPONSE_LIMIT),
        )
        .await
        .map_err(|_| ClientError::local("TIMEOUT"))?
        .map_err(|(error, _)| error)?;
        if reusable {
            self.session = Some(session);
        }
        Ok(response)
    }
}

/// Finds `ferryx-cli` where the daemon probe looks for it and runs `remote ssh-grant` with this
/// client's attach key on stdin; the key never appears in the command line.
fn ssh_grant_command(executor: RemoteExecutor) -> String {
    use ferryx_ssh::daemon_probe::ferryx_cli_locator;
    let script = match executor {
        RemoteExecutor::Sh => format!(
            "{} exec \"$c\" remote ssh-grant",
            ferryx_cli_locator(executor, "echo 'ferryx-cli not found' >&2; exit 127")
        ),
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => format!(
            "{} [Console]::In.ReadToEnd() | & $c remote ssh-grant; exit $LASTEXITCODE",
            ferryx_cli_locator(executor, "throw 'ferryx-cli not found'")
        ),
    };
    executor.command(&script)
}

/// The connect timeout alone is up to 10 s through a jump host and a Windows shell start was
/// measured at 6.7-12.0 s, before `ferryx-cli` runs once.
fn ssh_grant_budget(executor: RemoteExecutor, jump_host: bool) -> Duration {
    let base = match executor {
        RemoteExecutor::Sh => 15,
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => 30,
    };
    Duration::from_secs(base + if jump_host { 10 } else { 0 })
}

/// Code of the link error when `remote ssh-grant` found no daemon running on the target.
pub const SSH_DAEMON_NOT_RUNNING: &str = "SSH_DAEMON_NOT_RUNNING";

/// Maps a failed `remote ssh-grant` run. Its exit code, carried in the SSH error details, says
/// whether the target's daemon is down or older than its CLI; the message text is never read.
/// The details are kept. An outdated daemon is `SSH_DAEMON_UPGRADE_REQUIRED` with the versions
/// from the grant's last stderr line; that daemon keeps running and serving its sessions.
fn ssh_grant_error(error: IpcError) -> ServiceError {
    let exit_code = error
        .details
        .as_ref()
        .filter(|details| details["stage"] == "execution")
        .and_then(|details| details["exitCode"].as_i64());
    if exit_code
        == Some(i64::from(
            ferryx_foundation::constants::SSH_GRANT_EXIT_DAEMON_OUTDATED,
        ))
    {
        if let Some((running, installed)) =
            error.details.as_ref().and_then(outdated_daemon_versions)
        {
            let message = format!(
                "The Ferryx daemon on the SSH host runs {running} but its ferryx-cli is \
                 {installed}; it upgrades when it next restarts"
            );
            let details = serde_json::json!({
                "runningVersion": running,
                "installedVersion": installed,
            });
            let code = crate::daemon_route::SSH_DAEMON_UPGRADE_REQUIRED;
            return ServiceError::new(code, message)
                .with_details(Some(details))
                .with_retryable(false);
        }
    }
    let code = if exit_code
        == Some(i64::from(
            ferryx_foundation::constants::SSH_GRANT_EXIT_NO_DAEMON,
        )) {
        SSH_DAEMON_NOT_RUNNING
    } else {
        "SSH_GRANT_FAILED"
    };
    ServiceError::new(code, error.message).with_details(error.details)
}

/// The running and installed versions from the last stderr line of an outdated-daemon grant.
fn outdated_daemon_versions(details: &serde_json::Value) -> Option<(String, String)> {
    let stderr = details["stderr"].as_str()?;
    let line = stderr.lines().rev().find(|line| !line.trim().is_empty())?;
    let parsed: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let running = parsed["runningVersion"].as_str()?;
    let installed = parsed["installedVersion"].as_str()?;
    Some((running.to_owned(), installed.to_owned()))
}

pub fn parse_ssh_grant(output: &[u8]) -> Result<SshGrant, ServiceError> {
    let malformed = || {
        ServiceError::new(
            "MALFORMED_RESPONSE",
            "Failed to parse the SSH pairing grant",
        )
        .with_retryable(false)
    };
    let text = std::str::from_utf8(output).map_err(|_| malformed())?;
    let line = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(malformed)?;
    serde_json::from_str(line.trim()).map_err(|_| malformed())
}

fn identity_mismatch() -> ServiceError {
    ServiceError::new(
        "SSH_IDENTITY_MISMATCH",
        "The SSH host answered as a different machine than its probe reported",
    )
    .with_retryable(false)
}

fn tunnel_error(error: ClientError) -> ServiceError {
    ServiceError::new(error.code, "SSH forwarded attach failed")
}

fn build_header() -> (&'static str, String) {
    (
        "X-Ferryx-Client-Build",
        super::secure_http::CLIENT_BUILD.to_owned(),
    )
}

/// Pairs the daemon behind an SSH host the desktop has not paired yet, and links the two.
///
/// The SSH login is the credential: `ferryx-cli remote ssh-grant` on the target issues a
/// single-use machine-scope pairing capability for this client's attach key. The capability is
/// redeemed only inside a Noise IK attach over the SSH forward that proves `identity`, with no
/// relay candidate, and the paired row carries the SSH link in the same inventory record.
pub async fn link_unpaired_ssh_host(
    service: &PairedHostService,
    host: &SshHost,
    identity: &SshDaemonIdentity,
) -> Result<HostView, ServiceError> {
    let executor = ferryx_ssh::runtime::detect(host)
        .await
        .map_err(|error| ServiceError::new("SSH_GRANT_FAILED", error.message))?
        .executor;
    link_unpaired_ssh_host_with(
        service,
        host,
        identity,
        executor,
        |command, input, deadline| async move {
            let plan = ferryx_ssh::direct::ssh_plan(host, command, false)?;
            ferryx_ssh::direct::bounded_output_with_stdin(&plan, deadline, input).await
        },
        |port| ensure_forward_origin(host, port),
        |origin, machine_id, attach| ForwardTunnel {
            origin: origin.to_owned(),
            machine_id: machine_id.to_owned(),
            attach: attach.clone(),
            session: None,
        },
    )
    .await
}

pub async fn link_unpaired_ssh_host_with<E, EFut, F, FFut, O, T>(
    service: &PairedHostService,
    host: &SshHost,
    identity: &SshDaemonIdentity,
    executor: RemoteExecutor,
    exec: E,
    forward: F,
    open: O,
) -> Result<HostView, ServiceError>
where
    E: FnOnce(String, Vec<u8>, Duration) -> EFut,
    EFut: std::future::Future<Output = Result<Vec<u8>, IpcError>>,
    F: Fn(u16) -> FFut,
    FFut: std::future::Future<Output = Option<String>>,
    O: Fn(&str, &str, &HostAttach) -> T,
    T: AttachTunnel,
{
    let lock = LINK_LOCKS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(identity.machine_id.clone())
        .or_default()
        .clone();
    let _held = lock.lock().await;
    // Read under the lock: a link that waited finds the pairing the one before it saved.
    let rows = service
        .rows_for_machine(identity.machine_id.clone())
        .await?;
    if let Some(view) =
        link_with_existing_lease(service, host, identity, &rows, &forward, &open).await
    {
        return Ok(view);
    }

    let client_key = ferryx_foundation::blocking::run_blocking(|| {
        Ok(super::secure_http::client_attach_public_key())
    })
    .await
    .map_err(|error| {
        ServiceError::new(error.code.to_string(), error.message).with_details(error.details)
    })?
    .map_err(|error| ServiceError::new(error.code, "client attach identity unavailable"))?;
    let mut input = client_key.into_bytes();
    input.push(b'\n');
    let output = exec(
        ssh_grant_command(executor),
        input,
        ssh_grant_budget(executor, host.jump_host.is_some()),
    )
    .await
    .map_err(ssh_grant_error)?;
    let grant = parse_ssh_grant(&output)?;
    if grant.machine_id != identity.machine_id
        || grant.machine_attach_public_key != identity.attach_public_key
        || grant.gateway_port != identity.gateway_port
    {
        return Err(identity_mismatch());
    }
    let attach = HostAttach {
        machine_attach_public_key: grant.machine_attach_public_key,
        enrollment_epoch: grant.enrollment_epoch,
    };
    if !attach.is_valid_ssh_grant() {
        return Err(InventoryError::InvalidInput.into());
    }
    // A row already saved for this machine keeps its relay origin, so this pairing and any later
    // relay pairing land on that one row instead of a second one.
    let relay_origin = rows
        .first()
        .map(|row| row.relay_origin.clone())
        .unwrap_or_else(|| ferryx_remote_core::relay_url::DEFAULT_RELAY_URL.to_owned());
    let expected_generation = service
        .generation_for(&relay_origin, &identity.machine_id)
        .await?;

    let origin = forward(identity.gateway_port).await.ok_or_else(|| {
        ServiceError::new("HOST_UNAVAILABLE", "SSH forward could not be opened")
            .with_retryable(true)
    })?;
    let mut tunnel = open(&origin, &identity.machine_id, &attach);
    let exchange_body = serde_json::to_vec(&serde_json::json!({
        "code": grant.pairing_token.0,
        "deviceName": SSH_GRANT_DEVICE_NAME,
    }))
    .map_err(|_| ServiceError::from(InventoryError::InvalidInput))?;
    let exchange = tunnel
        .request(
            "POST",
            "/api/v1/pair/exchange",
            &[
                ("Content-Type", "application/json".to_owned()),
                build_header(),
            ],
            Some(exchange_body.as_slice()),
        )
        .await
        .map_err(tunnel_error)?;
    let exchanged = read_exchange(&exchange, &identity.machine_id)?;
    let caps = tunnel
        .request(
            "GET",
            "/api/v1/capabilities",
            &[
                ("Authorization", format!("Bearer {}", exchanged.token.0)),
                build_header(),
            ],
            None,
        )
        .await
        .map_err(tunnel_error)?;
    drop(tunnel);
    let (caps, grant_scope) = read_capabilities(&caps, &identity.machine_id)?;
    let pairing = Pairing {
        relay_origin,
        machine_id: identity.machine_id.clone(),
        display_label: display_label(host),
        grant_scope,
        device_token: exchanged.token.0,
    };
    let view = service
        .pair_ssh_linked(
            pairing,
            exchanged.device.id,
            attach,
            host.id.clone(),
            expected_generation,
            caps.published_origins,
        )
        .await?;
    record_verified_link(&host.id, &identity.machine_id);
    record_linked_gateway_port(&identity.machine_id, identity.gateway_port);
    Ok(view)
}

/// Proves a paired row's stored credential over the SSH forward and links the SSH host to it.
/// `None` when there is no such row or the proof failed; the caller then asks for a fresh grant.
async fn link_with_existing_lease<F, FFut, O, T>(
    service: &PairedHostService,
    host: &SshHost,
    identity: &SshDaemonIdentity,
    rows: &[HostView],
    forward: &F,
    open: &O,
) -> Option<HostView>
where
    F: Fn(u16) -> FFut,
    FFut: std::future::Future<Output = Option<String>>,
    O: Fn(&str, &str, &HostAttach) -> T,
    T: AttachTunnel,
{
    let row = rows
        .iter()
        .find(|row| row.auth_status == AuthStatus::Paired)?;
    let (mut view, lease) = service
        .capture_operation(row.host_id.clone(), row.generation)
        .await
        .ok()?;
    let attach = lease
        .attach()
        .filter(|attach| attach.machine_attach_public_key == identity.attach_public_key)?
        .clone();
    let bearer = lease.token().ok()?.to_owned();
    let origin = forward(identity.gateway_port).await?;
    let mut tunnel = open(&origin, &identity.machine_id, &attach);
    let caps = tunnel
        .request(
            "GET",
            "/api/v1/capabilities",
            &[
                ("Authorization", format!("Bearer {bearer}")),
                build_header(),
            ],
            None,
        )
        .await;
    drop(tunnel);
    if let Err(error) = caps
        .map_err(tunnel_error)
        .and_then(|caps| read_capabilities(&caps, &identity.machine_id))
    {
        tracing::debug!(
            host_id = %view.host_id,
            code = %error.code,
            "stored credential not accepted over the SSH forward; requesting a grant"
        );
        return None;
    }
    // The row stores one SSH route. A second saved host for this machine is linked beside it
    // without replacing it.
    let keeps_stored_link = match view.ssh_host_id.as_deref() {
        Some(stored) if stored != host.id => is_saved_ssh_host(stored).await,
        _ => false,
    };
    if keeps_stored_link {
        service
            .link_ssh_alias(view.host_id.clone(), view.generation, host.id.clone())
            .await
            .ok()?;
    } else {
        service
            .adopt_verified_ssh_link(view.host_id.clone(), view.generation, host.id.clone())
            .await
            .ok()?;
    }
    record_verified_link(&host.id, &identity.machine_id);
    record_linked_gateway_port(&identity.machine_id, identity.gateway_port);
    view.ssh_host_id = Some(host.id.clone());
    Some(view)
}

fn display_label(host: &SshHost) -> String {
    let label = host.label.trim();
    if label.is_empty() {
        host.hostname.trim().to_owned()
    } else {
        label.to_owned()
    }
}

#[cfg(any(test, feature = "test-support"))]
pub async fn spawn_test_forward<C, F, Fut>(connector: F) -> (String, tokio::task::AbortHandle)
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::io::Result<C>> + Send + 'static,
{
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let connector = Arc::new(connector);
    let handle = ferryx_foundation::task::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let connector = Arc::clone(&connector);
            ferryx_foundation::task::spawn(async move {
                if let Ok(mut remote) = connector().await {
                    let _ = tokio::io::copy_bidirectional(&mut tcp, &mut remote).await;
                }
            });
        }
    });
    (origin, handle.abort_handle())
}

#[cfg(test)]
#[path = "ssh_forward_tests.rs"]
mod tests;
