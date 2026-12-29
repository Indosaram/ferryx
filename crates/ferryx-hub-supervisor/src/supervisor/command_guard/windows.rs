//! The guard on Windows. A shim is the daemon's executable itself under the guarded program's
//! name: cmd.exe, PowerShell, Git Bash and `CreateProcess` all find an `.exe` in the first
//! `PATH` folder, where a `.cmd` would be passed over by `CreateProcess` and would mangle
//! arguments. The control socket is a named pipe that only the current user can open, and a
//! shim asks nothing of a pipe another user owns.

use std::ffi::{c_void, OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, ERROR_PIPE_BUSY, HANDLE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use super::{autonomy_rules, Installed, GUARD_DIR_NAME, NOT_FOUND_EXIT_CODE};

/// The file of a guard folder that names the control socket its shims ask.
const CONTROL_FILE: &str = ".control";
/// What a program name can end in, in the order cmd.exe tries them.
const EXTENSIONS: &[&str] = &["com", "exe", "bat", "cmd"];
/// How long a shim waits for a free instance of the pipe.
const BUSY_WAIT: Duration = Duration::from_secs(10);
/// Installs replace files one at a time.
static INSTALL: Mutex<()> = Mutex::new(());

/// When this process was started under a guarded program's name in a guard folder, acts as that
/// shim and returns its exit status. Every executable that can serve the hub calls it first.
pub fn wrapper_exit_code() -> Option<i32> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    if !dir.file_name()?.eq_ignore_ascii_case(GUARD_DIR_NAME) {
        return None;
    }
    let stem = exe.file_stem()?.to_string_lossy().to_ascii_lowercase();
    if !autonomy_rules::GUARDED_PROGRAMS.contains(&stem.as_str()) {
        return None;
    }
    let socket = match std::fs::read_to_string(dir.join(CONTROL_FILE)) {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("ferryx: {stem} was not run: the guard's control file was not read: {error}");
            return Some(super::BLOCKED_EXIT_CODE);
        }
    };
    let args = [OsString::from(socket), OsString::from(stem)]
        .into_iter()
        .chain(std::env::args_os().skip(1));
    Some(super::run(args))
}

/// The first `program` on `path` outside every guard folder.
pub(super) fn resolve_real_program(program: &str, path: &OsString) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .filter(|dir| {
            dir.file_name()
                .is_none_or(|name| !name.eq_ignore_ascii_case(GUARD_DIR_NAME))
        })
        .flat_map(|dir| {
            EXTENSIONS
                .iter()
                .map(move |extension| dir.join(format!("{program}.{extension}")))
        })
        .find(|candidate| candidate.is_file())
}

/// Runs the real program on this process's console and returns its exit status. Ctrl+C reaches
/// the program; the shim stays to report how it ended.
pub(super) fn wait_for(real: &Path, args: &[OsString]) -> std::io::Result<i32> {
    unsafe extern "system" fn stay(_event: u32) -> i32 {
        1
    }
    // SAFETY: the handler is a plain function that lives as long as the process.
    if unsafe { SetConsoleCtrlHandler(Some(stay), 1) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let status = std::process::Command::new(real).args(args).status()?;
    Ok(status.code().unwrap_or(NOT_FOUND_EXIT_CODE))
}

/// Exported bash functions for every shimmed program. Git's `bash.exe` and every login shell put
/// Git's own folders in front of `PATH`, and a function is found before any of them.
pub(super) fn shell_env(installed: &Installed) -> Vec<(String, String)> {
    let dir = installed.dir.to_string_lossy().replace('\\', "/");
    let dir = dir.replace('\'', "'\\''");
    installed
        .programs
        .iter()
        .map(|name| {
            (
                format!("BASH_FUNC_{name}%%"),
                format!("() {{ '{dir}/{name}.exe' \"$@\"; }}"),
            )
        })
        .collect()
}

/// Puts `exe` in the console subsystem. A shim copied from the desktop app would otherwise be a
/// window program, which shells do not wait for.
fn make_console(exe: &mut [u8]) -> std::io::Result<()> {
    const WINDOW: [u8; 2] = [2, 0];
    const CONSOLE: [u8; 2] = [3, 0];
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "not a PE executable");
    let header = exe.get(0x3c..0x40).ok_or_else(invalid)?;
    let header = u32::from_le_bytes(header.try_into().map_err(|_| invalid())?) as usize;
    if exe.get(header..header + 4) != Some(b"PE\0\0".as_slice()) {
        return Err(invalid());
    }
    // The signature and the file header are 24 bytes; Subsystem is 68 into the optional header.
    let at = header + 24 + 68;
    let subsystem = exe.get_mut(at..at + 2).ok_or_else(invalid)?;
    if *subsystem == WINDOW {
        subsystem.copy_from_slice(&CONSOLE);
    }
    Ok(())
}

fn stamp(file: &Path) -> std::io::Result<(u64, u128)> {
    let meta = file.metadata()?;
    let modified = meta
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(std::io::Error::other)?;
    Ok((meta.len(), modified.as_nanos()))
}

