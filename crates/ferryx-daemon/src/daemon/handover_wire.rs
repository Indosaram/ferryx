use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use serde_json::Value;

pub const HANDOVER_MAGIC: [u8; 4] = *b"FXHO";
pub const HANDOVER_FRAMING_VERSION: u16 = 1;
pub const HANDOVER_HEADER_BYTES: usize = 60;
pub const HANDOVER_MAX_PAYLOAD_BYTES: u32 = 4 * 1024 * 1024;
pub const HANDOVER_MAX_FDS: usize = 16;

#[derive(Debug)]
pub enum HandoverWireError {
    Io(io::Error),
    Closed,
    BadMagic,
    BadFramingVersion(u16),
    ReservedFlags(u16),
    BadTransferId(String),
    PayloadTooLarge(u32),
    TooManyFds(u16),
    TruncatedControl,
    FdCountMismatch { declared: u16, actual: usize },
    InvalidPayload(serde_json::Error),
}

impl std::fmt::Display for HandoverWireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "handover wire io error: {e}"),
            Self::Closed => write!(f, "handover wire closed by peer"),
            Self::BadMagic => write!(f, "handover wire bad magic"),
            Self::BadFramingVersion(v) => write!(f, "handover wire bad framing version {v}"),
            Self::ReservedFlags(v) => write!(f, "handover wire reserved flags set: {v}"),
            Self::BadTransferId(id) => write!(f, "handover wire bad transfer id {id:?}"),
            Self::PayloadTooLarge(n) => write!(f, "handover wire payload too large: {n}"),
            Self::TooManyFds(n) => write!(f, "handover wire too many fds: {n}"),
            Self::TruncatedControl => write!(f, "handover wire control data truncated"),
            Self::FdCountMismatch { declared, actual } => {
                write!(
                    f,
                    "handover wire fd count mismatch: declared {declared}, received {actual}"
                )
            }
            Self::InvalidPayload(e) => write!(f, "handover wire invalid payload: {e}"),
        }
    }
}

impl std::error::Error for HandoverWireError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCredentials {
    pub uid: u32,
    pub gid: u32,
    pub pid: Option<i32>,
}

#[derive(Debug)]
pub struct HandoverFrame {
    pub kind: u16,
    pub transfer_id: String,
    pub frame_sequence: u64,
    pub flags: u16,
    pub payload: Value,
    pub fds: Vec<OwnedFd>,
}

impl HandoverFrame {
    pub fn new(kind: u16, transfer_id: String, frame_sequence: u64, payload: Value) -> Self {
        Self {
            kind,
            transfer_id,
            frame_sequence,
            flags: 0,
            payload,
            fds: Vec::new(),
        }
    }

    pub fn with_fds(mut self, fds: Vec<OwnedFd>) -> Self {
        self.fds = fds;
        self
    }
}

pub fn encode_header(
    kind: u16,
    transfer_id: &str,
    frame_sequence: u64,
    fd_count: u16,
    flags: u16,
    payload_len: u32,
) -> Result<[u8; HANDOVER_HEADER_BYTES], HandoverWireError> {
    let id_bytes = transfer_id.as_bytes();
    if id_bytes.len() != 36 || !id_bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        return Err(HandoverWireError::BadTransferId(transfer_id.to_string()));
    }
    let mut header = [0u8; HANDOVER_HEADER_BYTES];
    header[0..4].copy_from_slice(&HANDOVER_MAGIC);
    header[4..6].copy_from_slice(&HANDOVER_FRAMING_VERSION.to_be_bytes());
    header[6..8].copy_from_slice(&kind.to_be_bytes());
    header[8..12].copy_from_slice(&payload_len.to_be_bytes());
    header[12..48].copy_from_slice(id_bytes);
    header[48..56].copy_from_slice(&frame_sequence.to_be_bytes());
    header[56..58].copy_from_slice(&fd_count.to_be_bytes());
    header[58..60].copy_from_slice(&flags.to_be_bytes());
    Ok(header)
}

