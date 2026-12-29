//! Owner-side commands. Every mutation crosses the owner socket only.

use std::fs;

use base64::Engine as _;
use serde_json::{json, Value};
use tokio::time::{sleep, Duration};

use keyferryx_core::audit::parse_stats_window;
use keyferryx_core::provider::{FIELD_PROVIDER, FIELD_REF, FIELD_REF_FIELD};
use keyferryx_core::service::use_layer::{FIELD_HTTP_HEADER, FIELD_HTTP_HOSTS, FIELD_HTTP_PREFIX};

use super::{
    read_secret, ApprovalsArgs, ApproveArgs, AuditCommand, BitwardenArgs, ClientTransport,
    EditArgs, Error, GrantCommand, ImportCommand, KdbxArgs, PolicyCommand, ProviderCommand,
    RevokeArgs, SetArgs, Surface,
};

/// Checks broker readiness and prints the device id.
pub async fn init(transport: &dyn ClientTransport) -> Result<Value, Error> {
    transport.call(Surface::Owner, "status", json!({})).await
}

/// Adds one item with a secret read from stdin or a no-echo prompt.
pub async fn add(transport: &dyn ClientTransport, args: &super::AddArgs) -> Result<Value, Error> {
    let secret = read_secret(args.stdin)?;
    transport
        .call(
            Surface::Owner,
            "item.add",
            json!({
                "kind": args.kind,
                "title": args.title,
                "username": args.username,
                "secret": secret,
                "origin": args.origin,
                "tags": args.tag,
            }),
        )
        .await
}

/// Updates metadata, and optionally the secret, of one item.
pub async fn edit(transport: &dyn ClientTransport, args: &EditArgs) -> Result<Value, Error> {
    let secret = if args.stdin {
        Some(read_secret(true)?)
    } else {
        None
    };
    transport
        .call(
            Surface::Owner,
            "item.update",
            json!({
                "id": args.id,
                "title": args.title,
                "username": args.username,
                "secret": secret,
                "origin": args.origin,
                "tags": args.tag,
            }),
        )
        .await
}

/// Deletes one item.
pub async fn rm(transport: &dyn ClientTransport, id: &str) -> Result<Value, Error> {
    transport
        .call(Surface::Owner, "item.delete", json!({ "id": id }))
        .await
}

/// Reveals one secret after the broker's own presence gate approves.
pub async fn reveal(transport: &dyn ClientTransport, id: &str) -> Result<Value, Error> {
    transport
        .call(Surface::Owner, "reveal", json!({ "id": id }))
        .await
}

/// Lists pending approvals, optionally polling until interrupted.
pub async fn approvals(
    transport: &dyn ClientTransport,
    args: &ApprovalsArgs,
) -> Result<Value, Error> {
    let method = "approvals.list";
    let first = transport.call(Surface::Owner, method, json!({})).await?;
    if !args.watch || args.once {
        return Ok(first);
    }
    loop {
        sleep(Duration::from_secs(1)).await;
        let _latest = transport.call(Surface::Owner, method, json!({})).await?;
    }
}

/// Approves one pending request; presence is checked inside the broker.
pub async fn approve(transport: &dyn ClientTransport, args: &ApproveArgs) -> Result<Value, Error> {
    transport
        .call(
            Surface::Owner,
            "approvals.decide",
            json!({
                "approval_id": args.id,
                "approve": true,
                "ttl_override": args.ttl,
                "interpreter_approved": args.interpreter_ok,
            }),
        )
        .await
}

/// Rejects one pending request.
pub async fn reject(transport: &dyn ClientTransport, id: &str) -> Result<Value, Error> {
    transport
        .call(
            Surface::Owner,
            "approvals.decide",
            json!({ "approval_id": id, "approve": false }),
        )
        .await
}

/// Shows, applies, or evaluates policy through the owner socket.
pub async fn policy(
    transport: &dyn ClientTransport,
    command: &PolicyCommand,
) -> Result<Value, Error> {
    match command {
        PolicyCommand::Show => {
            transport
                .call(Surface::Owner, "policy.show", json!({}))
                .await
        }
        PolicyCommand::Apply(args) => {
            let text = fs::read_to_string(&args.file)
                .map_err(|error| Error::Input(format!("policy file: {error}")))?;
            transport
                .call(Surface::Owner, "policy.apply", json!({ "toml": text }))
                .await
        }
        PolicyCommand::Check(args) => {
            transport
                .call(
                    Surface::Owner,
                    "policy.check",
                    json!({
                        "principal": args.principal,
                        "item": args.item,
                        "purpose": args.purpose,
                    }),
                )
                .await
        }
    }
}

/// Revokes leases by lease, principal, item, or everything.
pub async fn revoke(transport: &dyn ClientTransport, args: &RevokeArgs) -> Result<Value, Error> {
    let (target, params) = match (&args.lease, &args.principal, &args.item, args.all) {
        (Some(id), None, None, false) => ("lease", json!({ "lease_id": id })),
        (None, Some(principal), None, false) => ("principal", json!({ "principal": principal })),
        (None, None, Some(item), false) => ("item", json!({ "id": item })),
        (None, None, None, true) => ("all", json!({})),
        _ => return Err(Error::Usage("choose exactly one revoke target".into())),
    };
    let mut params = params;
    params["target"] = json!(target);
    transport.call(Surface::Owner, "revoke", params).await
}

