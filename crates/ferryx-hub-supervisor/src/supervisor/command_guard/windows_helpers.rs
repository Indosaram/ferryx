//! Pure, platform-independent helpers for the Windows command guard ([`super::windows`]).
//!
//! Kept outside `#[cfg(windows)]` so PE subsystem patching, `PATHEXT` resolution, Git Bash
//! function escaping, Git tool discovery, and named-pipe naming are compiled and unit-tested
//! on macOS and Linux CI as well as Windows.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{Installed, GUARD_DIR_NAME};

/// What a program name can end in, in the order cmd.exe tries them.
const EXTENSIONS: &[&str] = &["com", "exe", "bat", "cmd"];

/// The first `program` on `path` outside every guard folder, matching cmd.exe's extension order.
#[cfg_attr(not(windows), allow(dead_code))]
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

/// Exported bash functions for every shimmed program. Git's `bash.exe` and every login shell put
/// Git's own folders in front of `PATH`, and a function is found before any of them.
#[cfg_attr(not(windows), allow(dead_code))]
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
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn make_console(exe: &mut [u8]) -> std::io::Result<()> {
    const WINDOW: [u8; 2] = [2, 0];
    const CONSOLE: [u8; 2] = [3, 0];
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "not a PE executable");
    let header = exe.get(0x3c..0x40).ok_or_else(invalid)?;
    let header = u32::from_le_bytes(header.try_into().map_err(|_| invalid())?) as usize;
    let sig_end = header.checked_add(4).ok_or_else(invalid)?;
    if exe.get(header..sig_end) != Some(b"PE\0\0".as_slice()) {
        return Err(invalid());
    }
    // The signature and the file header are 24 bytes; Subsystem is 68 into the optional header.
    let at = header.checked_add(24 + 68).ok_or_else(invalid)?;
    let end = at.checked_add(2).ok_or_else(invalid)?;
    let subsystem = exe.get_mut(at..end).ok_or_else(invalid)?;
    if *subsystem == WINDOW {
        subsystem.copy_from_slice(&CONSOLE);
    }
    Ok(())
}

/// `search_path` and behind it the tools Git Bash brings: its own `rm` and `rmdir` are on no
/// `PATH` outside it, and must be shimmed all the same.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn with_git_tools(search_path: &OsString) -> std::io::Result<OsString> {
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

