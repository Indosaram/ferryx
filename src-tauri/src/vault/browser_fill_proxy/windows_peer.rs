use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, MIB_TCP_STATE_ESTAB,
    TCP_TABLE_OWNER_PID_ALL,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

fn open_process(pid: u32) -> Option<OwnedHandle> {
    // SAFETY: plain integer arguments; null denotes failure and no handle is inherited.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: OpenProcess transferred ownership of this non-null handle to us.
    Some(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(crate) fn process_image(pid: u32) -> Option<PathBuf> {
    use std::os::windows::io::AsRawHandle;
    let process = open_process(pid)?;
    let mut buffer = vec![0u16; 32768];
    let mut length = u32::try_from(buffer.len()).ok()?;
    // SAFETY: process remains open and buffer has length writable UTF-16 code units.
    if unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, buffer.as_mut_ptr(), &mut length)
    } == 0
    {
        return None;
    }
    let name = buffer.get(..usize::try_from(length).ok()?)?;
    PathBuf::from(std::ffi::OsString::from_wide(name))
        .canonicalize()
        .ok()
}

fn token_user(process: windows_sys::Win32::Foundation::HANDLE) -> Option<Vec<usize>> {
    use std::os::windows::io::AsRawHandle;
    let mut token = std::ptr::null_mut();
    // SAFETY: process is a live handle supplied by our callers; token is a writable out pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    // SAFETY: OpenProcessToken transferred ownership of a valid token handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut length = 0;
    // SAFETY: a null buffer and zero size request the required allocation size only.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut length,
        )
    };
    if usize::try_from(length).ok()? < std::mem::size_of::<TOKEN_USER>() {
        return None;
    }
    // usize storage provides alignment for TOKEN_USER and keeps its embedded SID alive.
    let words = usize::try_from(length)
        .ok()?
        .div_ceil(std::mem::size_of::<usize>());
    let mut buffer = vec![0usize; words];
    // SAFETY: buffer is aligned and at least length bytes long, and token remains open.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            length,
            &mut length,
        )
    } == 0
    {
        return None;
    }
    Some(buffer)
}

pub(crate) fn same_user(pid: u32) -> bool {
    use std::os::windows::io::AsRawHandle;
    let Some(process) = open_process(pid) else {
        return false;
    };
    let Some(peer) = token_user(process.as_raw_handle()) else {
        return false;
    };
    // SAFETY: GetCurrentProcess takes no arguments and returns a borrowed pseudo-handle.
    let Some(own) = token_user(unsafe { GetCurrentProcess() }) else {
        return false;
    };
    // SAFETY: successful TokenUser queries initialized aligned TOKEN_USER values and their
    // embedded SID pointers; both backing buffers remain alive for the EqualSid call.
    unsafe {
        let peer = &*peer.as_ptr().cast::<TOKEN_USER>();
        let own = &*own.as_ptr().cast::<TOKEN_USER>();
        EqualSid(peer.User.Sid, own.User.Sid) != 0
    }
}

/// Attributes the opposite end of an established IPv4 loopback connection. Pass the peer's
/// port first: this also works in the GUI when attributing an accepted daemon connection.
pub(crate) fn tcp_peer_pid(peer_port: u16, local_port: u16) -> Option<u32> {
    let mut length = 0;
    // SAFETY: null buffer with zero length only queries the required table size.
    let status = unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut length,
            0,
            u32::from(AF_INET),
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    };
    if status != ERROR_INSUFFICIENT_BUFFER {
        return None;
    }
    let mut buffer = vec![0u32; usize::try_from(length).ok()?.div_ceil(4)];
    let capacity = buffer.len().checked_mul(4)?;
    // SAFETY: buffer is DWORD-aligned and holds at least length writable bytes.
    if unsafe {
        GetExtendedTcpTable(
            buffer.as_mut_ptr().cast(),
            &mut length,
            0,
            u32::from(AF_INET),
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    } != NO_ERROR
    {
        return None;
    }
    let length = usize::try_from(length).ok()?;
    let offset = std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table);
    if length > capacity || length < offset {
        return None;
    }
    let count = usize::try_from(*buffer.first()?).ok()?;
    let row_size = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    if count.checked_mul(row_size)?.checked_add(offset)? > length {
        return None;
    }
    let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
    for index in 0..count {
        let position = offset.checked_add(index.checked_mul(row_size)?)?;
        // SAFETY: the checked table count bounds each row within the initialized allocation;
        // offset and row size are DWORD-aligned as required by MIB_TCPROW_OWNER_PID.
        let row = unsafe {
            &*buffer
                .as_ptr()
                .cast::<u8>()
                .add(position)
                .cast::<MIB_TCPROW_OWNER_PID>()
        };
        if row.dwState == u32::try_from(MIB_TCP_STATE_ESTAB).ok()?
            && row.dwLocalAddr == loopback
            && row.dwRemoteAddr == loopback
            && row.dwLocalPort == u32::from(peer_port.to_be())
            && row.dwRemotePort == u32::from(local_port.to_be())
        {
            return (row.dwOwningPid != 0).then_some(row.dwOwningPid);
        }
    }
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::vault::browser_fill_proxy::peer::{self, Expectation, Identity};

    #[test]
    fn established_loopback_peer_is_attributed_to_own_process() {
        // Given a real connected listener in this process, with both endpoints kept alive.
        let listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("bind listener");
        let server_port = listener.local_addr().expect("listener address").port();
        let client =
            std::net::TcpStream::connect(listener.local_addr().expect("address")).expect("connect");
        let (_accepted, _) = listener.accept().expect("accept");
        let client_port = client.local_addr().expect("client address").port();

        // When the server endpoint is looked up in the kernel table.
        let pid = tcp_peer_pid(server_port, client_port);

        // Then its owner is this test process.
        assert_eq!(pid, Some(std::process::id()));
    }

    #[test]
    fn same_user_peer_running_another_image_is_refused() {
        // Given two different real files so canonicalization succeeds for both images.
        let other = tempfile::NamedTempFile::new().expect("other image file");
        let identity = Identity {
            same_user: true,
            pid: Some(std::process::id()),
            exe: Some(other.path().to_path_buf()),
        };
        let expected = [Expectation::Image(peer::own_image())];

        // When the same shared decision function used in the transport judges the peer.
        let verdict = peer::judge(&identity, &expected);

        // Then a different image is refused even for the same user.
        assert_eq!(verdict, Err(peer::UNVERIFIED));
    }

    #[test]
    fn own_process_sid_and_image_are_accepted() {
        // Given the live identity resolved through the Windows helpers.
        let pid = std::process::id();
        let identity = Identity {
            same_user: same_user(pid),
            pid: Some(pid),
            exe: process_image(pid),
        };
        let expected = [Expectation::Published {
            pid,
            start: peer::process_start(pid).expect("own start time"),
            exe: peer::own_image(),
        }];

        // When the published identity is checked, then this process is accepted.
        assert_eq!(peer::judge(&identity, &expected), Ok(()));
    }
}
