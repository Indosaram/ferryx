//! Built-in SSHv2 server (`ssh_v1`) served over the authenticated remote gateway.
//!
//! `GET /api/v1/tunnel/ssh` upgrades over the paired E2E Noise tunnel (or direct adapter),
//! authorizes `Machine` + `Control` + active revocation exactly like `/api/v1/tunnel/tcp`, and
//! then runs a russh server on the WebSocket byte stream. No TCP port is bound and no OS `sshd`
//! is involved, so standard OpenSSH clients reach every paired host through
//! `ferryx-cli ssh-proxy` as their `ProxyCommand`.
//!
//! The stream is already bound to a paired device with machine control, so SSH authentication
//! needs no `authorized_keys`: `none` and `publickey` succeed for the account the daemon runs
//! as (or the reserved [`RESERVED_SSH_USER`]) and every other user name is refused.
//!
//! Supported channels: interactive shells and `exec` (on a PTY when one was requested, on pipes
//! otherwise), the `sftp` subsystem, `direct-tcpip` (`ssh -L`) and `tcpip-forward` (`ssh -R`,
//! loopback only).

use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::WebSocketUpgrade;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use russh::keys::ssh_key::{private::Ed25519Keypair, LineEnding};
use russh::keys::PrivateKey;
use russh::server::{Auth, ChannelOpenHandle, Msg, PublicKeyOffer, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, ChannelMsg, ChannelOpenFailure, MethodKind, MethodSet};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, Status,
    StatusCode as SftpStatus, Version,
};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

pub use ferryx_daemon_client::remote::ssh_server::{SSH_CAPABILITY, SSH_TARGET};
use ferryx_remote_core::auth::{DeviceAccessScope, DeviceInfo, DevicePermission};

/// File name of the persistent host key inside the remote data directory.
pub const SSH_HOST_KEY_FILE: &str = "ssh_host_ed25519";
/// The user name every paired client may always log in as; it maps to the daemon's account.
pub const RESERVED_SSH_USER: &str = "ferryx";

/// How long PTY output is still forwarded after the shell exited. Background jobs that keep the
/// terminal open must not hold the session forever.
const PTY_DRAIN_GRACE: Duration = Duration::from_secs(2);
const PTY_READ_CHUNK: usize = 32 * 1024;
const SFTP_READ_MAX: u32 = 256 * 1024;
const SFTP_READDIR_BATCH: usize = 128;
const SFTP_PIPE_BYTES: usize = 512 * 1024;
/// Buffer size for piped exec and TCP-forward copies (matches typical OS pipe buffers).
const IO_COPY_BUF_BYTES: usize = 64 * 1024;
/// Buffer size for SFTP outbound copies so a full `SFTP_READ_MAX` read isn't sliced into 8 KiB frames.
const SFTP_COPY_BUF_BYTES: usize = SFTP_READ_MAX as usize;
const DIRECT_TCPIP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Gateway authentication and revocation seam consumed by the built-in SSHv2 WebSocket route.
#[async_trait::async_trait]
pub trait SshGatewayContext: Send + Sync {
    async fn machine_socket_device(
        &self,
        headers: &HeaderMap,
        ticket: Option<&str>,
        token: Option<&str>,
        target: &str,
    ) -> Result<DeviceInfo, (StatusCode, String)>;
    fn device_revocation(
        &self,
        device_id: &str,
    ) -> Result<tokio::sync::watch::Receiver<bool>, (StatusCode, String)>;
}

#[derive(Debug, Deserialize)]
pub struct SshSocketQuery {
    #[serde(default)]
    pub ticket: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
}

