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
//! HTTPS (optional; without these flags the relay serves plain HTTP exactly as before):
//!
//! - `--tls-domain <name>` / `FERRYX_RELAY_TLS_DOMAIN` (repeatable, comma-separated): obtain
//!   and renew Let's Encrypt certificates over TLS-ALPN-01 on the listening port.
//! - `--tls-contact <email>` / `FERRYX_RELAY_TLS_CONTACT`: ACME account contact.
//! - `--tls-cache-dir <path>` / `FERRYX_RELAY_TLS_CACHE_DIR`: persisted ACME account key and
//!   certificates (default `<home>/.ferryx/relay-tls`).
//! - `--tls-staging` / `FERRYX_RELAY_TLS_STAGING=1`: use the Let's Encrypt staging directory.
//! - `--tls-cert <pem> --tls-key <pem>` / `FERRYX_RELAY_TLS_CERT`, `FERRYX_RELAY_TLS_KEY`:
//!   serve an operator-provided certificate instead of ACME.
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
use ferryx_lib::account::origin::{
    deployment_mode_with, missing_lemon_squeezy_env_vars, DeploymentMode,
};
use ferryx_lib::remote::relay_server::{
    bump_supervisor_lease_epoch, relay_router_with_account, spawn_session_reaper,
    spawn_suspension_sweeper, RelayState,
};
use ferryx_lib::remote::relay_tls::{self, AcmeSettings, TlsAcceptorMode};
use std::path::PathBuf;
use std::sync::Arc;

const DEFAULT_HTTP_PORT: u16 = 8787;
const DEFAULT_TLS_PORT: u16 = 443;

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

struct RelayConfig {
    port: u16,
    machine_tokens: Vec<String>,
    account_public_key: Option<String>,
    deployment_mode: DeploymentMode,
    tls: TlsConfig,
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

fn parse_args(args: &[String]) -> Result<RelayConfig, String> {
    parse_args_with(args, |name| std::env::var(name).ok())
}

/// `env` looks up environment variables, so tests can supply them without touching the
/// process environment.
fn parse_args_with(
    args: &[String],
    env: impl Fn(&str) -> Option<String>,
) -> Result<RelayConfig, String> {
    let deployment_mode = deployment_mode_with(&env)
        .map_err(|err| format!("configuration error: {}", err.message))?;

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

    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value_of = |flag: &str| -> Result<String, String> {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match arg.as_str() {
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

    Ok(RelayConfig {
        port: port.unwrap_or(default_port),
        machine_tokens,
        account_public_key,
        deployment_mode,
        tls,
    })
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

/// `FERRYX_ACCOUNT_DATA_DIR`, else [`default_account_data_dir`]; exits when neither resolves.
fn account_data_dir_or_exit() -> PathBuf {
    match std::env::var_os("FERRYX_ACCOUNT_DATA_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => match default_account_data_dir() {
            Some(dir) => dir,
            None => {
                eprintln!(
                    "ferryx-relay: cannot resolve the account data directory; set \
                     FERRYX_ACCOUNT_DATA_DIR or HOME (USERPROFILE on Windows), otherwise \
                     persistent account data would be written relative to the working directory"
                );
                std::process::exit(2);
            }
        },
    }
}

/// `ferryx-relay bump-lease-epoch`: one write transaction on the account store, then exit.
fn run_bump_lease_epoch(extra_args: &[String]) -> ! {
    if let Some(arg) = extra_args.first() {
        eprintln!("ferryx-relay: bump-lease-epoch: unrecognized argument: {arg}");
        std::process::exit(2);
    }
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
            let config = ferryx_foundation::task::spawn_blocking(move || {
                relay_tls::load_static_server_config(&cert, &key)
            })
            .await
            .map_err(|err| format!("TLS setup task failed: {err}"))??;
            eprintln!("ferryx-relay: tls: serving the operator-provided certificate");
            Ok(Some(TlsAcceptorMode::Static(config)))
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

#[tokio::main]
async fn main() {
    // The relay terminates TLS itself and also talks to the account origin over TLS.
    ferryx_lib::install_crypto_provider();
    tracing_subscriber::fmt::init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("bump-lease-epoch") {
        run_bump_lease_epoch(&args[1..]);
    }
    let config = match parse_args(&args) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("ferryx-relay: {err}");
            std::process::exit(2);
        }
    };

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

    let state = RelayState::new(config.machine_tokens);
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
    if let Err(err) = ferryx_lib::account::store::store_sqlite::check_schema_version(&data_dir) {
        eprintln!("ferryx-relay: {err}");
        std::process::exit(1);
    }
    let proxy_headers = match ferryx_lib::account::machine_requests::ProxyHeaders::from_env() {
        Ok(proxy_headers) => proxy_headers,
        Err(err) => {
            eprintln!("ferryx-relay: {err}");
            std::process::exit(2);
        }
    };
    let mailer = ferryx_lib::account::mailer::create_production_mailer(Some(data_dir.join("mail")));
    let account_state = Arc::new(
        ferryx_lib::account::service::AccountState::new(&data_dir, &origin, mailer)
            .with_relay_origin(relay_origin)
            .with_deployment_mode(config.deployment_mode)
            .with_proxy_headers(proxy_headers),
    );

    let account_public_key = config.account_public_key.or_else(|| {
        account_state
            .signing_key()
            .ok()
            .map(|k| base64::engine::general_purpose::STANDARD.encode(k.verifying_key().as_bytes()))
    });
    let router = relay_router_with_account(
        state.clone(),
        account_public_key,
        Some(account_state.clone()),
    );

    // A warm standby's account store is a read-only replica; the write-side sweepers start
    // after a promotion, which removes the marker and restarts the unit.
    let standby = account_state.is_read_only();
    if standby {
        tracing::info!(
            "ferryx-relay running as a read-only warm standby: account writes are refused"
        );
    }
    if matches!(config.deployment_mode, DeploymentMode::Commercial) && !standby {
        // Only a commercial relay enforces suspension. The task is detached on purpose: it
        // must outlive this scope for the whole process, like the session reaper above.
        let _suspension_sweeper = spawn_suspension_sweeper(state);

        // The grace, suspension and recovery notices are clock-driven and must fire while the
        // entitlement state stays unchanged, so the commercial relay runs one notice sweeper
        // next to the suspension sweeper. Self-host never enables billing and starts neither.
        let _notice_sweeper =
            ferryx_lib::account::billing::notices::spawn_billing_notice_sweeper(account_state);
    }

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
}
