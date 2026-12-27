use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::handover_wire::{
    peer_credentials, recv_frame, send_frame, HandoverFrame, HandoverWireError, PeerCredentials,
};
use super::server::DaemonLockFiles;
pub use ferryx_daemon_client::daemon::runtime_fs::lock_is_held_elsewhere;

pub const KIND_SESSION: u16 = 0x0001;
pub const KIND_SESSION_ACK: u16 = 0x0002;
pub const KIND_TRANSFER_DONE: u16 = 0x0003;
pub const KIND_AUTHORITY: u16 = 0x0010;
pub const KIND_AUTHORITY_ACK: u16 = 0x0011;
/// Additive (todo 8): the candidate asks the predecessor for its authority descriptors over the
/// handover socket; the predecessor answers with one KIND_AUTHORITY frame.
pub const KIND_AUTHORITY_REQUEST: u16 = 0x0012;

#[derive(Debug)]
pub enum HandoverSocketError {
    Wire(HandoverWireError),
    Io(io::Error),
    PeerUidMismatch { expected: u32, actual: u32 },
    UnexpectedMessageKind(u16),
    MissingRequiredDescriptor(&'static str),
    AdoptionFailed(String),
}

impl std::fmt::Display for HandoverSocketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Wire(e) => write!(f, "handover wire error: {e}"),
            Self::Io(e) => write!(f, "handover socket io error: {e}"),
            Self::PeerUidMismatch { expected, actual } => {
                write!(
                    f,
                    "handover peer uid mismatch: expected {expected}, actual {actual}"
                )
            }
            Self::UnexpectedMessageKind(k) => write!(f, "unexpected handover message kind: {k:#x}"),
            Self::MissingRequiredDescriptor(role) => {
                write!(f, "missing required descriptor for role: {role}")
            }
            Self::AdoptionFailed(reason) => write!(f, "descriptor adoption failed: {reason}"),
        }
    }
}

impl std::error::Error for HandoverSocketError {}

impl From<HandoverWireError> for HandoverSocketError {
    fn from(err: HandoverWireError) -> Self {
        Self::Wire(err)
    }
}

impl From<io::Error> for HandoverSocketError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorityMetadata {
    pub has_canonical_listener: bool,
    pub has_persistent_lock: bool,
    pub fd_roles: Vec<String>,
    /// Appended after the base fds (todo 8). Omitted when false so a handover-v1 base frame
    /// round-trips value for value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_control_listener: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_agent_state_listener: bool,
}

pub struct TransferredAuthority {
    pub canonical_listener: Option<OwnedFd>,
    pub legacy_lock: OwnedFd,
    pub persistent_lock: Option<OwnedFd>,
    pub control_listener: Option<OwnedFd>,
    pub agent_state_listener: Option<OwnedFd>,
}

/// Descriptors a predecessor hands to its successor, already duplicated (F_DUPFD_CLOEXEC) so
/// they share the predecessor's open file descriptions: the flock locks stay held by both
/// processes and the listening sockets keep their bound paths for the whole transfer.
pub struct AuthoritySources {
    pub canonical_listener: Option<OwnedFd>,
    pub legacy_lock: OwnedFd,
    pub persistent_lock: Option<OwnedFd>,
    pub control_listener: Option<OwnedFd>,
    pub agent_state_listener: Option<OwnedFd>,
}

/// What the candidate requires before it may commit: the runtime paths each received listener
/// must be bound to, and the lock files each received lock fd must hold.
#[derive(Debug, Clone)]
pub struct ExpectedAuthority {
    pub canonical_socket: PathBuf,
    pub legacy_lock: PathBuf,
    pub persistent_lock: Option<PathBuf>,
    pub control_socket: Option<PathBuf>,
    pub agent_state_socket: Option<PathBuf>,
}

/// The adopted form of a validated authority. Built only after the predecessor's decision reads
/// Retired: until then the descriptors stay plain OwnedFd values, whose drop closes this
/// process's copy without LOCK_UN (DaemonLockFiles would unlock the shared open file description).
pub struct AdoptedAuthority {
    pub canonical_listener: StdUnixListener,
    pub control_listener: Option<StdUnixListener>,
    pub agent_state_listener: Option<StdUnixListener>,
    pub lock_files: DaemonLockFiles,
}

pub fn get_handover_socket_path(transfer_id: &str) -> PathBuf {
    crate::daemon::server::get_runtime_dir().join(format!("handover-{transfer_id}.sock"))
}