/// Reads audit events, verifies the chain, or computes bounded statistics.
pub async fn audit(
    transport: &dyn ClientTransport,
    command: &AuditCommand,
) -> Result<Value, Error> {
    match command {
        AuditCommand::Tail(args) => {
            transport
                .call(Surface::Owner, "audit.tail", json!({ "n": args.n }))
                .await
        }
        AuditCommand::Verify => {
            transport
                .call(Surface::Owner, "audit.verify", json!({}))
                .await
        }
        AuditCommand::Stats(args) => {
            parse_stats_window(&args.since).map_err(|error| Error::Usage(error.to_string()))?;
            transport
                .call(
                    Surface::Owner,
                    "audit.stats",
                    json!({ "since": args.since }),
                )
                .await
        }
    }
}

/// Lists, creates or removes task grants.
pub async fn grant(
    transport: &dyn ClientTransport,
    command: &GrantCommand,
) -> Result<Value, Error> {
    let (method, params) = match command {
        GrantCommand::List => ("grant.list", json!({})),
        GrantCommand::Create(args) => (
            "grant.create",
            json!({
                "item": args.item,
                "principal": args.principal,
                "limits": { "ttl_seconds": args.ttl, "max_uses": args.uses },
            }),
        ),
        GrantCommand::Revoke(args) => ("grant.revoke", json!({ "grant_id": args.id })),
    };
    transport.call(Surface::Owner, method, params).await
}

/// Connects, unlocks or removes a password manager.
pub async fn provider(
    transport: &dyn ClientTransport,
    command: &ProviderCommand,
) -> Result<Value, Error> {
    let (method, params) = match command {
        ProviderCommand::List => ("provider.list", json!({})),
        ProviderCommand::Connect(args) => (
            "provider.connect",
            json!({ "provider": args.provider, "path": args.path }),
        ),
        ProviderCommand::Disconnect(args) => {
            ("provider.disconnect", json!({ "provider": args.provider }))
        }
        ProviderCommand::Unlock(args) => (
            "provider.unlock",
            json!({ "password": read_secret(args.stdin)? }),
        ),
        ProviderCommand::Lock => ("provider.lock", json!({})),
    };
    transport.call(Surface::Owner, method, params).await
}

/// Edits one item's link and delivery settings; settings not named stay as they are.
pub async fn set(transport: &dyn ClientTransport, args: &SetArgs) -> Result<Value, Error> {
    let mut settings = serde_json::Map::new();
    if !args.hosts.is_empty() {
        settings.insert(FIELD_HTTP_HOSTS.to_owned(), json!(args.hosts.join("\n")));
    }
    for (name, value) in [
        (FIELD_HTTP_HEADER, &args.header),
        (FIELD_HTTP_PREFIX, &args.prefix),
        (FIELD_PROVIDER, &args.provider),
        (FIELD_REF, &args.reference),
        (FIELD_REF_FIELD, &args.field),
    ] {
        if let Some(value) = value {
            settings.insert(name.to_owned(), json!(value));
        }
    }
    transport
        .call(
            Surface::Owner,
            "item.patch",
            json!({ "id": args.id, "patch": { "settings": settings } }),
        )
        .await
}

/// Lists enrolled devices through the owner surface.
pub async fn devices(transport: &dyn ClientTransport) -> Result<Value, Error> {
    transport.call(Surface::Owner, "devices", json!({})).await
}

/// Imports KDBX or Bitwarden JSON by sending file bytes over the owner socket.
pub async fn import(
    transport: &dyn ClientTransport,
    command: &ImportCommand,
) -> Result<Value, Error> {
    match command {
        ImportCommand::Kdbx(args) => import_kdbx(transport, args).await,
        ImportCommand::Bitwarden(args) => import_bitwarden(transport, args).await,
    }
}

async fn import_kdbx(transport: &dyn ClientTransport, args: &KdbxArgs) -> Result<Value, Error> {
    let password = if args.stdin {
        Some(read_secret(true)?)
    } else {
        None
    };
    let data = fs::read(&args.file).map_err(|error| Error::Input(format!("kdbx file: {error}")))?;
    transport
        .call(
            Surface::Owner,
            "import",
            json!({
                "format": "kdbx",
                "data": base64::engine::general_purpose::STANDARD.encode(data),
                "keyfile": args.keyfile.as_ref().map(|path| path.to_string_lossy().into_owned()),
                "password": password,
            }),
        )
        .await
}

async fn import_bitwarden(
    transport: &dyn ClientTransport,
    args: &BitwardenArgs,
) -> Result<Value, Error> {
    if args.stdin {
        let _ = read_secret(true)?;
    }
    let data =
        fs::read(&args.file).map_err(|error| Error::Input(format!("bitwarden file: {error}")))?;
    transport
        .call(
            Surface::Owner,
            "import",
            json!({
                "format": "bitwarden",
                "data": base64::engine::general_purpose::STANDARD.encode(data),
            }),
        )
        .await
}