pub async fn ws_ssh_handler_with_context(
    ws: WebSocketUpgrade,
    ctx: Arc<dyn SshGatewayContext>,
    headers: HeaderMap,
    query: SshSocketQuery,
) -> Result<Response, (StatusCode, String)> {
    let device = ctx
        .machine_socket_device(
            &headers,
            query.ticket.as_deref(),
            query.token.as_deref(),
            SSH_TARGET,
        )
        .await?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err((StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED".into()));
    }
    let mut revocation = ctx.device_revocation(&device.id)?;
    let config = server_config()
        .await
        .map_err(|message| (StatusCode::SERVICE_UNAVAILABLE, message))?;

    Ok(ws.on_upgrade(move |socket| async move {
        let stream = ferryx_remote_core::axum_ws::AxumWebSocketStream::new(socket);
        let session = match russh::server::start_stream(config, stream, SshSession::new()).await {
            Ok((_handle, session)) => session,
            Err(error) => {
                tracing::debug!(%error, "ssh_v1 handshake failed");
                return;
            }
        };
        // Dropping the session future ends the SSH session, so a revoked device loses it at once.
        tokio::select! {
            biased;
            _ = revocation.wait_for(|revoked| *revoked) => {},
            result = session => {
                if let Err(error) = result {
                    tracing::debug!(%error, "ssh_v1 session ended with an error");
                }
            },
        }
    }))
}

static SERVER_CONFIG: tokio::sync::OnceCell<Arc<russh::server::Config>> =
    tokio::sync::OnceCell::const_new();

async fn server_config() -> Result<Arc<russh::server::Config>, String> {
    SERVER_CONFIG
        .get_or_try_init(|| async {
            let key = ferryx_foundation::blocking::run_blocking(|| {
                let path = host_key_path().ok_or_else(|| {
                    ferryx_foundation::ipc_error::IpcError::internal(
                        "no per-user data directory for the SSH host key",
                    )
                })?;
                load_or_create_host_key(&path)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
            .map_err(|error| error.to_string())?;
            Ok(Arc::new(build_config(key)))
        })
        .await
        .cloned()
}

fn build_config(key: PrivateKey) -> russh::server::Config {
    russh::server::Config {
        server_id: russh::SshId::Standard(
            format!("SSH-2.0-Ferryx_{}", env!("CARGO_PKG_VERSION")).into(),
        ),
        methods: MethodSet::from(&[MethodKind::None, MethodKind::PublicKey][..]),
        auth_rejection_time: Duration::from_millis(250),
        auth_rejection_time_initial: Some(Duration::ZERO),
        keys: vec![key],
        // Idle interactive shells are legitimate; liveness is the client's ServerAliveInterval
        // and the server keepalive below.
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 4,
        ..Default::default()
    }
}

/// `<Ferryx data dir>/remote/ssh_host_ed25519`, beside the gateway's other remote state.
pub fn host_key_path() -> Option<PathBuf> {
    ferryx_remote_core::state::remote_data_dir().map(|dir| dir.join(SSH_HOST_KEY_FILE))
}

/// Loads the persistent ed25519 host key, creating it (mode 0600) on first use. Two daemons that
/// race on the first start both end up with the key that won the exclusive link.
pub fn load_or_create_host_key(path: &Path) -> Result<PrivateKey, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            tighten_key_permissions(path)?;
            return PrivateKey::from_openssh(text.as_bytes())
                .map_err(|error| format!("invalid SSH host key {}: {error}", path.display()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot read SSH host key {}: {error}",
                path.display()
            ))
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("SSH host key path {} has no parent", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    let seed: [u8; 32] = rand::random();
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
    let pem = key
        .to_openssh(LineEnding::LF)
        .map_err(|error| format!("cannot encode SSH host key: {error}"))?;
    let mut temp = tempfile::Builder::new()
        .prefix(".ssh_host_ed25519.")
        .tempfile_in(parent)
        .map_err(|error| format!("cannot create SSH host key: {error}"))?;
    {
        use std::io::Write;
        temp.write_all(pem.as_bytes())
            .and_then(|()| temp.as_file().sync_all())
            .map_err(|error| format!("cannot write SSH host key: {error}"))?;
    }
    // NamedTempFile is created 0600 on unix; persist_noclobber never replaces a key another
    // daemon wrote first.
    match temp.persist_noclobber(path) {
        Ok(_) => Ok(key),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read SSH host key {}: {error}", path.display()))?;
            PrivateKey::from_openssh(text.as_bytes())
                .map_err(|error| format!("invalid SSH host key {}: {error}", path.display()))
        }
        Err(error) => Err(format!("cannot store SSH host key: {}", error.error)),
    }
}

fn tighten_key_permissions(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(|error| format!("cannot stat SSH host key: {error}"))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("cannot restrict SSH host key: {error}"))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub use ferryx_remote_core::ssh_account::Account;

/// Whether an SSH user name may log in: the reserved [`RESERVED_SSH_USER`], or the daemon's own
/// account compared case-insensitively (a Windows `DOMAIN\user` matches on its user part).
pub fn ssh_user_allowed(requested: &str, account_name: Option<&str>) -> bool {
    let requested = requested.trim();
    if requested.is_empty() {
        return false;
    }
    if requested.eq_ignore_ascii_case(RESERVED_SSH_USER) {
        return true;
    }
    let Some(account) = account_name.map(str::trim).filter(|name| !name.is_empty()) else {
        return false;
    };
    let tail = |name: &str| name.rsplit('\\').next().unwrap_or(name).to_owned();
    requested.eq_ignore_ascii_case(account) || tail(requested).eq_ignore_ascii_case(&tail(account))
}

#[derive(Default)]
struct ChannelSetup {
    pty: Option<PtyRequest>,
    env: Vec<(String, String)>,
}

struct PtyRequest {
    term: String,
    size: portable_pty::PtySize,
}

type SharedMaster = Arc<Mutex<Box<dyn portable_pty::MasterPty + Send>>>;

struct SshSession {
    account: Account,
    channels: HashMap<ChannelId, Channel<Msg>>,
    setups: HashMap<ChannelId, ChannelSetup>,
    ptys: HashMap<ChannelId, SharedMaster>,
    remote_forwards: HashMap<(String, u32), tokio::task::AbortHandle>,
}

impl SshSession {
    fn new() -> Self {
        Self {
            account: Account::current(),
            channels: HashMap::new(),
            setups: HashMap::new(),
            ptys: HashMap::new(),
            remote_forwards: HashMap::new(),
        }
    }

    fn allows(&self, user: &str) -> bool {
        let allowed = ssh_user_allowed(user, self.account.name.as_deref());
        if !allowed {
            tracing::info!(user, "ssh_v1 refused a user other than the daemon account");
        }
        allowed
    }

    fn refusal() -> Auth {
        Auth::Reject {
            proceed_with_methods: Some(MethodSet::from(&[MethodKind::PublicKey][..])),
            partial_success: false,
        }
    }

    fn take_channel(&mut self, id: ChannelId) -> Option<(Channel<Msg>, ChannelSetup)> {
        let channel = self.channels.remove(&id)?;
        Some((channel, self.setups.remove(&id).unwrap_or_default()))
    }

    /// Starts the command (`None` = the login shell) for a session channel.
    fn start_process(
        &mut self,
        id: ChannelId,
        command: Option<String>,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let Some((channel, setup)) = self.take_channel(id) else {
            return session.channel_failure(id);
        };
        let spec = ProcessSpec {
            account: self.account.clone(),
            command,
            env: setup.env,
        };
        match setup.pty {
            Some(pty) => match spawn_pty(&spec, &pty) {
                Ok((master, child)) => {
                    let master: SharedMaster = Arc::new(Mutex::new(master));
                    self.ptys.insert(id, Arc::clone(&master));
                    session.channel_success(id)?;
                    ferryx_foundation::task::spawn(drive_pty(channel, master, child));
                }
                Err(error) => {
                    tracing::warn!(%error, "ssh_v1 could not start a PTY process");
                    session.channel_failure(id)?;
                }
            },
            None => match spawn_piped(&spec) {
                Ok(child) => {
                    session.channel_success(id)?;
                    ferryx_foundation::task::spawn(drive_piped(channel, child));
                }
                Err(error) => {
                    tracing::warn!(%error, "ssh_v1 could not start a process");
                    session.channel_failure(id)?;
                }
            },
        }
        Ok(())
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        for (_, forward) in self.remote_forwards.drain() {
            forward.abort();
        }
    }
}

impl russh::server::Handler for SshSession {
    type Error = anyhow::Error;

    async fn auth_none(&mut self, user: &str) -> Result<Auth, Self::Error> {
        Ok(if self.allows(user) {
            Auth::Accept
        } else {
            Self::refusal()
        })
    }

    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        _offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(if self.allows(user) {
            Auth::Accept
        } else {
            Self::refusal()
        })
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        _key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(if self.allows(user) {
            Auth::Accept
        } else {
            Self::refusal()
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.remove(&channel);
        self.setups.remove(&channel);
        self.ptys.remove(&channel);
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        pix_width: u32,
        pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.setups.entry(channel).or_default().pty = Some(PtyRequest {
            term: term.to_owned(),
            size: pty_size(col_width, row_height, pix_width, pix_height),
        });
        session.channel_success(channel)?;
        Ok(())
    }

    async fn env_request(
        &mut self,
        channel: ChannelId,
        variable_name: &str,
        variable_value: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if variable_name.is_empty() || variable_name.contains('=') || variable_name.contains('\0') {
            session.channel_failure(channel)?;
            return Ok(());
        }
        self.setups
            .entry(channel)
            .or_default()
            .env
            .push((variable_name.to_owned(), variable_value.to_owned()));
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.start_process(channel, None, session)?;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        self.start_process(channel, Some(command), session)?;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel)?;
            return Ok(());
        }
        let Some((handle, _setup)) = self.take_channel(channel) else {
            session.channel_failure(channel)?;
            return Ok(());
        };
        session.channel_success(channel)?;
        ferryx_foundation::task::spawn(drive_sftp(handle, self.account.home.clone()));
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        pix_width: u32,
        pix_height: u32,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(master) = self.ptys.get(&channel) {
            let size = pty_size(col_width, row_height, pix_width, pix_height);
            if let Err(error) = master
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .resize(size)
            {
                tracing::debug!(%error, "ssh_v1 PTY resize failed");
            }
        }
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let target = u16::try_from(port_to_connect).ok().and_then(|port| {
            ferryx_remote_core::gateway_targets::validate_forward_target(
                Some(host_to_connect),
                port,
            )
            .ok()
        });
        let Some((host, port)) = target else {
            reply.reject(ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        };
        // Connecting can take seconds; the session keeps serving other channels meanwhile.
        ferryx_foundation::task::spawn(async move {
            let connect = tokio::net::TcpStream::connect((host.as_str(), port));
            match tokio::time::timeout(DIRECT_TCPIP_CONNECT_TIMEOUT, connect).await {
                Ok(Ok(mut tcp)) => {
                    let _ = tcp.set_nodelay(true);
                    reply.accept().await;
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional_with_sizes(
                        &mut stream,
                        &mut tcp,
                        IO_COPY_BUF_BYTES,
                        IO_COPY_BUF_BYTES,
                    )
                    .await;
                }
                _ => reply.reject(ChannelOpenFailure::ConnectFailed).await,
            }
        });
        Ok(())
    }

    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        let Ok(requested) = u16::try_from(*port) else {
            return Ok(false);
        };
        // Like OpenSSH's default `GatewayPorts no`: a remote forward only ever listens on loopback.
        let ip = remote_forward_bind_ip(address);
        let listener = match tokio::net::TcpListener::bind((ip, requested)).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::debug!(%error, address, port = *port, "ssh_v1 remote forward bind failed");
                return Ok(false);
            }
        };
        let bound = listener
            .local_addr()
            .map(|addr| u32::from(addr.port()))
            .unwrap_or(*port);
        *port = bound;
        let handle = session.handle();
        let forward_address = address.to_owned();
        let task = ferryx_foundation::task::spawn(async move {
            loop {
                let Ok((mut tcp, peer)) = listener.accept().await else {
                    break;
                };
                let handle = handle.clone();
                let forward_address = forward_address.clone();
                ferryx_foundation::task::spawn(async move {
                    let Ok(channel) = handle
                        .channel_open_forwarded_tcpip(
                            forward_address,
                            bound,
                            peer.ip().to_string(),
                            u32::from(peer.port()),
                        )
                        .await
                    else {
                        return;
                    };
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional_with_sizes(
                        &mut stream,
                        &mut tcp,
                        IO_COPY_BUF_BYTES,
                        IO_COPY_BUF_BYTES,
                    )
                    .await;
                });
            }
        });
        if let Some(previous) = self
            .remote_forwards
            .insert((address.to_owned(), bound), task.abort_handle())
        {
            previous.abort();
        }
        Ok(true)
    }

    async fn cancel_tcpip_forward(
        &mut self,
        address: &str,
        port: u32,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        Ok(
            match self.remote_forwards.remove(&(address.to_owned(), port)) {
                Some(task) => {
                    task.abort();
                    true
                }
                None => false,
            },
        )
    }
}

