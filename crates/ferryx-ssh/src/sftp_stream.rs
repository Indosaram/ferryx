//! Async SFTP v3 random-access reader over OpenSSH (`ssh -T -s <target> sftp`) with automatic
//! shell ranged-read fallback when an SSH server disables the `sftp` subsystem.
//!
//! Zero external crate dependencies: implements the minimal SFTP v3 read subset (`INIT`,
//! `REALPATH`, `OPEN`, `FSTAT`, `STAT`, `READ`, `CLOSE`) over big-endian length-prefixed frames.
//! Rides [`crate::master`] ControlMaster on Unix when available so opening a stream avoids a
//! fresh SSH handshake, and terminates the child process immediately on `close()` / `Drop`.

use crate::direct;
use crate::master::{self, MasterLease};
use crate::remote_file::{remote_fetch_base, remote_target_path, windows_remote_target_path};
use crate::runtime::RemoteExecutor;
use crate::SshHost;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{Mutex, Notify};

const SSH_FXP_INIT: u8 = 1;
const SSH_FXP_VERSION: u8 = 2;
const SSH_FXP_OPEN: u8 = 3;
const SSH_FXP_READ: u8 = 5;
const SSH_FXP_FSTAT: u8 = 8;
const SSH_FXP_REALPATH: u8 = 16;
const SSH_FXP_STAT: u8 = 17;
const SSH_FXP_STATUS: u8 = 101;
const SSH_FXP_HANDLE: u8 = 102;
const SSH_FXP_DATA: u8 = 103;
const SSH_FXP_NAME: u8 = 104;
const SSH_FXP_ATTRS: u8 = 105;

const SSH_FXF_READ: u32 = 0x0000_0001;

const SSH_FX_EOF: u32 = 1;
const SSH_FX_NO_SUCH_FILE: u32 = 2;
const SSH_FX_PERMISSION_DENIED: u32 = 3;

const SSH_FILEXFER_ATTR_SIZE: u32 = 0x0000_0001;
const SSH_FILEXFER_ATTR_UIDGID: u32 = 0x0000_0002;
const SSH_FILEXFER_ATTR_PERMISSIONS: u32 = 0x0000_0004;
const SSH_FILEXFER_ATTR_ACMODTIME: u32 = 0x0000_0008;

const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;

/// Maximum SFTP frame payload accepted from a remote server.
const MAX_SFTP_PACKET_BYTES: usize = 4 * 1024 * 1024;
/// Chunk size per `SSH_FXP_READ` request (256 KiB; servers may return fewer bytes per packet).
pub const SFTP_READ_CHUNK_BYTES: u32 = 256 * 1024;
const SFTP_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const SFTP_IO_TIMEOUT: Duration = Duration::from_secs(30);

const SHELL_MARKER: &[u8] = b"FERRYX-REMOTE-RANGE:";
const SHELL_NOISE_ALLOWANCE: usize = 64 * 1024;

