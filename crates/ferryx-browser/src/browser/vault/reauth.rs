//! Asks the OS to confirm the user before a saved password is shown or copied.
//!
//! macOS: LocalAuthentication (Touch ID, Apple Watch or the login password,
//! LAPolicyDeviceOwnerAuthentication). Windows: Windows Hello (UserConsentVerifier: face,
//! fingerprint or the account PIN); when Hello is not set up, the request is refused with that
//! reason rather than allowed. Linux: polkit's `pkcheck` against Ferryx's own action
//! `com.ferryx.app.vault-reveal` (auth_self, shipped by the .deb/.rpm in
//! /usr/share/polkit-1/actions) with an auth dialog for the session user; when polkit or the
//! action is not installed (AppImage, source builds) the request is refused with the reason.
//!
//! Blocking: run it through `ferryx_foundation::blocking::run_blocking`.

/// `Ok(())` when the user confirmed; `Err(reason)` when they cancelled or the OS cannot ask.
pub fn confirm_user(reason: &str) -> Result<(), String> {
    platform::confirm_user(reason)
}

#[cfg(target_os = "macos")]
mod platform {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_foundation::{NSError, NSString};

    /// LAPolicyDeviceOwnerAuthentication: biometrics, watch or the account password.
    const DEVICE_OWNER_AUTHENTICATION: isize = 2;

    #[link(name = "LocalAuthentication", kind = "framework")]
    extern "C" {}

    pub(super) fn confirm_user(reason: &str) -> Result<(), String> {
        let class = AnyClass::get(c"LAContext").ok_or("LocalAuthentication is unavailable")?;
        // SAFETY: LAContext is an NSObject subclass; `new` returns a +1 instance.
        let context: Option<Retained<AnyObject>> = unsafe { msg_send![class, new] };
        let context = context.ok_or("could not create an authentication context")?;
        let (sender, receiver) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let reply = RcBlock::new(move |success: Bool, error: *mut NSError| {
            let outcome = if success.as_bool() {
                Ok(())
            } else if error.is_null() {
                Err("authentication failed".to_string())
            } else {
                // SAFETY: LocalAuthentication passes a valid NSError when it fails.
                Err(unsafe { (*error).localizedDescription() }.to_string())
            };
            let _ = sender.try_send(outcome);
        });
        let reason = NSString::from_str(&format!("Ferryx wants to {reason}."));
        // SAFETY: documented LAContext selector; the block is copied by the callee.
        unsafe {
            let _: () = msg_send![
                &*context,
                evaluatePolicy: DEVICE_OWNER_AUTHENTICATION,
                localizedReason: &*reason,
                reply: &*reply
            ];
        }
        receiver
            .recv()
            .map_err(|_| "authentication was interrupted".to_string())?
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use windows::core::HSTRING;
    use windows::Security::Credentials::UI::{
        UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability,
    };

    pub(super) fn confirm_user(reason: &str) -> Result<(), String> {
        let available = UserConsentVerifier::CheckAvailabilityAsync()
            .and_then(|operation| operation.get())
            .map_err(|error| format!("Windows Hello is unavailable: {error}"))?;
        if available != UserConsentVerifierAvailability::Available {
            return Err(
                "set up Windows Hello (PIN, face or fingerprint) to show saved passwords".into(),
            );
        }
        let result = UserConsentVerifier::RequestVerificationAsync(&HSTRING::from(format!(
            "Ferryx wants to {reason}."
        )))
        .and_then(|operation| operation.get())
        .map_err(|error| format!("Windows Hello failed: {error}"))?;
        if result == UserConsentVerificationResult::Verified {
            Ok(())
        } else {
            Err("Windows Hello did not confirm the user".into())
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::process::{Command, Stdio};

    /// Ferryx's own polkit action (packaging/linux/com.ferryx.app.vault-reveal.policy), which
    /// requires the user's own password (auth_self, no keep) for an active session. Only the
    /// .deb/.rpm install it; without it the reveal is refused.
    pub(super) const ACTION: &str = "com.ferryx.app.vault-reveal";

    pub(super) fn confirm_user(_reason: &str) -> Result<(), String> {
        let installed = Command::new("pkaction")
            .args(["--action-id", ACTION])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !installed {
            return Err(format!(
                "Ferryx's polkit action ({ACTION}) is not installed, so the system cannot confirm you; \
                 install Ferryx from the .deb/.rpm package to show saved passwords"
            ));
        }
        let process_spec = pkcheck_process_spec();
        let status = Command::new("pkcheck")
            .args([
                "--action-id",
                ACTION,
                "--process",
                &process_spec,
                "--allow-user-interaction",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| {
                format!("polkit (pkcheck) is unavailable to confirm the user: {error}")
            })?;
        if status.success() {
            Ok(())
        } else {
            Err("the system did not confirm the user".into())
        }
    }

    /// Builds `<pid>,<start_time>,<uid>` per `pkcheck(1)` so polkit avoids the deprecated
    /// PID-only race condition. Falls back to `<pid>` if `/proc/self/stat` cannot be read.
    fn pkcheck_process_spec() -> String {
        let pid = std::process::id();
        let uid = unsafe { libc::geteuid() };
        if let Ok(stat) = std::fs::read_to_string("/proc/self/stat") {
            if let Some(after_comm) = stat.rfind(')') {
                // Fields after `)` start at field 3 (state); starttime is field 22 -> index 19.
                if let Some(start_time) = stat[after_comm + 1..].split_whitespace().nth(19) {
                    if start_time.chars().all(|c| c.is_ascii_digit()) && !start_time.is_empty() {
                        return format!("{pid},{start_time},{uid}");
                    }
                }
            }
        }
        pid.to_string()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn action_matches_shipped_policy() {
        let policy = include_str!(
            "../../../../../src-tauri/packaging/linux/com.ferryx.app.vault-reveal.policy"
        );
        assert!(policy.contains(&format!("<action id=\"{}\">", super::platform::ACTION)));
        assert!(policy.contains("<allow_active>auth_self</allow_active>"));
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod platform {
    pub(super) fn confirm_user(_reason: &str) -> Result<(), String> {
        Err("this platform cannot confirm the user".into())
    }
}
