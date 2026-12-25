//! One vault item, resolved for one `cloud run`, so the host-side credential proxy can inject it.
//!
//! This is deliberately not the provider-key path in [`crate::cloud_secrets`]: nothing here is
//! cached, no rule is merged into the owner's policy, and one call answers one named item. Three
//! gates must all pass before a value is returned:
//!
//! 1. the owner confirms presence, before the store (and so any title) is decrypted;
//! 2. the owner's own policy says `allow` for [`CLOUD_RUN_PRINCIPAL`] on that item. `ask`, `deny`
//!    and a policy that does not mention the principal all refuse;
//! 3. the item itself names every requested host, by its origin or by a `cloud-run-host:<host>` tag.

use std::path::Path;
use std::time::Duration;

use keyferryx_core::identity::Identity;
use keyferryx_core::policy::{
    Policy, PolicyDecision, PolicyEngine, PolicyPurposeKind, PolicyRequest,
};
use keyferryx_core::presence::Presence;
use keyferryx_core::service::broker::DEFAULT_PRESENCE_TIMEOUT;
use keyferryx_core::service::Broker;
use keyferryx_core::store::ItemSummary;
use zeroize::Zeroizing;

use crate::cloud_secrets::{self, CloudSecretsError};
use crate::device_sync::open_authorized_store;

/// Principal the owner's policy must allow before a run may use an item.
pub const CLOUD_RUN_PRINCIPAL: &str = "ferryx:internal:cloud_run";
/// Tag naming a host an item may be sent to, beside the item's own origin.
pub const HOST_TAG_PREFIX: &str = "cloud-run-host:";

/// What one run asks for.
#[derive(Debug, Clone)]
pub struct RunSecretRequest {
    /// Item id or exact title.
    pub item: String,
    /// Upstreams the value will be bound to, shown to the owner in the prompt
    /// (`https://api.example.com:443`, `http://*.example.com:80`). An older CLI sends bare hosts.
    pub targets: Vec<String>,
    /// How the value is injected, shown to the owner in the prompt.
    pub injection: String,
    /// Longest lifetime the run wants; the policy may shorten it.
    pub ttl: Duration,
}

/// The resolved value and how long the run may keep using it.
pub struct RunSecret {
    pub value: Zeroizing<String>,
    pub ttl: Duration,
}

impl std::fmt::Debug for RunSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunSecret")
            .field("value", &"[REDACTED]")
            .field("ttl", &self.ttl)
            .finish()
    }
}

/// Resolve one item as the daemon's own vault identity.
///
/// # Errors
/// Returns [`CloudSecretsError::Identity`] without a vault identity, and every
/// [`resolve_with_presence`] failure.
pub fn resolve(
    broker: &Broker,
    presence: &dyn Presence,
    request: &RunSecretRequest,
) -> Result<RunSecret, CloudSecretsError> {
    let home = crate::vault_home();
    let identity = cloud_secrets::vault_identity(&home)?;
    let policy = cloud_secrets::installed_policy_toml(broker)?;
    resolve_with_presence(&home, &identity, presence, &policy, request)
}

/// [`resolve`] against an explicit home, identity and policy document.
///
/// # Errors
/// Returns [`CloudSecretsError::PresenceDenied`] when the owner does not confirm,
/// [`CloudSecretsError::RunRefused`] when the item, the policy or a host does not match, and
/// [`CloudSecretsError::Inspect`] when the store cannot be read.
#[allow(clippy::significant_drop_tightening)]
pub fn resolve_with_presence(
    home: &Path,
    identity: &Identity,
    presence: &dyn Presence,
    policy_toml: &str,
    request: &RunSecretRequest,
) -> Result<RunSecret, CloudSecretsError> {
    if request.targets.is_empty() {
        return Err(refused("no host was named for the item"));
    }
    presence
        .confirm(
            &format!(
                "let a cloud run use vault item \"{}\" as {} for {}",
                request.item,
                request.injection,
                request.targets.join(", ")
            ),
            DEFAULT_PRESENCE_TIMEOUT,
        )
        .map_err(|_| CloudSecretsError::PresenceDenied)?;

    let policy = Policy::from_toml(policy_toml)
        .map_err(|error| CloudSecretsError::PolicyMerge(error.to_string()))?;
    let store = open_authorized_store(home, identity)
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
    let mut matches: Vec<ItemSummary> = store
        .list()
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?
        .into_iter()
        .filter(|summary| summary.id.to_string() == request.item || summary.title == request.item)
        .collect();
    let summary = match matches.len() {
        1 => matches.remove(0),
        0 => return Err(refused("no vault item has that id or title")),
        _ => {
            return Err(refused(
                "several vault items have that title; use the item id",
            ))
        }
    };

    let item_id = uuid::Uuid::parse_str(&summary.id.to_string())
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
    let decision = PolicyEngine::new(&policy).evaluate(&PolicyRequest {
        principal: CLOUD_RUN_PRINCIPAL.to_owned(),
        machine: keyferryx_core::service::broker::machine_id(),
        item_id,
        item_tags: summary.tags.clone(),
        purpose_kind: PolicyPurposeKind::Http,
        is_interpreter_exec: false,
    });
    let PolicyDecision::Allow { ttl, .. } = decision else {
        return Err(refused(&format!(
            "the vault policy does not allow principal {CLOUD_RUN_PRINCIPAL} to use this item over http"
        )));
    };
    for target in &request.targets {
        let host = origin_host(target);
        if !item_names_host(&summary, host) {
            return Err(refused(&format!(
                "the item does not name {host}: set its origin, or add the tag {HOST_TAG_PREFIX}{host}"
            )));
        }
    }

    let stored = store
        .get(&summary.id)
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
    Ok(RunSecret {
        value: Zeroizing::new(stored.item.secret.expose_secret().to_owned()),
        ttl: ttl.min(request.ttl),
    })
}