/// The pipe that stands for the control socket at `socket`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn pipe_name(socket: &Path) -> String {
    let digest = crate::archive::sha256_hex(&socket.to_string_lossy().to_lowercase());
    format!(r"\\.\pipe\ferryx-hub-control-{}", &digest[..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_pe(pe_offset: u32, subsystem: [u8; 2]) -> Vec<u8> {
        let pe = pe_offset as usize;
        let len = pe + 24 + 70;
        let mut bytes = vec![0u8; len];
        bytes[0..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&pe_offset.to_le_bytes());
        bytes[pe..pe + 4].copy_from_slice(b"PE\0\0");
        bytes[pe + 24 + 68..pe + 24 + 70].copy_from_slice(&subsystem);
        bytes
    }

    #[test]
    fn make_console_patches_gui_subsystem_leaves_console_alone_and_rejects_invalid_pe() {
        let mut gui = synthetic_pe(0x80, [2, 0]);
        make_console(&mut gui).unwrap();
        assert_eq!(&gui[0x80 + 24 + 68..0x80 + 24 + 70], &[3, 0]);

        let mut already_console = synthetic_pe(0x80, [3, 0]);
        make_console(&mut already_console).unwrap();
        assert_eq!(&already_console[0x80 + 24 + 68..0x80 + 24 + 70], &[3, 0]);

        // Unrelated subsystems (e.g., native [1, 0]) stay untouched.
        let mut native = synthetic_pe(0x80, [1, 0]);
        make_console(&mut native).unwrap();
        assert_eq!(&native[0x80 + 24 + 68..0x80 + 24 + 70], &[1, 0]);

        // Truncated, missing PE signature, and overflowing e_lfanew all return InvalidData.
        assert_eq!(
            make_console(&mut [0u8; 64]).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        let mut bad_sig = synthetic_pe(0x80, [2, 0]);
        bad_sig[0x80..0x84].copy_from_slice(b"NOPE");
        assert_eq!(
            make_console(&mut bad_sig).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        let mut overflow = vec![0u8; 0x40];
        overflow[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            make_console(&mut overflow).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn resolve_real_program_skips_guard_dirs_case_insensitively_and_follows_pathext_order() {
        let root = std::env::temp_dir().join(format!(
            "guard-win-helpers-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let guard = root.join("Command-Guards");
        let tools = root.join("tools");
        let npm = root.join("npm");
        std::fs::create_dir_all(&guard).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::create_dir_all(&npm).unwrap();

        // Guard folder has .exe, must be ignored regardless of case.
        std::fs::write(guard.join("git.exe"), b"").unwrap();
        std::fs::write(guard.join("vercel.exe"), b"").unwrap();

        // Bare file without Windows extension is ignored; .cmd is chosen.
        std::fs::write(npm.join("vercel"), b"").unwrap();
        std::fs::write(npm.join("vercel.cmd"), b"@echo off\r\n").unwrap();

        // Precedence inside one directory: .com > .exe > .bat > .cmd.
        std::fs::write(tools.join("git.cmd"), b"").unwrap();
        std::fs::write(tools.join("git.bat"), b"").unwrap();
        std::fs::write(tools.join("git.exe"), b"").unwrap();
        std::fs::write(tools.join("tool.com"), b"").unwrap();
        std::fs::write(tools.join("tool.exe"), b"").unwrap();

        let path = std::env::join_paths([&guard, &npm, &tools]).unwrap();
        assert_eq!(
            resolve_real_program("vercel", &path),
            Some(npm.join("vercel.cmd"))
        );
        assert_eq!(
            resolve_real_program("git", &path),
            Some(tools.join("git.exe"))
        );
        assert_eq!(
            resolve_real_program("tool", &path),
            Some(tools.join("tool.com"))
        );
        assert_eq!(resolve_real_program("missing", &path), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shell_env_normalizes_backslashes_and_escapes_single_quotes() {
        let installed = Installed {
            dir: PathBuf::from(r"C:\Users\O'Brien\.ferryx\hub\command-guard\command-guards"),
            programs: vec!["git", "rm"],
        };
        assert_eq!(
            shell_env(&installed),
            vec![
                (
                    "BASH_FUNC_git%%".to_owned(),
                    "() { 'C:/Users/O'\\''Brien/.ferryx/hub/command-guard/command-guards/git.exe' \"$@\"; }".to_owned(),
                ),
                (
                    "BASH_FUNC_rm%%".to_owned(),
                    "() { 'C:/Users/O'\\''Brien/.ferryx/hub/command-guard/command-guards/rm.exe' \"$@\"; }".to_owned(),
                ),
            ]
        );
    }

    #[test]
    fn pipe_name_is_deterministic_case_insensitive_and_distinct_per_socket_path() {
        let upper = pipe_name(Path::new(r"C:\Users\Alice\.ferryx\hub\control.sock"));
        let lower = pipe_name(Path::new(r"c:\users\alice\.ferryx\hub\control.sock"));
        let other = pipe_name(Path::new(r"C:\Users\Bob\.ferryx\hub\control.sock"));
        assert_eq!(upper, lower);
        assert_ne!(upper, other);
        assert!(upper.starts_with(r"\\.\pipe\ferryx-hub-control-"));
        let suffix = upper.strip_prefix(r"\\.\pipe\ferryx-hub-control-").unwrap();
        assert_eq!(suffix.len(), 32);
        assert!(suffix.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn with_git_tools_appends_git_for_windows_usr_bin_when_present() {
        let root =
            std::env::temp_dir().join(format!("guard-git-tools-{}", uuid::Uuid::new_v4().simple()));
        let git_cmd = root.join("Git").join("cmd");
        let git_usr_bin = root.join("Git").join("usr").join("bin");
        std::fs::create_dir_all(&git_cmd).unwrap();
        std::fs::create_dir_all(&git_usr_bin).unwrap();
        std::fs::write(git_cmd.join("git.exe"), b"").unwrap();
        std::fs::write(git_usr_bin.join("rm.exe"), b"").unwrap();

        let search_path = std::env::join_paths([&git_cmd]).unwrap();
        let expanded = with_git_tools(&search_path).unwrap();
        let dirs: Vec<PathBuf> = std::env::split_paths(&expanded).collect();
        assert_eq!(dirs, vec![git_cmd, git_usr_bin]);
        assert!(resolve_real_program("rm", &expanded).is_some());

        let _ = std::fs::remove_dir_all(&root);
    }
}