fn remote_forward_bind_ip(address: &str) -> std::net::IpAddr {
    let address = address.trim().trim_start_matches('[').trim_end_matches(']');
    if address == "::1" || address == "::" {
        std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
    } else {
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    }
}

fn pty_size(cols: u32, rows: u32, pix_width: u32, pix_height: u32) -> portable_pty::PtySize {
    let clamp = |value: u32, fallback: u16| match u16::try_from(value) {
        Ok(0) | Err(_) => fallback,
        Ok(value) => value,
    };
    portable_pty::PtySize {
        rows: clamp(rows, 24),
        cols: clamp(cols, 80),
        pixel_width: u16::try_from(pix_width).unwrap_or(0),
        pixel_height: u16::try_from(pix_height).unwrap_or(0),
    }
}

struct ProcessSpec {
    account: Account,
    /// `None` runs the account's login shell.
    command: Option<String>,
    env: Vec<(String, String)>,
}

impl ProcessSpec {
    /// Program and arguments, the way `sshd` runs them: `$SHELL -c <command>` for a command and a
    /// login shell otherwise. Windows uses `cmd.exe /c` for commands, like Windows OpenSSH.
    fn argv(&self) -> (String, Vec<String>) {
        #[cfg(windows)]
        {
            match &self.command {
                Some(command) => (
                    "cmd.exe".into(),
                    vec!["/d".into(), "/c".into(), command.clone()],
                ),
                None => {
                    let builder = ferryx_terminal::shell::resolve_shell_command(None);
                    let argv: Vec<String> = builder
                        .get_argv()
                        .iter()
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect();
                    let mut argv = argv.into_iter();
                    let program = argv.next().unwrap_or_else(|| "powershell.exe".into());
                    (program, argv.collect())
                }
            }
        }
        #[cfg(not(windows))]
        {
            let shell = self
                .account
                .shell
                .clone()
                .filter(|shell| Path::new(shell).is_absolute())
                .unwrap_or_else(|| {
                    if cfg!(target_os = "macos") {
                        "/bin/zsh".into()
                    } else {
                        "/bin/sh".into()
                    }
                });
            match &self.command {
                Some(command) => (shell, vec!["-c".into(), command.clone()]),
                None => (shell, vec!["-l".into()]),
            }
        }
    }

