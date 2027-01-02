//! `ferryx-relay` - standalone entrypoint for the public relay server that
//! brokers WebSocket tunnels between desktop daemons and remote clients.
//!
//! Usage:
//!
//! ```text
//! ferryx-relay --port 8787 --machine-token <token> [--machine-token <token> ...]
//! ```
//!
//! The port defaults to `8787` and can also be set via `FERRYX_RELAY_PORT`.
//! Machine Tokens can additionally be supplied via the comma-separated
//! `FERRYX_RELAY_MACHINE_TOKENS` environment variable; tokens from both the
//! environment and `--machine-token` flags are accepted.
//! The relay origin advertised in machine records can be configured via
//! `FERRYX_ACCOUNT_RELAY_ORIGIN`, falling back to the resolved account origin.
//!
//! `--role <all|control|node>` / `FERRYX_RELAY_ROLE` (default `all`; `control` is the same): a
//! `node` serves only the tunnels of the machines its control relay routes to it. It opens no
//! account store and needs `FERRYX_RELAY_CONTROL_ORIGIN`, `FERRYX_RELAY_NODE_ID`,
//! `FERRYX_RELAY_NODE_TOKEN_FILE`, `FERRYX_RELAY_AUDIENCE` (its own public host) and
//! `FERRYX_RELAY_ACCOUNT_PUBLIC_KEY`.
//!
//! HTTPS (optional; without these flags the relay serves plain HTTP exactly as before):
//!
//! - `--tls-domain <name>` / `FERRYX_RELAY_TLS_DOMAIN` (repeatable, comma-separated): obtain
//!   and renew Let's Encrypt certificates over TLS-ALPN-01 on the listening port.
//! - `--tls-contact <email>` / `FERRYX_RELAY_TLS_CONTACT`: ACME account contact.
//! - `--tls-cache-dir <path>` / `FERRYX_RELAY_TLS_CACHE_DIR`: persisted ACME account key and
//!   certificates (default `<home>/.ferryx/relay-tls`).
//! - `--tls-staging` / `FERRYX_RELAY_TLS_STAGING=1`: use the Let's Encrypt staging directory.
//! - `--tls-cert <pem> --tls-key <pem>` / `FERRYX_RELAY_TLS_CERT`, `FERRYX_RELAY_TLS_KEY`:
//!   serve an operator-provided certificate instead of ACME. A replaced pair is picked up
//!   without a restart.
//!
//! With TLS enabled the port defaults to `443` instead of `8787`.
//!
//! Standby promotion:
//!
//! ```text
//! ferryx-relay bump-lease-epoch
//! ```
//!
//! Advances the supervisor lease epoch of the account store in `FERRYX_ACCOUNT_DATA_DIR`
//! (default `<home>/.ferryx/account-data`) inside one write transaction and exits. The
//! promotion runs it with the relay stopped and the `standby.readonly` marker removed, so every
//! fence the promoted relay grants is above every fence the old primary issued.

use axum::serve::ListenerExt as _;
use base64::Engine as _;
use ferryx_account::relay_routes::admin::{admin_router, AdminAuth, AdminState};
use ferryx_account::service::AccountState;
use ferryx_account::store::{lock_account_dir, random_token};
use ferryx_relay::relay_node::node::{origin_host, NodeSettings, RemoteAccountGateway};
use ferryx_relay::relay_node::recovery::spawn_node_recovery;
use ferryx_relay::relay_server::{
    bump_supervisor_lease_epoch, relay_node_router, relay_router_with_account,
    spawn_session_reaper, spawn_suspension_sweeper, RelayState, LEGACY_CONTROL_AUDIENCE,
};
use ferryx_relay::relay_tls::{self, AcmeSettings, TlsAcceptorMode};
use ferryx_remote_core::origin::{
    deployment_mode_with, missing_lemon_squeezy_env_vars, DeploymentMode,
};
use ferryx_remote_core::relay_routes::{is_valid_node_id, validate_node_origin, CONTROL_NODE_ID};
use ferryx_remote_core::relay_url::is_loopback_host;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_HTTP_PORT: u16 = 8787;
const DEFAULT_TLS_PORT: u16 = 443;
const ADMIN_TOKEN_FILENAME: &str = "relay-admin-token";
const ADMIN_USAGE: &str = "usage: ferryx-relay node <add <node-id> <origin>|list|drain <node-id> [<target-node-id>]|activate <node-id>|revoke <node-id>>
       ferryx-relay route <assign <machine-id> <node-id>|show <machine-id>|list>
options: --control-origin <origin> --admin-token-file <path>";

#[derive(Debug, PartialEq)]
enum TlsConfig {
    /// Plain HTTP, the historical behavior.
    Off,
    /// Operator-provided PEM certificate chain and private key.
    Manual { cert: PathBuf, key: PathBuf },
    /// Let's Encrypt certificates managed in-process.
    Acme {
        domains: Vec<String>,
        contact: Option<String>,
        /// `None` resolves to `<home>/.ferryx/relay-tls` at startup.
        cache_dir: Option<PathBuf>,
        staging: bool,
    },
}

#[derive(PartialEq)]
struct RelayConfig {
    port: u16,
    machine_tokens: Vec<String>,
    account_public_key: Option<String>,
    deployment_mode: DeploymentMode,
    tls: TlsConfig,
    admin_token: Option<String>,
    admin_token_file: Option<PathBuf>,
    /// Set for `--role node`; every other role serves the account store.
    node: Option<NodeSettings>,
}

/// Debug output leaves out every token.
impl std::fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayConfig")
            .field("port", &self.port)
            .field("deployment_mode", &self.deployment_mode)
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

/// How an admin command reaches the running control process.
#[derive(Clone, PartialEq, Eq)]
struct AdminCliOptions {
    control_origin: String,
    admin_token: Option<String>,
    admin_token_file: Option<PathBuf>,
}

impl std::fmt::Debug for AdminCliOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminCliOptions")
            .field("control_origin", &self.control_origin)
            .field("admin_token_file", &self.admin_token_file)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AdminCommand {
    NodeAdd {
        node_id: String,
        origin: String,
    },
    NodeList,
    /// Without a `target` the machines go to `node-0`.
    NodeDrain {
        node_id: String,
        target: Option<String>,
    },
    /// `action` is `activate` or `revoke`.
    NodeChange {
        node_id: String,
        action: String,
    },
    RouteAssign {
        machine_id: String,
        node_id: String,
    },
    RouteShow {
        machine_id: String,
    },
    RouteList,
}

#[derive(Debug, PartialEq)]
enum RelayCliAction {
    Serve(RelayConfig),
    BumpLeaseEpoch,
    Admin(AdminCommand, AdminCliOptions),
}

fn split_list(value: &str) -> impl Iterator<Item = String> + '_ {
    value
        .split(',')
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
}