#[derive(Debug)]
pub enum SshRangeError {
    Changed,
    Ipc(IpcError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SftpAttrs {
    size: Option<u64>,
    permissions: Option<u32>,
    mtime: Option<u32>,
}

impl SftpAttrs {
    fn is_non_regular_file(&self) -> bool {
        self.permissions
            .is_some_and(|mode| (mode & S_IFMT) != 0 && (mode & S_IFMT) != S_IFREG)
    }
}

struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_u32(&mut self) -> Result<u32, IpcError> {
        let end = self.pos.checked_add(4).ok_or_else(bad_packet)?;
        let slice = self.buf.get(self.pos..end).ok_or_else(bad_packet)?;
        self.pos = end;
        Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, IpcError> {
        let end = self.pos.checked_add(8).ok_or_else(bad_packet)?;
        let slice = self.buf.get(self.pos..end).ok_or_else(bad_packet)?;
        self.pos = end;
        Ok(u64::from_be_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8], IpcError> {
        let len = self.read_u32()? as usize;
        let end = self.pos.checked_add(len).ok_or_else(bad_packet)?;
        let slice = self.buf.get(self.pos..end).ok_or_else(bad_packet)?;
        self.pos = end;
        Ok(slice)
    }

    fn read_string(&mut self) -> Result<String, IpcError> {
        let bytes = self.read_bytes()?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    fn read_attrs(&mut self) -> Result<SftpAttrs, IpcError> {
        let flags = self.read_u32()?;
        let size = if flags & SSH_FILEXFER_ATTR_SIZE != 0 {
            Some(self.read_u64()?)
        } else {
            None
        };
        if flags & SSH_FILEXFER_ATTR_UIDGID != 0 {
            let _uid = self.read_u32()?;
            let _gid = self.read_u32()?;
        }
        let permissions = if flags & SSH_FILEXFER_ATTR_PERMISSIONS != 0 {
            Some(self.read_u32()?)
        } else {
            None
        };
        let mtime = if flags & SSH_FILEXFER_ATTR_ACMODTIME != 0 {
            let _atime = self.read_u32()?;
            Some(self.read_u32()?)
        } else {
            None
        };
        Ok(SftpAttrs {
            size,
            permissions,
            mtime,
        })
    }
}

fn bad_packet() -> IpcError {
    IpcError::new(
        IpcErrorCode::ParseError,
        "Malformed SFTP packet from remote host",
    )
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    push_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}

async fn write_packet<W: AsyncWrite + Unpin>(
    writer: &mut W,
    packet_type: u8,
    body: &[u8],
) -> Result<(), IpcError> {
    let total_len = 1usize
        .checked_add(body.len())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| IpcError::new(IpcErrorCode::InvalidRequest, "SFTP packet too large"))?;
    let mut header = [0u8; 5];
    header[..4].copy_from_slice(&total_len.to_be_bytes());
    header[4] = packet_type;
    writer
        .write_all(&header)
        .await
        .map_err(|e| IpcError::new(IpcErrorCode::IoError, format!("SFTP write failed: {e}")))?;
    if !body.is_empty() {
        writer
            .write_all(body)
            .await
            .map_err(|e| IpcError::new(IpcErrorCode::IoError, format!("SFTP write failed: {e}")))?;
    }
    writer
        .flush()
        .await
        .map_err(|e| IpcError::new(IpcErrorCode::IoError, format!("SFTP flush failed: {e}")))
}

async fn read_packet<R: AsyncRead + Unpin>(reader: &mut R) -> Result<(u8, Vec<u8>), IpcError> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| IpcError::new(IpcErrorCode::IoError, format!("SFTP read failed: {e}")))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_SFTP_PACKET_BYTES {
        return Err(bad_packet());
    }
    let mut packet = vec![0u8; len];
    reader
        .read_exact(&mut packet)
        .await
        .map_err(|e| IpcError::new(IpcErrorCode::IoError, format!("SFTP read failed: {e}")))?;
    let packet_type = packet[0];
    Ok((packet_type, packet[1..].to_vec()))
}

fn sftp_status_error(status: u32, message: &str, remote_path: &str) -> IpcError {
    match status {
        SSH_FX_NO_SUCH_FILE => IpcError::new(
            IpcErrorCode::NotFound,
            format!("Remote file not found or not a regular file: {remote_path}"),
        )
        .with_details(serde_json::json!({ "reason": "remoteFileMissing" })),
        SSH_FX_PERMISSION_DENIED => IpcError::new(
            IpcErrorCode::PermissionDenied,
            format!("Permission denied reading remote file: {remote_path}"),
        ),
        other => IpcError::new(
            IpcErrorCode::IoError,
            if message.is_empty() {
                format!("Remote SFTP error ({other}) for {remote_path}")
            } else {
                format!("Remote SFTP error ({other}): {message}")
            },
        ),
    }
}

/// Converts a normalized POSIX or Windows remote path to OpenSSH SFTP wire form.
/// Home-relative paths (`~`, `~/...`, `~\...`) are resolved using the SFTP server's `REALPATH(".")`.
pub fn to_sftp_wire_path(
    remote_path: &str,
    home_dir: Option<&str>,
    windows: bool,
) -> Result<String, IpcError> {
    if remote_path == "~" {
        return home_dir.map(str::to_owned).ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::IoError,
                "Could not resolve remote home directory",
            )
        });
    }
    if let Some(suffix) = remote_path
        .strip_prefix("~/")
        .or_else(|| remote_path.strip_prefix("~\\"))
    {
        let home = home_dir.ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::IoError,
                "Could not resolve remote home directory",
            )
        })?;
        let suffix_posix = if windows {
            suffix.replace('\\', "/")
        } else {
            suffix.to_string()
        };
        let home_trimmed = home.trim_end_matches(['/', '\\']);
        return Ok(format!("{home_trimmed}/{suffix_posix}"));
    }
    if !windows {
        return Ok(remote_path.to_string());
    }
    let normalized = remote_path.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        Ok(format!("/{normalized}"))
    } else {
        Ok(normalized)
    }
}

