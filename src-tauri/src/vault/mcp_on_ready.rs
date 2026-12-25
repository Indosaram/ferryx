//! The broker-readiness hook for MCP auto-registration. It stays in `ferryx` because its
//! `cfg!(test)` guard has to see this crate's test builds, which a dependency's `cfg` cannot.

use ferryx_vault::mcp_register::{auto_register, AutoRegisterAction, SystemCliRunner};

/// Runs [`auto_register`] for the real home on a blocking thread and logs each outcome. Called
/// from the vault broker's readiness hook; every ready publish re-runs it, which is safe because
/// it is idempotent.
#[allow(dead_code)]
pub async fn auto_register_on_ready() {
    // A test daemon starts the broker against an isolated vault home but the real `$HOME`; it must
    // never register into the developer's agent configs.
    if cfg!(test) {
        return;
    }
    let result = ferryx_foundation::blocking::run_blocking(|| {
        Ok(auto_register(None, &SystemCliRunner::default()))
    })
    .await;
    let outcomes = match result {
        Ok(outcomes) => outcomes,
        Err(error) => {
            tracing::warn!(?error, "vault MCP auto-registration did not run");
            return;
        }
    };
    for outcome in outcomes {
        let agent = outcome.agent.as_str();
        match outcome.action {
            AutoRegisterAction::Installed {
                method,
                config_path,
            } => {
                tracing::info!(agent, ?method, config = %config_path.display(), "registered ferryx-vault MCP server");
            }
            AutoRegisterAction::Failed { code, error } => {
                tracing::warn!(agent, code, %error, "ferryx-vault MCP auto-registration failed");
            }
            action => {
                tracing::debug!(agent, ?action, "ferryx-vault MCP auto-registration skipped");
            }
        }
    }
}
