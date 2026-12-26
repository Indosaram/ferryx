//! Installs, updates and removes the host's virtual microphone ("Ferryx Microphone") from host
//! settings. It runs in the GUI, not the daemon: the administrator prompt needs the owner's
//! desktop session, and the GUI owns the app bundle the driver ships in. The daemon is only asked
//! to probe again afterwards (`RemoteDesktopHostMicRefresh`), so no running session restarts.
//!
//! The driver files come from the installed app's resources, never from a staged or downloaded
//! copy: Windows elevates this same executable (`ferryx rd-host --install-mic-driver <inf>`), and
//! macOS runs the compiled-in
//! `remote_desktop_host_mic.sh`, which verifies its own root-owned copy of the driver. Linux needs no driver (a PipeWire node), so nothing here
//! applies there.

use ferryx_daemon_protocol::protocol::{RdHostMicSink, RdHostMicState};
use ferryx_rd_host::virtual_mic::MicInstallError;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, TryLockError};

/// Where the packaging step puts the driver, relative to the app's resource directory.
#[cfg(any(target_os = "macos", test))]
const MACOS_DRIVER: &str = "drivers/macos/FerryxMic.driver";
#[cfg(any(target_os = "windows", test))]
const WINDOWS_INF: &str = "drivers/windows/FerryxMic.inf";

/// Shown instead of the installer on a Microsoft Store (MSIX) install, which cannot install
/// kernel drivers.
pub const MSIX_NOTICE: &str = "Host microphone needs the standalone Ferryx installer";
/// Shown when this build carries no driver package.
pub const MISSING_PACKAGE_NOTICE: &str =
    "This Ferryx build does not include the virtual microphone driver";
/// Shown while the background service predates microphones.
pub const DAEMON_OUTDATED_NOTICE: &str =
    "Update the Ferryx background service to enable host microphone settings";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MicDriverAction {
    Install,
    Uninstall,
}

/// How this host gets its virtual microphone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicPlatform {
    /// A driver the owner installs from host settings (macOS, Windows installer builds).
    Driver,
    /// A Microsoft Store install: the driver needs the standalone installer.
    Msix,
    /// No driver to install (Linux PipeWire), or no virtual microphone at all.
    NoDriver,
}

#[cfg(target_os = "windows")]
fn has_windows_package_identity() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentPackageFullName(
            package_full_name_length: *mut u32,
            package_full_name: *mut u16,
        ) -> i32;
    }
    let mut len: u32 = 0;
    let rc = unsafe { GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) };
    rc == 122 || rc == 0
}

#[cfg(target_os = "windows")]
fn is_windows_store_install() -> bool {
    has_windows_package_identity()
        || std::env::var_os("FERRYX_STORE_BUILD").is_some()
        || std::env::current_exe()
            .map(|exe| {
                let p = exe.to_string_lossy().to_lowercase();
                p.contains(r"\windowsapps\")
                    || p.contains("windowsapps")
                    || exe
                        .parent()
                        .map(|d| d.join("msix.marker").exists())
                        .unwrap_or(false)
            })
            .unwrap_or(false)
}

fn current_platform() -> MicPlatform {
    #[cfg(target_os = "windows")]
    {
        if is_windows_store_install() {
            MicPlatform::Msix
        } else {
            MicPlatform::Driver
        }
    }
    #[cfg(target_os = "macos")]
    {
        MicPlatform::Driver
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        MicPlatform::NoDriver
    }
}

/// The driver package this build ships, if it ships one.
fn bundled_package(resource_dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let driver = resource_dir.join(MACOS_DRIVER);
        driver
            .join("Contents/Info.plist")
            .is_file()
            .then_some(driver)
    }
    #[cfg(target_os = "windows")]
    {
        let inf = resource_dir.join(WINDOWS_INF);
        inf.is_file().then_some(inf)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = resource_dir;
        None
    }
}