fn parse_flag(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// `env` looks up environment variables, so tests can supply them without touching the
/// process environment.
fn parse_args_with(
    args: &[String],
    env: impl Fn(&str) -> Option<String>,
) -> Result<RelayConfig, String> {
    let mut role = non_empty(env("FERRYX_RELAY_ROLE"));

    // A set but unparseable port is a startup error: silently binding the default sends the
    // operator chasing "connection refused" on the port they asked for.
    let mut port: Option<u16> = match non_empty(env("FERRYX_RELAY_PORT")) {
        Some(value) => Some(
            value
                .trim()
                .parse()
                .map_err(|_| format!("invalid FERRYX_RELAY_PORT value: {value:?}"))?,
        ),
        None => None,
    };
    let mut machine_tokens: Vec<String> = env("FERRYX_RELAY_MACHINE_TOKENS")
        .map(|value| split_list(&value).collect())
        .unwrap_or_default();
    let mut account_public_key = non_empty(env("FERRYX_RELAY_ACCOUNT_PUBLIC_KEY"));
    let mut tls_domains: Vec<String> = env("FERRYX_RELAY_TLS_DOMAIN")
        .map(|value| split_list(&value).collect())
        .unwrap_or_default();
    let mut tls_contact = non_empty(env("FERRYX_RELAY_TLS_CONTACT"));
    let mut tls_cache_dir = non_empty(env("FERRYX_RELAY_TLS_CACHE_DIR")).map(PathBuf::from);
    let mut tls_staging = env("FERRYX_RELAY_TLS_STAGING").is_some_and(|value| parse_flag(&value));
    let mut tls_cert = non_empty(env("FERRYX_RELAY_TLS_CERT")).map(PathBuf::from);
    let mut tls_key = non_empty(env("FERRYX_RELAY_TLS_KEY")).map(PathBuf::from);
    let admin_token = non_empty(env("FERRYX_RELAY_ADMIN_TOKEN"));
    let mut admin_token_file = non_empty(env("FERRYX_RELAY_ADMIN_TOKEN_FILE")).map(PathBuf::from);

    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value_of = |flag: &str| -> Result<String, String> {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match arg.as_str() {
            "--role" => role = Some(value_of("--role")?),
            "--port" => {
                let value = value_of("--port")?;
                port = Some(
                    value
                        .parse()
                        .map_err(|_| format!("invalid --port value: {value}"))?,
                );
            }
            "--machine-token" => {
                machine_tokens.push(value_of("--machine-token")?);
            }
            "--account-public-key" => {
                account_public_key = Some(value_of("--account-public-key")?);
            }
            "--tls-domain" => tls_domains.extend(split_list(&value_of("--tls-domain")?)),
            "--tls-contact" => tls_contact = Some(value_of("--tls-contact")?),
            "--tls-cache-dir" => tls_cache_dir = Some(PathBuf::from(value_of("--tls-cache-dir")?)),
            "--tls-staging" => tls_staging = true,
            "--tls-cert" => tls_cert = Some(PathBuf::from(value_of("--tls-cert")?)),
            "--tls-key" => tls_key = Some(PathBuf::from(value_of("--tls-key")?)),
            "--admin-token-file" => {
                let value = value_of("--admin-token-file")?;
                if value.trim().is_empty() {
                    return Err("--admin-token-file must not be empty".into());
                }
                admin_token_file = Some(PathBuf::from(value));
            }
            other => {
                return Err(format!("unrecognized argument: {other}"));
            }
        }
    }

    let acme_only_option = tls_contact.is_some() || tls_cache_dir.is_some() || tls_staging;
    let tls = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => {
            if !tls_domains.is_empty() || acme_only_option {
                return Err(
                    "--tls-cert/--tls-key serve a fixed certificate and cannot be combined with \
                     --tls-domain, --tls-contact, --tls-cache-dir or --tls-staging"
                        .into(),
                );
            }
            TlsConfig::Manual { cert, key }
        }
        (Some(_), None) => return Err("--tls-cert requires --tls-key".into()),
        (None, Some(_)) => return Err("--tls-key requires --tls-cert".into()),
        (None, None) if !tls_domains.is_empty() => TlsConfig::Acme {
            domains: tls_domains,
            contact: tls_contact,
            cache_dir: tls_cache_dir,
            staging: tls_staging,
        },
        (None, None) => {
            if acme_only_option {
                return Err(
                    "--tls-contact, --tls-cache-dir and --tls-staging require --tls-domain".into(),
                );
            }
            TlsConfig::Off
        }
    };
    let default_port = if tls == TlsConfig::Off {
        DEFAULT_HTTP_PORT
    } else {
        DEFAULT_TLS_PORT
    };

    let node = match role.as_deref() {
        None | Some("all" | "control") => None,
        Some("node") => {
            if !machine_tokens.is_empty() {
                return Err(
                    "a relay node admits daemons through control and takes no machine tokens"
                        .into(),
                );
            }
            let settings = node_settings(&env, account_public_key.as_deref())?;
            if let TlsConfig::Acme { domains, .. } = &tls {
                if !domains.contains(&settings.audience) {
                    return Err(format!(
                        "FERRYX_RELAY_AUDIENCE {:?} is not one of the TLS domains of this node",
                        settings.audience
                    ));
                }
            }
            Some(settings)
        }
        Some(other) => return Err(format!("unknown role {other:?}; use all, control or node")),
    };
    // A node bills nobody, so it needs no deployment mode.
    let deployment_mode = match node {
        Some(_) => DeploymentMode::SelfHost,
        None => deployment_mode_with(&env)
            .map_err(|err| format!("configuration error: {}", err.message))?,
    };

    Ok(RelayConfig {
        port: port.unwrap_or(default_port),
        machine_tokens,
        account_public_key,
        deployment_mode,
        tls,
        admin_token,
        admin_token_file,
        node,
    })
}

/// What a data node cannot run without. Control is not asked here: a node starts while control is
/// down and admits nobody until it answers.
fn node_settings(
    env: impl Fn(&str) -> Option<String>,
    account_public_key: Option<&str>,
) -> Result<NodeSettings, String> {
    let required =
        |name: &str| non_empty(env(name)).ok_or_else(|| format!("a relay node needs {name}"));
    let node_id = required("FERRYX_RELAY_NODE_ID")?;
    if !is_valid_node_id(&node_id) || node_id == CONTROL_NODE_ID {
        return Err(format!("invalid FERRYX_RELAY_NODE_ID value: {node_id:?}"));
    }
    let audience = required("FERRYX_RELAY_AUDIENCE")?;
    let is_host = origin_host(&format!("https://{audience}")).as_ref() == Some(&audience)
        || audience.parse::<std::net::IpAddr>().is_ok();
    if audience == LEGACY_CONTROL_AUDIENCE || !is_host {
        return Err(format!(
            "FERRYX_RELAY_AUDIENCE has to be this node's public host, got {audience:?}"
        ));
    }
    let control_origin = validate_node_origin(&required("FERRYX_RELAY_CONTROL_ORIGIN")?)
        .map_err(|error| format!("FERRYX_RELAY_CONTROL_ORIGIN: {error}"))?;
    if control_origin.starts_with("http://") && !is_loopback_host(&audience) {
        return Err(
            "a relay node reaches control over https, or over http when both are on loopback"
                .into(),
        );
    }
    let account_public_key =
        account_public_key.ok_or("a relay node needs FERRYX_RELAY_ACCOUNT_PUBLIC_KEY")?;
    base64::engine::general_purpose::STANDARD
        .decode(account_public_key)
        .ok()
        .and_then(|bytes| ed25519_dalek::VerifyingKey::try_from(bytes.as_slice()).ok())
        .ok_or("FERRYX_RELAY_ACCOUNT_PUBLIC_KEY is not a base64 Ed25519 public key")?;
    let token_file = PathBuf::from(required("FERRYX_RELAY_NODE_TOKEN_FILE")?);
    Ok(NodeSettings {
        control_origin,
        node_id,
        token: read_token_file("node", &token_file)?,
        audience,
    })
}

