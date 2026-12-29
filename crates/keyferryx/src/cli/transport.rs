//! Broker transports. Owner and agent sockets are never interchangeable.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use serde_json::{json, Value};
#[cfg(unix)]
use tokio::io::AsyncWriteExt as _;
use tokio::io::{AsyncBufReadExt as _, BufReader};

use super::{Error, Surface};

/// One newline-delimited JSON exchange with a broker surface.
pub trait ClientTransport: Send + Sync {
    /// Sends `params` under `method` and returns the raw reply.
    ///
    /// # Errors
    /// Returns a transport error when the broker cannot be reached or the
    /// reply is malformed.
    fn call<'a>(
        &'a self,
        surface: Surface,
        method: &'a str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, Error>> + Send + 'a>>;
}

/// Connects to the broker's Unix sockets, or its token-guarded loopback TCP
/// ports on non-Unix hosts.
#[derive(Clone, Copy, Debug, Default)]
pub struct SocketTransport;

impl ClientTransport for SocketTransport {
    fn call<'a>(
        &'a self,
        surface: Surface,
        method: &'a str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, Error>> + Send + 'a>> {
        Box::pin(async move { call_socket(surface, method, params).await })
    }
}

async fn call_socket(surface: Surface, method: &str, params: Value) -> Result<Value, Error> {
    let home = super::home()?;
    let request = json!({
        "id": format!("cli-{}", uuid::Uuid::new_v4()),
        "method": method,
        "params": params,
    });
    let line = serde_json::to_string(&request)?;
    #[cfg(unix)]
    let reply = {
        use tokio::net::UnixStream;
        let stream = UnixStream::connect(socket_path(&home, surface))
            .await
            .map_err(|error| Error::BrokerUnavailable(error.to_string()))?;
        #[cfg(target_os = "linux")]
        let _prompt = matches!(surface, Surface::Owner)
            .then(|| stream.peer_cred().ok()?.pid()?.try_into().ok())
            .flatten()
            .and_then(keyferryx_core::presence::TerminalPrompt::for_broker);
        // The broker binds a connection to a principal only through `hello`.
        let hello = match (surface, method, super::capability()) {
            (Surface::Agent, name, Some(capability)) if name != "hello" => {
                Some(serde_json::to_string(&json!({
                    "id": format!("cli-{}", uuid::Uuid::new_v4()),
                    "method": "hello",
                    "params": { "capability": capability },
                }))?)
            }
            _ => None,
        };
        exchange_unix(stream, hello.as_deref(), &line).await?
    };
    #[cfg(not(unix))]
    let reply = {
        use tokio::net::TcpStream;
        let (port, token) = port_and_token(&home, surface)?;
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|error| Error::BrokerUnavailable(error.to_string()))?;
        let mut hello = json!({
            "id": format!("cli-{}", uuid::Uuid::new_v4()),
            "method": "hello",
            "params": { "transport_token": token },
        });
        if matches!(surface, Surface::Agent) {
            if let Some(capability) = super::capability() {
                hello["params"]["capability"] = json!(capability);
            }
        }
        exchange_line(&mut stream, &serde_json::to_string(&hello)?).await?;
        if method != "hello" {
            exchange_line(&mut stream, &line).await?
        } else {
            serde_json::to_string(&hello)?
        }
    };
    let reply: super::Reply = serde_json::from_str(&reply)?;
    match reply.error {
        None => reply.result.ok_or(Error::Broker("empty reply".into())),
        Some(error) => Err(Error::from_code(&error.code, &error.message)),
    }
}

/// Path used for a surface's Unix socket.
#[cfg(unix)]
#[must_use]
pub fn socket_path(home: &Path, surface: Surface) -> PathBuf {
    match surface {
        Surface::Agent => home.join("agent.sock"),
        Surface::Owner => home.join("owner.sock"),
    }
}

/// Path used for a surface's loopback port/token file.
#[cfg(not(unix))]
#[must_use]
pub fn port_path(home: &Path, surface: Surface) -> PathBuf {
    match surface {
        Surface::Agent => home.join("agent.port"),
        Surface::Owner => home.join("owner.port"),
    }
}

#[cfg(not(unix))]
fn port_and_token(home: &Path, surface: Surface) -> Result<(u16, String), Error> {
    let text = std::fs::read_to_string(port_path(home, surface))
        .map_err(|error| Error::BrokerUnavailable(error.to_string()))?;
    let mut lines = text.lines();
    let port = lines
        .next()
        .unwrap_or_default()
        .trim()
        .parse::<u16>()
        .map_err(|_| Error::BrokerUnavailable("invalid port file".to_owned()))?;
    let token = lines.next().unwrap_or_default().trim().to_owned();
    Ok((port, token))
}

#[cfg(unix)]
async fn exchange_unix(
    stream: tokio::net::UnixStream,
    hello: Option<&str>,
    request: &str,
) -> Result<String, Error> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    for message in hello.into_iter().chain([request]) {
        writer.write_all(message.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        line.clear();
        reader.read_line(&mut line).await?;
    }
    Ok(line)
}

#[cfg(not(unix))]
async fn exchange_line<S>(stream: &mut S, request: &str) -> Result<String, Error>
where
    S: tokio::io::AsyncReadExt + tokio::io::AsyncWriteExt + Unpin,
{
    stream.write_all(request.as_bytes()).await?;
    stream.write_all(b"\n").await?;
    stream.flush().await?;
    let mut line = String::new();
    BufReader::new(&mut *stream).read_line(&mut line).await?;
    Ok(line)
}

/// Maps an I/O failure into the broker-unavailable exit status.
#[must_use]
pub fn broker_error(error: io::Error) -> Error {
    Error::BrokerUnavailable(error.to_string())
}