    fn base_env(&self) -> Vec<(String, String)> {
        let mut env = Vec::new();
        #[cfg(not(windows))]
        {
            env.push((
                "HOME".into(),
                self.account.home.to_string_lossy().into_owned(),
            ));
            if let Some(name) = &self.account.name {
                env.push(("USER".into(), name.clone()));
                env.push(("LOGNAME".into(), name.clone()));
            }
            env.push(("SHELL".into(), self.argv().0));
        }
        env.push(("SSH_CONNECTION".into(), "127.0.0.1 0 127.0.0.1 0".into()));
        env
    }
}

fn spawn_pty(
    spec: &ProcessSpec,
    request: &PtyRequest,
) -> Result<
    (
        Box<dyn portable_pty::MasterPty + Send>,
        Box<dyn portable_pty::Child + Send + Sync>,
    ),
    String,
> {
    let pair = portable_pty::native_pty_system()
        .openpty(request.size)
        .map_err(|error| format!("openpty failed: {error}"))?;
    let (program, args) = spec.argv();
    let mut command = portable_pty::CommandBuilder::new(program);
    command.args(&args);
    command.cwd(&spec.account.home);
    for (key, value) in spec.base_env().into_iter().chain(spec.env.iter().cloned()) {
        command.env(key, value);
    }
    let term = if request.term.is_empty() {
        "xterm-256color"
    } else {
        request.term.as_str()
    };
    command.env("TERM", term);
    let child = pair
        .slave
        .spawn_command(command)
        .map_err(|error| format!("spawn failed: {error}"))?;
    drop(pair.slave);
    Ok((pair.master, child))
}