/// Runs the SFTP v3 handshake + optional home lookup + open + fstat over arbitrary async streams.
async fn sftp_handshake_and_open<R, W>(
    reader: &mut R,
    writer: &mut W,
    remote_path: &str,
    windows: bool,
) -> Result<(String, Vec<u8>, SftpAttrs, u32), IpcError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut init_body = Vec::with_capacity(4);
    push_u32(&mut init_body, 3);
    write_packet(writer, SSH_FXP_INIT, &init_body).await?;
    let (pkt_type, payload) = read_packet(reader).await?;
    if pkt_type != SSH_FXP_VERSION || payload.len() < 4 {
        return Err(IpcError::new(
            IpcErrorCode::Unsupported,
            "Remote SSH server did not accept the SFTP subsystem",
        ));
    }

    let mut next_id: u32 = 1;
    let needs_home =
        remote_path == "~" || remote_path.starts_with("~/") || remote_path.starts_with("~\\");
    let home = if needs_home {
        let req_id = next_id;
        next_id = next_id.wrapping_add(1).max(1);
        let mut body = Vec::new();
        push_u32(&mut body, req_id);
        push_bytes(&mut body, b".");
        write_packet(writer, SSH_FXP_REALPATH, &body).await?;
        let (resp_type, resp_payload) = read_packet(reader).await?;
        let mut r = WireReader::new(&resp_payload);
        let id = r.read_u32()?;
        if id != req_id {
            return Err(bad_packet());
        }
        match resp_type {
            SSH_FXP_NAME => {
                let count = r.read_u32()?;
                if count == 0 {
                    return Err(bad_packet());
                }
                Some(r.read_string()?)
            }
            SSH_FXP_STATUS => {
                let code = r.read_u32()?;
                let msg = r.read_string().unwrap_or_default();
                return Err(sftp_status_error(code, &msg, remote_path));
            }
            _ => return Err(bad_packet()),
        }
    } else {
        None
    };

    let wire_path = to_sftp_wire_path(remote_path, home.as_deref(), windows)?;

    // Stat BEFORE opening so opening a remote FIFO never blocks sftp-server for 30s.
    let pre_stat = sftp_stat_path(reader, writer, &wire_path, &mut next_id, remote_path).await?;
    let Some(pre_attrs) = pre_stat else {
        return Err(IpcError::new(
            IpcErrorCode::NotFound,
            format!("Remote file not found or not a regular file: {remote_path}"),
        )
        .with_details(serde_json::json!({ "reason": "remoteFileMissing" })));
    };
    if pre_attrs.is_non_regular_file() || pre_attrs.size.is_none() {
        return Err(IpcError::new(
            IpcErrorCode::NotFound,
            format!("Remote file not found or not a regular file: {remote_path}"),
        )
        .with_details(serde_json::json!({ "reason": "remoteFileMissing" })));
    }

    let open_id = next_id;
    next_id = next_id.wrapping_add(1).max(1);
    let mut open_body = Vec::new();
    push_u32(&mut open_body, open_id);
    push_bytes(&mut open_body, wire_path.as_bytes());
    push_u32(&mut open_body, SSH_FXF_READ);
    push_u32(&mut open_body, 0); // empty ATTRS
    write_packet(writer, SSH_FXP_OPEN, &open_body).await?;

    let (resp_type, resp_payload) = read_packet(reader).await?;
    let mut r = WireReader::new(&resp_payload);
    if r.read_u32()? != open_id {
        return Err(bad_packet());
    }
    let handle = match resp_type {
        SSH_FXP_HANDLE => r.read_bytes()?.to_vec(),
        SSH_FXP_STATUS => {
            let code = r.read_u32()?;
            let msg = r.read_string().unwrap_or_default();
            return Err(sftp_status_error(code, &msg, remote_path));
        }
        _ => return Err(bad_packet()),
    };

    let stat_id = next_id;
    next_id = next_id.wrapping_add(1).max(1);
    let mut stat_body = Vec::new();
    push_u32(&mut stat_body, stat_id);
    push_bytes(&mut stat_body, &handle);
    write_packet(writer, SSH_FXP_FSTAT, &stat_body).await?;

    let (stat_type, stat_payload) = read_packet(reader).await?;
    let mut sr = WireReader::new(&stat_payload);
    if sr.read_u32()? != stat_id {
        return Err(bad_packet());
    }
    let attrs = match stat_type {
        SSH_FXP_ATTRS => sr.read_attrs()?,
        SSH_FXP_STATUS => {
            let code = sr.read_u32()?;
            let msg = sr.read_string().unwrap_or_default();
            return Err(sftp_status_error(code, &msg, remote_path));
        }
        _ => return Err(bad_packet()),
    };
    if attrs.is_non_regular_file() || attrs.size.is_none() {
        return Err(IpcError::new(
            IpcErrorCode::NotFound,
            format!("Remote file not found or not a regular file: {remote_path}"),
        )
        .with_details(serde_json::json!({ "reason": "remoteFileMissing" })));
    }
    Ok((wire_path, handle, attrs, next_id))
}

async fn sftp_read_exact_window<R, W>(
    reader: &mut R,
    writer: &mut W,
    handle: &[u8],
    next_id: &mut u32,
    offset: u64,
    target_len: usize,
    remote_path: &str,
) -> Result<Vec<u8>, IpcError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut out = Vec::with_capacity(target_len);
    let mut cursor = offset;
    while out.len() < target_len {
        let req_id = *next_id;
        *next_id = next_id.wrapping_add(1).max(1);
        let want = (target_len - out.len()).min(SFTP_READ_CHUNK_BYTES as usize) as u32;
        let mut body = Vec::with_capacity(20 + handle.len());
        push_u32(&mut body, req_id);
        push_bytes(&mut body, handle);
        push_u64(&mut body, cursor);
        push_u32(&mut body, want);
        write_packet(writer, SSH_FXP_READ, &body).await?;

        let (resp_type, resp_payload) = read_packet(reader).await?;
        let mut r = WireReader::new(&resp_payload);
        if r.read_u32()? != req_id {
            return Err(bad_packet());
        }
        match resp_type {
            SSH_FXP_DATA => {
                let data = r.read_bytes()?;
                if data.is_empty() {
                    break;
                }
                if data.len() > want as usize {
                    return Err(bad_packet());
                }
                cursor += data.len() as u64;
                out.extend_from_slice(data);
            }
            SSH_FXP_STATUS => {
                let code = r.read_u32()?;
                if code == SSH_FX_EOF {
                    break;
                }
                let msg = r.read_string().unwrap_or_default();
                return Err(sftp_status_error(code, &msg, remote_path));
            }
            _ => return Err(bad_packet()),
        }
    }
    Ok(out)
}

