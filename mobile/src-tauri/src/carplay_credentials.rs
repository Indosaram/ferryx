#[cfg(test)]
use std::path::Path;

#[cfg(target_os = "ios")]
use ferryx_mobile_ffi::car_bridge::CarStore;

#[cfg(test)]
#[derive(serde::Serialize)]
struct CarPlayCredentialsFile<'a> {
    #[serde(rename = "baseURL")]
    base_url: &'a str,
    token: &'a str,
}

#[cfg(test)]
pub(crate) fn write_credentials_to(path: &Path, base_url: &str, token: &str) -> Result<(), String> {
    let base_url = base_url.trim();
    let token = token.trim();
    if !(base_url.starts_with("https://") || base_url.starts_with("http://"))
        || base_url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("invalid CarPlay base URL".into());
    }
    if token.is_empty() || token.chars().any(|c| c.is_control()) {
        return Err("invalid CarPlay bearer token".into());
    }

    let dir = path
        .parent()
        .ok_or_else(|| "missing CarPlay credentials parent directory".to_string())?;
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("failed to create CarPlay credentials directory: {error}"))?;

    let payload = serde_json::to_vec(&CarPlayCredentialsFile { base_url, token })
        .map_err(|error| format!("failed to encode CarPlay credentials: {error}"))?;

    let temp = dir.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("carplay-credentials.json")
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        {
            use std::io::Write;
            let mut file = options.open(&temp)?;
            file.write_all(&payload)?;
            file.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temp, path)
    })();

    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("failed to write CarPlay credentials: {error}"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn clear_credentials_at(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("failed to clear CarPlay credentials: {error}")),
    }
}

#[cfg(target_os = "ios")]
#[tauri::command]
pub async fn write_carplay_credentials(base_url: String, token: String) -> Result<(), String> {
    let creds = ferryx_mobile_ffi::car_bridge::CarCredentials::Direct {
        base_url,
        token,
        label: None,
    };
    tauri::async_runtime::spawn_blocking(move || {
        CarStore::phone()
            .and_then(|store| store.save_credentials(&creds))
            .map_err(|err| err.message)
    })
    .await
    .map_err(|error| format!("CarPlay credentials worker failed: {error}"))?
}

#[cfg(target_os = "ios")]
#[tauri::command]
pub async fn clear_carplay_credentials() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        CarStore::phone()
            .and_then(|store| store.clear_all())
            .map_err(|err| err.message)
    })
    .await
    .map_err(|error| format!("CarPlay credentials worker failed: {error}"))?
}

#[cfg(not(target_os = "ios"))]
#[tauri::command]
pub async fn write_carplay_credentials(base_url: String, token: String) -> Result<(), String> {
    let _ = (base_url, token);
    Ok(())
}

#[cfg(not(target_os = "ios"))]
#[tauri::command]
pub async fn clear_carplay_credentials() -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_expected_json_with_0600_mode_and_clears_idempotently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("Ferryx").join("carplay-credentials.json");

        write_credentials_to(&path, "https://host.example.com", "device-token-123")
            .expect("write succeeds");

        let raw = std::fs::read_to_string(&path).expect("read written file");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed["baseURL"], "https://host.example.com");
        assert_eq!(parsed["token"], "device-token-123");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        clear_credentials_at(&path).expect("clear succeeds");
        assert!(!path.exists());
        clear_credentials_at(&path).expect("second clear is idempotent");
    }

    #[test]
    fn rejects_invalid_url_or_empty_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("carplay-credentials.json");
        assert!(write_credentials_to(&path, "ftp://host", "tok").is_err());
        assert!(write_credentials_to(&path, "https://host", "   ").is_err());
        assert!(!path.exists());
    }
}