/// Whether host settings may offer install/update/uninstall, and why not when they may not.
fn availability(platform: MicPlatform, packaged: bool) -> (bool, Option<String>) {
    match platform {
        MicPlatform::NoDriver => (false, None),
        MicPlatform::Msix => (false, Some(MSIX_NOTICE.into())),
        MicPlatform::Driver if packaged => (true, None),
        MicPlatform::Driver => (false, Some(MISSING_PACKAGE_NOTICE.into())),
    }
}

/// Fills the GUI's half of the microphone state: `installable` and `notice`.
pub fn describe(mic: &mut RdHostMicState, resource_dir: Option<&Path>) {
    let packaged = resource_dir.and_then(bundled_package).is_some();
    let (installable, notice) = availability(current_platform(), packaged);
    mic.installable = installable;
    mic.notice = notice;
}

/// The state shown while the daemon predates microphones: no grant, no installer, one notice.
pub fn daemon_outdated() -> RdHostMicState {
    RdHostMicState {
        sink: RdHostMicSink::Unsupported,
        active_guests: Vec::new(),
        installed_version: None,
        bundled_version: None,
        installable: false,
        notice: Some(DAEMON_OUTDATED_NOTICE.into()),
        daemon_outdated: true,
    }
}

/// Runs `action` behind the administrator prompt. Blocks until the elevated step ends.
pub fn run(action: MicDriverAction, resource_dir: &Path) -> Result<(), MicInstallError> {
    match current_platform() {
        MicPlatform::NoDriver => {
            return Err(MicInstallError::Unsupported(
                "This host's virtual microphone needs no driver".into(),
            ))
        }
        MicPlatform::Msix => return Err(MicInstallError::Unsupported(MSIX_NOTICE.into())),
        MicPlatform::Driver => {}
    }
    let package = match action {
        MicDriverAction::Install => Some(
            bundled_package(resource_dir)
                .ok_or_else(|| MicInstallError::PackageMissing(MISSING_PACKAGE_NOTICE.into()))?,
        ),
        MicDriverAction::Uninstall => None,
    };
    let _change = claim_driver_change()?;
    // The default input is the owner's preference, so it is kept here rather than by the
    // privileged step.
    ferryx_rd_host::virtual_mic_default::keeping_default_input(
        action == MicDriverAction::Install,
        chosen_input_marker().as_deref(),
        || elevated::run(action, resource_dir, package.as_deref()),
    )
}

/// Held while a driver change runs; host settings forget theirs when they are closed.
static DRIVER_CHANGE: Mutex<()> = Mutex::new(());

fn claim_driver_change() -> Result<MutexGuard<'static, ()>, MicInstallError> {
    match DRIVER_CHANGE.try_lock() {
        Ok(claim) => Ok(claim),
        Err(TryLockError::Poisoned(poisoned)) => Ok(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => Err(MicInstallError::Failed(
            "another install, update or uninstall is still running".into(),
        )),
    }
}

/// Remembers across an uninstall that the owner's default input was the virtual microphone.
fn chosen_input_marker() -> Option<PathBuf> {
    ferryx_foundation::worktree_naming::data_dir_with_env(|name| std::env::var_os(name))
        .map(|data| data.join("rd-mic-default-input"))
}

#[cfg(test)]
mod driver_change_tests {
    #[test]
    fn rd_mic_installer_refuses_a_second_driver_change_while_one_runs() {
        let first = super::claim_driver_change().expect("nothing runs");
        let second = super::claim_driver_change().expect_err("the first still runs");
        assert_eq!(second.code(), "MIC_INSTALL_FAILED");
        drop(first);
        super::claim_driver_change().expect("the first ended");
    }
}