async fn sftp_stat_path<R, W>(
    reader: &mut R,
    writer: &mut W,
    wire_path: &str,
    next_id: &mut u32,
    remote_path: &str,
) -> Result<Option<SftpAttrs>, IpcError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let req_id = *next_id;
    *next_id = next_id.wrapping_add(1).max(1);
    let mut body = Vec::with_capacity(8 + wire_path.len());
    push_u32(&mut body, req_id);
    push_bytes(&mut body, wire_path.as_bytes());
    write_packet(writer, SSH_FXP_STAT, &body).await?;

    let (resp_type, resp_payload) = read_packet(reader).await?;
    let mut r = WireReader::new(&resp_payload);
    if r.read_u32()? != req_id {
        return Err(bad_packet());
    }
    match resp_type {
        SSH_FXP_ATTRS => Ok(Some(r.read_attrs()?)),
        SSH_FXP_STATUS => {
            let code = r.read_u32()?;
            if code == SSH_FX_NO_SUCH_FILE {
                return Ok(None);
            }
            let msg = r.read_string().unwrap_or_default();
            Err(sftp_status_error(code, &msg, remote_path))
        }
        _ => Err(bad_packet()),
    }
}

struct LiveSftp {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    handle: Vec<u8>,
    next_id: u32,
    _lease: Option<MasterLease>,
}

/// Persistent SFTP v3 file session for zero-overhead random-access streaming over SSH.
///
/// Every in-flight SFTP I/O takes ownership of `LiveSftp` out of `self.live` before awaiting and
/// returns it only after a clean frame round-trip. If a caller drops/cancels an in-flight Range
/// request (e.g. video scrubbing) or times out, the potentially desynced child is dropped and
/// killed immediately (`kill_on_drop`), and the next read transparently reopens SFTP while
/// checking that the remote file identity (`size`, `mtime`) has not changed.
pub struct SftpFileSession {
    host: SshHost,
    windows: bool,
    live: Mutex<Option<LiveSftp>>,
    closed: AtomicBool,
    cancel: Notify,
    resolved_path: String,
    wire_path: String,
    total_bytes: u64,
    mtime: Option<u32>,
    version: String,
}

impl SftpFileSession {
    async fn connect_live(
        host: &SshHost,
        remote_path: &str,
        windows: bool,
    ) -> Result<(LiveSftp, String, SftpAttrs), IpcError> {
        let mut plan = direct::sftp_plan(host)?;
        let lease = master::acquire(host).await.ok().flatten();
        if let Some(ref lease) = lease {
            direct::use_master(&mut plan, lease.socket());
        }
        let mut child = direct::spawn_piped(&plan)?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| IpcError::new(IpcErrorCode::IoError, "SFTP stdin pipe missing"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| IpcError::new(IpcErrorCode::IoError, "SFTP stdout pipe missing"))?;

        let (wire_path, handle, attrs, next_id) = tokio::time::timeout(
            SFTP_OPEN_TIMEOUT,
            sftp_handshake_and_open(&mut stdout, &mut stdin, remote_path, windows),
        )
        .await
        .map_err(|_| {
            IpcError::new(
                IpcErrorCode::Timeout,
                format!("Timed out opening SFTP stream for {remote_path}"),
            )
        })??;

        Ok((
            LiveSftp {
                _child: child,
                stdin,
                stdout,
                handle,
                next_id,
                _lease: lease,
            },
            wire_path,
            attrs,
        ))
    }

    async fn open(host: &SshHost, remote_path: String, windows: bool) -> Result<Self, IpcError> {
        let (live, wire_path, attrs) = Self::connect_live(host, &remote_path, windows).await?;
        let total_bytes = attrs.size.unwrap_or(0);
        let version = format!("{total_bytes}-{}", attrs.mtime.unwrap_or(0));
        Ok(Self {
            host: host.clone(),
            windows,
            live: Mutex::new(Some(live)),
            closed: AtomicBool::new(false),
            cancel: Notify::new(),
            resolved_path: remote_path,
            wire_path,
            total_bytes,
            mtime: attrs.mtime,
            version,
        })
    }