/// Serves the machines that control routes here. Opens no account store.
fn node_router(settings: NodeSettings) -> Result<axum::Router, String> {
    tracing::info!(
        node_id = %settings.node_id,
        control = %settings.control_origin,
        "ferryx-relay running as a data node"
    );
    let state = RelayState::new_data_node(settings.audience.clone());
    spawn_session_reaper(state.clone());
    let gateway = Arc::new(RemoteAccountGateway::new(settings)?);
    let (link, link_state) = (Arc::clone(&gateway), state.clone());
    tokio::spawn(async move {
        let reason = link.run(link_state).await;
        eprintln!("ferryx-relay: {reason}");
        std::process::exit(2);
    });
    Ok(relay_node_router(state, gateway))
}

fn parse_admin_options<F>(
    args: &[String],
    env: &F,
) -> Result<(Vec<String>, AdminCliOptions), String>
where
    F: Fn(&str) -> Option<String>,
{
    let port = match non_empty(env("FERRYX_RELAY_PORT")) {
        Some(raw) => raw
            .trim()
            .parse::<u16>()
            .map_err(|_| format!("invalid FERRYX_RELAY_PORT value: {raw:?}"))?,
        None => DEFAULT_HTTP_PORT,
    };
    let mut control_origin = non_empty(env("FERRYX_RELAY_CONTROL_ORIGIN"))
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
    let mut admin_token_file = non_empty(env("FERRYX_RELAY_ADMIN_TOKEN_FILE")).map(PathBuf::from);
    let mut positionals = Vec::new();

    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value_of = |flag: &str| -> Result<String, String> {
            args.next()
                .filter(|value| !value.trim().is_empty())
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match arg.as_str() {
            "--control-origin" => control_origin = value_of("--control-origin")?,
            "--admin-token-file" => {
                admin_token_file = Some(PathBuf::from(value_of("--admin-token-file")?))
            }
            flag if flag.starts_with('-') => return Err(format!("unrecognized argument: {flag}")),
            // A URL path cannot carry "." or "..", so they are refused here.
            "." | ".." => return Err(format!("invalid argument: {arg:?}")),
            value if value.trim().is_empty() => return Err("arguments must not be empty".into()),
            value => positionals.push(value.to_string()),
        }
    }

    // The control origin follows the node origin rule: https, or http on loopback only, so the
    // admin token never crosses a network in plaintext.
    let control_origin = validate_node_origin(&control_origin)
        .map_err(|err| format!("invalid control origin: {err}"))?;
    Ok((
        positionals,
        AdminCliOptions {
            control_origin,
            admin_token: non_empty(env("FERRYX_RELAY_ADMIN_TOKEN")),
            admin_token_file,
        },
    ))
}

fn parse_cli_action_with<F>(args: &[String], env: F) -> Result<RelayCliAction, String>
where
    F: Fn(&str) -> Option<String>,
{
    match args.first().map(String::as_str) {
        Some("bump-lease-epoch") => {
            if let Some(arg) = args.get(1) {
                return Err(format!("bump-lease-epoch: unrecognized argument: {arg}"));
            }
            Ok(RelayCliAction::BumpLeaseEpoch)
        }
        Some(group @ ("node" | "route")) => {
            let verb = args.get(1).ok_or(ADMIN_USAGE)?;
            let (positionals, options) = parse_admin_options(&args[2..], &env)?;
            let positionals: Vec<&str> = positionals.iter().map(String::as_str).collect();
            let command = match (group, verb.as_str(), positionals.as_slice()) {
                ("node", "add", [node_id, origin]) => AdminCommand::NodeAdd {
                    node_id: node_id.to_string(),
                    origin: origin.to_string(),
                },
                ("node", "list", []) => AdminCommand::NodeList,
                ("node", "drain", [node_id]) => AdminCommand::NodeDrain {
                    node_id: node_id.to_string(),
                    target: None,
                },
                ("node", "drain", [node_id, target]) => AdminCommand::NodeDrain {
                    node_id: node_id.to_string(),
                    target: Some(target.to_string()),
                },
                ("node", action @ ("activate" | "revoke"), [node_id]) => AdminCommand::NodeChange {
                    node_id: node_id.to_string(),
                    action: action.to_string(),
                },
                ("route", "assign", [machine_id, node_id]) => AdminCommand::RouteAssign {
                    machine_id: machine_id.to_string(),
                    node_id: node_id.to_string(),
                },
                ("route", "show", [machine_id]) => AdminCommand::RouteShow {
                    machine_id: machine_id.to_string(),
                },
                ("route", "list", []) => AdminCommand::RouteList,
                _ => return Err(ADMIN_USAGE.into()),
            };
            Ok(RelayCliAction::Admin(command, options))
        }
        _ => parse_args_with(args, env).map(RelayCliAction::Serve),
    }
}

/// `<home>/.ferryx`. There is deliberately no working-directory fallback: a relay
/// started without `HOME` (Windows leaves it unset) must fail fast rather than write
/// durable data wherever it happened to be launched from.
fn ferryx_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .or_else(|| std::env::var_os("LOCALAPPDATA"));
    #[cfg(not(windows))]
    let base = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    base.filter(|base| !base.is_empty())
        .map(|base| PathBuf::from(base).join(".ferryx"))
}

/// `<home>/.ferryx/account-data`, the directory holding persistent relay account
/// state and the mail spool.
fn default_account_data_dir() -> Option<PathBuf> {
    ferryx_home_dir().map(|dir| dir.join("account-data"))
}

fn optional_account_data_dir() -> Option<PathBuf> {
    match std::env::var_os("FERRYX_ACCOUNT_DATA_DIR") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => default_account_data_dir(),
    }
}

/// `FERRYX_ACCOUNT_DATA_DIR`, else [`default_account_data_dir`]; exits when neither resolves.
fn account_data_dir_or_exit() -> PathBuf {
    match optional_account_data_dir() {
        Some(dir) => dir,
        None => {
            eprintln!(
                "ferryx-relay: cannot resolve the account data directory; set \
                 FERRYX_ACCOUNT_DATA_DIR or HOME (USERPROFILE on Windows), otherwise \
                 persistent account data would be written relative to the working directory"
            );
            std::process::exit(2);
        }
    }
}

fn admin_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join(ADMIN_TOKEN_FILENAME)
}

