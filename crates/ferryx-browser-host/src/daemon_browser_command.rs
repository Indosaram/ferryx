//! `DaemonRequest::Browser` and `DaemonRequest::HostCapabilities` over the local daemon socket.
//!
//! This is the client half of the seam `agents --host` already uses: the CLI opens the daemon
//! socket, hands the request over, and the daemon decides whether it runs here or is forwarded
//! to a paired host. No relay client lives in the CLI.

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use ferryx_daemon_client::daemon::protocol::{
    DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION,
};

/// The driver lease a caller holds for a browser; sent with every command so the host can
/// admit mutations. Wire values are decimal strings, as the host's lease guard reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserLeaseFields {
    pub lease_epoch: Option<u64>,
    pub device_id: Option<String>,
    pub connection_id: Option<String>,
    pub browser_instance_id: Option<String>,
    pub desktop_epoch: Option<u64>,
    pub document_generation: Option<u64>,
}

impl BrowserLeaseFields {
    /// Reads the lease a `driverClaim` answer carries (`value` of the host's command result,
    /// decimal strings or numbers). Every field must be present, or the host would refuse it.
    pub fn from_claim(value: &serde_json::Value) -> Result<Self, String> {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(|field| match field {
                    serde_json::Value::String(text) => Some(text.clone()),
                    serde_json::Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| format!("the driver claim answer has no `{key}`"))
        };
        let number = |key: &str| {
            text(key)?.parse::<u64>().map_err(|_| {
                format!("the driver claim answer's `{key}` is not an unsigned integer")
            })
        };
        Ok(Self {
            lease_epoch: Some(number("leaseEpoch")?),
            device_id: Some(text("deviceId")?),
            connection_id: Some(text("connectionId")?),
            browser_instance_id: Some(text("browserInstanceId")?),
            desktop_epoch: Some(number("desktopEpoch")?),
            document_generation: Some(number("documentGeneration")?),
        })
    }
}

/// The lease file a `browser driver claim --host` keeps for one browser on one host:
/// `<runtime>/browser-driver-leases/<sha256(host)>/<browser>.json`, owner-only. A host id is
/// `{origin}/host/{machine}`, so it names its directory by hash; a browser id that is not a
/// plain token is refused so it cannot name a path outside that directory.
pub fn lease_path(
    runtime_dir: &std::path::Path,
    host_id: &str,
    browser_id: &str,
) -> Result<std::path::PathBuf, String> {
    use sha2::{Digest, Sha256};
    let plain = !browser_id.is_empty()
        && browser_id.len() <= 200
        && browser_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && browser_id != "."
        && browser_id != "..";
    if host_id.is_empty() || !plain {
        return Err(
            "a host id is required and a browser id must be a plain token ([A-Za-z0-9._-])".into(),
        );
    }
    let host_dir: String = Sha256::digest(host_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(runtime_dir
        .join("browser-driver-leases")
        .join(host_dir)
        .join(format!("{browser_id}.json")))
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredLease {
    lease_epoch: u64,
    device_id: String,
    connection_id: String,
    browser_instance_id: String,
    desktop_epoch: u64,
    document_generation: u64,
}

/// Writes the lease file (directory 0700, file 0600 on Unix; the runtime dir is per user).
pub fn store_lease(path: &std::path::Path, lease: &BrowserLeaseFields) -> Result<(), String> {
    use std::io::Write;
    let missing = || "a stored lease needs the full fencing tuple".to_string();
    let stored = StoredLease {
        lease_epoch: lease.lease_epoch.ok_or_else(missing)?,
        device_id: lease.device_id.clone().ok_or_else(missing)?,
        connection_id: lease.connection_id.clone().ok_or_else(missing)?,
        browser_instance_id: lease.browser_instance_id.clone().ok_or_else(missing)?,
        desktop_epoch: lease.desktop_epoch.ok_or_else(missing)?,
        document_generation: lease.document_generation.ok_or_else(missing)?,
    };
    let io = |error: std::io::Error| format!("cannot write {}: {error}", path.display());
    if let Some(parent) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent).map_err(io)?;
    }
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let bytes = serde_json::to_vec(&stored).map_err(|error| error.to_string())?;
    let mut file = options.open(&temp).map_err(io)?;
    file.write_all(&bytes).map_err(io)?;
    drop(file);
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        io(error)
    })
}