    async fn take_or_reopen_live(&self) -> Result<LiveSftp, SshRangeError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(SshRangeError::Ipc(IpcError::new(
                IpcErrorCode::IoError,
                "SFTP stream closed",
            )));
        }
        {
            let mut guard = self.live.lock().await;
            if self.closed.load(Ordering::SeqCst) {
                guard.take();
                return Err(SshRangeError::Ipc(IpcError::new(
                    IpcErrorCode::IoError,
                    "SFTP stream closed",
                )));
            }
            if let Some(live) = guard.take() {
                return Ok(live);
            }
        }
        let reopened = tokio::select! {
            biased;
            _ = self.cancel.notified() => {
                return Err(SshRangeError::Ipc(IpcError::new(
                    IpcErrorCode::IoError,
                    "SFTP stream closed",
                )));
            }
            res = Self::connect_live(&self.host, &self.resolved_path, self.windows) => res,
        };
        let (live, _wire, attrs) = reopened.map_err(|err| {
            if err.code == IpcErrorCode::NotFound {
                SshRangeError::Changed
            } else {
                SshRangeError::Ipc(err)
            }
        })?;
        if self.closed.load(Ordering::SeqCst) {
            drop(live);
            return Err(SshRangeError::Ipc(IpcError::new(
                IpcErrorCode::IoError,
                "SFTP stream closed",
            )));
        }
        if attrs.size != Some(self.total_bytes) || attrs.mtime != self.mtime {
            drop(live);
            return Err(SshRangeError::Changed);
        }
        Ok(live)
    }

    async fn restore_live(&self, live: LiveSftp) {
        if self.closed.load(Ordering::SeqCst) {
            drop(live);
            return;
        }
        let mut guard = self.live.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            drop(live);
            guard.take();
        } else {
            *guard = Some(live);
        }
    }

    async fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, SshRangeError> {
        if offset >= self.total_bytes || len == 0 {
            return Ok(Vec::new());
        }
        let target_len = (self.total_bytes - offset).min(len as u64) as usize;
        // Take ownership of `LiveSftp` before awaiting I/O: if this future is dropped or times out
        // mid-frame, the desynced child is dropped instead of corrupting future reads.
        let mut live = self.take_or_reopen_live().await?;
        let outcome = tokio::select! {
            biased;
            _ = self.cancel.notified() => {
                drop(live);
                return Err(SshRangeError::Ipc(IpcError::new(
                    IpcErrorCode::IoError,
                    "SFTP stream closed",
                )));
            }
            res = tokio::time::timeout(
                SFTP_IO_TIMEOUT,
                sftp_read_exact_window(
                    &mut live.stdout,
                    &mut live.stdin,
                    &live.handle,
                    &mut live.next_id,
                    offset,
                    target_len,
                    &self.resolved_path,
                ),
            ) => res,
        };
        match outcome {
            Ok(Ok(bytes)) => {
                self.restore_live(live).await;
                Ok(bytes)
            }
            Ok(Err(err)) => {
                drop(live);
                Err(SshRangeError::Ipc(err))
            }
            Err(_) => {
                drop(live);
                Err(SshRangeError::Ipc(IpcError::new(
                    IpcErrorCode::Timeout,
                    "Timed out reading remote file range over SFTP",
                )))
            }
        }
    }

    async fn has_changed(&self) -> Result<bool, IpcError> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let mut live = match self.take_or_reopen_live().await {
            Ok(live) => live,
            Err(SshRangeError::Changed) => return Ok(true),
            Err(SshRangeError::Ipc(err)) => return Err(err),
        };
        let outcome = tokio::select! {
            biased;
            _ = self.cancel.notified() => {
                drop(live);
                return Ok(false);
            }
            res = tokio::time::timeout(
                SFTP_IO_TIMEOUT,
                sftp_stat_path(
                    &mut live.stdout,
                    &mut live.stdin,
                    &self.wire_path,
                    &mut live.next_id,
                    &self.resolved_path,
                ),
            ) => res,
        };
        match outcome {
            Ok(Ok(stat)) => {
                self.restore_live(live).await;
                let Some(attrs) = stat else {
                    return Ok(true);
                };
                Ok(attrs.size != Some(self.total_bytes) || attrs.mtime != self.mtime)
            }
            Ok(Err(err)) => {
                drop(live);
                Err(err)
            }
            Err(_) => {
                drop(live);
                Err(IpcError::new(
                    IpcErrorCode::Timeout,
                    "Timed out checking remote file status over SFTP",
                ))
            }
        }
    }

    fn close_sync(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cancel.notify_waiters();
        if let Ok(mut guard) = self.live.try_lock() {
            guard.take();
        }
    }
}

/// Shell-command fallback when an SSH server disables the `sftp` subsystem.
pub struct ShellRangedReader {
    host: SshHost,
    resolved_path: String,
    windows: bool,
    total_bytes: u64,
    version: String,
}

fn posix_quote_home(remote_path: &str) -> String {
    if remote_path == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(suffix) = remote_path.strip_prefix("~/") {
        format!("\"$HOME\"/{}", direct::quote_posix(suffix))
    } else {
        direct::quote_posix(remote_path)
    }
}

fn strip_shell_marker(bytes: &[u8]) -> Result<&[u8], IpcError> {
    bytes
        .windows(SHELL_MARKER.len())
        .position(|w| w == SHELL_MARKER)
        .map(|at| &bytes[at + SHELL_MARKER.len()..])
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::ParseError,
                "Remote ranged read response is missing its start marker",
            )
        })
}