pub struct HandoverSocketListener {
    listener: StdUnixListener,
    path: PathBuf,
}

impl HandoverSocketListener {
    pub fn bind(path: &Path) -> Result<Self, io::Error> {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        let listener = StdUnixListener::bind(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    pub fn accept(&self) -> Result<(StdUnixStream, PeerCredentials), HandoverSocketError> {
        let (stream, _) = self.listener.accept()?;
        let creds = peer_credentials(stream.as_raw_fd())?;
        let expected_uid = unsafe { libc::getuid() };
        if creds.uid != expected_uid {
            return Err(HandoverSocketError::PeerUidMismatch {
                expected: expected_uid,
                actual: creds.uid,
            });
        }
        Ok((stream, creds))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for HandoverSocketListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn connect_handover_socket(
    path: &Path,
) -> Result<(StdUnixStream, PeerCredentials), HandoverSocketError> {
    let stream = StdUnixStream::connect(path)?;
    let creds = peer_credentials(stream.as_raw_fd())?;
    let expected_uid = unsafe { libc::getuid() };
    if creds.uid != expected_uid {
        return Err(HandoverSocketError::PeerUidMismatch {
            expected: expected_uid,
            actual: creds.uid,
        });
    }
    Ok((stream, creds))
}

fn dup_cloexec(fd: RawFd) -> Result<OwnedFd, HandoverSocketError> {
    let duped = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duped < 0 {
        return Err(HandoverSocketError::Wire(HandoverWireError::Io(
            std::io::Error::last_os_error(),
        )));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

/// Duplicates one descriptor this process keeps for a later authority transfer.
pub fn dup_for_authority(fd: RawFd) -> Result<OwnedFd, HandoverSocketError> {
    dup_cloexec(fd)
}

pub fn send_authority(
    stream: &StdUnixStream,
    transfer_id: &str,
    frame_sequence: u64,
    canonical_listener: Option<RawFd>,
    legacy_lock: RawFd,
    persistent_lock: Option<RawFd>,
) -> Result<(), HandoverSocketError> {
    let sources = AuthoritySources {
        canonical_listener: canonical_listener.map(dup_cloexec).transpose()?,
        legacy_lock: dup_cloexec(legacy_lock)?,
        persistent_lock: persistent_lock.map(dup_cloexec).transpose()?,
        control_listener: None,
        agent_state_listener: None,
    };
    send_authority_sources(stream, transfer_id, frame_sequence, sources)
}

/// Sends every authority descriptor in the frozen order: the handover-v1 base fds
/// (canonical_listener, legacy_lock, persistent_lock) and then, appended, control_listener and
/// agent_state_listener.
pub fn send_authority_sources(
    stream: &StdUnixStream,
    transfer_id: &str,
    frame_sequence: u64,
    sources: AuthoritySources,
) -> Result<(), HandoverSocketError> {
    let mut fds = Vec::new();
    let mut roles = Vec::new();
    let has_canonical_listener = sources.canonical_listener.is_some();
    let has_persistent_lock = sources.persistent_lock.is_some();
    let has_control_listener = sources.control_listener.is_some();
    let has_agent_state_listener = sources.agent_state_listener.is_some();

    if let Some(fd) = sources.canonical_listener {
        fds.push(fd);
        roles.push("canonical_listener".to_string());
    }

    fds.push(sources.legacy_lock);
    roles.push("legacy_lock".to_string());

    if let Some(fd) = sources.persistent_lock {
        fds.push(fd);
        roles.push("persistent_lock".to_string());
    }
    if let Some(fd) = sources.control_listener {
        fds.push(fd);
        roles.push("control_listener".to_string());
    }
    if let Some(fd) = sources.agent_state_listener {
        fds.push(fd);
        roles.push("agent_state_listener".to_string());
    }

    let meta = AuthorityMetadata {
        has_canonical_listener,
        has_persistent_lock,
        fd_roles: roles,
        has_control_listener,
        has_agent_state_listener,
    };

    let payload = serde_json::to_value(&meta).map_err(HandoverWireError::InvalidPayload)?;

    let frame = HandoverFrame::new(
        KIND_AUTHORITY,
        transfer_id.to_string(),
        frame_sequence,
        payload,
    )
    .with_fds(fds);

    send_frame(stream.as_raw_fd(), &frame)?;
    Ok(())
}

pub fn recv_authority(stream: &StdUnixStream) -> Result<TransferredAuthority, HandoverSocketError> {
    let frame = recv_frame(stream.as_raw_fd())?;
    if frame.kind != KIND_AUTHORITY {
        return Err(HandoverSocketError::UnexpectedMessageKind(frame.kind));
    }

    let meta: AuthorityMetadata =
        serde_json::from_value(frame.payload).map_err(HandoverWireError::InvalidPayload)?;

    let mut fd_iter = frame.fds.into_iter();

    let canonical_listener = if meta.has_canonical_listener {
        Some(
            fd_iter
                .next()
                .ok_or(HandoverSocketError::MissingRequiredDescriptor(
                    "canonical_listener",
                ))?,
        )
    } else {
        None
    };

    let legacy_lock = fd_iter
        .next()
        .ok_or(HandoverSocketError::MissingRequiredDescriptor(
            "legacy_lock",
        ))?;

    let persistent_lock = if meta.has_persistent_lock {
        Some(
            fd_iter
                .next()
                .ok_or(HandoverSocketError::MissingRequiredDescriptor(
                    "persistent_lock",
                ))?,
        )
    } else {
        None
    };

    let control_listener = if meta.has_control_listener {
        Some(
            fd_iter
                .next()
                .ok_or(HandoverSocketError::MissingRequiredDescriptor(
                    "control_listener",
                ))?,
        )
    } else {
        None
    };

    let agent_state_listener = if meta.has_agent_state_listener {
        Some(
            fd_iter
                .next()
                .ok_or(HandoverSocketError::MissingRequiredDescriptor(
                    "agent_state_listener",
                ))?,
        )
    } else {
        None
    };

    Ok(TransferredAuthority {
        canonical_listener,
        legacy_lock,
        persistent_lock,
        control_listener,
        agent_state_listener,
    })
}

/// The path a listening unix socket is bound to, read with getsockname.
pub fn bound_socket_path(fd: RawFd) -> io::Result<PathBuf> {
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: address is a properly sized, writable sockaddr_un and length holds its size.
    let ret = unsafe {
        libc::getsockname(
            fd,
            (&mut address as *mut libc::sockaddr_un).cast(),
            &mut length,
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    if i32::from(address.sun_family) != libc::AF_UNIX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "descriptor is not a unix socket",
        ));
    }
    let bytes: Vec<u8> = address
        .sun_path
        .iter()
        .take_while(|byte| **byte != 0)
        .map(|byte| *byte as u8)
        .collect();
    use std::os::unix::ffi::OsStringExt;
    Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || matches!(
            (std::fs::canonicalize(left), std::fs::canonicalize(right)),
            (Ok(a), Ok(b)) if a == b
        )
}

fn validate_listener(
    role: &'static str,
    fd: Option<&OwnedFd>,
    expected: Option<&Path>,
) -> Result<(), HandoverSocketError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let fd = fd.ok_or(HandoverSocketError::MissingRequiredDescriptor(role))?;
    let bound = bound_socket_path(fd.as_raw_fd())?;
    if !same_path(&bound, expected) {
        return Err(HandoverSocketError::AdoptionFailed(format!(
            "{role} is bound to {} instead of {}",
            bound.display(),
            expected.display()
        )));
    }
    Ok(())
}

pub fn validate_lock(
    role: &'static str,
    fd: &OwnedFd,
    path: &Path,
) -> Result<(), HandoverSocketError> {
    use std::os::unix::fs::MetadataExt;
    // The fd must name the lock file at path (same device and inode) ...
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open and stat is a writable libc::stat.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let on_disk = match std::fs::metadata(path) {
        Ok(metadata) => Some(metadata),
        // The name is gone but the descriptor is not: the lock holder unlinked its own lock file
        // after taking the flock, which a long-lived daemon may do (a runtime prune or a rename
        // over the same name). Ownership then lives in the open description alone, so the fd is
        // the whole authority. This is not a hole: a caller can only reach here with the fd the
        // predecessor sent, and the ownership proof below (relocking this very description)
        // still has to succeed.
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(on_disk) = on_disk {
        #[cfg(target_os = "macos")]
        let same_device = stat.st_dev as u64 == on_disk.dev();
        #[cfg(not(target_os = "macos"))]
        let same_device = stat.st_dev == on_disk.dev();
        if !same_device || stat.st_ino != on_disk.ino() {
            return Err(HandoverSocketError::AdoptionFailed(format!(
                "{role} does not refer to {}",
                path.display()
            )));
        }
        // ... the lock must be held (a fresh open file description cannot take it) ...
        if !lock_is_held_elsewhere(path)? {
            return Err(HandoverSocketError::AdoptionFailed(format!(
                "{role} at {} is not locked",
                path.display()
            )));
        }
    }
    // ... and held by this very open file description: re-locking it succeeds only when the
    // exclusive lock is ours (a lock held by another description refuses it). This is the
    // ownership proof in both cases, so an unlinked lock file is still validated here.
    // SAFETY: fd is open for the duration of the call.
    if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(HandoverSocketError::AdoptionFailed(format!(
            "{role} does not hold the lock on {}",
            path.display()
        )));
    }
    Ok(())
}

/// Candidate-side validation of a received authority. Accepts on no listener.
pub fn validate_authority(
    authority: &TransferredAuthority,
    expected: &ExpectedAuthority,
) -> Result<(), HandoverSocketError> {
    validate_listener(
        "canonical_listener",
        authority.canonical_listener.as_ref(),
        Some(&expected.canonical_socket),
    )?;
    validate_lock("legacy_lock", &authority.legacy_lock, &expected.legacy_lock)?;
    if let Some(path) = expected.persistent_lock.as_deref() {
        let fd = authority.persistent_lock.as_ref().ok_or(
            HandoverSocketError::MissingRequiredDescriptor("persistent_lock"),
        )?;
        validate_lock("persistent_lock", fd, path)?;
    }
    validate_listener(
        "control_listener",
        authority.control_listener.as_ref(),
        expected.control_socket.as_deref(),
    )?;
    validate_listener(
        "agent_state_listener",
        authority.agent_state_listener.as_ref(),
        expected.agent_state_socket.as_deref(),
    )?;
    Ok(())
}

/// Turns a validated authority into listeners and lock files. Call only after the predecessor's
/// recorded decision is Retired.
pub fn adopt_validated_authority(
    authority: TransferredAuthority,
) -> Result<AdoptedAuthority, HandoverSocketError> {
    let canonical =
        authority
            .canonical_listener
            .ok_or(HandoverSocketError::MissingRequiredDescriptor(
                "canonical_listener",
            ))?;
    let listener = |fd: OwnedFd| -> Result<StdUnixListener, HandoverSocketError> {
        let listener = StdUnixListener::from(fd);
        listener.set_nonblocking(true)?;
        Ok(listener)
    };
    let canonical_listener = listener(canonical)?;
    let control_listener = authority.control_listener.map(listener).transpose()?;
    let agent_state_listener = authority.agent_state_listener.map(listener).transpose()?;
    let legacy_file = unsafe { File::from_raw_fd(authority.legacy_lock.into_raw_fd()) };
    let persistent_file = authority
        .persistent_lock
        .map(|fd| unsafe { File::from_raw_fd(fd.into_raw_fd()) });
    Ok(AdoptedAuthority {
        canonical_listener,
        control_listener,
        agent_state_listener,
        lock_files: DaemonLockFiles::from_locked_files(persistent_file, legacy_file),
    })
}

/// Candidate side: asks for the predecessor's authority on an accepted handover-socket stream
/// and receives it. Accepts on none of the received listeners.
pub fn request_authority(
    stream: &StdUnixStream,
    transfer_id: &str,
) -> Result<TransferredAuthority, HandoverSocketError> {
    let request = HandoverFrame::new(
        KIND_AUTHORITY_REQUEST,
        transfer_id.to_string(),
        1,
        serde_json::Value::Null,
    );
    send_frame(stream.as_raw_fd(), &request)?;
    recv_authority(stream)
}

/// Whether a `request_authority` failure means the predecessor hung up without answering.
///
/// A pre-plan predecessor (one that predates the authority transfer, e.g. 2026.1018.x) never
/// reads KIND_AUTHORITY_REQUEST: it closes its end of the handover stream once the sessions are
/// sent. Depending on timing the candidate then sees EOF on the reply (`Closed`) or fails the
/// request write itself (`EPIPE`, `ECONNRESET`). Every one of these means the same thing: no
/// authority is coming, so the candidate falls back to taking the locks after commit.
pub fn predecessor_closed_without_authority(error: &HandoverSocketError) -> bool {
    let io_error = match error {
        HandoverSocketError::Wire(HandoverWireError::Closed) => return true,
        HandoverSocketError::Wire(HandoverWireError::Io(error))
        | HandoverSocketError::Io(error) => error,
        _ => return false,
    };
    matches!(
        io_error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::UnexpectedEof
    )
}

/// Predecessor side: reads the candidate's KIND_AUTHORITY_REQUEST and answers it with the
/// duplicated authority descriptors.
pub fn serve_authority_request(
    stream: &StdUnixStream,
    sources: AuthoritySources,
) -> Result<(), HandoverSocketError> {
    let request = recv_frame(stream.as_raw_fd())?;
    if request.kind != KIND_AUTHORITY_REQUEST {
        return Err(HandoverSocketError::UnexpectedMessageKind(request.kind));
    }
    send_authority_sources(
        stream,
        &request.transfer_id,
        request.frame_sequence.saturating_add(1),
        sources,
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTransferMetadata {
    pub session_id: String,
    pub session_snapshot: crate::terminal::session::PtySessionSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_snapshot: Option<crate::terminal::output_hub::SessionHubSnapshot>,
    /// The exporting daemon's authoritative spawn record for this session, serialized verbatim
    /// (`daemon::session_service::StoredSessionMeta`). The export snapshot carries PTY-level
    /// identity only, so this record is the sole carrier of the workspace/worktree ownership and
    /// of the client-request identity a transferred session keeps. `None` when the predecessor
    /// holds no record for the session, which its successor refuses instead of inventing one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<serde_json::Value>,
}

pub fn send_session(
    stream: &StdUnixStream,
    transfer_id: &str,
    frame_sequence: u64,
    export: crate::terminal::session::PtySessionExport,
    owner: Option<serde_json::Value>,
) -> Result<(), HandoverSocketError> {
    let session_id = export.session_id.clone();
    let snapshot = export.snapshot();
    let meta = SessionTransferMetadata {
        session_id,
        hub_snapshot: None,
        session_snapshot: snapshot,
        owner,
    };
    let payload = serde_json::to_value(&meta).map_err(HandoverWireError::InvalidPayload)?;
    let frame = HandoverFrame::new(
        KIND_SESSION,
        transfer_id.to_string(),
        frame_sequence,
        payload,
    )
    .with_fds(vec![export.master_fd]);
    send_frame(stream.as_raw_fd(), &frame)?;
    Ok(())
}

pub fn send_transfer_done(
    stream: &StdUnixStream,
    transfer_id: &str,
    frame_sequence: u64,
) -> Result<(), HandoverSocketError> {
    let frame = HandoverFrame::new(
        KIND_TRANSFER_DONE,
        transfer_id.to_string(),
        frame_sequence,
        serde_json::Value::Null,
    );
    send_frame(stream.as_raw_fd(), &frame)?;
    Ok(())
}

pub fn recv_session(
    stream: &StdUnixStream,
) -> Result<Option<crate::terminal::session::PtySessionExport>, HandoverSocketError> {
    Ok(recv_session_with_owner(stream)?.map(|(export, _owner)| export))
}

/// Receives one exported session together with the owner record the predecessor sent for it.
///
/// The record is returned beside the export rather than merged into it: the adopting daemon must
/// check it against the predecessor's own describe answer before it takes ownership, and must be
/// able to refuse the session when the two disagree.
pub fn recv_session_with_owner(
    stream: &StdUnixStream,
) -> Result<
    Option<(
        crate::terminal::session::PtySessionExport,
        Option<serde_json::Value>,
    )>,
    HandoverSocketError,
> {
    let frame = recv_frame(stream.as_raw_fd())?;
    if frame.kind == KIND_TRANSFER_DONE {
        return Ok(None);
    }
    if frame.kind != KIND_SESSION {
        return Err(HandoverSocketError::UnexpectedMessageKind(frame.kind));
    }
    let mut meta: SessionTransferMetadata =
        serde_json::from_value(frame.payload).map_err(HandoverWireError::InvalidPayload)?;
    if meta.session_snapshot.hub_snapshot.is_none() {
        meta.session_snapshot.hub_snapshot = meta.hub_snapshot.take();
    }
    let master_fd =
        frame
            .fds
            .into_iter()
            .next()
            .ok_or(HandoverSocketError::MissingRequiredDescriptor(
                "pty_master_fd",
            ))?;
    Ok(Some((
        crate::terminal::session::PtySessionExport::from_parts(meta.session_snapshot, master_fd),
        meta.owner,
    )))
}
