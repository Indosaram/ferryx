//! Account reads and machine retirement, with session-first, enrolled-identity authentication.
use super::{billing, AccountCliError};
use crate::account::{enroll_client, peer_record};
use crate::remote::auth::MachineIdentity;
use serde::{Deserialize, Serialize};

const MACHINES_PATH: &str = "/api/account/v1/machines";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    List { json: bool },
    Remove { id: Option<String>, duplicates: bool, yes: bool, json: bool },
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    let remove = args.first().is_some_and(|arg| arg == "remove");
    let mut json = false;
    let mut yes = false;
    let mut duplicates = false;
    let mut id = None;
    for arg in args.iter().skip(usize::from(remove)) {
        match arg.as_str() {
            "--json" if !json => json = true,
            "--yes" if remove && !yes => yes = true,
            "--duplicates" if remove && !duplicates => duplicates = true,
            value if remove && !value.starts_with('-') && id.is_none() => id = Some(value.to_string()),
            value => return Err(format!("unknown account machines argument `{value}`")),
        }
    }
    if remove {
        if id.is_some() == duplicates {
            return Err("use `account machines remove <id|--duplicates> [--yes] [--json]`".into());
        }
        Ok(Command::Remove { id, duplicates, yes, json })
    } else {
        Ok(Command::List { json })
    }
}

fn identity() -> Result<MachineIdentity, AccountCliError> {
    let dir = crate::remote::auth::canonical_remote_dir().ok_or_else(||
        AccountCliError::local("ACCOUNT_IDENTITY_UNAVAILABLE", "cannot resolve the identity directory"))?;
    // Account reads must never generate a new identity as a side effect.
    let bytes = std::fs::read(dir.join("identity.json")).map_err(|error|
        AccountCliError::local("ACCOUNT_IDENTITY_UNAVAILABLE", format!("{error}; run `ferryx-cli account login --email <email>`")))?;
    serde_json::from_slice(&bytes).map_err(|error|
        AccountCliError::local("ACCOUNT_IDENTITY_UNAVAILABLE", error.to_string()))
}

fn authenticated_request(origin: &str, method: reqwest::Method, path: &str) -> Result<reqwest::RequestBuilder, AccountCliError> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build().map_err(|error| AccountCliError::local("ACCOUNT_CLIENT_FAILED", error.to_string()))?;
    let request = client.request(method.clone(), format!("{}{path}", origin.trim_end_matches('/')));
    let stored = enroll_client::load_account_session();
    let env_set = std::env::var(billing::SESSION_TOKEN_ENV).is_ok_and(|value| !value.trim().is_empty());
    if env_set || stored.is_some() {
        let token = billing::resolve_session_token_or_stored(origin, |key| std::env::var(key).ok(), stored.as_ref())?;
        return Ok(request.bearer_auth(token));
    }
    let enrollment = enroll_client::load_enrollment_record().ok_or_else(||
        AccountCliError::local(billing::ACCOUNT_SESSION_REQUIRED, "sign in with `ferryx-cli account login --email <email>` or enroll this machine first"))?;
    let saved_origin = crate::account::origin::normalize_account_origin(&enrollment.account_origin)
        .map_err(|error| AccountCliError::usage(error.to_string()))?;
    if saved_origin != origin {
        return Err(AccountCliError::local("ACCOUNT_ORIGIN_MISMATCH", "the enrolled identity belongs to a different account origin"));
    }
    let identity = identity()?;
    let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| AccountCliError::usage(error.to_string()))?.as_secs();
    let nonce = format!("ferryx-account-machine-v1:{}:{}:{path}", identity.machine_id, method.as_str());
    let signature = crate::remote::auth::sign_challenge(&identity, &nonce, timestamp)
        .map_err(|error| AccountCliError::local("ACCOUNT_SIGNATURE_FAILED", error))?;
    Ok(request.header(peer_record::PEER_AUTH_MACHINE_HEADER, identity.machine_id)
        .header(peer_record::PEER_AUTH_TS_HEADER, timestamp.to_string())
        .header(peer_record::PEER_AUTH_SIG_HEADER, signature))
}

async fn request(origin: &str, method: reqwest::Method, path: &str) -> Result<String, AccountCliError> {
    let response = authenticated_request(origin, method, path)?.send().await
        .map_err(|error| AccountCliError::local("ACCOUNT_UNREACHABLE", error.to_string()))?;
    let status = response.status();
    let body = response.text().await
        .map_err(|error| AccountCliError::local("ACCOUNT_UNREACHABLE", error.to_string()))?;
    if !status.is_success() {
        return Err(billing::billing_error(origin, status.as_u16(), &body));
    }
    Ok(body)
}

pub async fn plan(origin: &str) -> Result<billing::BillingEntitlement, AccountCliError> {
    billing::parse_entitlement(&request(origin, reqwest::Method::GET, billing::ENTITLEMENT_PATH).await?)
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
    this_machine: bool,
    #[serde(default)]
    duplicate: bool,
}

