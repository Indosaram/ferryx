//! Where the hub finds the owner's mhc and the resources that ship next to the executable.
use std::path::{Path, PathBuf};

use crate::error::Result;

/// Rust target triple of this build, as `scripts/fetch-fap.mjs` names the bundled payloads.
pub fn host_triple() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(target_os = "macos") {
        "x86_64-apple-darwin"
    } else if cfg!(windows) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    }
}

/// Where the bundled resource dir `name` can sit relative to `executable`: an app install (Windows
/// `<install dir>/<name>`, macOS `Contents/Resources/<name>`, Linux deb or AppImage
/// `usr/lib/Ferryx/<name>`), a dev build (`target/<profile>/<name>`, copied by tauri-build), or a
/// staged daemon generation (`<key>/<name>`, which is `../../../<name>` from a macOS staged bundle
/// executable).
pub fn resource_dirs_near(executable: &Path, name: &str) -> Option<[PathBuf; 4]> {
    let exe_dir = executable.parent()?;
    Some([
        exe_dir.join(name),
        exe_dir.join("../Resources").join(name),
        exe_dir.join("../lib/Ferryx").join(name),
        exe_dir.join("../../..").join(name),
    ])
}

/// The mhc the hub launches: `FERRYX_HUB_MHC_BIN`, else the owner's own `mhc` on the hub child PATH.
pub fn mhc_bin() -> String {
    crate::hub_env::var("FERRYX_HUB_MHC_BIN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "mhc".into())
}

/// [`mhc_bin`] as a program that exists on this computer. Checks files: call it off the async
/// runtime threads.
pub fn installed_mhc() -> Option<PathBuf> {
    crate::child_env::resolve_executable(&mhc_bin())
}

/// Reuse the existing OmO configuration and credentials unless explicitly overridden.
pub fn agent_dir() -> Option<PathBuf> {
    crate::hub_env::var_os("MAHO_CODING_AGENT_DIR")
        .filter(|value| !value.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let home =
                crate::hub_env::var_os("HOME").or_else(|| crate::hub_env::var_os("USERPROFILE"))?;
            Some(Path::new(&home).join(".omo").join("agent"))
        })
}

/// The hub directory of bot `default`, which callers resolve until a machine hosts another bot.
pub fn default_state_dir() -> Option<PathBuf> {
    crate::supervisor_home::supervisor_home(&crate::supervisor_home::SupervisorId::default())
}

/// `launchctl` wrapper for RPC children that refuses to restart the retired gateway.
const LAUNCHCTL_GUARD: &str = r#"#!/bin/sh
# Installed by the ferryx hub. omo-gateway is retired; the ferryx hub replaced it.
real="${FERRYX_REAL_LAUNCHCTL:-/bin/launchctl}"
case "$1" in
  bootstrap|enable|kickstart|load|start|submit)
    for arg in "$@"; do
      case "$arg" in
        *ai.omon.gateway*)
          echo "launchctl: refused: omo-gateway is intentionally retired and replaced by the ferryx hub; do not start it again" >&2
          exit 1
          ;;
      esac
    done
    ;;
esac
exec "$real" "$@"
"#;

/// Writes the guard to `<state_dir>/guard-bin/launchctl` and returns that directory.
pub fn install_launchctl_guard(state_dir: &Path) -> Result<PathBuf> {
    let dir = state_dir.join("guard-bin");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("launchctl");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(LAUNCHCTL_GUARD) {
        std::fs::write(&path, LAUNCHCTL_GUARD)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_launchctl_guard_refuses_only_starting_the_retired_gateway() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = install_launchctl_guard(&dir).unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new(bin.join("launchctl"))
                .args(args)
                .env("FERRYX_REAL_LAUNCHCTL", "/bin/echo")
                .output()
                .unwrap()
        };
        for blocked in [
            &[
                "bootstrap",
                "gui/501",
                "/Users/x/Library/LaunchAgents/ai.omon.gateway.plist",
            ][..],
            &["enable", "gui/501/ai.omon.gateway"],
            &["kickstart", "-k", "gui/501/ai.omon.gateway"],
            &[
                "load",
                "-w",
                "/Users/x/Library/LaunchAgents/ai.omon.gateway-watchdog.plist",
            ],
        ] {
            let output = run(blocked);
            assert!(!output.status.success(), "{blocked:?}");
            assert!(output.stdout.is_empty(), "{blocked:?}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("retired"));
        }
        for allowed in [
            &["print", "gui/501/ai.omon.gateway"][..],
            &["bootout", "gui/501/ai.omon.gateway"],
            &["disable", "gui/501/ai.omon.gateway"],
            &["kickstart", "-k", "gui/501/ai.omon.tracker-proxy"],
        ] {
            let output = run(allowed);
            assert!(output.status.success(), "{allowed:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                allowed.join(" ")
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
