//! Host-side `browser_fill` proxy adapter binding [`ferryx_vault::browser_fill_proxy::BrowserFillProxy`]
//! to the desktop GUI's authenticated local browser CLI socket (`crate::ipc::browser_cli`).

use std::path::PathBuf;

use async_trait::async_trait;
use keyferryx_core::service::broker::{
    BrowserFillFuture, BrowserFillHandler, BrowserFillOutcome, BrowserFillRequest,
};

use crate::ipc::browser_cli::{BrowserCliRequest, BrowserCliResponse};

pub use ferryx_vault::browser_fill_proxy::*;

#[cfg(all(test, unix))]
mod tests;

#[derive(Clone, Debug)]
struct BrowserCliFillTransport {
    socket_path: PathBuf,
}

impl BrowserCliFillTransport {
    async fn send(
        &self,
        request: BrowserCliRequest,
    ) -> Result<BrowserCliResponse, BrowserFillBridgeError> {
        match crate::ipc::browser_cli::send_verified_browser_cli_request_at_path(
            request,
            &self.socket_path,
        )
        .await
        {
            Ok(response) => Ok(response),
            // GUI missing/unreachable/unauthorized: fail closed, no panic, no secret leak.
            Err(_) => Err(BrowserFillBridgeError::Denied),
        }
    }
}

#[async_trait]
impl BrowserFillTransport for BrowserCliFillTransport {
    async fn resolve_tab_origin(
        &self,
        browser_id: String,
    ) -> Result<String, BrowserFillBridgeError> {
        let response = self
            .send(BrowserCliRequest::VaultTabOrigin { browser_id })
            .await?;
        match response {
            BrowserCliResponse::TabOrigin { origin } => Ok(origin),
            BrowserCliResponse::Error { .. } => Err(BrowserFillBridgeError::Denied),
            _ => Err(BrowserFillBridgeError::Transport(
                "unexpected browser fill bridge reply".to_owned(),
            )),
        }
    }

    async fn execute_fill(
        &self,
        request: BrowserFillBridgeRequest,
    ) -> Result<bool, BrowserFillBridgeError> {
        let response = self
            .send(BrowserCliRequest::VaultBrokerFill {
                browser_id: request.browser_id,
                origin: request.origin,
                item_id: request.item_id,
                username: request.username,
                lease_id: request.lease_id,
            })
            .await?;
        match response {
            BrowserCliResponse::VaultBrokerFilled { filled } => Ok(filled),
            BrowserCliResponse::Error { .. } => Err(BrowserFillBridgeError::Denied),
            _ => Err(BrowserFillBridgeError::Transport(
                "unexpected browser fill bridge reply".to_owned(),
            )),
        }
    }
}

/// Forwards `browser_fill` to the desktop GUI process over the authenticated browser CLI socket.
#[derive(Clone, Debug)]
pub struct GuiBrowserFillProxy {
    inner: BrowserFillProxy<BrowserCliFillTransport>,
}

impl GuiBrowserFillProxy {
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            inner: BrowserFillProxy::new(BrowserCliFillTransport { socket_path }),
        }
    }

    /// Default proxy targeting the daemon runtime's browser CLI endpoint.
    #[must_use]
    pub fn for_runtime() -> Self {
        Self::new(crate::ipc::browser_cli::browser_cli_socket_path())
    }
}

impl BrowserFillHandler for GuiBrowserFillProxy {
    fn redeems_browser_fill_lease(&self) -> bool {
        self.inner.redeems_browser_fill_lease()
    }

    fn resolve_tab_origin<'a>(&'a self, tab: &'a str) -> BrowserFillFuture<'a, String> {
        self.inner.resolve_tab_origin(tab)
    }

    fn execute_fill<'a>(
        &'a self,
        request: BrowserFillRequest,
    ) -> BrowserFillFuture<'a, BrowserFillOutcome> {
        self.inner.execute_fill(request)
    }
}
