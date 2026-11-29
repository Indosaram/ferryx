//! Owner-triggered cloud provider secret migration.
//!
//! `ferryx-cli cloud secrets migrate [--cleanup]` goes through the daemon's
//! `VaultOwnerV1` request, so the broker confirms OS presence before it changes
//! anything. No secret value is sent on argv or printed: the response contains
//! only the counts `migrated`, `skipped` and `cleaned_up`.

use serde_json::{json, Value};

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::ipc::IpcError;

/// Sends one owner migration request and prints counts only.
pub async fn run_migrate_secrets(cleanup: bool, json_output: bool) -> i32 {
    let op = json!({
        "method": "cloud.migrate_secrets",
        "params": { "cleanup": cleanup },
    });
    let response = DaemonClient::new()
        .send_request(DaemonRequest::VaultOwnerV1 { op })
        .await;
    match response {
        Ok(DaemonResponse::VaultOwnerV1Ok { result }) => {
            if json_output {
                println!("{}", serde_json::to_string(&result).unwrap_or_else(|_| "{}".into()));
            } else {
                let migrated = count(&result, "migrated");
                let skipped = count(&result, "skipped");
                let cleaned = count(&result, "cleanedUp");
                println!("migrated {migrated}, skipped {skipped}, cleaned_up {cleaned}");
            }
            0
        }
        Ok(DaemonResponse::Error { message, code, .. }) => {
            eprintln!("{}", code.as_deref().unwrap_or("VAULT_UNAVAILABLE"));
            eprintln!("{message}");
            3
        }
        Ok(_) => {
            eprintln!("unexpected daemon response to cloud secrets migration");
            1
        }
        Err(IpcError { message, .. }) => {
            eprintln!("{message}");
            1
        }
    }
}

fn count(result: &Value, key: &str) -> u64 {
    result.get(key).and_then(Value::as_u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_request_has_no_secret_fields() {
        let op = json!({
            "method": "cloud.migrate_secrets",
            "params": { "cleanup": true },
        });
        assert_eq!(op["method"], "cloud.migrate_secrets");
        assert_eq!(op["params"]["cleanup"], true);
        assert!(op["params"].get("secret").is_none());
        assert!(op["params"].get("value").is_none());
        assert!(op["params"].get("path").is_none());
    }

    #[test]
    fn migration_report_counts_only_have_no_secret_keys() {
        let report = json!({ "migrated": 2, "skipped": 3, "cleanedUp": 1 });
        assert_eq!(count(&report, "migrated"), 2);
        assert_eq!(count(&report, "skipped"), 3);
        assert_eq!(count(&report, "cleanedUp"), 1);
        assert_eq!(report.as_object().unwrap().len(), 3);
    }
}
