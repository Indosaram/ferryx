//! Account reads and machine retirement, with session-first, enrolled-identity authentication.
use super::{billing, AccountCliError};
use crate::account::{enroll_client, peer_record};
use crate::remote::auth::MachineIdentity;
use serde::{Deserialize, Serialize};

const MACHINES_PATH: &str = "/api/account/v1/machines";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    List {
        json: bool,
        origin: Option<String>,
    },
    Remove {
        id: Option<String>,
        duplicates: bool,
        yes: bool,
        force: bool,
        json: bool,
        origin: Option<String>,
    },
}

impl Command {
    /// The `--origin` the user passed, if any; the caller resolves the default.
    pub fn origin(&self) -> Option<String> {
        match self {
            Command::List { origin, .. } | Command::Remove { origin, .. } => origin.clone(),
        }
    }
}

const REMOVE_USAGE: &str =
    "use `account machines remove <id|--duplicates> [--yes] [--force] [--json] [--origin <url>]`";

pub fn parse(args: &[String]) -> Result<Command, String> {
    let remove = args.first().is_some_and(|arg| arg == "remove");
    let mut json = false;
    let mut yes = false;
    let mut force = false;
    let mut duplicates = false;
    let mut id = None;
    let mut origin = None;
    let mut rest = args.iter().skip(usize::from(remove));
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--json" if !json => json = true,
            "--origin" if origin.is_none() => match rest.next() {
                Some(value) if !value.starts_with('-') => origin = Some(value.clone()),
                _ => return Err("`--origin` needs a URL".into()),
            },
            "--yes" if remove && !yes => yes = true,
            "--force" if remove && !force => force = true,
            "--duplicates" if remove && !duplicates => duplicates = true,
            value if remove && !value.starts_with('-') && id.is_none() => {
                id = Some(value.to_string())
            }
            value => return Err(format!("unknown account machines argument `{value}`")),
        }
    }
    if remove {
        if id.is_some() == duplicates {
            return Err(REMOVE_USAGE.into());
        }
        Ok(Command::Remove {
            id,
            duplicates,
            yes,
            force,
            json,
            origin,
        })
    } else {
        Ok(Command::List { json, origin })
    }
}

