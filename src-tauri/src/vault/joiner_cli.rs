//! `ferryx-cli vault join` — the joining device's side of the SAS ceremony.
//!
//! Two verbs, because the ceremony has two halves and the human comparison sits between them:
//!
//! * `join begin --host <url> --token-stdin --name <name>` derives this device's code from its
//!   own broker identity and the host's public keys, prints it, and parks the join under
//!   `FERRYX_VAULT_HOME` so `join confirm` can finish later.
//! * `join confirm --code <digits> --token-stdin` compares what the user read on the host screen
//!   against the parked derivation, then pulls the host's items and pushes this device's own.
//!
//! The code is never accepted from the host: `begin` prints only what it derived, and `confirm`
//! re-derives from the parked request. A host that answered with a code fails at parse time.
//!
//! The machine bearer is required on both commands and is never written to disk. Only public keys,
//! the nonce and the derived code are parked. The bearer never travels in argv, which other local
//! users can read through `ps` or `/proc/<pid>/cmdline`: it is read as one line from stdin
//! (`--token-stdin`, or implicitly when stdin is not a terminal) or from `FERRYX_VAULT_JOIN_TOKEN`.
//! A plain `--token <bearer>` is refused with exit 2. The env var is removed from this process
//! before any work starts, so no child process inherits it.

use std::io::{self, BufRead, IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use keyferryx_core::identity::{load_for_broker, Identity};
use keyferryx_core::service::{device_id, identity_store};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::joiner::{
    begin_join, complete_join, reconcile_pending_join_recovery, HttpJoinTransport,
    HttpSyncTransport, JoinError, JoinOutcome, MAX_JOIN_NAME_LEN,
};
use super::vault_home;

const JOIN_HELP: &str = "\
ferryx-cli vault join — enroll this device with a vault host

Usage:
  ferryx-cli vault join begin --host <base-url> --token-stdin [--name <name>]
  ferryx-cli vault join confirm --code <XXX-XXX> --token-stdin
  ferryx-cli vault join status
  ferryx-cli vault join cancel

The machine bearer is never accepted in argv (`--token <bearer>` is refused). Supply it as one
line on stdin with `--token-stdin` (stdin that is not a terminal is read the same way), or in the
FERRYX_VAULT_JOIN_TOKEN environment variable. For example:
  printf '%s\\n' \"$BEARER\" | ferryx-cli vault join begin --host <base-url> --token-stdin

`begin` prints the six-digit code this device derived. Compare it with the code shown on the
host, then run `confirm` with the digits you read there. The host is never asked for the code.
";

/// Environment variable that may carry the machine bearer instead of stdin.
const TOKEN_ENV: &str = "FERRYX_VAULT_JOIN_TOKEN";

/// Join state parked between `begin` and `confirm`: public keys, the nonce and the derived code.
/// The machine bearer is deliberately absent, so this file holds no credential.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ParkedJoin {
    pub host_endpoint: String,
    pub join: super::device_sync::VaultDeviceJoinV1,
    pub host_pubkeys: super::device_sync::DevicePubkeys,
    pub sas_code: String,
}

fn state_path(home: &Path) -> PathBuf {
    home.join("join-pending.json")
}

pub(crate) fn park_join(
    home: &Path,
    host_endpoint: &str,
    join: &super::device_sync::VaultDeviceJoinV1,
    host_pubkeys: &super::device_sync::DevicePubkeys,
    sas_code: &str,
) -> Result<(), JoinError> {
    let parked = ParkedJoin {
        host_endpoint: host_endpoint.to_owned(),
        join: join.clone(),
        host_pubkeys: host_pubkeys.clone(),
        sas_code: sas_code.to_owned(),
    };
    write_parked(home, &parked).map_err(|_| JoinError::Transport)
}

pub(crate) fn read_parked(home: &Path) -> Result<Option<ParkedJoin>, JoinError> {
    read_parked_file(home).map_err(|_| JoinError::Transport)
}

pub(crate) fn pending_join_json(home: &Path) -> Result<serde_json::Value, JoinError> {
    let Some(parked) = read_parked(home)? else {
        return Ok(serde_json::Value::Null);
    };
    Ok(serde_json::json!({
        "deviceId": parked.join.device_id,
        "name": parked.join.name,
        "sasCode": parked.sas_code,
    }))
}

pub(crate) fn clear_join(home: &Path) -> Result<(), JoinError> {
    match std::fs::remove_file(state_path(home)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(JoinError::Transport),
    }
}