fn spawn_piped(spec: &ProcessSpec) -> std::io::Result<tokio::process::Child> {
    let (program, args) = spec.argv();
    let mut command = tokio::process::Command::new(program);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .args(&args)
        .current_dir(&spec.account.home)
        .envs(spec.base_env())
        .envs(spec.env.iter().cloned())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command.spawn()
}

fn exit_code(status: &std::process::ExitStatus) -> u32 {
    if let Some(code) = status.code() {
        return code as u32;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal as u32;
        }
    }
    255
}

/// Runs a process on pipes: stdin gets channel data until the client's EOF, stdout and stderr
/// are drained completely before the exit status, EOF and close are sent.
async fn drive_piped(channel: Channel<Msg>, mut child: tokio::process::Child) {
    let (mut reader, writer) = channel.split();
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let input = async {
        while let Some(message) = reader.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    if let Some(pipe) = stdin.as_mut() {
                        if pipe.write_all(&data).await.is_err() {
                            stdin = None;
                        }
                    }
                }
                ChannelMsg::Eof => {
                    if let Some(mut pipe) = stdin.take() {
                        let _ = pipe.shutdown().await;
                    }
                }
                _ => {}
            }
        }
    };
    let finished = async {
        let out = async {
            if let Some(pipe) = stdout {
                let mut pipe = tokio::io::BufReader::with_capacity(IO_COPY_BUF_BYTES, pipe);
                let mut sink = writer.make_writer();
                let _ = tokio::io::copy_buf(&mut pipe, &mut sink).await;
            }
        };
        let err = async {
            if let Some(pipe) = stderr {
                let mut pipe = tokio::io::BufReader::with_capacity(IO_COPY_BUF_BYTES, pipe);
                let mut sink = writer.make_writer_ext(Some(1));
                let _ = tokio::io::copy_buf(&mut pipe, &mut sink).await;
            }
        };
        tokio::join!(out, err);
        child.wait().await
    };

    tokio::select! {
        status = finished => {
            let code = status.as_ref().map(exit_code).unwrap_or(255);
            let _ = writer.exit_status(code).await;
            let _ = writer.eof().await;
            let _ = writer.close().await;
        }
        // The client closed the channel: the process goes with it (kill_on_drop).
        () = input => {}
    }
}

