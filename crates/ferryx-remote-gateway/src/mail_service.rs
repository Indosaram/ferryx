//! Mail gateway seam so `ferryx-remote-gateway` serves `/api/v1/mail/*` without depending on
//! `ferryx-mail`.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

pub use ferryx_daemon_client::daemon::mail_service::{
    send_dedupe_key, MailStatus, MAIL_CAPABILITY, MAIL_SCHEDULE_HANDOFF_CAPABILITY,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_mail_proto::MailEvent;
use futures_util::future::BoxFuture;
use tokio::sync::broadcast;

/// Wire code of a mail method refused to a non-owner device or pane process.
pub const MAIL_OWNER_ONLY: &str = "MAIL_OWNER_ONLY";

/// Wire code returned when the `mail` feature is not compiled in or no mail service is registered.
pub const MAIL_FEATURE_NOT_COMPILED: &str = "MAIL_FEATURE_NOT_COMPILED";

/// Broadcast channel carrying live [`MailEvent`] frames to WebSocket subscribers.
pub type MailEventSender = broadcast::Sender<MailEvent>;

/// Gateway-facing seam implemented by `src-tauri::daemon::mail_service` when `feature = "mail"`
/// is enabled.
pub trait MailGatewayService: Send + Sync + 'static {
    fn is_enabled(&self) -> bool;

    fn call<'a>(
        &'a self,
        method: &'a str,
        args: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, IpcError>>;

    fn status(&self) -> BoxFuture<'_, MailStatus>;

    fn wait_until_opened(&self) -> BoxFuture<'_, MailEventSender>;

    fn ensure_open(&self) -> BoxFuture<'_, Result<MailEventSender, IpcError>>;

    fn cached_attachment(&self, path: &str) -> Result<PathBuf, IpcError>;

    /// This computer's accounts as `(id, address)`, opening the mail store.
    fn accounts(&self) -> BoxFuture<'_, Result<Vec<(String, String)>, IpcError>>;
}

/// Default mail gateway service when `feature = "mail"` is disabled or unregistered.
pub struct DisabledMailGatewayService;

fn not_compiled() -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(MAIL_FEATURE_NOT_COMPILED.into()),
        "mail is not compiled in this build",
    )
}

impl MailGatewayService for DisabledMailGatewayService {
    fn is_enabled(&self) -> bool {
        false
    }

    fn call<'a>(
        &'a self,
        _method: &'a str,
        _args: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, IpcError>> {
        Box::pin(async { Err(not_compiled()) })
    }

    fn status(&self) -> BoxFuture<'_, MailStatus> {
        Box::pin(async {
            MailStatus {
                configured: false,
                opened: false,
            }
        })
    }

    fn wait_until_opened(&self) -> BoxFuture<'_, MailEventSender> {
        Box::pin(std::future::pending())
    }

    fn ensure_open(&self) -> BoxFuture<'_, Result<MailEventSender, IpcError>> {
        Box::pin(async { Err(not_compiled()) })
    }

    fn cached_attachment(&self, _path: &str) -> Result<PathBuf, IpcError> {
        Err(not_compiled())
    }

    fn accounts(&self) -> BoxFuture<'_, Result<Vec<(String, String)>, IpcError>> {
        Box::pin(async { Err(not_compiled()) })
    }
}

static MAIL_SERVICE: OnceLock<Arc<dyn MailGatewayService>> = OnceLock::new();
static DISABLED_MAIL_SERVICE: DisabledMailGatewayService = DisabledMailGatewayService;

/// Registers the process-wide mail gateway implementation (idempotent: first registration wins).
pub fn register_mail_gateway_service(service: Arc<dyn MailGatewayService>) {
    let _ = MAIL_SERVICE.set(service);
}

/// Returns the registered mail gateway service, or [`DisabledMailGatewayService`] if none is set.
pub fn mail_gateway_service() -> &'static dyn MailGatewayService {
    MAIL_SERVICE
        .get()
        .map(|service| service.as_ref())
        .unwrap_or(&DISABLED_MAIL_SERVICE)
}