/// Reads the `admin` or `node` token, as `kind` says, and refuses an empty one.
fn read_token_file(kind: &str, path: &Path) -> Result<String, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read {kind} token file {}: {err}", path.display()))?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        return Err(format!("{kind} token file {} is empty", path.display()));
    }
    Ok(trimmed)
}

/// The admin token from the environment or a token file, else the one in the data directory,
/// which is created (owner-readable only) on first start. A standby never writes one.
fn resolve_server_admin_auth(
    config: &RelayConfig,
    data_dir: &Path,
    standby: bool,
) -> Result<AdminAuth, String> {
    if let Some(token) = &config.admin_token {
        return AdminAuth::from_plaintext_token(token);
    }
    if let Some(path) = &config.admin_token_file {
        return AdminAuth::from_plaintext_token(&read_token_file("admin", path)?);
    }
    let path = admin_token_path(data_dir);
    if !path.exists() {
        if standby {
            return Ok(AdminAuth::unconfigured());
        }
        let _guard = lock_account_dir(data_dir)?;
        if !path.exists() {
            write_new_token_file(&path)?;
        }
    }
    AdminAuth::from_plaintext_token(&read_token_file("admin", &path)?)
}

/// Where mail signals go; `None` without APNs or FCM credentials.
fn mail_phones(
    signals: &Option<ferryx_relay::mail_push::MailSignals>,
) -> Option<Arc<dyn ferryx_relay::mail_watch::Phones>> {
    signals
        .clone()
        .map(|signals| Arc::new(signals) as Arc<dyn ferryx_relay::mail_watch::Phones>)
}

/// The admin API of this process: `route assign` asks the relay's live control channels, and
/// `node list` and the metrics show what it and its nodes serve.
fn relay_admin_state(
    account: &AccountState,
    auth: AdminAuth,
    relay: &RelayState,
    mail: Option<&ferryx_relay::mail_push::MailSignals>,
) -> Arc<AdminState> {
    let (probed, loaded) = (relay.clone(), relay.clone());
    let probe = Arc::new(move |machine_id: &str| probed.home_relay_status(machine_id));
    let mut state = AdminState::new(account, auth, probe)
        .with_load_probe(Arc::new(move |routes| loaded.node_loads(routes)));
    if let Some(mail) = mail.cloned() {
        state = state.with_extra_metrics(Arc::new(move || mail.metrics_text()));
    }
    Arc::new(state)
}

/// Writes through a rename, so a crash or a full disk never leaves an empty token file behind.
fn write_new_token_file(path: &Path) -> Result<(), String> {
    use std::io::Write as _;
    let partial = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(&partial)
        .and_then(|mut file| {
            writeln!(file, "{}", random_token())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&partial, path))
        .map_err(|err| format!("failed to write {}: {err}", path.display()))
}

/// The data-directory token is only ever sent to a loopback control origin.
fn resolve_cli_admin_token(
    options: &AdminCliOptions,
    data_dir: Option<&Path>,
) -> Result<String, String> {
    if let Some(token) = &options.admin_token {
        return Ok(token.clone());
    }
    if let Some(path) = &options.admin_token_file {
        return read_token_file("admin", path);
    }
    let loopback = reqwest::Url::parse(&options.control_origin)
        .is_ok_and(|url| url.host_str().is_some_and(is_loopback_host));
    if let Some(path) = data_dir.filter(|_| loopback).map(admin_token_path) {
        if path.exists() {
            return read_token_file("admin", &path);
        }
    }
    Err(
        "missing admin token: set FERRYX_RELAY_ADMIN_TOKEN, pass --admin-token-file, or run on \
         the control host with its account data directory"
            .into(),
    )
}