/// Runs a process on a PTY: client data is written to the master, output is forwarded until the
/// shell exits (plus a short drain), then the exit status, EOF and close are sent.
async fn drive_pty(
    channel: Channel<Msg>,
    master: SharedMaster,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
) {
    let (mut reader, writer) = channel.split();
    let pty_io = {
        let master = master
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        master
            .try_clone_reader()
            .and_then(|r| master.take_writer().map(|w| (r, w)))
    };
    let (mut pty_reader, mut pty_writer) = match pty_io {
        Ok(io) => io,
        Err(error) => {
            tracing::warn!(%error, "ssh_v1 PTY has no reader or writer");
            let _ = child.kill();
            let _ = writer.exit_status(255).await;
            let _ = writer.close().await;
            return;
        }
    };
    let mut killer = child.clone_killer();

    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = vec![0u8; PTY_READ_CHUNK];
        loop {
            match pty_reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if output_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let (input_tx, input_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        use std::io::Write;
        for chunk in input_rx {
            if pty_writer
                .write_all(&chunk)
                .and_then(|()| pty_writer.flush())
                .is_err()
            {
                break;
            }
        }
    });
    let mut exit = ferryx_foundation::task::spawn_blocking(move || child.wait());

    let input = async {
        while let Some(message) = reader.wait().await {
            if let ChannelMsg::Data { data } = message {
                if input_tx.send(data.to_vec()).is_err() {
                    break;
                }
            }
        }
    };
    let finished = async {
        let output = async {
            while let Some(chunk) = output_rx.recv().await {
                if writer.data_bytes(chunk).await.is_err() {
                    break;
                }
            }
        };
        tokio::pin!(output);
        let (status, output_done) = tokio::select! {
            status = &mut exit => (status, false),
            () = &mut output => (exit.await, true),
        };
        if !output_done {
            let _ = tokio::time::timeout(PTY_DRAIN_GRACE, &mut output).await;
        }
        status
    };

    tokio::select! {
        status = finished => {
            let code = match status {
                Ok(Ok(status)) => status.exit_code(),
                _ => 255,
            };
            let _ = writer.exit_status(code).await;
            let _ = writer.eof().await;
            let _ = writer.close().await;
        }
        () = input => {
            let _ = killer.kill();
        }
    }
}

/// Serves the sftp subsystem through an in-memory pipe so the channel outlives the server loop:
/// OpenSSH clients report a subsystem that closes without `exit-status` as failed (scp exits 1).
async fn drive_sftp(channel: Channel<Msg>, home: PathBuf) {
    let (mut reader, writer) = channel.split();
    let (ours, theirs) = tokio::io::duplex(SFTP_PIPE_BYTES);
    russh_sftp::server::run(theirs, SftpFs::new(home)).await;
    let (mut from_sftp, mut to_sftp) = tokio::io::split(ours);
    let input = async {
        while let Some(message) = reader.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    if to_sftp.write_all(&data).await.is_err() {
                        break;
                    }
                }
                ChannelMsg::Eof => break,
                _ => {}
            }
        }
        let _ = to_sftp.shutdown().await;
    };
    let output = async {
        let mut from_sftp = tokio::io::BufReader::with_capacity(SFTP_COPY_BUF_BYTES, from_sftp);
        let mut sink = writer.make_writer();
        let _ = tokio::io::copy_buf(&mut from_sftp, &mut sink).await;
        let _ = sink.flush().await;
    };
    tokio::pin!(input, output);
    let mut input_done = false;
    loop {
        tokio::select! {
            () = &mut output => break,
            () = &mut input, if !input_done => input_done = true,
        }
    }
    let _ = writer.exit_status(0).await;
    let _ = writer.eof().await;
    let _ = writer.close().await;
}

enum SftpOpen {
    File {
        path: PathBuf,
        file: tokio::fs::File,
    },
    Dir {
        entries: Vec<File>,
    },
}

/// The `sftp` subsystem on the daemon account's filesystem. Relative paths resolve against the
/// account's home directory, like OpenSSH's `sftp-server`.
struct SftpFs {
    home: PathBuf,
    next_handle: u64,
    open: HashMap<Vec<u8>, SftpOpen>,
}

fn sftp_ok(id: u32) -> Status {
    Status {
        id,
        status_code: SftpStatus::Ok,
        error_message: "Ok".into(),
        language_tag: "en-US".into(),
    }
}

fn sftp_io(error: std::io::Error) -> SftpStatus {
    match error.kind() {
        std::io::ErrorKind::NotFound => SftpStatus::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => SftpStatus::PermissionDenied,
        std::io::ErrorKind::UnexpectedEof => SftpStatus::Eof,
        _ => SftpStatus::Failure,
    }
}

impl SftpFs {
    fn new(home: PathBuf) -> Self {
        Self {
            home,
            next_handle: 0,
            open: HashMap::new(),
        }
    }

    fn insert(&mut self, entry: SftpOpen) -> SftpHandle {
        self.next_handle += 1;
        let key = format!("h{}", self.next_handle).into_bytes();
        self.open.insert(key.clone(), entry);
        SftpHandle::from(key)
    }

    fn path(&self, raw: &str) -> PathBuf {
        sftp_local_path(&self.home, raw)
    }

    fn file(&mut self, handle: &SftpHandle) -> Result<(&Path, &mut tokio::fs::File), SftpStatus> {
        match self.open.get_mut(handle.as_bytes()) {
            Some(SftpOpen::File { path, file }) => Ok((path.as_path(), file)),
            _ => Err(SftpStatus::Failure),
        }
    }
}