fn mark_duplicates(machines: &mut [Machine], current: Option<&str>) {
    // Keep this machine; otherwise keep the most recently seen/enrolled record. Hostnames
    // only flag candidates, not proof of identical hardware; removal always needs consent.
    machines.sort_by(|a, b| {
        let rank = |m: &Machine| (Some(m.machine_record_id.as_str()) == current, m.last_seen_at, m.enrolled_at);
        rank(b).cmp(&rank(a)).then_with(|| a.machine_record_id.cmp(&b.machine_record_id))
    });
    for index in 0..machines.len() {
        machines[index].this_machine = Some(machines[index].machine_record_id.as_str()) == current;
        machines[index].duplicate = machines[..index].iter().any(|prior|
            prior.machine_id == machines[index].machine_id || prior.public_key == machines[index].public_key ||
            (!prior.display_name.trim().is_empty() && prior.display_name == machines[index].display_name));
    }
}

pub async fn run(command: Command, origin: &str) -> Result<(), AccountCliError> {
    let body = request(origin, reqwest::Method::GET, MACHINES_PATH).await?;
    let mut machines: Vec<Machine> = serde_json::from_str(&body)
        .map_err(|error| AccountCliError::local("ACCOUNT_BAD_RESPONSE", error.to_string()))?;
    let current = enroll_client::load_enrollment_record().filter(|record|
        crate::account::origin::normalize_account_origin(&record.account_origin).is_ok_and(|saved| saved == origin));
    mark_duplicates(&mut machines, current.as_ref().map(|record| record.machine_record_id.as_str()));
    match command {
        Command::List { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(&machines).map_err(|error| AccountCliError::usage(error.to_string()))?);
            } else {
                println!("ID  NAME  ENROLLED_AT  LAST_SEEN  EPOCH  FLAGS (timestamps: Unix seconds)");
                for machine in machines {
                    println!("{}  {}  {}  {}  {}  {}{}", machine.machine_record_id,
                        machine.display_name, machine.enrolled_at, machine.last_seen_at, machine.enrollment_epoch,
                        if machine.this_machine { "this-machine " } else { "" },
                        if machine.duplicate { "duplicate-candidate" } else { "" });
                }
            }
        }
        Command::Remove { id, duplicates, yes, json } => {
            let targets: Vec<&Machine> = machines.iter().filter(|machine|
                if duplicates { machine.duplicate && !machine.this_machine }
                else { id.as_deref() == Some(machine.machine_record_id.as_str()) }).collect();
            if !duplicates && targets.is_empty() {
                return Err(AccountCliError::local("ACCOUNT_MACHINE_NOT_FOUND", "no machine with that record id"));
            }
            if !yes && !targets.is_empty() {
                use std::io::Write;
                eprintln!("Revoke these enrollments (same names may be different machines):");
                for machine in &targets { eprintln!("  {}  {}{}", machine.machine_record_id, machine.display_name,
                    if machine.this_machine { " [this machine]" } else { "" }); }
                eprint!("Type yes to revoke: ");
                std::io::stderr().flush().map_err(|error| AccountCliError::usage(error.to_string()))?;
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer).map_err(|error| AccountCliError::usage(error.to_string()))?;
                if answer.trim() != "yes" { return Err(AccountCliError::local("ACCOUNT_REMOVE_CANCELLED", "no machines revoked")); }
            }
            let mut removed = Vec::new();
            for machine in targets {
                let path = format!("{MACHINES_PATH}/{}/revoke", machine.machine_record_id);
                request(origin, reqwest::Method::POST, &path).await.map_err(|error|
                    AccountCliError { message: format!("{}; already revoked: {}", error.message, removed.join(", ")), exit_code: error.exit_code })?;
                removed.push(machine.machine_record_id.clone());
                if !json { println!("Revoked {} ({})", machine.machine_record_id, machine.display_name); }
            }
            if json { println!("{}", serde_json::json!({ "revoked": removed })); }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(values: &[&str]) -> Vec<String> { values.iter().map(|value| value.to_string()).collect() }
    #[test]
    fn parses_machine_management_and_rejects_ambiguous_removal() {
        assert_eq!(parse(&args(&["--json"])).unwrap(), Command::List { json: true });
        assert_eq!(parse(&args(&["remove", "rec-1", "--yes"])).unwrap(),
            Command::Remove { id: Some("rec-1".into()), duplicates: false, yes: true, json: false });
        assert_eq!(parse(&args(&["remove", "--duplicates", "--json"])).unwrap(),
            Command::Remove { id: None, duplicates: true, yes: false, json: true });
        for invalid in [&["remove"][..], &["remove", "x", "--duplicates"], &["--yes"], &["remove", "--wat"], &["remove", "x", "y"]] {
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
        assert!(machines.iter().find(|m| m.machine_record_id == "current").unwrap().this_machine);
        assert_eq!(machines.iter().filter(|m| m.duplicate).map(|m| m.machine_record_id.as_str()).collect::<Vec<_>>(), vec!["old"]);
    }
}
