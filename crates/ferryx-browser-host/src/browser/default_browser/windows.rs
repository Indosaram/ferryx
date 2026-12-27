//! Windows: per-user `HKCU` registration through `reg.exe`, then the Default Apps page, since
//! Windows only lets the user pick the default browser.

use std::os::windows::process::CommandExt;
use std::process::Command;

use super::{DefaultBrowserStatus, MakeDefaultOutcome};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn reg(args: &[String]) -> Result<std::process::Output, String> {
    Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| format!("could not run reg.exe: {error}"))
}

fn user_choice(scheme: &str) -> Option<String> {
    let output = reg(&[
        "query".into(),
        super::windows_user_choice_key(scheme),
        "/v".into(),
        "ProgId".into(),
    ])
    .ok()?;
    output
        .status
        .success()
        .then(|| super::windows_prog_id_from_reg_query(&String::from_utf8_lossy(&output.stdout)))
        .flatten()
}

pub fn mail_status() -> DefaultBrowserStatus {
    let choice = user_choice("mailto");
    let package = choice
        .as_deref()
        .map(str::trim)
        .filter(|id| id.starts_with("AppX"))
        .and_then(|id| {
            let output = reg(&[
                "query".into(),
                format!(r"HKCR\{id}\Application"),
                "/v".into(),
                "AppUserModelID".into(),
            ])
            .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
        });
    super::windows_mail_status_from_choice(choice.as_deref(), package.as_deref())
}

pub fn make_default_mail() -> Result<MakeDefaultOutcome, String> {
    let exe =
        std::env::current_exe().map_err(|error| format!("could not locate Ferryx: {error}"))?;
    let exe = exe.to_string_lossy().into_owned();
    // An MSIX install is registered by its manifest; only the settings page is needed.
    let uri = if super::windows_is_packaged_exe(&exe) {
        "ms-settings:defaultapps"
    } else {
        for value in super::windows_mail_registry_values(&exe) {
            let output = reg(&super::windows_reg_add_args(&value))?;
            if !output.status.success() {
                return Err(format!(
                    "reg.exe could not write HKCU\\{}: {}",
                    value.key,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
        }
        super::WINDOWS_MAIL_DEFAULT_APPS_URI
    };
    crate::browser_input::open_system_target(std::ffi::OsStr::new(uri))
        .map_err(|error| error.message)?;
    Ok(MakeDefaultOutcome::OpenedSystemSettings)
}

pub fn status() -> DefaultBrowserStatus {
    super::windows_status_from_prog_ids(
        user_choice("http").as_deref(),
        user_choice("https").as_deref(),
    )
}

pub fn make_default() -> Result<MakeDefaultOutcome, String> {
    let exe =
        std::env::current_exe().map_err(|error| format!("could not locate Ferryx: {error}"))?;
    let exe = exe.to_string_lossy().into_owned();
    for value in super::windows_registry_values(&exe) {
        let output = reg(&super::windows_reg_add_args(&value))?;
        if !output.status.success() {
            return Err(format!(
                "reg.exe could not write HKCU\\{}: {}",
                value.key,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    crate::browser_input::open_system_target(std::ffi::OsStr::new(super::WINDOWS_DEFAULT_APPS_URI))
        .map_err(|error| error.message)?;
    Ok(MakeDefaultOutcome::OpenedSystemSettings)
}