fn map_exit_3(err: IpcError, remote_path: &str) -> IpcError {
    let is_missing = err
        .details
        .as_ref()
        .and_then(|d| d.get("exitCode"))
        .and_then(|c| c.as_i64())
        == Some(3);
    if is_missing {
        IpcError::new(
            IpcErrorCode::NotFound,
            format!("Remote file not found or not a regular file: {remote_path}"),
        )
        .with_details(serde_json::json!({ "reason": "remoteFileMissing" }))
    } else {
        err
    }
}

impl ShellRangedReader {
    async fn probe_size(host: &SshHost, remote_path: &str, windows: bool) -> Result<u64, IpcError> {
        let command = if windows {
            use crate::runtime::powershell_data;
            let resolve = if remote_path == "~" {
                "$p=$HOME".to_string()
            } else if let Some(suffix) = remote_path.strip_prefix("~\\") {
                format!("$p=Join-Path $HOME {}", powershell_data(suffix))
            } else {
                format!("$p={}", powershell_data(remote_path))
            };
            // Open FileStream directly so Windows symlinks report target Length (not 0) and
            // UnauthorizedAccessException is not masked as exit 3 (NotFound).
            RemoteExecutor::Powershell.command(&format!(
                "{resolve}; if ([IO.Directory]::Exists($p)) {{ exit 3 }}; \
                 try {{ $f=[IO.File]::Open($p,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::ReadWrite) }} \
                 catch [IO.FileNotFoundException],[IO.DirectoryNotFoundException] {{ exit 3 }}; \
                 try {{ [Console]::Out.Write('FERRYX-REMOTE-RANGE:' + $f.Length) }} \
                 finally {{ $f.Dispose() }}"
            ))
        } else {
            let q = posix_quote_home(remote_path);
            let marker = String::from_utf8_lossy(SHELL_MARKER);
            RemoteExecutor::Sh.command(&format!(
                "test -f {q} || exit 3; test -r {q} || exit 13; \
                 sz=$(stat -c '%s' -- {q} 2>/dev/null || stat -f '%z' -- {q} 2>/dev/null || wc -c < {q}); \
                 printf '%s%s' '{marker}' \"$sz\""
            ))
        };
        let mut plan = direct::ssh_plan(host, command, false)?;
        let _lease = master::acquire(host).await.ok().flatten();
        if let Some(ref lease) = _lease {
            direct::use_master(&mut plan, lease.socket());
        }
        let raw = direct::bounded_output_with_limit(
            &plan,
            SFTP_OPEN_TIMEOUT,
            SHELL_MARKER.len() + SHELL_NOISE_ALLOWANCE + 64,
        )
        .await
        .map_err(|e| map_exit_3(e, remote_path))?;
        let text = String::from_utf8_lossy(strip_shell_marker(&raw)?);
        text.trim().parse::<u64>().map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Could not parse remote file size: {e}"),
            )
        })
    }

    async fn open(host: &SshHost, remote_path: String, windows: bool) -> Result<Self, IpcError> {
        let total_bytes = Self::probe_size(host, &remote_path, windows).await?;
        let version = format!("size-{total_bytes}");
        Ok(Self {
            host: host.clone(),
            resolved_path: remote_path,
            windows,
            total_bytes,
            version,
        })
    }

    async fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, SshRangeError> {
        if offset >= self.total_bytes || len == 0 {
            return Ok(Vec::new());
        }
        let want = (self.total_bytes - offset).min(len as u64) as usize;
        let (command, wire_limit) = if self.windows {
            use crate::runtime::powershell_data;
            let resolve = if self.resolved_path == "~" {
                "$p=$HOME".to_string()
            } else if let Some(suffix) = self.resolved_path.strip_prefix("~\\") {
                format!("$p=Join-Path $HOME {}", powershell_data(suffix))
            } else {
                format!("$p={}", powershell_data(&self.resolved_path))
            };
            let script = format!(
                "{resolve}; if ([IO.Directory]::Exists($p)) {{ exit 3 }}; \
                 $buf=New-Object byte[] {want}; $t=0; \
                 try {{ $f=[IO.File]::Open($p,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::ReadWrite) }} \
                 catch [IO.FileNotFoundException],[IO.DirectoryNotFoundException] {{ exit 3 }}; \
                 try {{ $null=$f.Seek({offset},[IO.SeekOrigin]::Begin); \
                 while ($t -lt {want}) {{ $r=$f.Read($buf,$t,{want}-$t); if ($r -le 0) {{ break }}; $t+=$r }} }} \
                 finally {{ $f.Dispose() }}; \
                 [Console]::Out.Write('FERRYX-REMOTE-RANGE:' + [Convert]::ToBase64String($buf,0,$t))"
            );
            (
                RemoteExecutor::Powershell.command(&script),
                want.div_ceil(3) * 4 + SHELL_MARKER.len() + SHELL_NOISE_ALLOWANCE,
            )
        } else {
            let q = posix_quote_home(&self.resolved_path);
            let start_one_based = offset.saturating_add(1);
            let marker = String::from_utf8_lossy(SHELL_MARKER);
            // Open fd 3 BEFORE printing marker or entering the pipe so missing/unreadable files
            // fail immediately instead of being masked by `head`'s exit 0.
            (
                RemoteExecutor::Sh.command(&format!(
                    "test -f {q} || exit 3; exec 3< {q} || exit 13; \
                     printf '%s' '{marker}'; tail -c +{start_one_based} <&3 | head -c {want}"
                )),
                want + SHELL_MARKER.len() + SHELL_NOISE_ALLOWANCE,
            )
        };
        let mut plan = direct::ssh_plan(&self.host, command, false).map_err(SshRangeError::Ipc)?;
        let _lease = master::acquire(&self.host).await.ok().flatten();
        if let Some(ref lease) = _lease {
            direct::use_master(&mut plan, lease.socket());
        }
        let raw = direct::bounded_output_with_limit(&plan, SFTP_IO_TIMEOUT, wire_limit)
            .await
            .map_err(|e| {
                let mapped = map_exit_3(e, &self.resolved_path);
                if mapped.code == IpcErrorCode::NotFound {
                    SshRangeError::Changed
                } else {
                    SshRangeError::Ipc(mapped)
                }
            })?;
        let payload = strip_shell_marker(&raw).map_err(SshRangeError::Ipc)?;
        if self.windows {
            use base64::{engine::general_purpose::STANDARD, Engine as _};
            let cleaned: Vec<u8> = payload
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            STANDARD.decode(cleaned).map_err(|e| {
                SshRangeError::Ipc(IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("Invalid base64 range from Windows SSH host: {e}"),
                ))
            })
        } else {
            Ok(payload.to_vec())
        }
    }

    async fn has_changed(&self) -> Result<bool, IpcError> {
        match Self::probe_size(&self.host, &self.resolved_path, self.windows).await {
            Ok(len) => Ok(len != self.total_bytes),
            Err(err) if err.code == IpcErrorCode::NotFound => Ok(true),
            Err(err) => Err(err),
        }
    }
}