pub fn run_join_cli(args: &[String]) -> ExitCode {
    // Take the bearer out of the environment before anything else runs, so no child process this
    // command might start can inherit it. It is consumed even by verbs that do not need it.
    let env_token = std::env::var(TOKEN_ENV).ok().map(Zeroizing::new);
    std::env::remove_var(TOKEN_ENV);
    let Some(verb) = args.first().map(String::as_str) else {
        eprintln!("{JOIN_HELP}");
        return ExitCode::from(2);
    };
    if matches!(verb, "--help" | "-h" | "help") {
        println!("{JOIN_HELP}");
        return ExitCode::SUCCESS;
    }
    let bearer = if matches!(verb, "begin" | "confirm") {
        let stdin = io::stdin();
        let stdin_is_tty = stdin.is_terminal();
        match resolve_bearer(&args[1..], env_token, stdin_is_tty, &mut stdin.lock()) {
            Ok(bearer) => Some(bearer),
            Err(message) => {
                eprintln!("ferryx-cli vault join {verb}: {message}\n\n{JOIN_HELP}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("ferryx-cli vault join: runtime init failed: {error}");
            return ExitCode::from(4);
        }
    };
    let home = vault_home();
    match (verb, bearer) {
        ("begin", Some(bearer)) => runtime.block_on(run_begin(&args[1..], &home, &bearer)),
        ("confirm", Some(bearer)) => runtime.block_on(run_confirm(&args[1..], &home, &bearer)),
        ("status", _) => run_status(&home),
        ("cancel", _) => run_cancel(&home),
        (other, _) => {
            eprintln!("ferryx-cli vault join: unknown subcommand `{other}`\n\n{JOIN_HELP}");
            ExitCode::from(2)
        }
    }
}

/// Resolves the machine bearer without ever taking it from argv.
///
/// Order: a plain `--token` is refused outright; `--token-stdin` reads one line from `stdin`;
/// otherwise the env value is used; otherwise stdin is read when it is not a terminal. With none
/// of these there is no source: this binary has no echo-off prompt dependency, so the caller must
/// pipe the bearer or set the env var.
fn resolve_bearer(
    args: &[String],
    env_token: Option<Zeroizing<String>>,
    stdin_is_tty: bool,
    stdin: &mut dyn BufRead,
) -> Result<Zeroizing<String>, String> {
    if args
        .iter()
        .any(|arg| arg == "--token" || arg.starts_with("--token="))
    {
        return Err(format!(
            "--token is not accepted because argv is visible to other local users; \
             pass the bearer with --token-stdin or the {TOKEN_ENV} environment variable"
        ));
    }
    let explicit_stdin = args.iter().any(|arg| arg == "--token-stdin");
    let bearer = if explicit_stdin {
        read_token_line(stdin)?
    } else if let Some(token) = env_token {
        token
    } else if !stdin_is_tty {
        read_token_line(stdin)?
    } else {
        return Err(format!(
            "the machine bearer is required; pipe it with --token-stdin or set {TOKEN_ENV}"
        ));
    };
    if bearer.trim().is_empty() {
        return Err("the machine bearer is empty".to_owned());
    }
    Ok(bearer)
}

/// Reads exactly one line and strips its trailing `\n` / `\r\n`. The buffer is zeroized on drop.
fn read_token_line(stdin: &mut dyn BufRead) -> Result<Zeroizing<String>, String> {
    let mut line = Zeroizing::new(String::with_capacity(256));
    stdin
        .read_line(&mut line)
        .map_err(|error| format!("could not read the bearer from stdin: {error}"))?;
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    Ok(line)
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let prefix = format!("--{name}=");
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if let Some(value) = arg.strip_prefix(&prefix) {
            return Some(value);
        }
        if arg == format!("--{name}") {
            return args.get(index + 1).map(String::as_str);
        }
        index += 1;
    }
    None
}

fn normalize_host_base(raw: &str) -> Result<String, JoinError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let base = trimmed
        .strip_suffix("/api/v1/vault/join")
        .or_else(|| trimmed.strip_suffix("/api/v1/vault/sync/snapshot"))
        .or_else(|| trimmed.strip_suffix("/api/v1/vault/sync/apply"))
        .or_else(|| trimmed.strip_suffix("/api/v1/vault"))
        .unwrap_or(trimmed);
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        return Err(JoinError::InvalidRecord);
    }
    Ok(base.to_owned())
}

fn join_endpoint(base: &str) -> String {
    format!("{}/api/v1/vault/join", base.trim_end_matches('/'))
}

