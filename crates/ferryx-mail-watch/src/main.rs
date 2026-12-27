//! `ferryx-mail-watch`: runs on its own host under its own account.
//!
//! - `FERRYX_MAIL_WATCH_DATA_DIR`: the database. Exclude it from every backup.
//! - `FERRYX_MAIL_WATCH_TRANSPORT_KEY_DIR`: `<key id>.key` files (base64, mode 0600), outside the
//!   data directory.
//! - `FERRYX_MAIL_WATCH_KEY_COMMAND`: the managed key service program (`wrap`/`unwrap`), killed
//!   when it takes longer than 10 seconds. For tests only: `FERRYX_MAIL_WATCH_LOCAL_KEY_FILE` with
//!   `FERRYX_MAIL_WATCH_ALLOW_LOCAL_KEY=1`.
//! - `FERRYX_MAIL_WATCH_RELAY_ORIGIN`, `FERRYX_MAIL_WATCH_TOKEN_FILE`: the internal channel.
//! - `FERRYX_MAIL_WATCH_LISTEN`: loopback address the TLS proxy forwards to (127.0.0.1:8790).
//! - `FERRYX_MAIL_WATCH_DISABLE_FILE`: while it exists nothing is watched.
//! - `FERRYX_MAIL_WATCH_MAX_MAILBOXES`: default 20000.
//!
//! `ferryx-mail-watch public-key <file>` prints the public key an app build pins.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use ferryx_mail_watch::engine::{system_clock, Engine, Settings};
use ferryx_mail_watch::keys::{
    read_key_file, CommandKeyWrapper, KeyRing, KeyWrapper, LocalKeyWrapper,
};
use ferryx_mail_watch::net::SystemNet;
use ferryx_mail_watch::relay::HttpRelay;
use ferryx_mail_watch::store::Store;

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn required(name: &str) -> Result<String, String> {
    env(name).ok_or_else(|| format!("{name} is not set"))
}

fn wrapper() -> Result<Arc<dyn KeyWrapper>, String> {
    if let Some(command) = env("FERRYX_MAIL_WATCH_KEY_COMMAND") {
        return Ok(Arc::new(CommandKeyWrapper::new(PathBuf::from(command))));
    }
    if env("FERRYX_MAIL_WATCH_ALLOW_LOCAL_KEY").as_deref() != Some("1") {
        return Err("FERRYX_MAIL_WATCH_KEY_COMMAND is not set".into());
    }
    let file = required("FERRYX_MAIL_WATCH_LOCAL_KEY_FILE")?;
    let key = read_key_file(Path::new(&file)).map_err(|e| format!("local key: {e}"))?;
    Ok(Arc::new(LocalKeyWrapper(key)))
}

async fn run() -> Result<(), String> {
    let data_dir = PathBuf::from(required("FERRYX_MAIL_WATCH_DATA_DIR")?);
    std::fs::create_dir_all(&data_dir).map_err(|e| format!("data directory: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("data directory: {e}"))?;
    }
    let keys = KeyRing::load(
        Path::new(&required("FERRYX_MAIL_WATCH_TRANSPORT_KEY_DIR")?),
        &data_dir,
    )
    .map_err(|e| format!("transport keys: {e}"))?;
    let token = std::fs::read_to_string(required("FERRYX_MAIL_WATCH_TOKEN_FILE")?)
        .map_err(|e| format!("channel token: {e}"))?
        .trim()
        .to_string();
    if token.len() < 32 {
        return Err("the channel token is shorter than 32 characters".into());
    }
    let listen: SocketAddr = env("FERRYX_MAIL_WATCH_LISTEN")
        .unwrap_or_else(|| "127.0.0.1:8790".into())
        .parse()
        .map_err(|_| "invalid FERRYX_MAIL_WATCH_LISTEN".to_string())?;
    if !listen.ip().is_loopback() {
        return Err("listen on loopback and put the TLS proxy in front".into());
    }
    let max_mailboxes = match env("FERRYX_MAIL_WATCH_MAX_MAILBOXES") {
        Some(value) => value
            .parse()
            .map_err(|_| "invalid FERRYX_MAIL_WATCH_MAX_MAILBOXES".to_string())?,
        None => 20_000,
    };
    let relay = HttpRelay::new(&required("FERRYX_MAIL_WATCH_RELAY_ORIGIN")?, token.clone())?;
    let engine = Engine::new(
        Arc::new(Store::open(&data_dir).map_err(|e| format!("database: {e}"))?),
        Arc::new(SystemNet::new()?),
        Arc::new(relay),
        keys,
        wrapper()?,
        system_clock(),
        Settings {
            max_mailboxes,
            disable_file: env("FERRYX_MAIL_WATCH_DISABLE_FILE").map(PathBuf::from),
        },
    );
    engine.start().await?;
    tokio::spawn(engine.clone().run());
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| format!("listen: {e}"))?;
    axum::serve(listener, ferryx_mail_watch::http::router(engine, &token))
        .await
        .map_err(|e| format!("serve: {e}"))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => run().await,
        ["public-key", file] => read_key_file(Path::new(file))
            .map(|key| {
                println!(
                    "{}",
                    base64::engine::general_purpose::STANDARD
                        .encode(ferryx_mail_seal::public_key(&key))
                );
            })
            .map_err(|e| e.to_string()),
        _ => Err("usage: ferryx-mail-watch [public-key <file>]".into()),
    };
    if let Err(error) = result {
        eprintln!("ferryx-mail-watch: {error}");
        std::process::exit(1);
    }
}
