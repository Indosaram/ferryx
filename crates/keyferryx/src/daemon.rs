//! Long-running broker daemon shared by the CLI and library hosts.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::presence::{HelperPresence, OsPresence, Presence};
use keyferryx_core::service::{
    default_endpoints, device_id, identity_store, start_all, stop_all, Broker, BrokerConfig,
};

/// Runs the daemon until SIGINT or SIGTERM.
///
/// # Errors
/// Returns startup or shutdown failures printed to stderr by the caller.
pub async fn run(home: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(&home)?;
    let store = identity_store(&home)?;
    let id = device_id(&home)?;
    let config = BrokerConfig::new(home, id, store)
        .approval_timeout(Duration::from_secs(120))
        .presence_timeout(Duration::from_secs(120));
    let presence = choose_presence();
    let broker = Broker::start(config, presence)?;
    let endpoints = default_endpoints(broker.home())?;
    let listeners = start_all(Arc::clone(&broker), endpoints).await?;
    eprintln!("keyferryx broker ready");

    let mut signal = shutdown_signal().await?;
    let _ = signal.recv().await;
    broker.shutdown().await?;
    stop_all(listeners).await;
    Ok(())
}

#[cfg(unix)]
async fn shutdown_signal() -> Result<tokio::sync::mpsc::Receiver<()>, Box<dyn std::error::Error>> {
    use tokio::signal::unix::{signal, SignalKind};
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = sigint.recv() => { let _ = tx.send(()).await; }
            _ = sigterm.recv() => { let _ = tx.send(()).await; }
        }
    });
    Ok(rx)
}

#[cfg(not(unix))]
async fn shutdown_signal() -> Result<tokio::sync::mpsc::Receiver<()>, Box<dyn std::error::Error>> {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = tx.send(()).await;
        }
    });
    Ok(rx)
}

fn choose_presence() -> Arc<dyn Presence> {
    if std::env::var_os("KEYFERRYX_PRESENCE_HELPER").is_some() {
        match std::env::current_exe() {
            Ok(executable) => Arc::new(HelperPresence::new(&executable)),
            Err(error) => {
                eprintln!("could not resolve helper executable, using OS presence: {error}");
                Arc::new(OsPresence)
            }
        }
    } else {
        Arc::new(OsPresence)
    }
}