fn vault_api_base(base: &str) -> String {
    format!("{}/api/v1/vault", base.trim_end_matches('/'))
}

async fn run_begin(args: &[String], home: &Path, bearer: &str) -> ExitCode {
    let Some(host) = flag(args, "host") else {
        eprintln!("ferryx-cli vault join begin: --host is required\n\n{JOIN_HELP}");
        return ExitCode::from(2);
    };
    let host_base = match normalize_host_base(host) {
        Ok(base) => base,
        Err(error) => return join_failure(error),
    };
    let name = flag(args, "name").unwrap_or("joining device");
    if name.trim().is_empty() || name.chars().count() > MAX_JOIN_NAME_LEN {
        eprintln!("ferryx-cli vault join begin: --name must be 1..={MAX_JOIN_NAME_LEN} characters");
        return ExitCode::from(2);
    }
    let identity = match load_identity(home) {
        Ok(identity) => identity,
        Err(code) => return code,
    };
    let transport = match HttpJoinTransport::new(join_endpoint(&host_base), bearer) {
        Ok(transport) => transport,
        Err(error) => return join_failure(error),
    };
    match begin_join(&identity, name, &transport).await {
        Ok((join, reply, sas_code)) => {
            if let Err(error) = park_join(home, &host_base, &join, &reply.host_pubkeys, &sas_code) {
                eprintln!("ferryx-cli vault join begin: {}", error.code());
                return ExitCode::from(4);
            }
            println!("{sas_code}");
            eprintln!(
                "Compare this code with the one shown on the host, then run:\n  \
                 ferryx-cli vault join confirm --code <the digits you read on the host> --token-stdin\n\
                 with the machine bearer on stdin (or in {TOKEN_ENV})"
            );
            ExitCode::SUCCESS
        }
        Err(error) => join_failure(error),
    }
}

async fn run_confirm(args: &[String], home: &Path, bearer: &str) -> ExitCode {
    let Some(code) = flag(args, "code") else {
        eprintln!("ferryx-cli vault join confirm: --code is required\n\n{JOIN_HELP}");
        return ExitCode::from(2);
    };
    let parked = match read_parked(home) {
        Ok(Some(parked)) => parked,
        Ok(None) => {
            eprintln!("ferryx-cli vault join confirm: no pending join; run `join begin` first");
            return ExitCode::from(2);
        }
        Err(error) => {
            eprintln!("ferryx-cli vault join confirm: {}", error.code());
            return ExitCode::from(4);
        }
    };
    let identity = match load_identity(home) {
        Ok(identity) => std::sync::Arc::new(identity),
        Err(code) => return code,
    };
    let host_base = match normalize_host_base(&parked.host_endpoint) {
        Ok(base) => base,
        Err(error) => return join_failure(error),
    };
    let transport = match HttpSyncTransport::new(vault_api_base(&host_base), bearer) {
        Ok(transport) => transport,
        Err(error) => return join_failure(error),
    };
    // Safe startup/retry recovery: if a previous confirm crashed after journaling, replay the
    // durable recovery record before attempting a new complete_join. This is idempotent and
    // identity-safe; it does not revoke unrelated same-key devices.
    if let Err(error) =
        reconcile_pending_join_recovery(home, &identity, &parked.host_pubkeys, &transport).await
    {
        return join_failure(error);
    }
    match complete_join(
        home,
        &identity,
        &parked.join,
        &parked.host_pubkeys,
        code,
        &transport,
    )
    .await
    {
        Ok(outcome) => {
            let _ = clear_join(home);
            print_outcome(&outcome);
            ExitCode::SUCCESS
        }
        Err(error) => join_failure(error),
    }
}

fn run_status(home: &Path) -> ExitCode {
    match read_parked(home) {
        Ok(Some(parked)) => {
            println!(
                "pending join for {} ({})",
                parked.join.name, parked.join.device_id
            );
            println!("this device's code: {}", parked.sas_code);
            ExitCode::SUCCESS
        }
        Ok(None) => {
            println!("no pending join");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("ferryx-cli vault join status: {}", error.code());
            ExitCode::from(4)
        }
    }
}

fn run_cancel(home: &Path) -> ExitCode {
    match clear_join(home) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ferryx-cli vault join cancel: {}", error.code());
            ExitCode::from(4)
        }
    }
}