/// The stored lease, or `None` when this CLI holds none for that browser.
pub fn load_lease(path: &std::path::Path) -> Result<Option<BrowserLeaseFields>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let stored: StoredLease = serde_json::from_slice(&bytes)
        .map_err(|error| format!("unreadable driver lease {}: {error}", path.display()))?;
    Ok(Some(BrowserLeaseFields {
        lease_epoch: Some(stored.lease_epoch),
        device_id: Some(stored.device_id),
        connection_id: Some(stored.connection_id),
        browser_instance_id: Some(stored.browser_instance_id),
        desktop_epoch: Some(stored.desktop_epoch),
        document_generation: Some(stored.document_generation),
    }))
}

/// Forgets the stored lease; a missing file is already forgotten.
pub fn remove_lease(path: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot remove {}: {error}", path.display())),
    }
}

/// Runs one browser command through the daemon and returns its answer as printed JSON.
///
/// `host_id` absent runs it on this machine's browser; `Some` forwards it to that paired host.
pub async fn request_browser_daemon(
    browser_id: String,
    command: String,
    params: Option<serde_json::Value>,
    host_id: Option<String>,
    lease: BrowserLeaseFields,
) -> Result<String, String> {
    let (mut reader, mut write_half) = open_session().await?;
    let response = exchange(
        &mut reader,
        &mut write_half,
        &DaemonRequest::Browser {
            browser_id,
            command,
            params,
            host_id,
            document_generation: lease.document_generation.map(|value| value.to_string()),
            browser_instance_id: lease.browser_instance_id,
            desktop_epoch: lease.desktop_epoch.map(|value| value.to_string()),
            lease_epoch: lease.lease_epoch.map(|value| value.to_string()),
            device_id: lease.device_id,
            connection_id: lease.connection_id,
        },
    )
    .await?;

    match response {
        DaemonResponse::BrowserOk { result } => {
            let mut value = serde_json::json!({ "ok": true });
            if let (Some(out), serde_json::Value::Object(fields)) = (value.as_object_mut(), result)
            {
                out.extend(fields);
            }
            Ok(value.to_string())
        }
        other => Err(error_json(other)),
    }
}

/// Reads a paired host's advertised capabilities so a caller can see what it can actually do.
pub async fn request_capabilities_daemon(host_id: &str) -> Result<String, String> {
    let (mut reader, mut write_half) = open_session().await?;
    let response = exchange(
        &mut reader,
        &mut write_half,
        &DaemonRequest::HostCapabilities {
            host_id: host_id.to_string(),
        },
    )
    .await?;

    match response {
        DaemonResponse::HostCapabilitiesOk { capabilities } => Ok(capabilities.to_string()),
        other => Err(error_json(other)),
    }
}

/// Answer to [`request_browser_agent_forward`].
#[derive(Debug, Clone)]
pub struct ForwardedBrowserAgentReply {
    pub response: serde_json::Value,
    pub machine_tabs: Option<serde_json::Value>,
}