/// Moves `staged` over `target`. A running executable cannot be replaced, only moved aside.
fn replace(staged: &Path, target: &Path) -> std::io::Result<()> {
    if std::fs::rename(staged, target).is_ok() {
        return Ok(());
    }
    let aside = target.with_file_name(format!(".old-{}", uuid::Uuid::new_v4()));
    std::fs::rename(target, aside)?;
    std::fs::rename(staged, target)
}

fn remove_if_present(file: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// `search_path` and behind it the tools Git Bash brings: its own `rm` and `rmdir` are on no
/// `PATH` outside it, and must be shimmed all the same.
fn with_git_tools(search_path: &OsString) -> std::io::Result<OsString> {
    let tools = std::env::split_paths(search_path)
        .filter(|dir| dir.join("git.exe").is_file())
        .flat_map(|dir| {
            dir.ancestors()
                .map(|root| root.join("usr").join("bin"))
                .collect::<Vec<_>>()
        })
        .find(|tools| tools.is_dir());
    std::env::join_paths(std::env::split_paths(search_path).chain(tools))
        .map_err(std::io::Error::other)
}

/// Writes a shim for every guarded program that `search_path` or Git Bash holds.
pub(super) fn install_guards(
    state_dir: &Path,
    program: &Path,
    socket: &Path,
    search_path: &OsString,
) -> std::io::Result<Installed> {
    let _installing = INSTALL.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = state_dir.join(GUARD_DIR_NAME);
    std::fs::create_dir_all(&dir)?;
    let (len, modified) = stamp(program)?;
    // One console copy per build of the program; every shim is a hard link to it.
    let master_name = format!(".shim-{len}-{modified}.exe");
    let master = dir.join(&master_name);
    let fresh = !master.is_file();
    if fresh {
        let mut bytes = std::fs::read(program)?;
        make_console(&mut bytes)?;
        let staged = dir.join(format!(".{}", uuid::Uuid::new_v4()));
        std::fs::write(&staged, bytes)?;
        std::fs::rename(&staged, &master)?;
    }
    // The libraries the program loads from its own folder.
    if let Some(folder) = program.parent() {
        for entry in std::fs::read_dir(folder)? {
            let library = entry?.path();
            let is_library = library
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("dll"));
            let Some(name) = library.file_name().filter(|_| is_library) else {
                continue;
            };
            let copy = dir.join(name);
            if copy.is_file() && stamp(&copy)? == stamp(&library)? {
                continue;
            }
            let staged = dir.join(format!(".{}", uuid::Uuid::new_v4()));
            std::fs::copy(&library, &staged)?;
            replace(&staged, &copy)?;
        }
    }
    let in_shells = with_git_tools(search_path)?;
    let mut programs = Vec::new();
    for &name in autonomy_rules::GUARDED_PROGRAMS {
        let shim = dir.join(format!("{name}.exe"));
        if resolve_real_program(name, &in_shells).is_none() {
            remove_if_present(&shim)?;
            continue;
        }
        programs.push(name);
        if !shim.is_file() || stamp(&shim)? != stamp(&master)? {
            let staged = dir.join(format!(".{}", uuid::Uuid::new_v4()));
            std::fs::hard_link(&master, &staged)?;
            replace(&staged, &shim)?;
        }
    }
    let control = dir.join(CONTROL_FILE);
    let socket = socket.to_string_lossy();
    if !std::fs::read_to_string(&control).is_ok_and(|written| written == socket) {
        let staged = dir.join(format!(".{}", uuid::Uuid::new_v4()));
        std::fs::write(&staged, socket.as_bytes())?;
        std::fs::rename(&staged, &control)?;
    }
    if fresh {
        discard_replaced(&dir, &master_name)?;
    }
    Ok(Installed { dir, programs })
}

/// Deletes what earlier builds left. A shim still running keeps its file until a later install.
fn discard_replaced(dir: &Path, master_name: &str) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let stale =
            name.starts_with(".old-") || (name.starts_with(".shim-") && name != master_name);
        if stale {
            if let Err(error) = std::fs::remove_file(entry.path()) {
                tracing::debug!(%error, name, "an earlier shim is still in use");
            }
        }
    }
    Ok(())
}

/// The pipe that stands for the control socket at `socket`.
fn pipe_name(socket: &Path) -> String {
    let digest = crate::archive::sha256_hex(&socket.to_string_lossy().to_lowercase());
    format!(r"\\.\pipe\ferryx-hub-control-{}", &digest[..32])
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain([0]).collect()
}