#[allow(clippy::type_complexity)]
pub fn decode_header(
    header: &[u8; HANDOVER_HEADER_BYTES],
) -> Result<(u16, String, u64, u16, u16, u32), HandoverWireError> {
    if header[0..4] != HANDOVER_MAGIC {
        return Err(HandoverWireError::BadMagic);
    }
    let version = u16::from_be_bytes([header[4], header[5]]);
    if version != HANDOVER_FRAMING_VERSION {
        return Err(HandoverWireError::BadFramingVersion(version));
    }
    let kind = u16::from_be_bytes([header[6], header[7]]);
    let payload_len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    let transfer_id_bytes = &header[12..48];
    if !transfer_id_bytes
        .iter()
        .all(|b| b.is_ascii_graphic() || *b == b' ')
    {
        return Err(HandoverWireError::BadTransferId(
            String::from_utf8_lossy(transfer_id_bytes).into_owned(),
        ));
    }
    let transfer_id = String::from_utf8_lossy(transfer_id_bytes).into_owned();
    if transfer_id.len() != 36 {
        return Err(HandoverWireError::BadTransferId(transfer_id));
    }
    let frame_sequence = u64::from_be_bytes(header[48..56].try_into().expect("8 bytes"));
    let fd_count = u16::from_be_bytes([header[56], header[57]]);
    let flags = u16::from_be_bytes([header[58], header[59]]);
    if flags != 0 {
        return Err(HandoverWireError::ReservedFlags(flags));
    }
    Ok((
        kind,
        transfer_id,
        frame_sequence,
        fd_count,
        flags,
        payload_len,
    ))
}

pub fn send_frame(fd: RawFd, frame: &HandoverFrame) -> Result<(), HandoverWireError> {
    let payload = serde_json::to_vec(&frame.payload).map_err(HandoverWireError::InvalidPayload)?;
    let payload_len =
        u32::try_from(payload.len()).map_err(|_| HandoverWireError::PayloadTooLarge(u32::MAX))?;
    if payload.len() as u64 > HANDOVER_MAX_PAYLOAD_BYTES as u64 {
        return Err(HandoverWireError::PayloadTooLarge(payload_len));
    }
    if frame.fds.len() > HANDOVER_MAX_FDS {
        return Err(HandoverWireError::TooManyFds(frame.fds.len() as u16));
    }
    let header = encode_header(
        frame.kind,
        &frame.transfer_id,
        frame.frame_sequence,
        frame.fds.len() as u16,
        frame.flags,
        payload_len,
    )?;
    let fd_values: Vec<RawFd> = frame.fds.iter().map(AsRawFd::as_raw_fd).collect();
    unsafe { send_raw_with_fds(fd, &header, &payload, &fd_values).map_err(HandoverWireError::Io) }
}

pub unsafe fn send_raw_with_fds(
    fd: RawFd,
    header: &[u8; HANDOVER_HEADER_BYTES],
    payload: &[u8],
    fds: &[RawFd],
) -> io::Result<()> {
    let mut iov: [libc::iovec; 2] = unsafe { std::mem::zeroed() };
    iov[0].iov_base = header.as_ptr() as *mut libc::c_void;
    iov[0].iov_len = header.len();
    iov[1].iov_base = payload.as_ptr() as *mut libc::c_void;
    iov[1].iov_len = payload.len();

    let mut _control_storage: Vec<usize>;
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = 2;
    if !fds.is_empty() {
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as _) } as usize;
        let usize_len = space.div_ceil(std::mem::size_of::<usize>());
        _control_storage = vec![0usize; usize_len];
        msg.msg_control = _control_storage.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = space as _;
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = unsafe { libc::CMSG_LEN(std::mem::size_of_val(fds) as _) } as _;
        let data = unsafe { libc::CMSG_DATA(cmsg) } as *mut RawFd;
        for (index, value) in fds.iter().enumerate() {
            data.add(index).write(*value);
        }
    }

    let total = header.len() + payload.len();
    let sent = loop {
        let n = unsafe { libc::sendmsg(fd, &msg, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break n as usize;
    };
    let mut offset = sent;
    let mut iov_offset = offset;
    while offset < total {
        let (slice, skip) = if iov_offset < header.len() {
            (&header[iov_offset..], 0usize)
        } else {
            let payload_offset = iov_offset - header.len();
            (&payload[payload_offset..], 0usize)
        };
        let _ = skip;
        let n = {
            let n = unsafe { libc::write(fd, slice.as_ptr() as *const libc::c_void, slice.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            n as usize
        };
        offset += n;
        iov_offset += n;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "handover wire short write",
            ));
        }
    }
    Ok(())
}