fn identity() -> Result<MachineIdentity, AccountCliError> {
    let dir = crate::remote::auth::canonical_remote_dir().ok_or_else(|| {
        AccountCliError::local(
            "ACCOUNT_IDENTITY_UNAVAILABLE",
            "cannot resolve the identity directory",
        )
    })?;
    // Account reads must never generate a new identity as a side effect.
    let bytes = std::fs::read(dir.join("identity.json")).map_err(|error| {
        AccountCliError::local(
            "ACCOUNT_IDENTITY_UNAVAILABLE",
            format!("{error}; run `ferryx-cli account login --email <email>`"),
        )
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|error| AccountCliError::local("ACCOUNT_IDENTITY_UNAVAILABLE", error.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Auth {
    /// The environment or saved account session.
    Session,
    /// The enrolled machine's own signature.
    Machine,
}

fn http_client() -> Result<reqwest::Client, AccountCliError> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| AccountCliError::local("ACCOUNT_CLIENT_FAILED", error.to_string()))
}

/// The session to try first, or `None` when only the machine identity can authenticate.
fn session_token(origin: &str) -> Result<Option<String>, AccountCliError> {
    let stored = enroll_client::load_account_session();
    let env_set =
        std::env::var(billing::SESSION_TOKEN_ENV).is_ok_and(|value| !value.trim().is_empty());
    if !env_set && stored.is_none() {
        return Ok(None);
    }
    billing::resolve_session_token_or_stored(origin, |key| std::env::var(key).ok(), stored.as_ref())
        .map(Some)
}

fn machine_signed(
    request: reqwest::RequestBuilder,
    origin: &str,
    method: &reqwest::Method,
    path: &str,
) -> Result<reqwest::RequestBuilder, AccountCliError> {
    let enrollment = enroll_client::load_enrollment_record().ok_or_else(|| {
        AccountCliError::local(
            billing::ACCOUNT_SESSION_REQUIRED,
            "sign in with `ferryx-cli account login --email <email>` or enroll this machine first",
        )
    })?;
    let saved_origin = crate::account::origin::normalize_account_origin(&enrollment.account_origin)
        .map_err(|error| AccountCliError::usage(error.to_string()))?;
    if saved_origin != origin {
        return Err(AccountCliError::local(
            "ACCOUNT_ORIGIN_MISMATCH",
            "the enrolled identity belongs to a different account origin",
        ));
    }
    let identity = identity()?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| AccountCliError::usage(error.to_string()))?
        .as_secs();
    let nonce = format!(
        "ferryx-account-machine-v1:{}:{}:{path}",
        identity.machine_id,
        method.as_str()
    );
    let signature = crate::remote::auth::sign_challenge(&identity, &nonce, timestamp)
        .map_err(|error| AccountCliError::local("ACCOUNT_SIGNATURE_FAILED", error))?;
    Ok(request
        .header(peer_record::PEER_AUTH_MACHINE_HEADER, identity.machine_id)
        .header(peer_record::PEER_AUTH_TS_HEADER, timestamp.to_string())
        .header(peer_record::PEER_AUTH_SIG_HEADER, signature))
}

async fn send(
    origin: &str,
    method: &reqwest::Method,
    path: &str,
    auth: Auth,
    token: Option<&str>,
) -> Result<(u16, String), AccountCliError> {
    let request = http_client()?.request(
        method.clone(),
        format!("{}{path}", origin.trim_end_matches('/')),
    );
    let request = match (auth, token) {
        (Auth::Session, Some(token)) => request.bearer_auth(token),
        _ => machine_signed(request, origin, method, path)?,
    };
    let response = request
        .send()
        .await
        .map_err(|error| AccountCliError::local("ACCOUNT_UNREACHABLE", error.to_string()))?;
    let status = response.status().as_u16();
    let body = response
        .text()
        .await
        .map_err(|error| AccountCliError::local("ACCOUNT_UNREACHABLE", error.to_string()))?;
    Ok((status, body))
}

/// Sends with the session first. A session the service no longer accepts (expired or signed
/// out elsewhere) falls back once to the machine's own signature when this machine is enrolled
/// at `origin`, instead of failing a command the enrolled identity could have authorised.
async fn request(
    origin: &str,
    method: reqwest::Method,
    path: &str,
) -> Result<String, AccountCliError> {
    let token = session_token(origin)?;
    let first = if token.is_some() {
        Auth::Session
    } else {
        Auth::Machine
    };
    let (mut status, mut body) = send(origin, &method, path, first, token.as_deref()).await?;
    if status == 401 && first == Auth::Session && enroll_client::load_enrollment_record().is_some()
    {
        (status, body) = send(origin, &method, path, Auth::Machine, None).await?;
    }
    if !(200..300).contains(&status) {
        return Err(billing::billing_error(origin, status, &body));
    }
    Ok(body)
}

pub async fn plan(origin: &str) -> Result<billing::BillingEntitlement, AccountCliError> {
    billing::parse_entitlement(
        &request(origin, reqwest::Method::GET, billing::ENTITLEMENT_PATH).await?,
    )
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Machine {
    machine_record_id: String,
    machine_id: String,
    display_name: String,
    public_key: String,
    enrollment_epoch: u64,
    #[serde(default)]
    enrolled_at: u64,
    last_seen_at: u64,
    #[serde(default)]
    online: bool,
    #[serde(default)]
    this_machine: bool,
    #[serde(default)]
    duplicate: bool,
    /// Shares its display name with another record; shown only, never auto-selected.
    #[serde(default)]
    same_name: bool,
    /// Stable per-device fingerprint from the account service; absent on records enrolled by
    /// older clients or from installs that send none (containers, cloud slot boxes).
    #[serde(default)]
    device_key: Option<String>,
}

fn mark_duplicates(machines: &mut [Machine], current: Option<&str>) {
    // Keep this machine; otherwise keep the most recently seen/enrolled record. The same
    // machine id, the same signing key, or the same non-empty device key proves two records
    // are one machine: hostnames repeat across real machines ("MacBook-Pro"), so a shared
    // name is shown but never selected. Within a device-key group, live (`online == true`)
    // records are never marked duplicate: two live installs sharing a device key are distinct
    // running machines (such as cloned VMs), while any offline sibling is marked duplicate.
    machines.sort_by(|a, b| {
        let rank = |m: &Machine| {
            (
                Some(m.machine_record_id.as_str()) == current,
                m.last_seen_at,
                m.enrolled_at,
            )
        };
        rank(b)
            .cmp(&rank(a))
            .then_with(|| a.machine_record_id.cmp(&b.machine_record_id))
    });
    for index in 0..machines.len() {
        machines[index].this_machine = Some(machines[index].machine_record_id.as_str()) == current;
        let same_id_or_key = machines[..index].iter().any(|prior| {
            prior.machine_id == machines[index].machine_id
                || prior.public_key == machines[index].public_key
        });
        let same_device_key = !machines[index].online
            && machines[index]
                .device_key
                .as_deref()
                .filter(|key| !key.is_empty())
                .is_some_and(|key| {
                    machines.iter().enumerate().any(|(other, peer)| {
                        other != index && peer.online && peer.device_key.as_deref() == Some(key)
                    }) || machines[..index]
                        .iter()
                        .any(|prior| prior.device_key.as_deref() == Some(key))
                });
        machines[index].duplicate = same_id_or_key || same_device_key;
        machines[index].same_name = !machines[index].duplicate
            && machines.iter().enumerate().any(|(other, peer)| {
                other != index
                    && !peer.display_name.trim().is_empty()
                    && peer.display_name == machines[index].display_name
            });
    }
}

/// Drops the local enrollment record after this machine revoked its own enrollment, so later
/// commands report "not enrolled" instead of failing with a signature the service now refuses.
fn forget_local_enrollment() {
    if let Some(path) = enroll_client::enrollment_record_path() {
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("warning: could not remove {}: {error}", path.display());
            }
        }
    }
}

