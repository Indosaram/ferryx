//! The process-wide web login service.

use super::*;

/// This process's web login service, set once by [`ensure_web_login_service`].
pub(super) static WEB_LOGIN_SERVICE: std::sync::OnceLock<
    Arc<crate::remote::web_login::WebLoginService>,
> = std::sync::OnceLock::new();

/// The web login service whose tickets and cookies this process's gateway honours, once the
/// gateway has loaded it. A ticket is redeemable only if it was minted here.
#[cfg(feature = "desktop")]
pub(crate) fn shared_web_login_service() -> Option<Arc<crate::remote::web_login::WebLoginService>> {
    WEB_LOGIN_SERVICE.get().map(Arc::clone)
}

/// The process's web login service for a test, loaded from a key under `data_dir` unless an
/// earlier test already loaded one: the service is process-wide, as in the gateway.
#[cfg(test)]
pub(crate) fn install_test_web_login_service(
    data_dir: &std::path::Path,
) -> Arc<crate::remote::web_login::WebLoginService> {
    Arc::clone(WEB_LOGIN_SERVICE.get_or_init(|| {
        Arc::new(
            crate::remote::web_login::WebLoginService::load_or_create(
                crate::remote::web_login::web_login_hmac_path(data_dir),
                Arc::new(crate::remote::web_login::SystemWebLoginClock),
            )
            .expect("web login key"),
        )
    }))
}

/// Loads the web login service once from the signing key in the Ferryx data directory, the same
/// file the desktop's `Open in browser` reads, so a session cookie signed by either process
/// verifies at the other. The key file is read on a blocking worker.
pub(super) async fn ensure_web_login_service(
) -> Option<Arc<crate::remote::web_login::WebLoginService>> {
    if let Some(service) = WEB_LOGIN_SERVICE.get() {
        return Some(Arc::clone(service));
    }
    let data_dir = crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))?;
    let loaded = crate::ipc::run_blocking(move || {
        crate::remote::web_login::WebLoginService::load_or_create(
            crate::remote::web_login::web_login_hmac_path(&data_dir),
            Arc::new(crate::remote::web_login::SystemWebLoginClock),
        )
        .map_err(crate::ipc::IpcError::internal)
    })
    .await;
    match loaded {
        Ok(service) => Some(Arc::clone(
            WEB_LOGIN_SERVICE.get_or_init(|| Arc::new(service)),
        )),
        Err(error) => {
            tracing::error!(error = %error.message, "Web login key unavailable; browser login is disabled");
            None
        }
    }
}
