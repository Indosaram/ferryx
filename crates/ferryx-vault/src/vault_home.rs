use std::path::PathBuf;

/// Broker home: `<app data>/vault`, or `FERRYX_VAULT_HOME` when a test isolates it.
pub fn vault_home() -> PathBuf {
    if let Some(home) = std::env::var_os("FERRYX_VAULT_HOME") {
        return PathBuf::from(home);
    }
    if let Some(data) = std::env::var_os("FERRYX_DATA_DIR") {
        return PathBuf::from(data).join("vault");
    }
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Application Support/Ferryx"));
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("Ferryx"));
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|dir| dir.join("Ferryx"));
    base.unwrap_or_else(|| PathBuf::from(".ferryx"))
        .join("vault")
}