/// Sends one admin command to the running control process and returns its JSON answer.
async fn execute_admin_command(
    command: &AdminCommand,
    options: &AdminCliOptions,
    data_dir: Option<&Path>,
) -> Result<String, (String, String)> {
    let fail = |code: &str, message: String| (code.to_string(), message);
    let (method, path, body) = match command {
        AdminCommand::NodeAdd { node_id, origin } => (
            reqwest::Method::POST,
            vec!["nodes"],
            Some(serde_json::json!({ "nodeId": node_id, "origin": origin })),
        ),
        AdminCommand::NodeList => (reqwest::Method::GET, vec!["nodes"], None),
        AdminCommand::NodeDrain { node_id, target } => (
            reqwest::Method::POST,
            vec!["nodes", node_id, "drain"],
            target
                .as_ref()
                .map(|target| serde_json::json!({ "targetNodeId": target })),
        ),
        AdminCommand::NodeChange { node_id, action } => {
            (reqwest::Method::POST, vec!["nodes", node_id, action], None)
        }
        AdminCommand::RouteAssign {
            machine_id,
            node_id,
        } => (
            reqwest::Method::POST,
            vec!["routes", "assign"],
            Some(serde_json::json!({ "machineId": machine_id, "nodeId": node_id })),
        ),
        AdminCommand::RouteShow { machine_id } => {
            (reqwest::Method::GET, vec!["routes", machine_id], None)
        }
        AdminCommand::RouteList => (reqwest::Method::GET, vec!["routes"], None),
    };

    let token = resolve_cli_admin_token(options, data_dir)
        .map_err(|message| fail("ADMIN_TOKEN_MISSING", message))?;
    let mut url = reqwest::Url::parse(&options.control_origin)
        .map_err(|err| fail("INVALID_CONTROL_ORIGIN", err.to_string()))?;
    url.path_segments_mut()
        .map_err(|()| fail("INVALID_CONTROL_ORIGIN", "not a base URL".into()))?
        .clear()
        .extend(["internal", "admin", "v1"])
        .extend(path);

    let unreachable =
        |err: reqwest::Error| fail("CONTROL_UNREACHABLE", format!("request failed: {err}"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(unreachable)?;
    let mut request = client.request(method, url).bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.map_err(unreachable)?;
    let status = response.status();
    let text = response.text().await.map_err(unreachable)?;
    let answer = serde_json::from_str::<serde_json::Value>(&text);

    if !status.is_success() {
        let field = |name: &str| {
            answer
                .as_ref()
                .ok()
                .and_then(|value| value.get(name))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        return Err((
            field("code").unwrap_or_else(|| format!("HTTP_{}", status.as_u16())),
            field("message").unwrap_or_else(|| text.clone()),
        ));
    }
    answer
        .and_then(|value| serde_json::to_string_pretty(&value))
        .map_err(|err| fail("INVALID_ADMIN_RESPONSE", err.to_string()))
}

/// `ferryx-relay bump-lease-epoch`: one write transaction on the account store, then exit.
fn run_bump_lease_epoch() -> ! {
    let data_dir = account_data_dir_or_exit();
    match bump_supervisor_lease_epoch(&data_dir) {
        Ok(epoch) => {
            println!("ferryx-relay: supervisor lease epoch is now {epoch}");
            std::process::exit(0)
        }
        Err(err) => {
            eprintln!("ferryx-relay: bump-lease-epoch failed: {err}");
            std::process::exit(1)
        }
    }
}

/// Resolves the TLS configuration into an acceptor. Disk work (reading PEM files,
/// creating the ACME cache) runs on a blocking thread.
async fn prepare_tls(tls: TlsConfig) -> Result<Option<TlsAcceptorMode>, String> {
    match tls {
        TlsConfig::Off => Ok(None),
        TlsConfig::Manual { cert, key } => {
            let mode = relay_tls::start_static(cert, key).await?;
            eprintln!("ferryx-relay: tls: serving the operator-provided certificate");
            Ok(Some(mode))
        }
        TlsConfig::Acme {
            domains,
            contact,
            cache_dir,
            staging,
        } => {
            let cache_dir =
                match cache_dir.or_else(|| ferryx_home_dir().map(|d| d.join("relay-tls"))) {
                    Some(dir) => dir,
                    None => {
                        return Err("cannot resolve the TLS cache directory; set \
                                FERRYX_RELAY_TLS_CACHE_DIR or pass --tls-cache-dir"
                            .into())
                    }
                };
            let probe_dir = cache_dir.clone();
            ferryx_foundation::task::spawn_blocking(move || {
                relay_tls::prepare_cache_dir(&probe_dir)
            })
            .await
            .map_err(|err| format!("TLS setup task failed: {err}"))??;
            relay_tls::start_acme(AcmeSettings {
                domains,
                contact,
                cache_dir,
                staging,
            })
            .map(Some)
        }
    }
}

/// The account server and canonical relay. Exits when its account store cannot be served.
fn control_router(config: &RelayConfig) -> axum::Router {
    if config.machine_tokens.is_empty() {
        eprintln!(
            "ferryx-relay: no Machine Tokens configured; set FERRYX_RELAY_MACHINE_TOKENS \
             or pass --machine-token to make this relay private. Until then self-enrollment \
             is open: any daemon can register a new Ed25519 machine key"
        );
    }

    match config.deployment_mode {
        DeploymentMode::SelfHost => {
            tracing::info!(
                "ferryx-relay running in selfhost mode: billing disabled, all entitlement checks skipped"
            );
        }
        DeploymentMode::Commercial => {
            let missing = missing_lemon_squeezy_env_vars();
            if !missing.is_empty() {
                eprintln!(
                    "ferryx-relay: WARNING: commercial mode is running without complete Lemon Squeezy configuration; \
                     missing variables: {}. Billing routes and paid surfaces will fail closed with 503 BILLING_UNCONFIGURED",
                    missing.join(", ")
                );
            } else {
                tracing::info!(
                    "ferryx-relay running in commercial mode with Lemon Squeezy configured"
                );
            }
        }
    }

    let state = RelayState::new(config.machine_tokens.clone());
    spawn_session_reaper(state.clone());

    let origin = std::env::var("FERRYX_ACCOUNT_ORIGIN")
        .unwrap_or_else(|_| "https://relay.ferryx.dev".into());
    let relay_origin = std::env::var("FERRYX_ACCOUNT_RELAY_ORIGIN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| origin.clone());
    let data_dir = account_data_dir_or_exit();
    // Migrations are forward-only: an older relay must never run on a store a newer one
    // migrated (a rollback), so refuse to start before serving anything.
    if let Err(err) = ferryx_account::store::store_sqlite::check_schema_version(&data_dir) {
        eprintln!("ferryx-relay: {err}");
        std::process::exit(1);
    }
    let proxy_headers = match ferryx_account::machine_requests::ProxyHeaders::from_env() {
        Ok(proxy_headers) => proxy_headers,
        Err(err) => {
            eprintln!("ferryx-relay: {err}");
            std::process::exit(2);
        }
    };
    let mailer = ferryx_account::mailer::create_production_mailer(Some(data_dir.join("mail")));
    let account_state = Arc::new(
        AccountState::new(&data_dir, &origin, mailer)
            .with_relay_origin(relay_origin)
            .with_deployment_mode(config.deployment_mode)
            .with_proxy_headers(proxy_headers),
    );
    // Installs the registry's push sender; it stays unavailable without APNs or FCM credentials.
    let mail_signals = ferryx_relay::mail_push::install_from_env(&account_state);
    if let Some(signals) = mail_signals.as_ref() {
        state.set_push_alerts(Some(signals.push_service()));
    }
    let standby = account_state.is_read_only();
    let admin_auth = match resolve_server_admin_auth(config, &data_dir, standby) {
        Ok(auth) => auth,
        Err(err) => {
            eprintln!("ferryx-relay: {err}");
            std::process::exit(1);
        }
    };
    let admin_state = relay_admin_state(&account_state, admin_auth, &state, mail_signals.as_ref());

    let account_public_key = config.account_public_key.clone().or_else(|| {
        account_state
            .signing_key()
            .ok()
            .map(|k| base64::engine::general_purpose::STANDARD.encode(k.verifying_key().as_bytes()))
    });
    let mail_watch =
        ferryx_relay::mail_watch::MailWatch::from_env(account_state.clone(), mail_signals.clone());
    let router = relay_router_with_account(
        state.clone(),
        account_public_key,
        Some(account_state.clone()),
    )
    .merge(admin_router(admin_state))
    .merge(ferryx_relay::mail_watch::router(mail_watch.clone()))
    .merge(ferryx_relay::mail_webhooks::router(
        account_state.clone(),
        mail_signals.clone(),
    ))
    .merge(ferryx_relay::mail_hosts::router(
        ferryx_relay::mail_hosts::MailHosts {
            account: account_state.clone(),
            phones: mail_phones(&mail_signals),
        },
    ));

    // A warm standby's account store is a read-only replica; the write-side sweepers start
    // after a promotion, which removes the marker and restarts the unit.
    if standby {
        tracing::info!(
            "ferryx-relay running as a read-only warm standby: account writes are refused"
        );
    }
    if !standby {
        // Detached like the session reaper: it lives as long as the process.
        let _mail_alert_sweeper =
            ferryx_account::mail_alerts::spawn_expiry_sweeper(account_state.data_dir.clone());
        let _mail_watch_monitor = mail_watch.spawn_heartbeat_monitor();
        let _mail_schedule = mail_phones(&mail_signals).map(|phones| {
            ferryx_relay::mail_schedule::MailSchedule::new(
                account_state.clone(),
                phones,
                ferryx_account::store::now_secs(),
            )
            .spawn()
        });
        let _node_recovery = spawn_node_recovery(state.clone(), data_dir);
        // Self-host needs it too, for revoked machines and signed-out logins. The task is detached
        // on purpose: it must outlive this scope for the whole process, like the session reaper
        // above.
        let _suspension_sweeper = spawn_suspension_sweeper(state);
    }
    if matches!(config.deployment_mode, DeploymentMode::Commercial) && !standby {
        // The grace, suspension and recovery notices are clock-driven and must fire while the
        // entitlement state stays unchanged, so the commercial relay runs one notice sweeper
        // next to the suspension sweeper. Self-host never enables billing and starts none.
        let _notice_sweeper =
            ferryx_account::billing::notices::spawn_billing_notice_sweeper(account_state);
    }
    router
}

#[tokio::main]
async fn main() {
    // The relay terminates TLS itself and also talks to the account origin over TLS.
    ferryx_remote_core::install_crypto_provider();
    tracing_subscriber::fmt::init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = match parse_cli_action_with(&args, |name| std::env::var(name).ok()) {
        Ok(RelayCliAction::BumpLeaseEpoch) => run_bump_lease_epoch(),
        Ok(RelayCliAction::Admin(command, options)) => {
            let data_dir = optional_account_data_dir();
            match execute_admin_command(&command, &options, data_dir.as_deref()).await {
                Ok(out) => {
                    println!("{out}");
                    return;
                }
                Err((code, message)) => {
                    eprintln!("ferryx-relay: {code}: {message}");
                    std::process::exit(1);
                }
            }
        }
        Ok(RelayCliAction::Serve(config)) => config,
        Err(err) => {
            eprintln!("ferryx-relay: {err}");
            std::process::exit(2);
        }
    };

    // Integration tests opt in to stdin-EOF teardown so child relays exit immediately when the
    // test runner dies (even on SIGKILL/OOM where Drop guards cannot run), across all OSes.
    if std::env::var("FERRYX_RELAY_EXIT_ON_STDIN_EOF")
        .ok()
        .is_some_and(|value| parse_flag(&value))
    {
        std::thread::spawn(|| {
            use std::io::Read as _;
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => std::process::exit(0),
                    Ok(_) => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => std::process::exit(0),
                }
            }
        });
    }

    let router = match config.node.clone() {
        None => control_router(&config),
        Some(settings) => match node_router(settings) {
            Ok(router) => router,
            Err(err) => {
                eprintln!("ferryx-relay: {err}");
                std::process::exit(2);
            }
        },
    };

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], config.port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("ferryx-relay: failed to bind {addr}: {err}");
            std::process::exit(1);
        }
    };

    // Certificates are prepared only after the port is held, so ACME validation can reach it.
    let tls = match prepare_tls(config.tls).await {
        Ok(tls) => tls,
        Err(err) => {
            eprintln!("ferryx-relay: {err}");
            std::process::exit(2);
        }
    };
    if let Some(mode) = tls {
        tracing::info!("ferryx-relay listening on {addr} (HTTPS)");
        if let Err(err) = relay_tls::serve(listener, mode, router).await {
            eprintln!("ferryx-relay: server error: {err}");
            std::process::exit(1);
        }
        return;
    }

    tracing::info!("ferryx-relay listening on {addr}");
    // Nagle off for every accepted socket, as on the TLS path. Both paths share one HTTP server,
    // which bounds every request head (relay_tls::serve_http).
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    if let Err(err) = relay_tls::serve_http(listener, router).await {
        eprintln!("ferryx-relay: server error: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_account::relay_routes::MachineCapabilityStatus;
    use std::collections::HashMap;

    fn parse(args: &[&str], env: &[(&str, &str)]) -> Result<RelayConfig, String> {
        let mut vars: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        vars.entry("FERRYX_DEPLOYMENT_MODE".into())
            .or_insert_with(|| "selfhost".into());
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        parse_args_with(&args, |name| vars.get(name).cloned())
    }

    #[test]
    fn no_tls_flags_keep_plain_http_on_8787() {
        let config = parse(&[], &[]).unwrap();
        assert_eq!(config.tls, TlsConfig::Off);
        assert_eq!(config.port, 8787);
        assert_eq!(parse(&["--port", "9000"], &[]).unwrap().port, 9000);
    }

    #[test]
    fn an_invalid_relay_port_env_is_a_startup_error() {
        assert_eq!(
            parse(&[], &[("FERRYX_RELAY_PORT", " 8443 ")]).unwrap().port,
            8443
        );
        assert!(parse(&[], &[("FERRYX_RELAY_PORT", "https")])
            .err()
            .is_some_and(|error| error.contains("FERRYX_RELAY_PORT")));
        assert!(parse(&[], &[("FERRYX_RELAY_PORT", "70000")]).is_err());
        // An empty value is the same as unset.
        assert_eq!(parse(&[], &[("FERRYX_RELAY_PORT", "")]).unwrap().port, 8787);
    }

    #[test]
    fn tls_domain_enables_acme_and_defaults_port_to_443() {
        let config = parse(
            &[
                "--tls-domain",
                "relay.example.com, alt.example.com",
                "--tls-domain",
                "third.example.com",
                "--tls-contact",
                "ops@example.com",
                "--tls-cache-dir",
                "/srv/relay-tls",
                "--tls-staging",
            ],
            &[],
        )
        .unwrap();
        assert_eq!(config.port, 443);
        assert_eq!(
            config.tls,
            TlsConfig::Acme {
                domains: vec![
                    "relay.example.com".into(),
                    "alt.example.com".into(),
                    "third.example.com".into()
                ],
                contact: Some("ops@example.com".into()),
                cache_dir: Some(PathBuf::from("/srv/relay-tls")),
                staging: true,
            }
        );
    }

    #[test]
    fn tls_settings_are_read_from_the_environment() {
        let config = parse(
            &[],
            &[
                (
                    "FERRYX_RELAY_TLS_DOMAIN",
                    "relay.example.com,alt.example.com",
                ),
                ("FERRYX_RELAY_TLS_CONTACT", "ops@example.com"),
                ("FERRYX_RELAY_TLS_STAGING", "1"),
            ],
        )
        .unwrap();
        assert_eq!(config.port, 443);
        assert_eq!(
            config.tls,
            TlsConfig::Acme {
                domains: vec!["relay.example.com".into(), "alt.example.com".into()],
                contact: Some("ops@example.com".into()),
                cache_dir: None,
                staging: true,
            }
        );
        // An explicit port still wins over the TLS default.
        let config = parse(
            &["--port", "8443"],
            &[("FERRYX_RELAY_TLS_DOMAIN", "relay.example.com")],
        )
        .unwrap();
        assert_eq!(config.port, 8443);
        let config = parse(
            &[],
            &[
                ("FERRYX_RELAY_TLS_DOMAIN", "relay.example.com"),
                ("FERRYX_RELAY_PORT", "8443"),
            ],
        )
        .unwrap();
        assert_eq!(config.port, 8443);
        let config = parse(
            &[],
            &[
                ("FERRYX_RELAY_TLS_DOMAIN", "relay.example.com"),
                ("FERRYX_RELAY_TLS_STAGING", "0"),
            ],
        )
        .unwrap();
        assert!(matches!(config.tls, TlsConfig::Acme { staging: false, .. }));
    }

    #[test]
    fn manual_certificate_mode_uses_443() {
        let config = parse(
            &["--tls-cert", "/etc/cert.pem", "--tls-key", "/etc/key.pem"],
            &[],
        )
        .unwrap();
        assert_eq!(config.port, 443);
        assert_eq!(
            config.tls,
            TlsConfig::Manual {
                cert: PathBuf::from("/etc/cert.pem"),
                key: PathBuf::from("/etc/key.pem"),
            }
        );
    }

    #[test]
    fn inconsistent_tls_flags_are_rejected() {
        for args in [
            &["--tls-cert", "c.pem"][..],
            &["--tls-key", "k.pem"][..],
            &[
                "--tls-cert",
                "c.pem",
                "--tls-key",
                "k.pem",
                "--tls-domain",
                "a.example",
            ][..],
            &["--tls-staging"][..],
            &["--tls-contact", "ops@example.com"][..],
            &["--tls-domain"][..],
        ] {
            assert!(parse(args, &[]).is_err(), "{args:?} must be rejected");
        }
    }

    fn parse_cli(args: &[&str], env: &[(&str, &str)]) -> Result<RelayCliAction, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        parse_cli_action_with(&args, |name| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn node_and_route_cli_parser_handles_valid_and_malformed_inputs() {
        let action = parse_cli(
            &["node", "add", "node-1", "https://node-1.relay.ferryx.dev"],
            &[
                ("FERRYX_RELAY_PORT", "18787"),
                ("FERRYX_RELAY_ADMIN_TOKEN", "tok-123"),
            ],
        )
        .unwrap();
        assert!(!format!("{action:?}").contains("tok-123"));
        assert_eq!(
            action,
            RelayCliAction::Admin(
                AdminCommand::NodeAdd {
                    node_id: "node-1".into(),
                    origin: "https://node-1.relay.ferryx.dev".into(),
                },
                AdminCliOptions {
                    control_origin: "http://127.0.0.1:18787".into(),
                    admin_token: Some("tok-123".into()),
                    admin_token_file: None,
                },
            )
        );
        assert_eq!(
            parse_cli(
                &[
                    "route",
                    "assign",
                    "m1",
                    "node-1",
                    "--control-origin",
                    "https://relay.example.com",
                    "--admin-token-file",
                    "/run/token",
                ],
                &[],
            )
            .unwrap(),
            RelayCliAction::Admin(
                AdminCommand::RouteAssign {
                    machine_id: "m1".into(),
                    node_id: "node-1".into(),
                },
                AdminCliOptions {
                    control_origin: "https://relay.example.com".into(),
                    admin_token: None,
                    admin_token_file: Some(PathBuf::from("/run/token")),
                },
            )
        );

        for bad in [
            &["node"][..],
            &["node", "bogus"],
            &["node", "add"],
            &["node", "add", "node-1"],
            &["node", "add", "", "https://a.example"],
            &["node", "add", "node-1", "https://a.example", "extra"],
            &["node", "list", "extra"],
            &["node", "drain"],
            &["node", "drain", "node-1", "node-2", "extra"],
            &["node", "activate"],
            &["node", "activate", "node-1", "node-2"],
            &["node", "revoke", ".."],
            &["route"],
            &["route", "bogus"],
            &["route", "assign", "m1"],
            &["route", "assign", "m1", "node-1", "extra"],
            &["route", "show"],
            &["route", "show", ""],
            &["route", "show", "."],
            &["route", "list", "extra"],
            &["node", "list", "--unknown-flag"],
            &["node", "list", "--admin-token-file"],
            &["node", "list", "--control-origin", "http://public.example"],
            &[
                "node",
                "list",
                "--control-origin",
                "https://relay.example.com/path",
            ],
            &["bump-lease-epoch", "extra"],
        ] {
            assert!(parse_cli(bad, &[]).is_err(), "{bad:?} must fail");
        }
    }

    #[test]
    fn server_admin_token_is_created_once_private_and_never_on_a_standby() {
        let dir = tempfile::tempdir().unwrap();
        let config = parse(&[], &[]).unwrap();
        let path = admin_token_path(dir.path());

        resolve_server_admin_auth(&config, dir.path(), true).unwrap();
        assert!(!path.exists(), "a standby writes nothing");

        resolve_server_admin_auth(&config, dir.path(), false).unwrap();
        let token = read_token_file("admin", &path).unwrap();
        assert_eq!(token.len(), 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let auth = resolve_server_admin_auth(&config, dir.path(), false).unwrap();
        assert_eq!(read_token_file("admin", &path).unwrap(), token);
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        assert!(auth.verify(&headers).is_ok());
        assert!(AdminAuth::unconfigured().verify(&headers).is_err());
    }

    /// Every setting a node needs. Its token file is in `dir`.
    fn node_env(dir: &Path) -> Vec<(&'static str, String)> {
        let token_file = dir.join("node-token");
        std::fs::write(&token_file, "node-secret\n").unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let key = base64::engine::general_purpose::STANDARD.encode(key.verifying_key());
        vec![
            ("FERRYX_RELAY_ROLE", "node".into()),
            (
                "FERRYX_RELAY_CONTROL_ORIGIN",
                "https://relay.example.com".into(),
            ),
            ("FERRYX_RELAY_NODE_ID", "node-1".into()),
            (
                "FERRYX_RELAY_NODE_TOKEN_FILE",
                token_file.to_str().unwrap().into(),
            ),
            ("FERRYX_RELAY_AUDIENCE", "node-1.example.com".into()),
            ("FERRYX_RELAY_ACCOUNT_PUBLIC_KEY", key),
        ]
    }

    fn parse_node(args: &[&str], env: &[(&'static str, String)]) -> Result<RelayConfig, String> {
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        parse(args, &env)
    }

    #[test]
    fn a_node_starts_only_with_everything_it_needs() {
        let dir = tempfile::tempdir().unwrap();
        let env = node_env(dir.path());
        let config = parse_node(&[], &env).unwrap();
        let node = config.node.clone().expect("the node role");
        assert_eq!(node.token, "node-secret");
        assert_eq!(node.audience, "node-1.example.com");
        assert!(!format!("{config:?}{node:?}").contains("node-secret"));

        for (name, _) in &env[1..] {
            let without: Vec<_> = env.iter().filter(|(k, _)| k != name).cloned().collect();
            let Err(refusal) = parse_node(&[], &without) else {
                panic!("a node must not start without {name}");
            };
            assert!(refusal.contains(name), "{refusal}");
        }
        let refuse = |name: &'static str, values: &[&str]| {
            for value in values {
                let mut env = env.clone();
                env.iter_mut().find(|(k, _)| *k == name).unwrap().1 = value.to_string();
                assert!(parse_node(&[], &env).is_err(), "{name}={value:?}");
            }
        };
        refuse(
            "FERRYX_RELAY_AUDIENCE",
            &[
                "relay",
                "https://node-1.example.com",
                "node-1.example.com:443",
                "Node-1.example.com",
            ],
        );
        refuse("FERRYX_RELAY_NODE_ID", &["node-0", "Node 1"]);
        refuse(
            "FERRYX_RELAY_CONTROL_ORIGIN",
            &[
                "http://relay.example.com",
                "http://127.0.0.1:8787",
                "relay.example.com",
            ],
        );
        refuse(
            "FERRYX_RELAY_ACCOUNT_PUBLIC_KEY",
            &["not a key", "c2hvcnQ="],
        );
        refuse("FERRYX_RELAY_NODE_TOKEN_FILE", &["/nonexistent/node-token"]);
        refuse("FERRYX_RELAY_ROLE", &["worker"]);
        assert!(parse_node(&["--machine-token", "shared"], &env).is_err());
        assert!(parse_node(&["--tls-domain", "other.example.com"], &env).is_err());
        assert!(parse_node(&["--tls-domain", "node-1.example.com"], &env).is_ok());

        let token_file = dir.path().join("node-token");
        std::fs::write(&token_file, " \n").unwrap();
        let empty = parse_node(&[], &env).err().unwrap();
        std::fs::remove_file(&token_file).unwrap();
        let missing = parse_node(&[], &env).err().unwrap();
        for refusal in [empty, missing] {
            assert!(refusal.contains("node token file"), "{refusal}");
        }
    }

    #[test]
    fn the_role_defaults_to_the_account_server() {
        assert!(parse(&[], &[]).unwrap().node.is_none());
        for role in ["all", "control"] {
            assert!(parse(&["--role", role], &[]).unwrap().node.is_none());
        }
        assert!(parse(&["--role", "node"], &[]).is_err());
    }

    #[test]
    fn a_short_operator_admin_token_stops_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("operator-token");
        std::fs::write(&file, "short-secret\n").unwrap();
        let file = file.to_str().unwrap();
        for env in [
            ("FERRYX_RELAY_ADMIN_TOKEN", "short-secret"),
            ("FERRYX_RELAY_ADMIN_TOKEN_FILE", file),
        ] {
            let config = parse(&[], &[env]).unwrap();
            let Err(refusal) = resolve_server_admin_auth(&config, dir.path(), false) else {
                panic!("{} must refuse a short token", env.0);
            };
            assert!(refusal.contains("too short"), "{refusal}");
            assert!(!refusal.contains("short-secret"), "{refusal}");
        }
    }

    /// Runs one admin command against `origin`. No token is in the options: the CLI reads the
    /// control host's data directory.
    async fn run_admin_cli(
        origin: &str,
        data_dir: &Path,
        args: &[&str],
    ) -> Result<serde_json::Value, (String, String)> {
        let mut args = args.to_vec();
        args.extend(["--control-origin", origin]);
        let Ok(RelayCliAction::Admin(command, options)) = parse_cli(&args, &[]) else {
            panic!("{args:?} must parse as an admin command");
        };
        execute_admin_command(&command, &options, Some(data_dir))
            .await
            .map(|out| serde_json::from_str(&out).unwrap())
    }

    async fn serve_app(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (origin, server)
    }

    #[tokio::test]
    async fn the_running_relay_refuses_unsafe_nodes_and_unconnected_machines() {
        ferryx_remote_core::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let mailer = Arc::new(ferryx_account::mailer::FileMailer::with_dir(
            dir.path().join("mail"),
        ));
        let account = AccountState::new(dir.path(), "https://account.example.com", mailer)
            .with_relay_origin("https://relay.example.com");
        let config = parse(&[], &[]).unwrap();
        let auth = resolve_server_admin_auth(&config, dir.path(), false).unwrap();
        let relay = RelayState::new(vec![]);
        let (origin, server) = serve_app(admin_router(relay_admin_state(
            &account, auth, &relay, None,
        )))
        .await;
        let run = async |args: &[&str]| run_admin_cli(&origin, dir.path(), args).await;

        for unsafe_origin in ["https://relay.example.com.", "http://127.0.0.1:9001"] {
            let refused = run(&["node", "add", "node-1", unsafe_origin]).await;
            assert_eq!(refused.unwrap_err().0, "INVALID_NODE_ORIGIN");
        }
        run(&["node", "add", "node-1", "https://node-1.example.com"])
            .await
            .expect("node add");
        let refused = run(&["route", "assign", "mistyped", "node-1"]).await;
        assert_eq!(refused.unwrap_err().0, "MACHINE_OFFLINE");
        let routes = run(&["route", "list"]).await.unwrap();
        assert_eq!(routes["routes"], serde_json::json!([]));
        run(&["route", "assign", "mistyped", "node-0"])
            .await
            .expect("control itself needs no capability");
        let listed = run(&["node", "list"]).await.unwrap();
        let control = &listed["nodes"][0];
        assert_eq!(control["nodeId"], "node-0");
        assert_eq!(control["machines"], 0, "the running relay was asked");

        server.abort();
    }

    #[tokio::test]
    async fn mounted_admin_router_handles_cli_happy_and_refusal_flows() {
        ferryx_remote_core::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let mailer = Arc::new(ferryx_account::mailer::FileMailer::with_dir(
            dir.path().join("mail"),
        ));
        let account_state = Arc::new(AccountState::new(
            dir.path(),
            "http://127.0.0.1:8787",
            mailer,
        ));
        let config = parse(&[], &[]).unwrap();
        let auth = resolve_server_admin_auth(&config, dir.path(), false).unwrap();
        // No daemon connects in this test, so the machine the flow assigns is declared capable.
        let probe = Arc::new(|machine_id: &str| match machine_id {
            "m1" => MachineCapabilityStatus::Supported,
            _ => MachineCapabilityStatus::Offline,
        });
        let admin_state = Arc::new(AdminState::new(&account_state, auth, probe));
        let app = relay_router_with_account(RelayState::new(vec![]), None, Some(account_state))
            .merge(admin_router(admin_state));

        let (origin, server) = serve_app(app).await;
        let run = async |args: &[&str]| run_admin_cli(&origin, dir.path(), args).await;

        let added = run(&["node", "add", "node-1", "https://node-1.example.com"])
            .await
            .expect("node add");
        assert_eq!(added["node"]["nodeId"], "node-1");
        assert_eq!(added["token"].as_str().unwrap().len(), 64);
        let listed = run(&["node", "list"]).await.unwrap();
        assert_eq!(listed["nodes"][1]["nodeId"], "node-1");
        assert!(listed["nodes"][1].get("token").is_none());

        let assigned = run(&["route", "assign", "m1", "node-1"]).await.unwrap();
        assert_eq!(assigned["route"]["routeEpoch"], 1);

        let assign = &["route", "assign", "m1", "node-1"];
        let unknown = run(&["route", "assign", "m1", "missing-node"]).await;
        assert_eq!(unknown.unwrap_err().0, "NODE_UNKNOWN");
        let drained = run(&["node", "drain", "node-1"]).await.unwrap();
        assert_eq!(drained["node"]["drain"]["targetNodeId"], "node-0");
        assert_eq!(run(assign).await.unwrap_err().0, "NODE_DRAINING");
        run(&["node", "add", "node-2", "https://node-2.example.com"])
            .await
            .expect("node add");
        let drained = run(&["node", "drain", "node-1", "node-2"]).await.unwrap();
        assert_eq!(drained["node"]["drain"]["targetNodeId"], "node-2");
        let refused = run(&["node", "drain", "node-2", "node-1"]).await;
        assert_eq!(refused.unwrap_err().0, "NODE_DRAINING");
        run(&["node", "revoke", "node-1"]).await.unwrap();
        assert_eq!(run(assign).await.unwrap_err().0, "NODE_REVOKED");

        let shown = run(&["route", "show", "m1"]).await.unwrap();
        assert_eq!(shown["route"]["routeEpoch"], 1);
        let unrouted = run(&["route", "show", "m2"]).await.unwrap();
        assert_eq!(unrouted["route"]["nodeId"], "node-0");

        server.abort();
    }
}
