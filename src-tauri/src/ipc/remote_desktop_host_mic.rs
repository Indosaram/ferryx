//! Installs, updates and removes the host's virtual microphone ("Ferryx Microphone") from host
//! settings. It runs in the GUI, not the daemon: the administrator prompt needs the owner's
//! desktop session, and the GUI owns the app bundle the driver ships in. The daemon is only asked
//! to probe again afterwards (`RemoteDesktopHostMicRefresh`), so no running session restarts.
//!
//! The driver files come from the installed app's resources, never from a staged or downloaded
//! copy: Windows elevates this same executable (`ferryx rd-host --install-mic-driver <inf>`), and
//! macOS runs `install.sh` from the signed `.app` only after `codesign --verify --strict` accepts
//! both the app and the driver bundle. Linux needs no driver (a PipeWire node), so nothing here
//! applies there.

use crate::daemon::protocol::RdHostMicState;
use ferryx_rd_host::virtual_mic::MicInstallError;
use std::path::{Path, PathBuf};

/// Where the packaging step puts the driver, relative to the app's resource directory.
#[cfg(any(target_os = "macos", test))]
const MACOS_DRIVER: &str = "drivers/macos/FerryxMic.driver";
#[cfg(any(target_os = "macos", test))]
const MACOS_INSTALL_SCRIPT: &str = "drivers/macos/install.sh";
#[cfg(any(target_os = "macos", test))]
const MACOS_UNINSTALL_SCRIPT: &str = "drivers/macos/uninstall.sh";
#[cfg(any(target_os = "windows", test))]
const WINDOWS_INF: &str = "drivers/windows/ferryxmic.inf";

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

fn current_platform() -> MicPlatform {
    if cfg!(target_os = "windows") {
        if crate::ipc::updater::updater_managed_externally() {
            MicPlatform::Msix
        } else {
            MicPlatform::Driver
        }
    } else if cfg!(target_os = "macos") {
        MicPlatform::Driver
    } else {
        MicPlatform::NoDriver
    }
}

/// The driver package this build ships, if it ships one.
fn bundled_package(resource_dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let driver = resource_dir.join(MACOS_DRIVER);
        let script = resource_dir.join(MACOS_INSTALL_SCRIPT);
        (driver.join("Contents/Info.plist").is_file() && script.is_file()).then_some(driver)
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
        sink: crate::daemon::protocol::RdHostMicSink::Unsupported,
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
    elevated::run(action, resource_dir, package.as_deref())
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
    use super::{MicDriverAction, MicInstallError, MACOS_INSTALL_SCRIPT, MACOS_UNINSTALL_SCRIPT};
    use std::path::Path;
    use std::process::Command;

    /// The `.app` that holds `resource_dir` (`<app>/Contents/Resources`).
    fn app_bundle(resource_dir: &Path) -> Option<&Path> {
        let contents = resource_dir.parent()?;
        let app = contents.parent()?;
        (resource_dir.file_name()? == "Resources"
            && contents.file_name()? == "Contents"
            && app.extension()? == "app")
            .then_some(app)
    }

    fn verify_signature(path: &Path) -> Result<(), MicInstallError> {
        let output = Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(path)
            .output()
            .map_err(|error| MicInstallError::Failed(format!("running codesign: {error}")))?;
        if output.status.success() {
            return Ok(());
        }
        Err(MicInstallError::SignatureRejected(format!(
            "{}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    /// Runs the bundled script as root through the system administrator prompt. The paths
    /// reach the shell only as `quoted form of` the AppleScript arguments.
    pub(super) fn run(
        action: MicDriverAction,
        resource_dir: &Path,
        driver: Option<&Path>,
    ) -> Result<(), MicInstallError> {
        let app = app_bundle(resource_dir).ok_or_else(|| {
            MicInstallError::Unsupported(
                "The virtual microphone is installed from the Ferryx app in Applications".into(),
            )
        })?;
        // The app's seal covers the scripts; the driver carries its own signature.
        verify_signature(app)?;
        let mut command = Command::new("/usr/bin/osascript");
        command.args([
            "-e",
            "on run argv",
            "-e",
            "set shellCommand to quoted form of item 1 of argv",
            "-e",
            "if (count of argv) > 1 then set shellCommand to shellCommand & \" \" & quoted form of item 2 of argv",
            "-e",
            "do shell script shellCommand with administrator privileges",
            "-e",
            "end run",
        ]);
        match action {
            MicDriverAction::Install => {
                let driver = driver.ok_or_else(|| {
                    MicInstallError::PackageMissing(super::MISSING_PACKAGE_NOTICE.into())
                })?;
                verify_signature(driver)?;
                command
                    .arg(resource_dir.join(MACOS_INSTALL_SCRIPT))
                    .arg(driver);
            }
            MicDriverAction::Uninstall => {
                command.arg(resource_dir.join(MACOS_UNINSTALL_SCRIPT));
            }
        }
        let output = command
            .output()
            .map_err(|error| MicInstallError::Failed(format!("running osascript: {error}")))?;
        if output.status.success() {
            return Ok(());
        }
        Err(classify_osascript_failure(&String::from_utf8_lossy(
            &output.stderr,
        )))
    }

    /// `osascript` reports the dismissed prompt as error -128 and a failed script with its
    /// own stderr; `install.sh` names a rejected signature.
    pub(super) fn classify_osascript_failure(stderr: &str) -> MicInstallError {
        let detail = stderr.trim().to_owned();
        if detail.contains("(-128)") || detail.contains("User canceled") {
            MicInstallError::Cancelled
        } else if detail.contains("has no valid signature") {
            MicInstallError::SignatureRejected(detail)
        } else {
            MicInstallError::Failed(detail)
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
    use crate::daemon::protocol::RdHostMicSink;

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
        for path in [
            MACOS_DRIVER,
            MACOS_INSTALL_SCRIPT,
            MACOS_UNINSTALL_SCRIPT,
            WINDOWS_INF,
        ] {
            assert!(
                Path::new(path).is_relative() && !path.contains(".."),
                "{path}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rd_mic_installer_maps_a_dismissed_prompt_to_cancelled() {
        assert_eq!(
            elevated::classify_osascript_failure("0:120: execution error: User canceled. (-128)\n"),
            MicInstallError::Cancelled
        );
        assert_eq!(
            elevated::classify_osascript_failure(
                "execution error: install.sh: /x has no valid signature (1)"
            )
            .code(),
            "MIC_INSTALL_SIGNATURE_REJECTED"
        );
    }
}