/// Unified random-access SSH file reader: prefers persistent SFTP v3, falls back to shell ranges.
pub enum SshRemoteFileReader {
    Sftp(SftpFileSession),
    Shell(ShellRangedReader),
}

impl SshRemoteFileReader {
    /// Resolves `path` against `cwd` and opens a streaming reader on `host`.
    pub async fn open(
        host: &SshHost,
        path: &str,
        cwd: Option<&str>,
        windows: bool,
    ) -> Result<Self, IpcError> {
        let base = remote_fetch_base(path, cwd, windows)?;
        let remote_path = if windows {
            windows_remote_target_path(path, base)?
        } else {
            remote_target_path(path, base)?
        };
        match SftpFileSession::open(host, remote_path.clone(), windows).await {
            Ok(session) => Ok(Self::Sftp(session)),
            Err(err)
                if matches!(
                    err.code,
                    IpcErrorCode::NotFound
                        | IpcErrorCode::PermissionDenied
                        | IpcErrorCode::InvalidRequest
                        | IpcErrorCode::InvalidPath
                ) =>
            {
                Err(err)
            }
            Err(sftp_err) => {
                tracing::debug!(
                    host = %host.id,
                    error = %sftp_err.message,
                    "SFTP subsystem unavailable; falling back to shell ranged reader"
                );
                ShellRangedReader::open(host, remote_path, windows)
                    .await
                    .map(Self::Shell)
            }
        }
    }

    pub fn resolved_path(&self) -> &str {
        match self {
            Self::Sftp(s) => &s.resolved_path,
            Self::Shell(s) => &s.resolved_path,
        }
    }

    pub fn total_bytes(&self) -> u64 {
        match self {
            Self::Sftp(s) => s.total_bytes,
            Self::Shell(s) => s.total_bytes,
        }
    }

    pub fn version(&self) -> &str {
        match self {
            Self::Sftp(s) => &s.version,
            Self::Shell(s) => &s.version,
        }
    }

    pub async fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, SshRangeError> {
        match self {
            Self::Sftp(s) => s.read_range(offset, len).await,
            Self::Shell(s) => s.read_range(offset, len).await,
        }
    }

    pub async fn has_changed(&self) -> Result<bool, IpcError> {
        match self {
            Self::Sftp(s) => s.has_changed().await,
            Self::Shell(s) => s.has_changed().await,
        }
    }

