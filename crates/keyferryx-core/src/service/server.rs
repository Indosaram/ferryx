//! Socket accept loops for the two externally reachable broker surfaces.

use std::path::Path;
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::JoinSet;

use super::broker::Broker;
#[cfg(not(unix))]
use super::transport::TcpEndpoint;
use super::transport::{BoundEndpoint, Endpoint};

/// Default loopback ports for TCP-only hosts.
pub const AGENT_TCP_PORT: u16 = 27_741;
/// Default owner loopback port for TCP-only hosts.
pub const OWNER_TCP_PORT: u16 = 27_742;

/// Starts all configured listeners on the current Tokio runtime.
///
/// # Errors
/// Returns a bind error if any configured endpoint cannot be created.
pub async fn start_all(
    broker: Arc<Broker>,
    endpoints: Vec<Box<dyn Endpoint>>,
) -> Result<JoinSet<()>, super::broker::BrokerError> {
    let mut tasks = JoinSet::new();
    for endpoint in endpoints {
        let listener = Arc::new(endpoint.bind()?);
        let broker = Arc::clone(&broker);
        let shutdown = broker.shutdown_signal();
        let serve_shutdown = shutdown.clone();
        let stop_listener = Arc::clone(&listener);
        let stop_signal = shutdown.clone();
        tasks.spawn(async move {
            if let Err(error) = watch_stop(stop_signal, stop_listener).await {
                eprintln!("broker shutdown watch failed: {error}");
            }
        });
        tasks.spawn(async move {
            run_one(broker, listener, serve_shutdown, shutdown).await;
        });
    }
    Ok(tasks)
}

async fn watch_stop(
    mut shutdown: watch::Receiver<bool>,
    listener: Arc<BoundEndpoint>,
) -> Result<(), watch::error::RecvError> {
    if !*shutdown.borrow() {
        shutdown.changed().await?;
    }
    drop(listener);
    Ok(())
}

async fn run_one(
    broker: Arc<Broker>,
    listener: Arc<BoundEndpoint>,
    serve_shutdown: watch::Receiver<bool>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok(stream) => {
                        let broker = Arc::clone(&broker);
                        let connection = Arc::clone(&listener);
                        let serve_shutdown = serve_shutdown.clone();
                        tokio::spawn(async move {
                            if let Err(error) =
                                connection.serve(broker, stream, serve_shutdown).await
                            {
                                eprintln!("broker connection failed: {error}");
                            }
                        });
                    }
                    Err(error) => {
                        eprintln!("broker socket accept failed: {error}");
                        break;
                    }
                }
            }
        }
    }
}

/// Stops all listener tasks and waits for their completion.
pub async fn stop_all(mut tasks: JoinSet<()>) {
    while tasks.join_next().await.is_some() {}
}

/// Creates the default Unix sockets on Unix, and loopback TCP sockets elsewhere.
///
/// # Errors
/// Returns endpoint construction failures.
pub fn default_endpoints(
    home: &Path,
) -> Result<Vec<Box<dyn Endpoint>>, super::broker::BrokerError> {
    #[cfg(unix)]
    {
        Ok(vec![
            Box::new(super::transport::unix_agent(home)?),
            Box::new(super::transport::unix_owner(home)?),
        ])
    }
    #[cfg(not(unix))]
    {
        let token = TcpEndpoint::token_hex()?;
        Ok(vec![
            Box::new(TcpEndpoint::new(AGENT_TCP_PORT, home, token.clone(), true)),
            Box::new(TcpEndpoint::new(OWNER_TCP_PORT, home, token, false)),
        ])
    }
}