/// Maps an SFTP path to a local one: `~` and relative paths resolve against `home`; on Windows a
/// leading `/C:/...` becomes `C:/...`.
pub fn sftp_local_path(home: &Path, raw: &str) -> PathBuf {
    let raw = if raw.is_empty() { "." } else { raw };
    #[cfg(windows)]
    let raw_owned: String;
    #[cfg(windows)]
    let raw = {
        let bytes = raw.as_bytes();
        if bytes.len() == 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            raw_owned = format!("{}/", &raw[1..]);
            raw_owned.as_str()
        } else if bytes.len() >= 4
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && matches!(bytes[3], b'/' | b'\\')
        {
            &raw[1..]
        } else {
            raw
        }
    };
    let joined = if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        home.join(raw)
    };
    lexical_normalize(&joined)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// The wire form of a local path: forward slashes, and `/C:/...` on Windows.
pub fn sftp_wire_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let normalized = if let Some(unc) = text
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| text.strip_prefix(r"\\?\unc\"))
    {
        format!("//{}", unc.replace('\\', "/"))
    } else {
        let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
        if cfg!(windows) {
            stripped.replace('\\', "/")
        } else {
            stripped.to_owned()
        }
    };
    if cfg!(windows) && normalized.as_bytes().get(1) == Some(&b':') {
        format!("/{normalized}")
    } else {
        normalized
    }
}

async fn apply_attrs(path: PathBuf, attrs: FileAttributes) -> Result<(), SftpStatus> {
    ferryx_foundation::task::spawn_blocking(move || -> std::io::Result<()> {
        if let Some(size) = attrs.size {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)?
                .set_len(size)?;
        }
        #[cfg(unix)]
        if let Some(permissions) = attrs.permissions {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(permissions & 0o7777))?;
        }
        if attrs.atime.is_some() || attrs.mtime.is_some() {
            let at = |secs: u32| std::time::UNIX_EPOCH + Duration::from_secs(u64::from(secs));
            let mut times = std::fs::FileTimes::new();
            if let Some(atime) = attrs.atime {
                times = times.set_accessed(at(atime));
            }
            if let Some(mtime) = attrs.mtime {
                times = times.set_modified(at(mtime));
            }
            #[cfg(unix)]
            std::fs::File::open(&path)?.set_times(times)?;
            #[cfg(not(unix))]
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
                file.set_times(times)?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| SftpStatus::Failure)?
    .map_err(sftp_io)
}

/// Reads a directory and stats every entry inside one blocking task instead of issuing 2*N
/// sequential `tokio::fs` threadpool round-trips. Returned in reverse order so `readdir` can
/// pop batches from the tail in O(1).
fn read_dir_entries(path: &Path) -> std::io::Result<Vec<File>> {
    let dir = std::fs::read_dir(path)?;
    let mut entries = Vec::new();
    for name in [".", ".."] {
        if let Ok(meta) = std::fs::metadata(path.join(name)) {
            entries.push(File::new(name, FileAttributes::from(&meta)));
        }
    }
    for entry in dir {
        let entry = entry?;
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        entries.push(File::new(
            entry.file_name().to_string_lossy().into_owned(),
            FileAttributes::from(&meta),
        ));
    }
    entries.reverse();
    Ok(entries)
}

impl russh_sftp::server::Handler for SftpFs {
    type Error = SftpStatus;

