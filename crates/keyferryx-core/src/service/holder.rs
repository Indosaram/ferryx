//! Requests between this broker and the machine that holds the owner's vault.
//!
//! A machine that defers to a holder keeps its own broker, which knows which local process is
//! asking, and passes every one-request operation to the holder through a host hook. Its own items
//! are not used, so the owner always approves on the holder.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;

use super::agent::CallerTrust;
use super::broker::{Broker, BrokerError};
use super::protocol::Principal;

/// Methods a machine may ask its holder for.
pub const HOLDER_METHODS: [&str; 5] = ["list_items", "need", "use.http", "use.run", "use.fill"];
const MAX_PRINCIPAL_BYTES: usize = 256;

/// Refusal or transport failure reported by the holder.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct HolderError {
    /// Stable wire code, such as `HOLDER_OFFLINE` or the holder's own refusal code.
    pub code: String,
    /// Text without secret data.
    pub message: String,
}

/// Boxed future used by [`Holder`].
pub type HolderFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, HolderError>> + Send + 'a>>;

/// Host hook that reaches the machine holding the vault.
///
/// `use.run` and `use.fill` are the host's to complete: it must run the program or fill the tab on
/// this machine with a value the holder sealed to it, and never return that value.
pub trait Holder: Send + Sync {
    /// Performs one of [`HOLDER_METHODS`] for a local principal.
    fn call<'a>(&'a self, principal: &'a str, method: &'a str, params: Value) -> HolderFuture<'a>;
}

/// Passes a request to the holder. `None` means: handle it here.
pub(super) async fn forward(
    broker: &Arc<Broker>,
    principal: &Principal,
    method: &str,
    params: &Value,
) -> Option<Result<Value, BrokerError>> {
    let holder = broker.holder()?;
    let method = if method == "browser_fill" {
        "use.fill"
    } else {
        method
    };
    if !HOLDER_METHODS.contains(&method) {
        return None;
    }
    Some(
        holder
            .call(principal.as_str(), method, params.clone())
            .await
            .map_err(BrokerError::Holder),
    )
}

/// Principal of a request that another machine makes for one of its own principals.
///
/// Only `machine_id` is authenticated. The rest is that machine's claim, kept visible so the
/// owner can see it and a grant can name it.
///
/// # Errors
/// Returns a bad request when a part could be confused with another principal.
pub fn machine_principal(machine_id: &str, claimed: &str) -> Result<Principal, BrokerError> {
    let printable =
        |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_graphic());
    if !printable(machine_id)
        || machine_id.contains(['/', ':', '*'])
        || !printable(claimed)
        || claimed.contains('*')
        || machine_id.len() + claimed.len() > MAX_PRINCIPAL_BYTES
    {
        return Err(BrokerError::BadRequest(
            "invalid machine principal".to_owned(),
        ));
    }
    Ok(Principal::Agent {
        name: format!("machine:{machine_id}/{claimed}"),
        capability: String::new(),
    })
}

/// Serves one request from another machine. It is never forwarded again. `use.run` and `use.fill`
/// are refused because the program and the tab are on that machine: see
/// [`Broker::host_remote_run`] and [`Broker::host_remote_fill`].
///
/// # Errors
/// Returns the same errors as the local agent surface.
pub async fn serve_machine(
    broker: &Arc<Broker>,
    principal: &Principal,
    method: &str,
    params: &Value,
) -> Result<Value, BrokerError> {
    match method {
        "list_items" => super::agent::list_items(broker),
        "need" => super::use_layer::need(broker, principal, params).await,
        "use.http" => {
            super::use_layer::http(broker, principal, params, CallerTrust::Verified).await
        }
        _ => Err(BrokerError::MethodNotAvailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_cannot_name_a_principal_of_this_or_another_machine() {
        let principal = machine_principal("dev-1", "ferryx:ws:pane").expect("principal");
        assert_eq!(principal.as_str(), "machine:dev-1/ferryx:ws:pane");
        for (machine, claimed) in [
            ("dev-1/x", "a"),
            ("dev:1", "a"),
            ("", "a"),
            ("dev-1", ""),
            ("dev-1", "a*"),
            ("dev-1", "a\nb"),
        ] {
            assert!(machine_principal(machine, claimed).is_err());
        }
    }
}