fn recv_bytes(fd: RawFd, buf: &mut [u8]) -> Result<usize, HandoverWireError> {
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(HandoverWireError::Io(err));
        }
        if n == 0 {
            return Err(HandoverWireError::Closed);
        }
        return Ok(n as usize);
    }
}

fn set_cloexec(fd: RawFd) -> Result<(), HandoverWireError> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(HandoverWireError::Io(io::Error::last_os_error()));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(HandoverWireError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(feature = "test-support")]
thread_local! {
    static FIRST_FRAGMENT_TX: std::cell::RefCell<Option<std::sync::mpsc::SyncSender<usize>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "test-support")]
pub fn set_first_fragment_tx(tx: Option<std::sync::mpsc::SyncSender<usize>>) {
    FIRST_FRAGMENT_TX.with(|slot| {
        *slot.borrow_mut() = tx;
    });
}

pub unsafe fn recv_header_with_control_capacity(
    fd: RawFd,
    header: &mut [u8; HANDOVER_HEADER_BYTES],
    control_ptr: *mut libc::c_void,
    control_len: usize,
    received: &mut Vec<OwnedFd>,
) -> Result<(), HandoverWireError> {
    let mut iov: [libc::iovec; 1] = unsafe { std::mem::zeroed() };
    iov[0].iov_base = header.as_mut_ptr() as *mut libc::c_void;
    iov[0].iov_len = header.len();
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = 1;
    msg.msg_control = control_ptr;
    msg.msg_controllen = control_len as _;

    let n = loop {
        let n = unsafe { libc::recvmsg(fd, &mut msg, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(HandoverWireError::Io(err));
        }
        break n as usize;
    };
    if n == 0 {
        return Err(HandoverWireError::Closed);
    }
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    // A truncated control message may report a length larger than the buffer that actually
    // holds it, and the kernel closes the descriptors that did not fit. Reading past the
    // buffer would wrap already-closed numbers, whose drop aborts the process; so collect
    // raw numbers here, bounded by the space the caller really provided, and wrap them only
    // once the truncation flag has been checked.
    let capacity = control_len.saturating_sub(unsafe { libc::CMSG_LEN(0) } as usize)
        / std::mem::size_of::<RawFd>();
    let mut raw_fds: Vec<RawFd> = Vec::new();
    while !cmsg.is_null() {
        if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
            let data_start = unsafe { libc::CMSG_DATA(cmsg) } as *const RawFd;
            let header_bytes = unsafe { libc::CMSG_LEN(0) } as usize;
            let data_len = (*cmsg).cmsg_len as usize - header_bytes;
            let count = (data_len / std::mem::size_of::<RawFd>()).min(capacity - raw_fds.len());
            for index in 0..count {
                raw_fds.push(unsafe { data_start.add(index).read() });
            }
        }
        cmsg = unsafe { libc::CMSG_NXTHDR(&msg, cmsg) };
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        // These received descriptors are still ours, so close them without wrapping: a number
        // the kernel already reclaimed must not reach an OwnedFd drop.
        for raw in raw_fds {
            unsafe { libc::close(raw) };
        }
        return Err(HandoverWireError::TruncatedControl);
    }
    for raw in raw_fds {
        received.push(unsafe { OwnedFd::from_raw_fd(raw) });
    }
    let mut received_bytes = n;
    #[cfg(feature = "test-support")]
    if received_bytes < HANDOVER_HEADER_BYTES {
        FIRST_FRAGMENT_TX.with(|slot| {
            if let Some(tx) = slot.borrow_mut().take() {
                let _ = tx.send(received_bytes);
            }
        });
    }
    while received_bytes < HANDOVER_HEADER_BYTES {
        let read = recv_bytes(fd, &mut header[received_bytes..HANDOVER_HEADER_BYTES])?;
        received_bytes += read;
    }
    Ok(())
}