    fn unimplemented(&self) -> Self::Error {
        SftpStatus::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = self.path(&filename);
        let mut options = tokio::fs::OpenOptions::new();
        let append = pflags.contains(OpenFlags::APPEND);
        let create = pflags.contains(OpenFlags::CREATE);
        let exclusive = pflags.contains(OpenFlags::EXCLUDE);
        options
            .read(pflags.contains(OpenFlags::READ))
            .write(pflags.contains(OpenFlags::WRITE) || append)
            .append(append)
            .truncate(pflags.contains(OpenFlags::TRUNCATE))
            .create(create && !exclusive)
            .create_new(create && exclusive);
        #[cfg(unix)]
        if let Some(permissions) = attrs.permissions {
            options.mode(permissions & 0o7777);
        }
        #[cfg(not(unix))]
        let _ = attrs;
        let file = options.open(&path).await.map_err(sftp_io)?;
        let handle = self.insert(SftpOpen::File { path, file });
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        match self.open.remove(handle.as_bytes()) {
            Some(SftpOpen::File { mut file, .. }) => {
                file.flush().await.map_err(sftp_io)?;
                Ok(sftp_ok(id))
            }
            Some(SftpOpen::Dir { .. }) => Ok(sftp_ok(id)),
            None => Err(SftpStatus::Failure),
        }
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let (_, file) = self.file(&handle)?;
        file.seek(SeekFrom::Start(offset)).await.map_err(sftp_io)?;
        let mut data = vec![0u8; len.min(SFTP_READ_MAX) as usize];
        let mut filled = 0;
        while filled < data.len() {
            let n = file.read(&mut data[filled..]).await.map_err(sftp_io)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 && !data.is_empty() {
            return Err(SftpStatus::Eof);
        }
        data.truncate(filled);
        Ok(Data { id, data })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let (_, file) = self.file(&handle)?;
        file.seek(SeekFrom::Start(offset)).await.map_err(sftp_io)?;
        file.write_all(&data).await.map_err(sftp_io)?;
        Ok(sftp_ok(id))
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let meta = tokio::fs::symlink_metadata(self.path(&path))
            .await
            .map_err(sftp_io)?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&meta),
        })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let meta = tokio::fs::metadata(self.path(&path))
            .await
            .map_err(sftp_io)?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&meta),
        })
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let (_, file) = self.file(&handle)?;
        file.flush().await.map_err(sftp_io)?;
        let meta = file.metadata().await.map_err(sftp_io)?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&meta),
        })
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        apply_attrs(self.path(&path), attrs).await?;
        Ok(sftp_ok(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: SftpHandle,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let (path, file) = self.file(&handle)?;
        let path = path.to_path_buf();
        file.flush().await.map_err(sftp_io)?;
        apply_attrs(path, attrs).await?;
        Ok(sftp_ok(id))
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        let path = self.path(&path);
        let entries = ferryx_foundation::task::spawn_blocking(move || read_dir_entries(&path))
            .await
            .map_err(|_| SftpStatus::Failure)?
            .map_err(sftp_io)?;
        let handle = self.insert(SftpOpen::Dir { entries });
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let Some(SftpOpen::Dir { entries }) = self.open.get_mut(handle.as_bytes()) else {
            return Err(SftpStatus::Failure);
        };
        if entries.is_empty() {
            return Err(SftpStatus::Eof);
        }
        let take = entries.len().min(SFTP_READDIR_BATCH);
        let files: Vec<File> = (0..take).filter_map(|_| entries.pop()).collect();
        Ok(Name { id, files })
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
        tokio::fs::remove_file(self.path(&filename))
            .await
            .map_err(sftp_io)?;
        Ok(sftp_ok(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let path = self.path(&path);
        tokio::fs::create_dir(&path).await.map_err(sftp_io)?;
        if attrs.permissions.is_some() {
            let permissions = FileAttributes {
                permissions: attrs.permissions,
                ..Default::default()
            };
            apply_attrs(path, permissions).await?;
        }
        Ok(sftp_ok(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        tokio::fs::remove_dir(self.path(&path))
            .await
            .map_err(sftp_io)?;
        Ok(sftp_ok(id))
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let local = self.path(&path);
        let resolved = tokio::fs::canonicalize(&local).await.unwrap_or(local);
        Ok(Name {
            id,
            files: vec![File::dummy(sftp_wire_path(&resolved))],
        })
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, Self::Error> {
        tokio::fs::rename(self.path(&oldpath), self.path(&newpath))
            .await
            .map_err(sftp_io)?;
        Ok(sftp_ok(id))
    }

    async fn readlink(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let target = tokio::fs::read_link(self.path(&path))
            .await
            .map_err(sftp_io)?;
        Ok(Name {
            id,
            files: vec![File::dummy(target.to_string_lossy().into_owned())],
        })
    }

    /// OpenSSH clients send the link target first and the new link second (the reverse of the
    /// draft), and every OpenSSH-compatible server follows them.
    async fn symlink(
        &mut self,
        id: u32,
        linkpath: String,
        targetpath: String,
    ) -> Result<Status, Self::Error> {
        #[cfg(windows)]
        let target = {
            let bytes = linkpath.as_bytes();
            let normalized = if bytes.len() == 3
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
            {
                format!(r"{}\", &linkpath[1..])
            } else if bytes.len() >= 4
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
                && matches!(bytes[3], b'/' | b'\\')
            {
                linkpath[1..].replace('/', "\\")
            } else {
                linkpath.replace('/', "\\")
            };
            PathBuf::from(normalized)
        };
        #[cfg(not(windows))]
        let target = PathBuf::from(&linkpath);
        let link = self.path(&targetpath);
        ferryx_foundation::task::spawn_blocking(move || {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, &link)
            }
            #[cfg(windows)]
            {
                let resolved_target = if target.is_absolute() {
                    target.clone()
                } else {
                    link.parent()
                        .map(|parent| parent.join(&target))
                        .unwrap_or_else(|| target.clone())
                };
                if resolved_target.is_dir() {
                    std::os::windows::fs::symlink_dir(&target, &link)
                } else {
                    std::os::windows::fs::symlink_file(&target, &link)
                }
            }
        })
        .await
        .map_err(|_| SftpStatus::Failure)?
        .map_err(sftp_io)?;
        Ok(sftp_ok(id))
    }
}

#[cfg(test)]
#[path = "ssh_server_tests.rs"]
mod tests;