    pub fn close(&self) {
        if let Self::Sftp(s) = self {
            s.close_sync();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_sftp_wire_path_handles_posix_windows_and_home() {
        assert_eq!(
            to_sftp_wire_path("/var/video.mp4", None, false).unwrap(),
            "/var/video.mp4"
        );
        assert_eq!(
            to_sftp_wire_path("~/clips/demo.mp4", Some("/home/indo"), false).unwrap(),
            "/home/indo/clips/demo.mp4"
        );
        assert_eq!(
            to_sftp_wire_path(r"C:\Users\sook\demo.mp4", None, true).unwrap(),
            "/C:/Users/sook/demo.mp4"
        );
        assert_eq!(
            to_sftp_wire_path(r"~\Videos\a.mov", Some("/C:/Users/sook"), true).unwrap(),
            "/C:/Users/sook/Videos/a.mov"
        );
    }

    #[tokio::test]
    async fn sftp_v3_client_reads_random_ranges_over_pipe() {
        let (mut client_in, mut server_in) = tokio::io::duplex(64 * 1024);
        let (mut server_out, mut client_out) = tokio::io::duplex(64 * 1024);
        let file_bytes: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        let server_bytes = file_bytes.clone();

        let server = tokio::spawn(async move {
            // INIT -> VERSION
            let (ty, body) = read_packet(&mut server_in).await.unwrap();
            assert_eq!(ty, SSH_FXP_INIT);
            assert_eq!(u32::from_be_bytes(body[..4].try_into().unwrap()), 3);
            let mut ver = Vec::new();
            push_u32(&mut ver, 3);
            write_packet(&mut server_out, SSH_FXP_VERSION, &ver)
                .await
                .unwrap();

            // STAT (pre-open regular-file check) -> ATTRS
            let (ty, body) = read_packet(&mut server_in).await.unwrap();
            assert_eq!(ty, SSH_FXP_STAT);
            let mut r = WireReader::new(&body);
            let id = r.read_u32().unwrap();
            assert_eq!(r.read_string().unwrap(), "/srv/demo.mp4");
            let mut resp = Vec::new();
            push_u32(&mut resp, id);
            push_u32(
                &mut resp,
                SSH_FILEXFER_ATTR_SIZE
                    | SSH_FILEXFER_ATTR_PERMISSIONS
                    | SSH_FILEXFER_ATTR_ACMODTIME,
            );
            push_u64(&mut resp, server_bytes.len() as u64);
            push_u32(&mut resp, S_IFREG | 0o644);
            push_u32(&mut resp, 77);
            push_u32(&mut resp, 77);
            write_packet(&mut server_out, SSH_FXP_ATTRS, &resp)
                .await
                .unwrap();

            // OPEN -> HANDLE
            let (ty, body) = read_packet(&mut server_in).await.unwrap();
            assert_eq!(ty, SSH_FXP_OPEN);
            let mut r = WireReader::new(&body);
            let id = r.read_u32().unwrap();
            assert_eq!(r.read_string().unwrap(), "/srv/demo.mp4");
            let mut resp = Vec::new();
            push_u32(&mut resp, id);
            push_bytes(&mut resp, b"h1");
            write_packet(&mut server_out, SSH_FXP_HANDLE, &resp)
                .await
                .unwrap();

            // FSTAT -> ATTRS (regular file, 1024 bytes, mtime 77)
            let (ty, body) = read_packet(&mut server_in).await.unwrap();
            assert_eq!(ty, SSH_FXP_FSTAT);
            let mut r = WireReader::new(&body);
            let id = r.read_u32().unwrap();
            let mut resp = Vec::new();
            push_u32(&mut resp, id);
            push_u32(
                &mut resp,
                SSH_FILEXFER_ATTR_SIZE
                    | SSH_FILEXFER_ATTR_PERMISSIONS
                    | SSH_FILEXFER_ATTR_ACMODTIME,
            );
            push_u64(&mut resp, server_bytes.len() as u64);
            push_u32(&mut resp, S_IFREG | 0o644);
            push_u32(&mut resp, 77);
            push_u32(&mut resp, 77);
            write_packet(&mut server_out, SSH_FXP_ATTRS, &resp)
                .await
                .unwrap();

            // READ(500, 100) -> DATA split across two responses
            for expected_offset in [500u64, 560u64] {
                let (ty, body) = read_packet(&mut server_in).await.unwrap();
                assert_eq!(ty, SSH_FXP_READ);
                let mut r = WireReader::new(&body);
                let id = r.read_u32().unwrap();
                let _handle = r.read_bytes().unwrap();
                let offset = r.read_u64().unwrap();
                let len = r.read_u32().unwrap() as usize;
                assert_eq!(offset, expected_offset);
                let slice_len = len.min(60);
                let mut resp = Vec::new();
                push_u32(&mut resp, id);
                push_bytes(
                    &mut resp,
                    &server_bytes[offset as usize..offset as usize + slice_len],
                );
                write_packet(&mut server_out, SSH_FXP_DATA, &resp)
                    .await
                    .unwrap();
            }
        });

        let (wire, handle, attrs, mut next_id) =
            sftp_handshake_and_open(&mut client_out, &mut client_in, "/srv/demo.mp4", false)
                .await
                .unwrap();
        assert_eq!(wire, "/srv/demo.mp4");
        assert_eq!(attrs.size, Some(1024));
        assert_eq!(attrs.mtime, Some(77));

        let data = sftp_read_exact_window(
            &mut client_out,
            &mut client_in,
            &handle,
            &mut next_id,
            500,
            100,
            "/srv/demo.mp4",
        )
        .await
        .unwrap();
        assert_eq!(data, file_bytes[500..600]);
        server.await.unwrap();
    }
}