fn load_identity(home: &Path) -> Result<Identity, ExitCode> {
    let store = identity_store(home).map_err(|error| {
        eprintln!("ferryx-cli vault join: keystore unavailable: {error}");
        ExitCode::from(4)
    })?;
    let device = device_id(home).map_err(|error| {
        eprintln!("ferryx-cli vault join: device id unavailable: {error}");
        ExitCode::from(4)
    })?;
    load_for_broker(store.as_ref(), device).map_err(|error| {
        eprintln!("ferryx-cli vault join: identity unavailable: {error}");
        ExitCode::from(4)
    })
}

fn write_parked(home: &Path, parked: &ParkedJoin) -> io::Result<()> {
    std::fs::create_dir_all(home)?;
    let bytes = serde_json::to_vec_pretty(parked).map_err(io::Error::other)?;
    let path = state_path(home);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(&bytes)
}

fn read_parked_file(home: &Path) -> io::Result<Option<ParkedJoin>> {
    let path = state_path(home);
    let mut text = String::new();
    match std::fs::File::open(&path) {
        Ok(mut file) => {
            file.read_to_string(&mut text)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn print_outcome(outcome: &JoinOutcome) {
    println!("enrolled: {}", outcome.host_device_id);
    println!("pulled {} item(s) from the host", outcome.pulled_items);
    println!("pushed {} batch(es) to the host", outcome.pushed_batches);
}

fn join_failure(error: JoinError) -> ExitCode {
    eprintln!("ferryx-cli vault join: {}: {error:?}", error.code());
    match error {
        JoinError::SasNotConfirmed | JoinError::SasMismatch => ExitCode::from(3),
        JoinError::Transport => ExitCode::from(5),
        _ => ExitCode::from(4),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::device_sync::{compute_sas_code, DevicePubkeys, VaultDeviceJoinV1};
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use keyferryx_core::identity::{load_for_broker, DeviceId, MemoryStore};

    fn identity() -> Identity {
        load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("identity")
    }

    fn parked_with(host: &Identity, nonce: u8) -> (ParkedJoin, VaultDeviceJoinV1) {
        let joiner = identity();
        let pubkeys = DevicePubkeys::from_identity(&joiner);
        let join = VaultDeviceJoinV1 {
            device_id: joiner.device_id().to_string(),
            x25519_recipient: pubkeys.x25519_recipient,
            ed25519_pub_b64: pubkeys.ed25519_pub_b64,
            name: "laptop".to_owned(),
            session_nonce_b64: BASE64.encode([nonce; 32]),
        };
        let host_pubkeys = DevicePubkeys::from_identity(host);
        let sas_code = compute_sas_code(
            &join.pubkeys(),
            &host_pubkeys,
            &BASE64.decode(&join.session_nonce_b64).unwrap(),
        )
        .unwrap();
        let parked = ParkedJoin {
            host_endpoint: "https://host.invalid".to_owned(),
            join: join.clone(),
            host_pubkeys,
            sas_code,
        };
        (parked, join)
    }

    #[test]
    fn status_reports_nothing_before_a_join_is_parked() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            pending_join_json(home.path()).unwrap(),
            serde_json::Value::Null
        );
        assert!(read_parked(home.path()).unwrap().is_none());
    }

    #[test]
    fn a_parked_join_round_trips_and_reports_this_devices_code() {
        let home = tempfile::tempdir().unwrap();
        let host = identity();
        let (parked, _join) = parked_with(&host, 4);
        park_join(
            home.path(),
            &parked.host_endpoint,
            &parked.join,
            &parked.host_pubkeys,
            &parked.sas_code,
        )
        .unwrap();

        let status = pending_join_json(home.path()).unwrap();
        assert_eq!(status["sasCode"], parked.sas_code.as_str());
        assert_eq!(status["name"], "laptop");
        assert_eq!(status["deviceId"], parked.join.device_id.as_str());

        let read = read_parked(home.path()).unwrap().unwrap();
        assert_eq!(read.sas_code, parked.sas_code);
        assert_eq!(read.host_pubkeys, parked.host_pubkeys);
    }

    #[test]
    fn cancel_clears_the_parked_join_and_is_idempotent() {
        let home = tempfile::tempdir().unwrap();
        let host = identity();
        let (parked, _join) = parked_with(&host, 6);
        park_join(
            home.path(),
            &parked.host_endpoint,
            &parked.join,
            &parked.host_pubkeys,
            &parked.sas_code,
        )
        .unwrap();

        clear_join(home.path()).unwrap();
        assert!(read_parked(home.path()).unwrap().is_none());
        clear_join(home.path()).unwrap();
    }

    #[test]
    fn the_parked_file_is_owner_only_and_carries_no_secret() {
        let home = tempfile::tempdir().unwrap();
        let host = identity();
        let (parked, _join) = parked_with(&host, 8);
        park_join(
            home.path(),
            &parked.host_endpoint,
            &parked.join,
            &parked.host_pubkeys,
            &parked.sas_code,
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(state_path(home.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let text = std::fs::read_to_string(state_path(home.path())).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(
            value.get("sasCode").is_some(),
            "the derived code is displayed"
        );
        assert!(
            value.get("sessionNonceB64").is_none(),
            "nonce lives inside join"
        );
        assert!(!text.contains("private"), "{text}");
    }

    #[test]
    fn confirming_with_an_empty_code_is_a_refusal_not_a_join() {
        let home = tempfile::tempdir().unwrap();
        let host = identity();
        let (parked, join) = parked_with(&host, 10);
        let result = crate::vault::joiner::confirm_join(&join, &parked.host_pubkeys, "  ");
        assert_eq!(result, Err(JoinError::SasNotConfirmed));
        assert!(
            read_parked(home.path()).unwrap().is_none(),
            "nothing was written"
        );
    }

    #[test]
    fn host_normalization_accepts_root_join_and_vault_forms() {
        let cases = [
            "http://127.0.0.1:8787",
            "http://127.0.0.1:8787/",
            "http://127.0.0.1:8787/api/v1/vault",
            "http://127.0.0.1:8787/api/v1/vault/",
            "http://127.0.0.1:8787/api/v1/vault/join",
            "http://127.0.0.1:8787/api/v1/vault/sync/snapshot",
            "http://127.0.0.1:8787/api/v1/vault/sync/apply",
        ];
        for raw in cases {
            let base = normalize_host_base(raw).expect(raw);
            assert_eq!(base, "http://127.0.0.1:8787");
            assert_eq!(
                join_endpoint(&base),
                "http://127.0.0.1:8787/api/v1/vault/join"
            );
            assert_eq!(vault_api_base(&base), "http://127.0.0.1:8787/api/v1/vault");
        }
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn a_plain_token_flag_is_refused_and_names_the_replacements() {
        for args in [
            argv(&["--host", "http://h", "--token", "secret"]),
            argv(&["--code", "123-456", "--token=secret"]),
        ] {
            let mut stdin: &[u8] = b"from-stdin\n";
            let env = Some(Zeroizing::new("from-env".to_owned()));
            let error = resolve_bearer(&args, env, false, &mut stdin).unwrap_err();
            assert!(error.contains("--token-stdin"), "{error}");
            assert!(error.contains(TOKEN_ENV), "{error}");
            assert!(!error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn token_stdin_reads_one_line_and_trims_the_newline() {
        let args = argv(&["--code", "123-456", "--token-stdin"]);
        let mut stdin: &[u8] = b"bearer-value\r\nsecond line\n";
        let env = Some(Zeroizing::new("from-env".to_owned()));
        let bearer = resolve_bearer(&args, env, true, &mut stdin).unwrap();
        assert_eq!(bearer.as_str(), "bearer-value");
        assert_eq!(stdin, b"second line\n", "only one line is consumed");
    }

    #[test]
    fn non_tty_stdin_is_read_without_the_flag() {
        let args = argv(&["--host", "http://h"]);
        let mut stdin: &[u8] = b"piped";
        let bearer = resolve_bearer(&args, None, false, &mut stdin).unwrap();
        assert_eq!(bearer.as_str(), "piped");
    }

    #[test]
    fn the_env_source_is_read_when_stdin_is_not_requested() {
        let args = argv(&["--host", "http://h"]);
        let mut stdin: &[u8] = b"";
        let env = Some(Zeroizing::new("from-env".to_owned()));
        let bearer = resolve_bearer(&args, env, true, &mut stdin).unwrap();
        assert_eq!(bearer.as_str(), "from-env");
    }

    #[test]
    fn no_source_or_an_empty_bearer_is_refused() {
        let args = argv(&["--host", "http://h"]);
        let mut stdin: &[u8] = b"";
        let error = resolve_bearer(&args, None, true, &mut stdin).unwrap_err();
        assert!(error.contains("--token-stdin"), "{error}");
        let mut stdin: &[u8] = b"\n";
        assert!(resolve_bearer(&argv(&["--token-stdin"]), None, true, &mut stdin).is_err());
    }
}
