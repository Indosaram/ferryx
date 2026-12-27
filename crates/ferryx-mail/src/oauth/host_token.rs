//! Token-provider authentication: accounts whose access token comes from the phone, not from a
//! refresh token in the store. Google's Android authorization client keeps the grant itself and
//! hands the app only short-lived access tokens, so before a refresh the engine asks native code
//! for a current one, in the foreground and in background work alike.

use std::sync::{Arc, RwLock};

use crate::error::{MailFfiError, Result};

/// The `oauth2_client_id` of an account whose tokens come from the host.
pub const HOST_TOKEN_CLIENT_ID: &str = "ferryx:host-token-provider";

pub struct HostTokenRequest {
    pub provider: String,
    pub email: String,
    /// The stored token being replaced; the host drops it from its cache first.
    pub rejected_token: Option<String>,
}

pub struct HostToken {
    pub access_token: String,
    /// RFC 3339; when the engine asks again.
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostTokenError {
    /// The user has to sign in visibly; a background call never shows the consent screen.
    ConsentRequired,
    Unavailable(String),
}

pub trait HostTokenProvider: Send + Sync {
    /// Blocking; never shows UI.
    fn access_token(
        &self,
        request: &HostTokenRequest,
    ) -> std::result::Result<HostToken, HostTokenError>;
}

static PROVIDER: RwLock<Option<Arc<dyn HostTokenProvider>>> = RwLock::new(None);

pub fn set_host_token_provider(provider: Arc<dyn HostTokenProvider>) {
    *PROVIDER
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(provider);
}

pub(crate) fn host_access_token(request: &HostTokenRequest) -> Result<HostToken> {
    let provider = PROVIDER
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .ok_or_else(|| {
            MailFfiError::OAuth2Refresh("this device has no token provider for the account".into())
        })?;
    provider.access_token(request).map_err(|error| match error {
        HostTokenError::ConsentRequired => {
            MailFfiError::OAuth2Refresh("consent_required: sign in to this account again".into())
        }
        HostTokenError::Unavailable(reason) => {
            MailFfiError::OAuth2Refresh(format!("host token provider: {reason}"))
        }
    })
}