fn refused(detail: &str) -> CloudSecretsError {
    CloudSecretsError::RunRefused(detail.to_owned())
}

/// Whether the item's origin or a host tag names exactly this pattern. A requested wildcard is
/// matched only by the same wildcard, so a run can never widen what the owner wrote.
fn item_names_host(summary: &ItemSummary, host: &str) -> bool {
    let origin = summary.origin.as_deref().map(origin_host);
    origin.is_some_and(|origin| origin.eq_ignore_ascii_case(host))
        || summary
            .tags
            .iter()
            .filter_map(|tag| tag.strip_prefix(HOST_TAG_PREFIX))
            .any(|named| named.eq_ignore_ascii_case(host))
}

/// The host part of `https://host:port/path` or of a bare `host`.
fn origin_host(origin: &str) -> &str {
    let rest = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => host,
        _ => authority,
    }
}

#[cfg(test)]
mod tests {
    use super::origin_host;

    #[test]
    fn an_origin_yields_only_its_host() {
        assert_eq!(origin_host("https://api.example.com/v1"), "api.example.com");
        assert_eq!(
            origin_host("https://api.example.com:8443"),
            "api.example.com"
        );
        assert_eq!(origin_host("http://*.example.com:80"), "*.example.com");
        assert_eq!(origin_host("api.example.com"), "api.example.com");
    }

    /// Needs the Linux file identity the broker opts into for tests.
    #[cfg(target_os = "linux")]
    mod vault {
        use super::super::*;
        use keyferryx_core::presence::{PresenceError, PresenceMethod, ScriptedPresence};
        use keyferryx_core::service::owner::ItemInput;
        use keyferryx_core::service::{device_id, identity_store, BrokerConfig};
        use keyferryx_core::store::ItemKind;
        use std::sync::Arc;

        const ALLOW: &str = r#"
[[rule]]
action = "allow"
[rule.match]
principal = "ferryx:internal:cloud_run"
machine = "*"
item = "*"
purpose = "http"
"#;

        fn request(targets: &[&str]) -> RunSecretRequest {
            RunSecretRequest {
                item: "Example API".into(),
                targets: targets.iter().map(|at| (*at).to_owned()).collect(),
                injection: "header Authorization".into(),
                ttl: Duration::from_secs(3_600),
            }
        }

        async fn attempt(
            answer: Result<PresenceMethod, PresenceError>,
            policy: &str,
            request: &RunSecretRequest,
        ) -> Result<RunSecret, CloudSecretsError> {
            std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
            let dir = tempfile::tempdir().expect("home");
            let home = dir.path();
            let store = identity_store(home).expect("identity store");
            let device = device_id(home).expect("device id");
            let broker = Broker::start(
                BrokerConfig::new(home.to_path_buf(), device, store),
                Arc::new(ScriptedPresence::new(vec![Ok(PresenceMethod::Scripted)])),
            )
            .expect("broker");
            broker
                .owner_item_add(&ItemInput {
                    id: None,
                    kind: ItemKind::ApiKey,
                    title: "Example API".into(),
                    username: None,
                    secret: "vault-secret-value".into(),
                    origin: Some("https://api.example.com".into()),
                    tags: vec!["cloud-run-host:files.example.com".into()],
                })
                .expect("add");
            let identity = cloud_secrets::vault_identity(home).expect("identity");
            let presence = ScriptedPresence::new(vec![answer]);
            let result = resolve_with_presence(home, &identity, &presence, policy, request);
            broker.shutdown().await.expect("shutdown");
            result
        }

        #[tokio::test]
        async fn an_allowed_item_resolves_for_the_hosts_it_names() {
            let found = attempt(
                Ok(PresenceMethod::Scripted),
                ALLOW,
                &request(&["api.example.com", "https://files.example.com:8443"]),
            )
            .await
            .expect("resolved");
            assert_eq!(found.value.as_str(), "vault-secret-value");
            assert!(found.ttl <= Duration::from_secs(3_600));
            assert!(!format!("{found:?}").contains("vault-secret-value"));
        }

        #[tokio::test]
        async fn presence_policy_and_host_each_refuse_on_their_own() {
            let denied = attempt(
                Err(PresenceError::Denied),
                ALLOW,
                &request(&["api.example.com"]),
            )
            .await
            .expect_err("denied");
            assert!(matches!(denied, CloudSecretsError::PresenceDenied));

            for (policy, host) in [("", "api.example.com"), (ALLOW, "evil.example.net")] {
                let error = attempt(Ok(PresenceMethod::Scripted), policy, &request(&[host]))
                    .await
                    .expect_err("refused");
                assert!(matches!(error, CloudSecretsError::RunRefused(_)), "{error}");
                assert!(!error.to_string().contains("vault-secret-value"));
            }
        }
    }
}
