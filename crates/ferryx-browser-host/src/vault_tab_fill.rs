//! Approved login fills for every browser tab of this machine.
//!
//! A desktop tab is filled by the app, which redeems the approval itself. A headless tab belongs to
//! this daemon, so the daemon redeems it here and the value never leaves the process except into the
//! engine's isolated fill world.

use std::sync::{Arc, Weak};

use keyferryx_core::service::broker::{
    BrowserFillFuture, BrowserFillHandler, BrowserFillOutcome, BrowserFillRequest,
};
use keyferryx_core::service::BrokerError;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use ferryx_vault::VaultBrokerSlot;

use crate::browser::vault::autofill::fill_for_page;
use crate::browser::vault::origin::{canonicalize_origin, origin_of_page};
use crate::browser::vault::store::VaultCredential;
use crate::browser_cli::GuiBrowserFillProxy;
use crate::remote::headless_browser_backend::{is_headless_browser_id, HeadlessBrowserBackend};

/// The fill handler of a daemon.
pub struct TabFillHandler {
    app: GuiBrowserFillProxy,
    headless: Option<Arc<HeadlessBrowserBackend>>,
    vault: Weak<VaultBrokerSlot>,
}

impl TabFillHandler {
    #[must_use]
    pub fn new(
        app: GuiBrowserFillProxy,
        headless: Option<Arc<HeadlessBrowserBackend>>,
        vault: &Arc<VaultBrokerSlot>,
    ) -> Self {
        Self {
            app,
            headless,
            vault: Arc::downgrade(vault),
        }
    }

    fn headless(&self) -> Result<&HeadlessBrowserBackend, BrokerError> {
        self.headless.as_deref().ok_or(BrokerError::Denied)
    }

    fn origin(&self, tab: &str) -> Result<String, BrokerError> {
        let url = self.headless()?.page_url(tab).ok_or(BrokerError::Denied)?;
        let origin = origin_of_page(&url).map_err(|_| BrokerError::Denied)?;
        Ok(origin.as_str().to_owned())
    }

    async fn fill(&self, request: BrowserFillRequest) -> Result<BrowserFillOutcome, BrokerError> {
        if self.origin(&request.tab)? != request.origin {
            return Err(BrokerError::Denied);
        }
        let vault = self.vault.upgrade().ok_or(BrokerError::Denied)?;
        let mut redeemed = vault
            .owner(
                request.lease_id.to_string(),
                json!({
                    "method": "lease.redeem_browser_fill",
                    "params": {
                        "lease_id": request.lease_id.to_string(),
                        "item_id": request.item_id.to_string(),
                        "origin": request.origin,
                    },
                }),
            )
            .await
            .map_err(|_| BrokerError::Denied)?;
        let Some(Value::String(password)) = redeemed.get_mut("secret").map(Value::take) else {
            return Err(BrokerError::Denied);
        };
        let credential = VaultCredential {
            origin: canonicalize_origin(&request.origin).map_err(|_| BrokerError::Denied)?,
            username: Zeroizing::new(request.username.unwrap_or_default()),
            password: Zeroizing::new(password),
        };
        // The page may have moved while the approval was redeemed. The script checks once more.
        let url = self
            .headless()?
            .page_url(&request.tab)
            .ok_or(BrokerError::Denied)?;
        let script = fill_for_page(&credential, &url).map_err(|_| BrokerError::Denied)?;
        self.headless()?
            .fill_login(&request.tab, script)
            .await
            .map_err(|_| BrokerError::Transport("browser fill dispatch failed".to_owned()))?;
        Ok(BrowserFillOutcome { filled: true })
    }
}

impl BrowserFillHandler for TabFillHandler {
    fn redeems_browser_fill_lease(&self) -> bool {
        true
    }

    fn resolve_tab_origin<'a>(&'a self, tab: &'a str) -> BrowserFillFuture<'a, String> {
        if is_headless_browser_id(tab) {
            return Box::pin(async move { self.origin(tab) });
        }
        self.app.resolve_tab_origin(tab)
    }

    fn execute_fill<'a>(
        &'a self,
        request: BrowserFillRequest,
    ) -> BrowserFillFuture<'a, BrowserFillOutcome> {
        if is_headless_browser_id(&request.tab) {
            return Box::pin(self.fill(request));
        }
        self.app.execute_fill(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::headless_browser_backend::fake_engine::FakeEngine;
    use keyferryx_core::store::ItemId;
    use uuid::Uuid;

    const ORIGIN: &str = "https://example.com";

    fn request(tab: &str, lease_id: Uuid, item_id: &ItemId, origin: &str) -> BrowserFillRequest {
        BrowserFillRequest {
            principal: "agent".to_owned(),
            item_id: item_id.clone(),
            title: "Example".to_owned(),
            username: Some("me".to_owned()),
            secret: Zeroizing::new(String::new()),
            origin: origin.to_owned(),
            tab: tab.to_owned(),
            lease_id,
        }
    }

    #[tokio::test]
    async fn a_headless_tab_is_filled_once_and_only_on_the_approved_site() {
        let engine = FakeEngine::ready();
        let headless = HeadlessBrowserBackend::new(engine.clone());
        let tab = headless
            .open_tab(&format!("{ORIGIN}/login"), (1280, 800), None)
            .await
            .expect("open")
            .browser_id;
        let vault = Arc::new(VaultBrokerSlot::new());
        let handler = TabFillHandler::new(
            GuiBrowserFillProxy::new("/nonexistent/browser.sock".into()),
            Some(headless),
            &vault,
        );
        assert_eq!(handler.resolve_tab_origin(&tab).await.unwrap(), ORIGIN);
        assert!(handler.resolve_tab_origin("headless-gone").await.is_err());

        let (lease_id, item_id) = (Uuid::new_v4(), ItemId::new());
        let _waiting = vault.offer_fill_for_test(lease_id, &item_id, ORIGIN, "sentinel");
        let other = request(&tab, lease_id, &item_id, "https://other.example");
        assert!(handler.execute_fill(other).await.is_err());
        assert!(engine.fills.lock().is_empty());

        let approved = || request(&tab, lease_id, &item_id, ORIGIN);
        assert!(handler.execute_fill(approved()).await.unwrap().filled);
        assert!(handler.execute_fill(approved()).await.is_err());
        let fills = engine.fills.lock();
        assert_eq!(fills.len(), 1);
        assert!(fills[0].contains("sentinel"));
    }
}