fn sid_text(sid: PSID) -> std::io::Result<String> {
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` is a SID the system returned; `text` receives an allocation freed below.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `text` is a NUL-terminated string until it is freed.
    let sid = unsafe {
        let len = (0..).take_while(|&at| *text.add(at) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    };
    // SAFETY: `text` was allocated by `ConvertSidToStringSidW`.
    unsafe { LocalFree(text.cast()) };
    Ok(sid)
}

/// The current user's SID.
fn user_sid() -> std::io::Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo handle of this process is always valid; `token` is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut len = 0u32;
    // SAFETY: a null buffer of length 0 asks for the length.
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    // In words, so that the `TOKEN_USER` at its start is aligned.
    let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buffer` holds `len` bytes.
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast::<c_void>(),
            len,
            &mut len,
        )
    };
    let sid = if read == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        // SAFETY: the call filled `buffer` with a `TOKEN_USER` whose SID points into it.
        sid_text(unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid })
    };
    // SAFETY: `token` was opened above.
    unsafe { CloseHandle(token) };
    sid
}

/// The instances of the control pipe at `socket`, open to the current user alone.
pub struct ControlPipe {
    name: String,
    sddl: Vec<u16>,
}

impl ControlPipe {
    pub fn new(socket: &Path) -> std::io::Result<Self> {
        let sid = user_sid()?;
        Ok(Self {
            name: pipe_name(socket),
            // Owned by the user, which a shim checks, with a list that names nobody else.
            sddl: wide(&format!("O:{sid}D:P(A;;GA;;;{sid})")),
        })
    }

    /// One more instance. The `first` one fails while any process holds the name, so a pipe is
    /// never joined to one somebody else made.
    pub fn instance(&self, first: bool) -> std::io::Result<NamedPipeServer> {
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; `descriptor` receives an allocation freed below.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                self.sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: `attributes` and its descriptor live across the call, which copies them.
        let server = unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    &self.name,
                    std::ptr::from_mut(&mut attributes).cast(),
                )
        };
        // SAFETY: `descriptor` was allocated by the conversion above.
        unsafe { LocalFree(descriptor) };
        server
    }
}

/// Opens the control pipe of `socket` and checks that the current user owns it.
fn connect(socket: &Path) -> std::io::Result<std::fs::File> {
    let name = pipe_name(socket);
    let deadline = Instant::now() + BUSY_WAIT;
    let pipe = loop {
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            // The server may learn who asks, never act as them.
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&name);
        match opened {
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && Instant::now() < deadline =>
            {
                let left = deadline.saturating_duration_since(Instant::now());
                // SAFETY: the name is NUL-terminated. A failed wait is seen by the next open.
                unsafe { WaitNamedPipeW(wide(&name).as_ptr(), left.as_millis().max(1) as u32) };
            }
            opened => break opened?,
        }
    };
    let mut owner: PSID = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: the handle is open; `owner` points into `descriptor`, freed below.
    let status = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle() as HANDLE,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(std::io::Error::from_raw_os_error(status as i32));
    }
    let owner = sid_text(owner);
    // SAFETY: `descriptor` was allocated by `GetSecurityInfo`.
    unsafe { LocalFree(descriptor) };
    if owner? != user_sid()? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "another user owns the control pipe",
        ));
    }
    Ok(pipe)
}

pub(super) fn answers(socket: &Path) -> std::io::Result<()> {
    connect(socket).map(drop)
}

/// Sends one control line and reads the line that answers it, within `wait`.
pub(super) fn exchange(socket: &Path, line: &str, wait: Duration) -> std::io::Result<String> {
    let mut pipe = connect(socket)?;
    pipe.write_all(line.as_bytes())?;
    let (sender, answered) = std::sync::mpsc::channel();
    // A pipe opened this way has no read timeout. The thread ends with the shim's process.
    std::thread::spawn(move || {
        let mut answer = String::new();
        let read = BufReader::new(pipe).read_line(&mut answer).map(|_| answer);
        if sender.send(read).is_err() {
            tracing::debug!("the hub answered after the shim gave up");
        }
    });
    answered
        .recv_timeout(wait)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_program_is_made_a_console_program() {
        let mut exe = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let header = u32::from_le_bytes(exe[0x3c..0x40].try_into().unwrap()) as usize;
        let at = header + 24 + 68;
        exe[at] = 2;
        make_console(&mut exe).unwrap();
        assert_eq!(exe[at..at + 2], [3, 0]);
        assert!(make_console(&mut [0; 64]).is_err());
    }

    #[test]
    fn a_program_is_found_by_the_extensions_cmd_tries_outside_the_guard_folder() {
        let root = std::env::temp_dir().join(format!("guard-path-{}", uuid::Uuid::new_v4()));
        let (guard, tools) = (root.join(GUARD_DIR_NAME), root.join("tools"));
        std::fs::create_dir_all(&guard).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(guard.join("vercel.exe"), "").unwrap();
        std::fs::write(tools.join("vercel"), "").unwrap();
        std::fs::write(tools.join("vercel.cmd"), "").unwrap();
        let path = std::env::join_paths([&guard, &tools]).unwrap();
        assert_eq!(
            resolve_real_program("vercel", &path),
            Some(tools.join("vercel.cmd"))
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
