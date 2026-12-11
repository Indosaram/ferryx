pub mod agent_guard_core;
pub mod agent_hook_core;
pub mod config;
pub mod git_hook_stage;
pub mod git_shim_stage;
pub mod helper;
pub mod hygiene;
pub mod process;

pub fn private_file(path: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            path,
            std::fs::Permissions::from_mode(if path.is_dir() { 0o700 } else { 0o600 }),
        )
        .map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        let user = std::env::var("USERNAME").map_err(|e| e.to_string())?;
        let grant = if path.is_dir() {
            format!("{user}:(OI)(CI)(F)")
        } else {
            format!("{user}:(F)")
        };
        let result = std::process::Command::new("icacls")
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .arg(path)
            .args(["/inheritance:r", "/grant:r", &grant])
            .output()
            .map_err(|e| e.to_string())?;
        if !result.status.success() {
            return Err("REMOTE_PERMISSION_DENIED: cannot restrict runtime ACL".into());
        }
    }
    Ok(())
}
