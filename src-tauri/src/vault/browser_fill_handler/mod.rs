//! Daemon-broker `browser_fill` adapter that reuses the existing browser vault fill path.
//!
//! The keyferryx broker owns authorization (policy, presence, lease, origin binding) and only
//! hands a decrypted secret to [`keyferryx_core::service::BrowserFillHandler::execute_fill`].
//! This adapter resolves the live tab origin, refuses eval-blocked / untrusted contexts, and
//! executes the same isolated-world fill script as [`crate::ipc::browser_vault::cmd_browser_vault_fill`].
//! It never logs or returns secret values; failures map to metadata-only errors at the broker
//! boundary.

use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::service::broker::{
    BrowserFillFuture, BrowserFillHandler, BrowserFillOutcome, BrowserFillRequest,
};
use keyferryx_core::service::BrokerError;
use tauri::{AppHandle, Manager, Runtime};
use zeroize::Zeroizing;

use crate::browser::vault::{fill_for_page, origin_of_page};

use crate::browser::{BrowserEngine, BrowserError, BrowserManager, TrustedBridgeKind};
use crate::ipc::browser_vault::with_store;

/// Upper bound for a fill dispatch. Broker shutdown drains in-flight requests with its own
/// timeout; this keeps a wedged webview from holding a broker connection task indefinitely.
const FILL_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound for tab-origin resolution. This is a local state lookup but we bound it anyway so
/// a poisoned/contended manager lock cannot wedge broker drain.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Ferryx GUI-backed browser fill handler.
///
/// Installed on the daemon broker only when a desktop [`BrowserManager`] is available in-process.
/// Without it the broker does not advertise `browserFill` and `browser_fill_login` stays
/// unsupported, preserving the pre-task-19 behavior.
pub struct FerryxBrowserFillHandler<R: Runtime> {
    app: AppHandle<R>,
    manager: Arc<BrowserManager>,
}

impl<R: Runtime> FerryxBrowserFillHandler<R> {
    #[must_use]
    pub fn new(app: AppHandle<R>, manager: Arc<BrowserManager>) -> Self {
        Self { app, manager }
    }

    fn resolve_tab_origin_sync(&self, tab: &str) -> Result<String, BrokerError> {
        let state = self
            .manager
            .get_state(tab)
            .map_err(|_| BrokerError::Denied)?;
        let origin = origin_of_page(&state.url).map_err(|_| BrokerError::Denied)?;
        Ok(origin.as_str().to_owned())
    }

    async fn execute_fill_inner(
        &self,
        request: BrowserFillRequest,
    ) -> Result<BrowserFillOutcome, BrokerError> {
        let tab = request.tab.clone();
        let origin = request.origin.clone();
        let item_id = request.item_id.to_string();
        let lease_id = request.lease_id.to_string();

        let state = self
            .manager
            .get_state(&tab)
            .map_err(|_| BrokerError::Denied)?;

        // The broker already verified the lease/purpose against the live origin it resolved.
        // Re-check the current tab origin at execution time to fail closed on navigation races.
        let current_origin = origin_of_page(&state.url).map_err(|_| BrokerError::Denied)?;
        if current_origin.as_str() != origin {
            return Err(BrokerError::Denied);
        }

        // F6 parity: an eval grant on the same origin lets a controller read page-world values
        // back after filling. The CLI/browser-agent vault path refuses in that case; terminal-agent
        // broker fills must refuse too. This is origin-wide and fail-closed on parse errors.
        if eval_blocks_vault_for_origin(&origin) {
            return Err(BrokerError::Denied);
        }

        let expected_origin = origin.clone();
        let app = self.app.clone();
        let script = tokio::time::timeout(
            FILL_TIMEOUT,
            with_store(&app, move |store, _| {
                let credential = store.leased_credential(&item_id, &lease_id, &expected_origin)?;
                if credential.origin.as_str() != expected_origin {
                    return Err(crate::browser::vault::VaultError::InvalidArgument(
                        "credential origin mismatch".to_owned(),
                    ));
                }
                fill_for_page(&credential, &format!("{expected_origin}/"))
            }),
        )
        .await
        .map_err(|_| fill_failure("browser fill timed out"))?
        .map_err(|_| BrokerError::Denied)?;

        let current = self
            .manager
            .get_state(&tab)
            .map_err(|_| BrokerError::Denied)?;
        if current.generation != state.generation
            || origin_of_page(&current.url).ok().as_ref() != Some(&current_origin)
            || eval_blocks_vault_for_origin(&origin)
        {
            return Err(BrokerError::Denied);
        }
        dispatch_fill_script(&self.app, &self.manager, &tab, script).await?;
        Ok(BrowserFillOutcome { filled: true })
    }
}

impl<R: Runtime> BrowserFillHandler for FerryxBrowserFillHandler<R> {
    fn redeems_browser_fill_lease(&self) -> bool {
        true
    }

    fn resolve_tab_origin<'a>(&'a self, tab: &'a str) -> BrowserFillFuture<'a, String> {
        let tab = tab.to_owned();
        Box::pin(async move {
            tokio::time::timeout(RESOLVE_TIMEOUT, async {
                self.resolve_tab_origin_sync(&tab)
            })
            .await
            .map_err(|_| fill_failure("browser tab origin lookup timed out"))?
        })
    }

    fn execute_fill<'a>(
        &'a self,
        request: BrowserFillRequest,
    ) -> BrowserFillFuture<'a, BrowserFillOutcome> {
        Box::pin(async move {
            tokio::time::timeout(FILL_TIMEOUT, self.execute_fill_inner(request))
                .await
                .map_err(|_| fill_failure("browser fill timed out"))?
        })
    }
}

/// Constant, secret-free refusal for a fill the host could not carry out. The broker maps every
/// handler failure to one error of its own and never echoes this text to the agent.
fn fill_failure(reason: &'static str) -> BrokerError {
    BrokerError::Transport(reason.to_owned())
}

fn eval_blocks_vault_for_origin(origin: &str) -> bool {
    // The browser agent authority is process-local. Any controller holding eval on this origin
    // can read back filled values from page world; block vault fills on that origin regardless of
    // which controller requested the terminal-agent fill. The check is origin-wide and
    // fail-closed on parse errors.
    crate::browser::agent::service::origin_has_eval_grant(origin)
}

async fn dispatch_fill_script<R: Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    script: Zeroizing<String>,
) -> Result<(), BrokerError> {
    let state = manager
        .get_state(browser_id)
        .map_err(|_| BrokerError::Denied)?;
    match state.engine {
        BrowserEngine::Chromium => {
            crate::ipc::browser_vault::fill_chromium(browser_id, script.to_string())
                .map_err(|_| fill_failure("browser fill dispatch failed"))
        }
        BrowserEngine::System => {
            if state.trusted_bridge != TrustedBridgeKind::Isolated {
                return Err(BrokerError::Denied);
            }
            let webview = app
                .get_webview(&state.webview_label)
                .ok_or_else(|| fill_failure("browser webview is gone"))?;
            let script_string = script.to_string();
            tokio::time::timeout(
                FILL_TIMEOUT,
                crate::browser::bridge::eval_in_world(webview, script_string),
            )
            .await
            .map_err(|_| fill_failure("browser fill timed out"))?
            .map_err(|error| match error {
                BrowserError::WebviewNotFound(_) => fill_failure("browser webview is gone"),
                _ => fill_failure("browser fill dispatch failed"),
            })?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