/// Sends one full browser-agent request (`BrowserCliRequest` or `AgentRequest`) to `host_id`
/// through the local daemon (`DaemonRequest::BrowserAgentForward`).
///
/// The daemon opens `/api/v1/browser/agent` when the target advertises `browserAgentV1`, falls
/// back to the legacy `browserRemoteV1` subset when absent, and never retries on a lost answer
/// (`OPERATION_OUTCOME_UNKNOWN`).
pub async fn request_browser_agent_forward(
    host_id: &str,
    request: serde_json::Value,
    is_agent: bool,
    controller_auth: Option<crate::browser_cli::ControllerAuth>,
) -> Result<ForwardedBrowserAgentReply, String> {
    let (mut reader, mut write_half) = open_session().await?;
    let response = exchange(
        &mut reader,
        &mut write_half,
        &DaemonRequest::BrowserAgentForward {
            host_id: host_id.to_string(),
            request,
            is_agent,
            controller_auth: controller_auth.map(|auth| {
                ferryx_daemon_client::daemon::protocol::DaemonBrowserControllerAuth {
                    id: auth.id,
                    secret: auth.secret,
                }
            }),
        },
    )
    .await
    .map_err(|error| {
        serde_json::json!({
            "ok": false,
            "code": ferryx_daemon_client::remote::server::browser_routes::OPERATION_OUTCOME_UNKNOWN,
            "message": error,
        })
        .to_string()
    })?;

    match response {
        DaemonResponse::BrowserAgentForwardOk {
            response,
            machine_tabs,
        } => Ok(ForwardedBrowserAgentReply {
            response,
            machine_tabs,
        }),
        other => Err(error_json(other)),
    }
}

/// Lists non-private browser tabs across the local machine and every online paired host
/// (`DaemonRequest::BrowserListAll`), returning `{ "tabs": [...], "hosts": [...] }`.
pub async fn request_browser_list_all(
    controller_auth: Option<crate::browser_cli::ControllerAuth>,
) -> Result<serde_json::Value, String> {
    let (mut reader, mut write_half) = open_session().await?;
    let response = exchange(
        &mut reader,
        &mut write_half,
        &DaemonRequest::BrowserListAll {
            controller_auth: controller_auth.map(|auth| {
                ferryx_daemon_client::daemon::protocol::DaemonBrowserControllerAuth {
                    id: auth.id,
                    secret: auth.secret,
                }
            }),
        },
    )
    .await?;

    match response {
        DaemonResponse::BrowserListAllOk { tabs, hosts } => Ok(serde_json::json!({
            "tabs": tabs,
            "hosts": hosts,
        })),
        other => Err(error_json(other)),
    }
}

fn error_json(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let code = code
                .filter(|code| !code.is_empty())
                .unwrap_or_else(|| "INTERNAL".into());
            serde_json::json!({
                "ok": false,
                "code": code,
                "message": message,
                "details": details,
            })
            .to_string()
        }
        DaemonResponse::ProtocolMismatch { .. } => {
            r#"{"ok":false,"code":"UNSUPPORTED","message":"the daemon speaks another protocol version"}"#
                .to_string()
        }
        other => serde_json::json!({
            "ok": false,
            "code": "INTERNAL",
            "message": format!("unexpected daemon response: {other:?}"),
        })
        .to_string(),
    }
}

type Session = (
    BufReader<tokio::io::ReadHalf<DaemonStream>>,
    tokio::io::WriteHalf<DaemonStream>,
);

async fn open_session() -> Result<Session, String> {
    let stream = connect_daemon()
        .await
        .map_err(|(value, _)| value.to_string())?;
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    exchange(
        &mut reader,
        &mut write_half,
        &DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: ferryx_daemon_client::daemon::client::read_transport_token(),
        },
    )
    .await?;
    Ok((reader, write_half))
}

#[cfg(unix)]
type DaemonStream = tokio::net::UnixStream;

#[cfg(not(unix))]
type DaemonStream = tokio::net::TcpStream;

#[cfg(unix)]
async fn connect_daemon() -> Result<DaemonStream, (serde_json::Value, i32)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let path = ferryx_foundation::runtime_paths::get_socket_path();
    let not_running = || {
        (
            serde_json::json!({
                "ok": false,
                "code": "NOT_FOUND",
                "message": format!("no Ferryx daemon is listening at {}", path.display()),
            }),
            3,
        )
    };
    let metadata = std::fs::symlink_metadata(&path).map_err(|_| not_running())?;
    // SAFETY: getuid takes no arguments, dereferences nothing and cannot fail.
    let uid = unsafe { libc::getuid() };
    if !metadata.file_type().is_socket() || metadata.uid() != uid {
        return Err((
            serde_json::json!({
                "ok": false,
                "code": "FORBIDDEN",
                "message": "the daemon socket is not a socket owned by this user",
            }),
            4,
        ));
    }
    tokio::net::UnixStream::connect(&path)
        .await
        .map_err(|_| not_running())
}

