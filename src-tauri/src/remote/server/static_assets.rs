//! Web UI assets and router fallbacks.

use super::*;

pub(crate) fn resolve_dist_dir_from(
    cwd: Option<&Path>,
    exe: Option<&Path>,
    manifest_dir: Option<&Path>,
) -> Option<PathBuf> {
    let mut candidates = Vec::new();

    // 1. Packaged Tauri bundle resource directory (established by bundle.resources: {"../ui/dist": "ui/dist"})
    if let Some(exe) = exe {
        if let Some(exe_dir) = exe.parent() {
            // macOS bundle: Ferryx.app/Contents/MacOS/ferryx -> Contents/Resources/ui/dist
            candidates.push(exe_dir.join("../Resources/ui/dist"));
            // Windows / Linux packaged layout: next to executable or resources subdirectory
            candidates.push(exe_dir.join("ui/dist"));
            candidates.push(exe_dir.join("resources/ui/dist"));
            // Linux deb/AppImage: binary at usr/bin, resources at usr/lib/<productName>.
            candidates.push(exe_dir.join("../lib/Ferryx/ui/dist"));
            candidates.push(exe_dir.join("../lib/ui/dist"));
        }
    }

    // 2. Dev / debug compile-time manifest directory
    if let Some(manifest_dir) = manifest_dir {
        candidates.push(manifest_dir.join("../ui/dist"));
        candidates.push(manifest_dir.join("ui/dist"));
    }

    // 3. Dev / standalone CWD
    if let Some(cwd) = cwd {
        candidates.push(cwd.join("ui/dist"));
        candidates.push(cwd.join("../ui/dist"));
    }

    // 4. Default fallback relative path
    candidates.push(PathBuf::from("ui/dist"));
    candidates.push(PathBuf::from("../ui/dist"));

    for c in candidates {
        if c.is_dir() && c.join("index.html").is_file() {
            return Some(c.canonicalize().unwrap_or(c));
        }
    }
    None
}

/// Resolves the directory containing static UI assets for the remote web client.
///
/// If `FERRYX_UI_DIST_DIR` is set and non-empty, that directory is used (after
/// canonicalizing/validating it exists) before checking packaged resource bundles
/// or compile-time manifest locations.
pub(crate) fn resolve_dist_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("FERRYX_UI_DIST_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.exists() {
                return path.canonicalize().unwrap_or(path);
            }
        }
    }

    let cwd = std::env::current_dir().ok();
    let exe = std::env::current_exe().ok();
    let manifest_dir = option_env!("CARGO_MANIFEST_DIR").map(Path::new);

    if let Some(found) = resolve_dist_dir_from(cwd.as_deref(), exe.as_deref(), manifest_dir) {
        return found;
    }
    PathBuf::from("ui/dist")
}

/// Parse once, before joining to a filesystem root. Reject Windows separators,
/// prefixes and alternate data streams on every host, not just on Windows.
pub(super) fn static_relative_path(raw: &str) -> Option<PathBuf> {
    let mut decoded = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            u8::try_from(high * 16 + low).ok()?
        } else {
            byte
        });
    }
    let decoded = std::str::from_utf8(&decoded).ok()?;
    let relative = decoded.strip_prefix('/')?;
    // Residual escapes are not decoded again by us or interpreted as filenames.
    if relative.contains(['\\', ':', '%', '\0']) || relative.starts_with('/') {
        return None;
    }
    let mut path = PathBuf::new();
    for component in relative.split('/') {
        if component == "." || component == ".." {
            return None;
        }
        if !component.is_empty() {
            path.push(component);
        }
    }
    Some(path)
}

pub(crate) async fn serve_static_or_index(uri: axum::http::Uri) -> Response {
    if uri.path().starts_with("/api/") {
        return machine_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    }
    // Discovery uses synchronous filesystem metadata, so keep it off the reactor.
    let dist_dir = match crate::ipc::run_blocking(|| Ok(resolve_dist_dir())).await {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "remote asset root discovery failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    serve_static_from(dist_dir, uri).await
}

/// Serves `uri` from the asset root `dist_dir`, falling back to its index.html.
pub(crate) async fn serve_static_from(dist_dir: PathBuf, uri: axum::http::Uri) -> Response {
    let Some(path) = static_relative_path(uri.path()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(root) = tokio::fs::canonicalize(dist_dir).await else {
        return Html(EMBEDDED_FALLBACK_HTML).into_response();
    };
    // Check the fallback too: index.html itself may be a symlink. Read the
    // canonical target, never the unchecked request path after validation.
    for candidate in [root.join(&path), root.join("index.html")] {
        if let Ok(canonical) = tokio::fs::canonicalize(candidate).await {
            if !canonical.starts_with(&root) {
                return StatusCode::NOT_FOUND.into_response();
            }
            if let Ok(bytes) = tokio::fs::read(&canonical).await {
                let mime = mime_guess::from_path(&canonical).first_or_octet_stream();
                return ([(header::CONTENT_TYPE, mime.as_ref())], bytes).into_response();
            }
        }
    }
    Html(EMBEDDED_FALLBACK_HTML).into_response()
}

pub(super) const EMBEDDED_FALLBACK_HTML: &str = r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"/><title>Ferryx Remote</title></head>
<body style="background:#09090b;color:#fafafa;font-family:sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;">
  <div style="text-align:center;">
    <h2>Ferryx Remote Server Active</h2>
    <p style="color:#a1a1aa;font-size:14px;">Building the UI bundle or connect through the Ferryx desktop app.</p>
  </div>
</body>
</html>"#;

pub(super) async fn remote_fallback(method: axum::http::Method, uri: axum::http::Uri) -> Response {
    if uri.path().starts_with("/api/") {
        return machine_error(StatusCode::NOT_FOUND, "NOT_FOUND");
    }
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    serve_static_or_index(uri).await
}

pub(super) async fn remote_method_not_allowed() -> Response {
    machine_error(StatusCode::METHOD_NOT_ALLOWED, "METHOD_NOT_ALLOWED")
}