pub async fn run(command: Command, origin: &str) -> Result<(), AccountCliError> {
    let body = request(origin, reqwest::Method::GET, MACHINES_PATH).await?;
    let mut machines: Vec<Machine> = serde_json::from_str(&body)
        .map_err(|error| AccountCliError::local("ACCOUNT_BAD_RESPONSE", error.to_string()))?;
    let current = enroll_client::load_enrollment_record().filter(|record| {
        crate::account::origin::normalize_account_origin(&record.account_origin)
            .is_ok_and(|saved| saved == origin)
    });
    mark_duplicates(
        &mut machines,
        current
            .as_ref()
            .map(|record| record.machine_record_id.as_str()),
    );
    match command {
        Command::List { json, .. } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&machines)
                        .map_err(|error| AccountCliError::usage(error.to_string()))?
                );
            } else {
                println!(
                    "ID  NAME  ENROLLED_AT  LAST_SEEN  EPOCH  FLAGS (timestamps: Unix seconds)"
                );
                for machine in machines {
                    println!(
                        "{}  {}  {}  {}  {}  {}{}",
                        machine.machine_record_id,
                        machine.display_name,
                        machine.enrolled_at,
                        machine.last_seen_at,
                        machine.enrollment_epoch,
                        if machine.this_machine {
                            "this-machine "
                        } else {
                            ""
                        },
                        if machine.duplicate {
                            "duplicate"
                        } else if machine.same_name {
                            "same-name"
                        } else {
                            ""
                        }
                    );
                }
            }
        }
        Command::Remove {
            id,
            duplicates,
            yes,
            force,
            json,
            ..
        } => {
            let targets: Vec<&Machine> = machines
                .iter()
                .filter(|machine| {
                    if duplicates {
                        machine.duplicate && !machine.this_machine
                    } else {
                        id.as_deref() == Some(machine.machine_record_id.as_str())
                    }
                })
                .collect();
            if !duplicates && targets.is_empty() {
                return Err(AccountCliError::local(
                    "ACCOUNT_MACHINE_NOT_FOUND",
                    "no machine with that record id",
                ));
            }
            // Revoking this machine's own enrollment cuts it off from the account; require the
            // explicit flag so a pasted id cannot do that by accident.
            if !force && targets.iter().any(|machine| machine.this_machine) {
                return Err(AccountCliError::local(
                    "ACCOUNT_REMOVE_SELF",
                    "that is this machine's own enrollment; pass --force to revoke it (this machine will need `ferryx-cli up` to enroll again)",
                ));
            }
            if !yes && !targets.is_empty() {
                use std::io::Write;
                eprintln!("Revoke these enrollments:");
                for machine in &targets {
                    eprintln!(
                        "  {}  {}{}",
                        machine.machine_record_id,
                        machine.display_name,
                        if machine.this_machine {
                            " [this machine]"
                        } else {
                            ""
                        }
                    );
                }
                eprint!("Type yes to revoke: ");
                std::io::stderr()
                    .flush()
                    .map_err(|error| AccountCliError::usage(error.to_string()))?;
                let mut answer = String::new();
                std::io::stdin()
                    .read_line(&mut answer)
                    .map_err(|error| AccountCliError::usage(error.to_string()))?;
                if answer.trim() != "yes" {
                    return Err(AccountCliError::local(
                        "ACCOUNT_REMOVE_CANCELLED",
                        "no machines revoked",
                    ));
                }
            }
            let mut removed = Vec::new();
            for machine in targets {
                let path = format!("{MACHINES_PATH}/{}/revoke", machine.machine_record_id);
                request(origin, reqwest::Method::POST, &path)
                    .await
                    .map_err(|error| AccountCliError {
                        message: format!(
                            "{}; already revoked: {}",
                            error.message,
                            removed.join(", ")
                        ),
                        exit_code: error.exit_code,
                    })?;
                removed.push(machine.machine_record_id.clone());
                if machine.this_machine {
                    forget_local_enrollment();
                }
                if !json {
                    println!(
                        "Revoked {} ({})",
                        machine.machine_record_id, machine.display_name
                    );
                }
            }
            if json {
                println!("{}", serde_json::json!({ "revoked": removed }));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }
    #[test]
    fn parses_machine_management_and_rejects_ambiguous_removal() {
        assert_eq!(
            parse(&args(&["--json"])).unwrap(),
            Command::List {
                json: true,
                origin: None
            }
        );
        assert_eq!(
            parse(&args(&["--origin", "https://acct.example"])).unwrap(),
            Command::List {
                json: false,
                origin: Some("https://acct.example".into())
            }
        );
        assert_eq!(
            parse(&args(&["remove", "rec-1", "--yes"])).unwrap(),
            Command::Remove {
                id: Some("rec-1".into()),
                duplicates: false,
                yes: true,
                force: false,
                json: false,
                origin: None
            }
        );
        assert_eq!(
            parse(&args(&["remove", "--duplicates", "--json", "--force"])).unwrap(),
            Command::Remove {
                id: None,
                duplicates: true,
                yes: false,
                force: true,
                json: true,
                origin: None
            }
        );
        for invalid in [
            &["remove"][..],
            &["remove", "x", "--duplicates"],
            &["--yes"],
            &["--force"],
            &["remove", "--wat"],
            &["remove", "x", "y"],
            &["--origin"],
            &["--origin", "--json"],
        ] {
            assert!(parse(&args(invalid)).is_err(), "{invalid:?}");
        }
    }
    #[test]
    fn duplicate_selection_keeps_current_machine_and_distinct_hosts() {
        let mut machines: Vec<Machine> = serde_json::from_value(serde_json::json!([
            {"machineRecordId":"old","machineId":"a","displayName":"box","publicKey":"key-a","enrollmentEpoch":1,"lastSeenAt":99},
            {"machineRecordId":"current","machineId":"b","displayName":"box","publicKey":"key-b","enrollmentEpoch":2,"lastSeenAt":1},
            {"machineRecordId":"other","machineId":"c","displayName":"other","publicKey":"key-c","enrollmentEpoch":1,"lastSeenAt":2}
        ])).unwrap();
        mark_duplicates(&mut machines, Some("current"));
        assert!(
            machines
                .iter()
                .find(|m| m.machine_record_id == "current")
                .unwrap()
                .this_machine
        );
        // "old" and "current" only share a hostname: different machine ids and keys, so neither
        // is a duplicate and `remove --duplicates` must not select either.
        assert!(
            machines.iter().all(|m| !m.duplicate),
            "a shared hostname is not a duplicate"
        );
        assert!(
            machines
                .iter()
                .find(|m| m.machine_record_id == "old")
                .unwrap()
                .same_name
        );
    }

    #[test]
    fn duplicates_are_records_of_the_same_machine_id_or_key() {
        let mut machines: Vec<Machine> = serde_json::from_value(serde_json::json!([
            {"machineRecordId":"rekeyed","machineId":"a","displayName":"one","publicKey":"key-new","enrollmentEpoch":2,"lastSeenAt":50},
            {"machineRecordId":"stale-id","machineId":"a","displayName":"one","publicKey":"key-old","enrollmentEpoch":1,"lastSeenAt":10},
            {"machineRecordId":"stale-key","machineId":"z","displayName":"two","publicKey":"key-new","enrollmentEpoch":1,"lastSeenAt":5}
        ])).unwrap();
        mark_duplicates(&mut machines, None);
        let mut duplicates: Vec<&str> = machines
            .iter()
            .filter(|m| m.duplicate)
            .map(|m| m.machine_record_id.as_str())
            .collect();
        duplicates.sort_unstable();
        assert_eq!(
            duplicates,
            vec!["stale-id", "stale-key"],
            "the newest record of a machine is kept"
        );
    }

    #[test]
    fn duplicates_are_records_of_the_same_device_key() {
        // A reinstall enrolls with a new machine id and a new signing key; only the shared
        // device key proves the older record is the same physical machine.
        let mut machines: Vec<Machine> = serde_json::from_value(serde_json::json!([
            {"machineRecordId":"reinstalled","machineId":"a","displayName":"one","publicKey":"key-new","enrollmentEpoch":1,"lastSeenAt":50,"deviceKey":"f".repeat(64)},
            {"machineRecordId":"prior-install","machineId":"b","displayName":"one","publicKey":"key-old","enrollmentEpoch":1,"lastSeenAt":10,"deviceKey":"f".repeat(64)}
        ]))
        .unwrap();
        mark_duplicates(&mut machines, None);
        let kept = machines
            .iter()
            .find(|m| m.machine_record_id == "reinstalled")
            .unwrap();
        assert!(!kept.duplicate, "the most recently seen record is kept");
        let stale = machines
            .iter()
            .find(|m| m.machine_record_id == "prior-install")
            .unwrap();
        assert!(
            stale.duplicate,
            "an equal non-empty device key flags the older record"
        );
        assert!(
            !stale.same_name,
            "a device-key duplicate is not additionally reported as same-name"
        );
    }

    #[test]
    fn device_key_does_not_merge_records_without_or_with_distinct_keys() {
        let mut machines: Vec<Machine> = serde_json::from_value(serde_json::json!([
            {"machineRecordId":"newer","machineId":"a","displayName":"one","publicKey":"key-new","enrollmentEpoch":1,"lastSeenAt":50},
            {"machineRecordId":"older-no-key","machineId":"b","displayName":"one","publicKey":"key-old","enrollmentEpoch":1,"lastSeenAt":10},
            {"machineRecordId":"other-device","machineId":"c","displayName":"one","publicKey":"key-c","enrollmentEpoch":1,"lastSeenAt":5,"deviceKey":"e".repeat(64)},
            {"machineRecordId":"empty-key","machineId":"d","displayName":"one","publicKey":"key-d","enrollmentEpoch":1,"lastSeenAt":2,"deviceKey":""}
        ]))
        .unwrap();
        mark_duplicates(&mut machines, None);
        assert!(
            machines.iter().all(|m| !m.duplicate),
            "absent, empty or distinct device keys never merge records"
        );
    }

    #[test]
    fn two_live_records_with_same_device_key_are_never_marked_duplicate() {
        let mut machines: Vec<Machine> = serde_json::from_value(serde_json::json!([
            {"machineRecordId":"live-a","machineId":"a","displayName":"vm","publicKey":"key-a","enrollmentEpoch":1,"lastSeenAt":50,"online":true,"deviceKey":"f".repeat(64)},
            {"machineRecordId":"live-b","machineId":"b","displayName":"vm","publicKey":"key-b","enrollmentEpoch":1,"lastSeenAt":10,"online":true,"deviceKey":"f".repeat(64)}
        ]))
        .unwrap();
        mark_duplicates(&mut machines, Some("live-a"));
        assert!(
            machines.iter().all(|m| !m.duplicate),
            "two live records sharing a device key must never be marked duplicate"
        );
    }

    #[test]
    fn live_device_key_record_is_kept_and_offline_sibling_is_marked_duplicate() {
        let mut machines: Vec<Machine> = serde_json::from_value(serde_json::json!([
            {"machineRecordId":"offline-newer","machineId":"a","displayName":"box","publicKey":"key-a","enrollmentEpoch":1,"lastSeenAt":50,"online":false,"deviceKey":"f".repeat(64)},
            {"machineRecordId":"live-older","machineId":"b","displayName":"box","publicKey":"key-b","enrollmentEpoch":1,"lastSeenAt":10,"online":true,"deviceKey":"f".repeat(64)}
        ]))
        .unwrap();
        mark_duplicates(&mut machines, None);
        let live = machines
            .iter()
            .find(|m| m.machine_record_id == "live-older")
            .unwrap();
        assert!(
            !live.duplicate,
            "the live record must never be marked duplicate"
        );
        let offline = machines
            .iter()
            .find(|m| m.machine_record_id == "offline-newer")
            .unwrap();
        assert!(
            offline.duplicate,
            "the offline sibling in a live device-key group must be marked duplicate"
        );
    }
}