#[cfg(not(unix))]
async fn connect_daemon() -> Result<DaemonStream, (serde_json::Value, i32)> {
    let path = ferryx_foundation::runtime_paths::get_socket_path();
    let not_running = || {
        (
            serde_json::json!({
                "ok": false,
                "code": "NOT_FOUND",
                "message": "no Ferryx daemon is listening",
            }),
            3,
        )
    };
    let port: u16 = tokio::fs::read_to_string(&path)
        .await
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .ok_or_else(not_running)?;
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|_| not_running())
}

async fn exchange<R, W>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    request: &DaemonRequest,
) -> Result<DaemonResponse, String>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut line = serde_json::to_string(request).map_err(|error| error.to_string())?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    writer.flush().await.map_err(|error| error.to_string())?;
    let mut response = String::new();
    if reader
        .read_line(&mut response)
        .await
        .map_err(|error| error.to_string())?
        == 0
    {
        return Err("the daemon closed the connection".into());
    }
    serde_json::from_str(response.trim())
        .map_err(|error| format!("unreadable daemon response: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claim_answer_round_trips_through_the_owner_only_lease_file() {
        let claim = serde_json::json!({
            "leaseEpoch": "7", "deviceId": "dev-1", "connectionId": "conn-1",
            "browserInstanceId": "inst-1", "desktopEpoch": "3", "documentGeneration": 12,
            "expiresInMs": 15000,
        });
        let lease = BrowserLeaseFields::from_claim(&claim).unwrap();
        assert_eq!(lease.lease_epoch, Some(7));
        assert_eq!(lease.document_generation, Some(12));

        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(dir.path(), "host-a", "b1").unwrap();
        assert_eq!(load_lease(&path).unwrap(), None);
        store_lease(&path, &lease).unwrap();
        assert_eq!(load_lease(&path).unwrap(), Some(lease));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        remove_lease(&path).unwrap();
        remove_lease(&path).unwrap();
        assert_eq!(load_lease(&path).unwrap(), None);
    }

    #[test]
    fn a_partial_claim_or_a_path_like_id_is_refused() {
        let partial = serde_json::json!({ "leaseEpoch": "7", "deviceId": "dev-1" });
        assert!(BrowserLeaseFields::from_claim(&partial)
            .unwrap_err()
            .contains("connectionId"));
        let root = std::path::Path::new("/run");
        for (host, browser) in [
            ("host", "../b1"),
            ("host", "b/1"),
            ("host", ".."),
            ("", "b1"),
        ] {
            assert!(
                lease_path(root, host, browser).is_err(),
                "{host:?} {browser:?}"
            );
        }
    }

    /// A real paired-host id (`{origin}/host/{machine}`) names one hashed directory under the
    /// lease root, distinct per host, and a traversal-shaped host id cannot escape it.
    #[test]
    fn a_relay_host_id_maps_to_a_hashed_directory_under_the_lease_root() {
        let root = std::path::Path::new("/run");
        let leases = root.join("browser-driver-leases");
        let path = lease_path(root, "https://relay.x/host/m-1", "b1").unwrap();
        assert_eq!(path.parent().unwrap().parent().unwrap(), leases);
        assert_eq!(path.file_name().unwrap(), "b1.json");
        let dir = path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(dir.len(), 64);
        assert!(dir.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(
            path,
            lease_path(root, "https://relay.x/host/m-2", "b1").unwrap()
        );
        let escaped = lease_path(root, "../../etc", "b1").unwrap();
        assert_eq!(escaped.parent().unwrap().parent().unwrap(), leases);
    }
}