pub fn recv_frame(fd: RawFd) -> Result<HandoverFrame, HandoverWireError> {
    recv_frame_with_control_capacity(fd, HANDOVER_MAX_FDS)
}

fn recv_frame_with_control_capacity(
    fd: RawFd,
    control_capacity_fds: usize,
) -> Result<HandoverFrame, HandoverWireError> {
    let mut header = [0u8; HANDOVER_HEADER_BYTES];
    let control_bytes =
        unsafe { libc::CMSG_SPACE((control_capacity_fds * std::mem::size_of::<RawFd>()) as _) }
            as usize;
    let usize_len = control_bytes.max(1).div_ceil(std::mem::size_of::<usize>());
    let mut control = vec![0usize; usize_len];
    let mut received: Vec<OwnedFd> = Vec::new();
    let outcome = unsafe {
        recv_header_with_control_capacity(
            fd,
            &mut header,
            control.as_mut_ptr() as *mut libc::c_void,
            control_bytes,
            &mut received,
        )
    };
    if let Err(error) = outcome {
        drop(received);
        return Err(error);
    }
    let (kind, transfer_id, frame_sequence, fd_count, flags, payload_len) =
        match decode_header(&header) {
            Ok(parsed) => parsed,
            Err(error) => {
                drop(received);
                return Err(error);
            }
        };
    if fd_count as usize > HANDOVER_MAX_FDS {
        drop(received);
        return Err(HandoverWireError::TooManyFds(fd_count));
    }
    if received.len() != fd_count as usize {
        let actual = received.len();
        drop(received);
        return Err(HandoverWireError::FdCountMismatch {
            declared: fd_count,
            actual,
        });
    }
    if payload_len > HANDOVER_MAX_PAYLOAD_BYTES {
        drop(received);
        return Err(HandoverWireError::PayloadTooLarge(payload_len));
    }
    let mut payload = vec![0u8; payload_len as usize];
    let mut filled = 0usize;
    while filled < payload.len() {
        match recv_bytes(fd, &mut payload[filled..]) {
            Ok(n) => filled += n,
            Err(error) => {
                drop(received);
                return Err(error);
            }
        }
    }
    let value: Value = match serde_json::from_slice(&payload) {
        Ok(value) => value,
        Err(error) => {
            drop(received);
            return Err(HandoverWireError::InvalidPayload(error));
        }
    };
    for descriptor in &received {
        if let Err(error) = set_cloexec(descriptor.as_raw_fd()) {
            drop(received);
            return Err(error);
        }
    }
    Ok(HandoverFrame {
        kind,
        transfer_id,
        frame_sequence,
        flags,
        payload: value,
        fds: received,
    })
}

pub fn peer_credentials(fd: RawFd) -> Result<PeerCredentials, HandoverWireError> {
    #[cfg(target_os = "macos")]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
            return Err(HandoverWireError::Io(io::Error::last_os_error()));
        }
        Ok(PeerCredentials {
            uid,
            gid,
            pid: None,
        })
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut libc::c_void,
                &mut len,
            )
        } != 0
        {
            return Err(HandoverWireError::Io(io::Error::last_os_error()));
        }
        Ok(PeerCredentials {
            uid: cred.uid,
            gid: cred.gid,
            pid: Some(cred.pid),
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = fd;
        Err(HandoverWireError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "peer credentials unsupported on this platform",
        )))
    }
}
