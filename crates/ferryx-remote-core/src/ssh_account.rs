//! Current OS user account metadata used by the built-in SSH server and remote host checks.

use std::path::PathBuf;

/// The account the daemon runs as: what SSH sessions run as, and the only user they may name.
#[derive(Debug, Clone)]
pub struct Account {
    pub name: Option<String>,
    pub home: PathBuf,
    #[cfg_attr(windows, allow(dead_code))]
    pub shell: Option<String>,
}

impl Account {
    pub fn current() -> Self {
        #[cfg(unix)]
        {
            if let Some(account) = unix_account() {
                return account;
            }
        }
        let name = ["USER", "USERNAME", "LOGNAME"]
            .iter()
            .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()));
        let home = dirs::home_dir().unwrap_or_else(std::env::temp_dir);
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|value| !value.is_empty());
        Self { name, home, shell }
    }
}

#[cfg(unix)]
fn unix_account() -> Option<Account> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: getpwuid_r writes only into `pwd` and `buf`, both owned here and sized as passed;
    // every string it points at lives in `buf` and is copied out before `buf` goes away.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0 as libc::c_char; 16 * 1024];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            libc::geteuid(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() {
            return None;
        }
        let text = |ptr: *const libc::c_char| {
            (!ptr.is_null())
                .then(|| std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned())
                .filter(|value| !value.is_empty())
        };
        let home = (!pwd.pw_dir.is_null()).then(|| {
            PathBuf::from(std::ffi::OsStr::from_bytes(
                std::ffi::CStr::from_ptr(pwd.pw_dir).to_bytes(),
            ))
        })?;
        Some(Account {
            name: text(pwd.pw_name),
            home,
            shell: text(pwd.pw_shell),
        })
    }
}