#[cfg(target_os = "windows")]
mod elevated {
    use super::{MicDriverAction, MicInstallError};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, WaitForSingleObject, INFINITE,
    };
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };

    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Quotes one argument for `CommandLineToArgvW`: backslashes before a quote are doubled.
    fn quote(argument: &str) -> String {
        let mut quoted = String::from("\"");
        let mut backslashes = 0;
        for ch in argument.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    quoted.push('"');
                    backslashes = 0;
                    continue;
                }
                _ => {}
            }
            if ch != '\\' {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                quoted.push(ch);
            }
        }
        quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
        quoted.push('"');
        quoted
    }

    /// Elevates this executable as `rd-host --install-mic-driver <inf>` or
    /// `rd-host --uninstall-mic-driver`; the helper reports its typed failure as its exit status.
    pub(super) fn run(
        action: MicDriverAction,
        _resource_dir: &Path,
        inf: Option<&Path>,
    ) -> Result<(), MicInstallError> {
        let exe = std::env::current_exe()
            .map_err(|error| MicInstallError::Failed(format!("locating Ferryx: {error}")))?;
        let parameters = match (action, inf) {
            (MicDriverAction::Install, Some(inf)) => format!(
                "rd-host --install-mic-driver {}",
                quote(&inf.to_string_lossy())
            ),
            (MicDriverAction::Install, None) => {
                return Err(MicInstallError::PackageMissing(
                    super::MISSING_PACKAGE_NOTICE.into(),
                ))
            }
            (MicDriverAction::Uninstall, _) => "rd-host --uninstall-mic-driver".into(),
        };
        let verb = wide("runas".as_ref());
        let file = wide(exe.as_os_str());
        let parameters = wide(parameters.as_ref());
        // SAFETY: an all-zero SHELLEXECUTEINFOW is its documented empty value.
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = parameters.as_ptr();
        info.nShow = 0; // SW_HIDE: the helper prints nothing the owner needs to see.
                        // SAFETY: every string is NUL-terminated and outlives the call; `info` is initialised.
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            // SAFETY: reads the calling thread's last-error value.
            let code = unsafe { GetLastError() };
            return Err(MicInstallError::from_windows_code(
                code as i32,
                format!("starting the elevated installer failed (error {code})"),
            ));
        }
        if info.hProcess.is_null() {
            return Err(MicInstallError::Failed(
                "the elevated installer did not start".into(),
            ));
        }
        let mut exit_code = 0_u32;
        // SAFETY: `hProcess` is the live process handle SEE_MASK_NOCLOSEPROCESS returned; it is
        // closed exactly once below.
        let read = unsafe {
            WaitForSingleObject(info.hProcess, INFINITE);
            let read = GetExitCodeProcess(info.hProcess, &mut exit_code);
            CloseHandle(info.hProcess);
            read
        };
        if read == 0 {
            return Err(MicInstallError::Failed(
                "reading the elevated installer's result failed".into(),
            ));
        }
        match exit_code as i32 {
            0 => Ok(()),
            code => Err(MicInstallError::from_exit_code(
                code,
                format!("the elevated installer exited with status {code}"),
            )),
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn rd_mic_installer_quotes_paths_for_the_command_line() {
            assert_eq!(
                super::quote(r"C:\Program Files\x.inf"),
                r#""C:\Program Files\x.inf""#
            );
            assert_eq!(super::quote(r"C:\dir\"), r#""C:\dir\\""#);
            assert_eq!(super::quote(r#"a"b"#), r#""a\"b""#);
        }
    }
}

#[cfg(target_os = "macos")]
mod elevated {
    use super::{MicDriverAction, MicInstallError};
    use std::ffi::OsString;
    use std::path::Path;
    use std::process::Command;

    /// Compiled in, so root never runs a file the user can rewrite.
    pub(super) const SCRIPT: &str =
        include_str!("../../../src-tauri/src/ipc/remote_desktop_host_mic.sh");

    const PRIVILEGED: &str = "do shell script shellCommand with administrator privileges";

    /// `osascript` arguments running `script` as root under `/bin/bash -p -c`. Every value
    /// reaches the shell as AppleScript's `quoted form of`, and the outcome is printed as
    /// `ferryx-mic:<error number>`, so nothing depends on localized message text.
    pub(super) fn osascript_args(script: &str, parameters: &[OsString]) -> Vec<OsString> {
        let lines = [
            "on run argv",
            "set shellCommand to \"/bin/bash -p -c\"",
            "repeat with argument in argv",
            "set shellCommand to shellCommand & \" \" & quoted form of argument",
            "end repeat",
            "try",
            PRIVILEGED,
            "on error errorMessage number errorNumber",
            "return \"ferryx-mic:\" & errorNumber & \" \" & errorMessage",
            "end try",
            "return \"ferryx-mic:0\"",
            "end run",
        ];
        let mut args = Vec::new();
        for line in lines {
            args.push("-e".into());
            args.push(line.into());
        }
        args.push(script.into());
        args.push("ferryx-mic".into());
        args.extend(parameters.iter().cloned());
        args
    }

    pub(super) fn outcome(stdout: &str, stderr: &str) -> Result<(), MicInstallError> {
        let Some((number, detail)) = stdout
            .trim()
            .strip_prefix("ferryx-mic:")
            .map(|rest| rest.split_once(' ').unwrap_or((rest, "")))
        else {
            return Err(MicInstallError::Failed(stderr.trim().to_owned()));
        };
        let detail = detail.to_owned();
        Err(match number.parse::<i32>() {
            Ok(0) => return Ok(()),
            Ok(-128) => MicInstallError::Cancelled,
            Ok(30) => {
                MicInstallError::SignatureRejected("the driver is not the one Ferryx signed".into())
            }
            Ok(31) => MicInstallError::RestartRequired,
            Ok(32) => MicInstallError::PackageMissing(super::MISSING_PACKAGE_NOTICE.into()),
            Ok(33) => MicInstallError::NeedsAdministrator,
            _ => MicInstallError::Failed(detail),
        })
    }

    pub(super) fn run(
        action: MicDriverAction,
        _resource_dir: &Path,
        driver: Option<&Path>,
    ) -> Result<(), MicInstallError> {
        let parameters: Vec<OsString> = match action {
            MicDriverAction::Install => {
                let driver = driver.ok_or_else(|| {
                    MicInstallError::PackageMissing(super::MISSING_PACKAGE_NOTICE.into())
                })?;
                vec!["install".into(), driver.into()]
            }
            MicDriverAction::Uninstall => vec!["uninstall".into()],
        };
        let output = Command::new("/usr/bin/osascript")
            .args(osascript_args(SCRIPT, &parameters))
            .output()
            .map_err(|error| MicInstallError::Failed(format!("running osascript: {error}")))?;
        outcome(
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The shipped argv, minus only the administrator clause.
        fn unprivileged(script: &str, parameters: &[OsString]) -> (Vec<OsString>, String) {
            let args = osascript_args(script, parameters)
                .into_iter()
                .map(|arg| match arg.to_str() {
                    Some(PRIVILEGED) => "do shell script shellCommand".into(),
                    _ => arg,
                })
                .collect::<Vec<_>>();
            let output = Command::new("/usr/bin/osascript")
                .args(&args)
                .output()
                .expect("osascript");
            (args, String::from_utf8_lossy(&output.stdout).into_owned())
        }

        #[test]
        fn rd_mic_installer_passes_hostile_paths_to_bash_unchanged() {
            let hostile = r#"/tmp/a b/'q' "d" $HOME \ \n; false/FerryxMic.driver"#;
            let (args, stdout) = unprivileged(
                r#"[ "$0|$1|$2" = 'ferryx-mic|install|/tmp/a b/'\''q'\'' "d" $HOME \ \n; false/FerryxMic.driver' ]"#,
                &["install".into(), hostile.into()],
            );
            assert_eq!(args.last().unwrap(), hostile);
            assert_eq!(outcome(&stdout, ""), Ok(()), "{stdout}");
        }

        #[test]
        fn rd_mic_installer_runs_the_compiled_script_and_maps_its_exit_codes() {
            let args = osascript_args(SCRIPT, &["uninstall".into()]);
            assert!(args.iter().any(|arg| arg == PRIVILEGED));
            assert_eq!(args[args.len() - 3], SCRIPT);
            // Not root: the real script refuses before touching the system.
            let (_, stdout) = unprivileged(SCRIPT, &["uninstall".into()]);
            assert_eq!(
                outcome(&stdout, ""),
                Err(MicInstallError::NeedsAdministrator)
            );
            for (number, code) in [
                (-128, "MIC_INSTALL_CANCELLED"),
                (30, "MIC_INSTALL_SIGNATURE_REJECTED"),
                (31, "MIC_INSTALL_RESTART_REQUIRED"),
                (32, "MIC_INSTALL_PACKAGE_MISSING"),
                (1, "MIC_INSTALL_FAILED"),
            ] {
                let error = outcome(&format!("ferryx-mic:{number} x"), "").unwrap_err();
                assert_eq!(error.code(), code);
            }
        }

        fn verify(driver: &Path) -> Option<i32> {
            Command::new("/bin/bash")
                .args(["-p", "-c", SCRIPT, "ferryx-mic", "verify"])
                .arg(driver)
                .status()
                .expect("bash")
                .code()
        }

        /// Runs the shipped install steps against a temporary HAL folder, without root: only
        /// the folder line is rewritten, and `stubs` shadow the root-only commands.
        fn install_into(hal: &Path, source: &Path, stubs: &str) -> Option<i32> {
            let folder = "hal=/Library/Audio/Plug-Ins/HAL\n";
            assert!(SCRIPT.contains(folder));
            let script = format!(
                "id() {{ echo 0; }}; chown() {{ :; }}; killall() {{ :; }}\n{stubs}\n{}",
                SCRIPT.replace(folder, &format!("hal='{}'\n", hal.display()))
            );
            Command::new("/bin/bash")
                .args(["-p", "-c", &script, "ferryx-mic", "install"])
                .arg(source)
                .status()
                .expect("bash")
                .code()
        }

        fn shell(command: &str, path: &Path) -> String {
            let output = Command::new("/bin/bash")
                .args(["-p", "-c", command, "sh"])
                .arg(path)
                .output()
                .expect("bash");
            assert!(output.status.success(), "{command}");
            String::from_utf8_lossy(&output.stdout).into_owned()
        }

        fn signed_copy(root: &Path) -> std::path::PathBuf {
            let target = root.join("source/FerryxMic.driver");
            std::fs::create_dir_all(root.join("source")).expect("mkdir");
            assert!(Command::new("/usr/bin/ditto")
                .arg(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../../src-tauri/resources/drivers/macos/signed/FerryxMic.driver"),
                )
                .arg(&target)
                .status()
                .expect("ditto")
                .success());
            target
        }

        #[test]
        fn rd_mic_installer_strips_acls_and_normalizes_modes() {
            let dir = tempfile::tempdir().expect("tempdir");
            let source = signed_copy(dir.path());
            shell(
                r#"find "$1" -type d -exec chmod 700 {} + && find "$1" -type f -exec chmod 600 {} + && chmod 700 "$1/Contents/MacOS/FerryxMic" && chmod -R +a "everyone allow write" "$1""#,
                &source,
            );
            assert!(shell(r#"ls -leR "$1""#, &source).contains(" allow "));
            let hal = dir.path().join("hal");
            assert_eq!(install_into(&hal, &source, ""), Some(0));
            let installed = hal.join("FerryxMic.driver");
            assert!(!shell(r#"ls -leR "$1""#, &installed).contains(" allow "));
            let modes = shell(
                r#"cd "$1" && stat -f %Lp . Contents/Info.plist Contents/MacOS/FerryxMic"#,
                &installed,
            );
            assert_eq!(modes, "755\n644\n755\n");
        }

        #[test]
        fn rd_mic_installer_keeps_the_previous_driver_when_the_swap_dies() {
            let dir = tempfile::tempdir().expect("tempdir");
            let source = signed_copy(dir.path());
            let hal = dir.path().join("hal");
            let marker = hal.join("FerryxMic.driver/previous-install");
            for failure in ["return 1", "kill -TERM $$"] {
                std::fs::create_dir_all(hal.join("FerryxMic.driver")).expect("mkdir");
                std::fs::write(&marker, "old").expect("marker");
                let stubs = format!(
                    r#"mv() {{ case "$1" in */.FerryxMic.install.*/FerryxMic.driver) {failure};; *) command mv "$@";; esac; }}"#
                );
                assert_ne!(install_into(&hal, &source, &stubs), Some(0), "{failure}");
                assert!(marker.is_file(), "{failure}");
            }
        }

        #[test]
        fn rd_mic_installer_accepts_only_the_ferryx_signed_driver() {
            let signed = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../src-tauri/resources/drivers/macos/signed/FerryxMic.driver");
            assert_eq!(verify(&signed), Some(0));
            let dir = tempfile::tempdir().expect("tempdir");
            let copy = |name: &str| {
                let target = dir.path().join(name).join("FerryxMic.driver");
                std::fs::create_dir_all(target.parent().unwrap()).expect("mkdir");
                assert!(Command::new("/usr/bin/ditto")
                    .args([&signed, &target])
                    .status()
                    .expect("ditto")
                    .success());
                target
            };
            let adhoc = copy("adhoc");
            assert!(Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(&adhoc)
                .status()
                .expect("codesign")
                .success());
            assert_eq!(verify(&adhoc), Some(30));
            let modified = copy("modified");
            let plist = modified.join("Contents/Info.plist");
            let mut text = std::fs::read(&plist).expect("read plist");
            text.push(b'\n');
            std::fs::write(&plist, text).expect("write plist");
            assert_eq!(verify(&modified), Some(30));
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod elevated {
    use super::{MicDriverAction, MicInstallError};
    use std::path::Path;

    pub(super) fn run(
        _action: MicDriverAction,
        _resource_dir: &Path,
        _package: Option<&Path>,
    ) -> Result<(), MicInstallError> {
        Err(MicInstallError::Unsupported(
            "This host's virtual microphone needs no driver".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_daemon_protocol::protocol::RdHostMicSink;

    #[test]
    fn rd_mic_installer_is_offered_only_where_a_driver_ships() {
        assert_eq!(availability(MicPlatform::Driver, true), (true, None));
        assert_eq!(
            availability(MicPlatform::Driver, false),
            (false, Some(MISSING_PACKAGE_NOTICE.into()))
        );
        assert_eq!(
            availability(MicPlatform::Msix, true),
            (false, Some(MSIX_NOTICE.into()))
        );
        // Linux: hidden, the state comes from the PipeWire probe alone.
        assert_eq!(availability(MicPlatform::NoDriver, true), (false, None));
    }

    #[test]
    fn rd_mic_installer_reports_an_outdated_daemon() {
        let mic = daemon_outdated();
        assert!(mic.daemon_outdated && !mic.installable);
        assert_eq!(mic.sink, RdHostMicSink::Unsupported);
        assert_eq!(mic.notice.as_deref(), Some(DAEMON_OUTDATED_NOTICE));
    }

    #[test]
    fn rd_mic_installer_actions_parse_from_the_ui() {
        assert_eq!(
            serde_json::from_str::<MicDriverAction>(r#""install""#).unwrap(),
            MicDriverAction::Install
        );
        assert_eq!(
            serde_json::from_str::<MicDriverAction>(r#""uninstall""#).unwrap(),
            MicDriverAction::Uninstall
        );
        assert!(serde_json::from_str::<MicDriverAction>(r#""update""#).is_err());
    }

    #[test]
    fn rd_mic_installer_resource_paths_stay_inside_the_bundle() {
        for path in [MACOS_DRIVER, WINDOWS_INF] {
            assert!(
                Path::new(path).is_relative() && !path.contains(".."),
                "{path}"
            );
        }
    }
}
