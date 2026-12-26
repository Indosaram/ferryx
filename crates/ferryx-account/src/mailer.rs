use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailerError {
    // The Display text is the detail only: every wire and CLI site prefixes `MAIL_FAILED`
    // itself, so `#[error("MAIL_FAILED: {0}")]` produced `MAIL_FAILED: MAIL_FAILED: ...`.
    #[error("{0}")]
    MailFailed(String),
}

impl MailerError {
    pub const CODE: &'static str = "MAIL_FAILED";

    pub fn code(&self) -> &'static str {
        match self {
            MailerError::MailFailed(_) => Self::CODE,
        }
    }

    pub fn mail_failed(message: impl Into<String>) -> Self {
        Self::MailFailed(message.into())
    }
}

impl From<std::io::Error> for MailerError {
    fn from(err: std::io::Error) -> Self {
        Self::mail_failed(err.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingNoticeType {
    GraceStarted,
    DayBefore,
    Stopped,
    Recovered,
}

impl BillingNoticeType {
    pub fn as_str(&self) -> &'static str {
        match self {
            BillingNoticeType::GraceStarted => "grace_started",
            BillingNoticeType::DayBefore => "day_before",
            BillingNoticeType::Stopped => "stopped",
            BillingNoticeType::Recovered => "recovered",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BillingMessage {
    pub to: String,
    pub notice_type: BillingNoticeType,
    pub subject: String,
    pub body_text: String,
    pub body_html: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portal_url: Option<String>,
}

pub trait Mailer: Send + Sync {
    fn send_magic_link(&self, to: &str, url: &str) -> Result<(), MailerError>;

    /// Sends the machine-approval link. Following this link authorizes a computer; it never
    /// creates a browser session, so it must not be worded as a sign-in. Mailers that only
    /// transport a URL keep the default delegation.
    fn send_approval_link(&self, to: &str, url: &str) -> Result<(), MailerError> {
        self.send_magic_link(to, url)
    }

    fn send_billing_notice(&self, message: &BillingMessage) -> Result<(), MailerError> {
        let _ = message;
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct FileMailer {
    mail_dir: Option<PathBuf>,
}

impl FileMailer {
    pub fn new() -> Self {
        Self { mail_dir: None }
    }

    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            mail_dir: Some(dir.into()),
        }
    }

    fn resolve_dir(&self) -> Result<PathBuf, MailerError> {
        if let Some(dir) = &self.mail_dir {
            return Ok(dir.clone());
        }
        match std::env::var("FERRYX_MAIL_DIR") {
            Ok(val) if !val.trim().is_empty() => Ok(PathBuf::from(val.trim())),
            _ => Err(MailerError::mail_failed(
                "FERRYX_MAIL_DIR is not set or empty",
            )),
        }
    }
}

impl Mailer for FileMailer {
    fn send_magic_link(&self, _to: &str, url: &str) -> Result<(), MailerError> {
        let dir = self.resolve_dir()?;

        if !dir.exists() {
            if let Some(parent) = dir.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    return Err(MailerError::mail_failed(format!(
                        "Parent directory does not exist: {}",
                        parent.display()
                    )));
                }
            }
            std::fs::create_dir_all(&dir).map_err(|e| {
                MailerError::mail_failed(format!("Failed to create mail directory: {e}"))
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
        }

        if !dir.is_dir() {
            return Err(MailerError::mail_failed(format!(
                "Path is not a directory: {}",
                dir.display()
            )));
        }

        let file_name = format!(
            "magic-link-{}-{}.txt",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            uuid::Uuid::new_v4()
        );
        let file_path = dir.join(file_name);

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        use std::io::Write as _;
        let mut file = options
            .open(&file_path)
            .map_err(|e| MailerError::mail_failed(format!("Failed to create file: {e}")))?;

        file.write_all(url.as_bytes())
            .map_err(|e| MailerError::mail_failed(format!("Failed to write content: {e}")))?;

        file.flush()
            .map_err(|e| MailerError::mail_failed(format!("Failed to flush file: {e}")))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| MailerError::mail_failed(format!("Failed to set permissions: {e}")))?;
        }

        Ok(())
    }

    fn send_billing_notice(&self, message: &BillingMessage) -> Result<(), MailerError> {
        let dir = self.resolve_dir()?;

        if !dir.exists() {
            if let Some(parent) = dir.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    return Err(MailerError::mail_failed(format!(
                        "Parent directory does not exist: {}",
                        parent.display()
                    )));
                }
            }
            std::fs::create_dir_all(&dir).map_err(|e| {
                MailerError::mail_failed(format!("Failed to create mail directory: {e}"))
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
        }

        if !dir.is_dir() {
            return Err(MailerError::mail_failed(format!(
                "Path is not a directory: {}",
                dir.display()
            )));
        }

        let file_name = format!(
            "billing-notice-{}-{}-{}.json",
            message.notice_type.as_str(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            uuid::Uuid::new_v4()
        );
        let file_path = dir.join(file_name);

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        let json_bytes = serde_json::to_vec_pretty(message).map_err(|e| {
            MailerError::mail_failed(format!("Failed to serialize billing message: {e}"))
        })?;

        use std::io::Write as _;
        let mut file = options
            .open(&file_path)
            .map_err(|e| MailerError::mail_failed(format!("Failed to create file: {e}")))?;

        file.write_all(&json_bytes)
            .map_err(|e| MailerError::mail_failed(format!("Failed to write content: {e}")))?;

        file.flush()
            .map_err(|e| MailerError::mail_failed(format!("Failed to flush file: {e}")))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| MailerError::mail_failed(format!("Failed to set permissions: {e}")))?;
        }

        Ok(())
    }
}

fn block_on_send(
    fut: impl std::future::Future<Output = Result<(), MailerError>>,
) -> Result<(), MailerError> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| handle.block_on(fut))
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| MailerError::mail_failed(e.to_string()))?
            .block_on(fut)
    }
}

fn make_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

fn resend_payload(from_address: &str, to: &str, url: &str) -> serde_json::Value {
    serde_json::json!({
        "from": from_address,
        "to": [to],
        "subject": "Sign in to Ferryx",
        "html": format!("<div style=\"font-family:sans-serif;max-width:500px;margin:0 auto;padding:20px;\"><h2>Sign in to Ferryx</h2><p>Click the button below to authorize this machine:</p><p><a href=\"{url}\" style=\"display:inline-block;padding:12px 24px;background:#10b981;color:#ffffff;text-decoration:none;border-radius:6px;font-weight:bold;\">Authorize Machine</a></p><p style=\"color:#666;font-size:12px;\">Or copy and paste this link into your browser:<br/><a href=\"{url}\">{url}</a></p></div>")
    })
}

fn resend_approval_payload(from_address: &str, to: &str, url: &str) -> serde_json::Value {
    let html = format!(
        r#"<div style="background:#f6f7f9;padding:32px 16px;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;">
<div style="max-width:480px;margin:0 auto;background:#ffffff;border:1px solid #e5e7eb;border-radius:14px;padding:28px;">
<p style="margin:0 0 20px;font-size:12px;font-weight:600;letter-spacing:.08em;text-transform:uppercase;color:#10b981;">Ferryx</p>
<h1 style="margin:0 0 10px;font-size:21px;line-height:1.3;color:#111827;">Approve this computer</h1>
<p style="margin:0 0 22px;font-size:14px;line-height:1.6;color:#4b5563;">A computer is asking to join your Ferryx account. Approve it only if you just started this yourself and the code on its screen matches.</p>
<p style="margin:0 0 24px;"><a href="{url}" style="display:inline-block;padding:13px 26px;background:#10b981;color:#ffffff;text-decoration:none;border-radius:8px;font-weight:600;font-size:15px;">Approve this computer</a></p>
<p style="margin:0;font-size:13px;line-height:1.6;color:#4b5563;">Approving does not sign you in to Ferryx here. Open the link, confirm, then go back to your terminal — the computer finishes enrolling on its own.</p>
<p style="margin:20px 0 0;padding-top:16px;border-top:1px solid #eef0f3;font-size:12px;line-height:1.6;color:#9ca3af;">If you did not request this, ignore this email and the code expires in 15 minutes.<br/><a href="{url}" style="color:#9ca3af;">{url}</a></p>
</div></div>"#
    );
    serde_json::json!({
        "from": from_address,
        "to": [to],
        "subject": "Approve this computer for Ferryx",
        "html": html,
    })
}

fn resend_billing_payload(from_address: &str, message: &BillingMessage) -> serde_json::Value {
    serde_json::json!({
        "from": from_address,
        "to": [&message.to],
        "subject": &message.subject,
        "html": &message.body_html,
        "text": &message.body_text,
    })
}

fn webhook_payload(to: &str, url: &str) -> serde_json::Value {
    serde_json::json!({ "to": to, "url": url })
}

/// The approval kind travels with the URL so a self-hosted webhook sends approval wording instead
/// of reusing its sign-in template: following an approval link never signs the browser in.
fn webhook_approval_payload(to: &str, url: &str) -> serde_json::Value {
    serde_json::json!({ "to": to, "url": url, "kind": "approval" })
}

fn webhook_billing_payload(message: &BillingMessage) -> serde_json::Value {
    serde_json::json!({
        "event": "billing_notice",
        "to": &message.to,
        "noticeType": message.notice_type.as_str(),
        "subject": &message.subject,
        "bodyText": &message.body_text,
        "bodyHtml": &message.body_html,
        "deadline": message.deadline,
        "portalUrl": &message.portal_url,
    })
}

#[derive(Debug, Clone)]
pub struct ResendMailer {
    api_key: String,
    from_address: String,
    client: reqwest::Client,
}

impl ResendMailer {
    pub fn new(api_key: impl Into<String>, from_address: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            from_address: from_address.into(),
            client: make_http_client(),
        }
    }

    fn post_email(&self, payload: serde_json::Value) -> Result<(), MailerError> {
        let fut = async {
            let resp = self
                .client
                .post("https://api.resend.com/emails")
                .bearer_auth(&self.api_key)
                .json(&payload)
                .send()
                .await
                .map_err(|e| MailerError::mail_failed(e.to_string()))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(MailerError::mail_failed(format!(
                    "Resend API error {status}: {body}"
                )));
            }
            Ok(())
        };
        block_on_send(fut)
    }
}

impl Mailer for ResendMailer {
    fn send_magic_link(&self, to: &str, url: &str) -> Result<(), MailerError> {
        self.post_email(resend_payload(&self.from_address, to, url))
    }

    fn send_approval_link(&self, to: &str, url: &str) -> Result<(), MailerError> {
        self.post_email(resend_approval_payload(&self.from_address, to, url))
    }

    fn send_billing_notice(&self, message: &BillingMessage) -> Result<(), MailerError> {
        self.post_email(resend_billing_payload(&self.from_address, message))
    }
}

#[derive(Debug, Clone)]
pub struct WebhookMailer {
    url: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl WebhookMailer {
    pub fn new(url: impl Into<String>, token: Option<String>) -> Self {
        Self {
            url: url.into(),
            token: token.filter(|t| !t.trim().is_empty()),
            client: make_http_client(),
        }
    }
}

impl Mailer for WebhookMailer {
    fn send_magic_link(&self, to: &str, url: &str) -> Result<(), MailerError> {
        self.post(webhook_payload(to, url))
    }

    fn send_approval_link(&self, to: &str, url: &str) -> Result<(), MailerError> {
        self.post(webhook_approval_payload(to, url))
    }

    fn send_billing_notice(&self, message: &BillingMessage) -> Result<(), MailerError> {
        self.post(webhook_billing_payload(message))
    }
}

impl WebhookMailer {
    fn post(&self, payload: serde_json::Value) -> Result<(), MailerError> {
        let fut = async {
            let mut req = self.client.post(&self.url).json(&payload);
            if let Some(token) = &self.token {
                req = req.bearer_auth(token);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| MailerError::mail_failed(e.to_string()))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(MailerError::mail_failed(format!(
                    "Webhook API error {status}: {body}"
                )));
            }
            Ok(())
        };
        block_on_send(fut)
    }
}

pub fn create_production_mailer(fallback_dir: Option<PathBuf>) -> Arc<dyn Mailer> {
    if let Ok(key) = std::env::var("RESEND_API_KEY") {
        if !key.is_empty() {
            let from_address = std::env::var("FERRYX_MAIL_FROM")
                .unwrap_or_else(|_| "Ferryx <login@ferryx.dev>".to_string());
            return Arc::new(ResendMailer::new(key, from_address));
        }
    }
    if let Ok(webhook) = std::env::var("FERRYX_MAIL_WEBHOOK_URL") {
        if !webhook.is_empty() {
            let token = std::env::var("FERRYX_MAIL_WEBHOOK_TOKEN").ok();
            return Arc::new(WebhookMailer::new(webhook, token));
        }
    }
    Arc::new(FileMailer::with_dir(
        fallback_dir.unwrap_or_else(|| PathBuf::from("mail")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard};

    static MAIL_DIR_ENV_LOCK: Mutex<()> = Mutex::new(());

    fn lock_mail_dir_env() -> MutexGuard<'static, ()> {
        MAIL_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn file_mailer_writes_link() {
        let temp_dir =
            std::env::temp_dir().join(format!("ferryx-test-mail-{}", uuid::Uuid::new_v4()));
        let mailer = FileMailer::with_dir(&temp_dir);

        let test_url = "https://ferryx.dev/auth/magic?token=deadbeef12345678";
        let res = mailer.send_magic_link("alice@example.com", test_url);
        assert!(res.is_ok(), "send_magic_link should succeed");

        let entries: Vec<_> = std::fs::read_dir(&temp_dir)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .collect();

        assert_eq!(entries.len(), 1, "Exactly one file should be created");
        let file_path = entries[0].path();
        let content = std::fs::read_to_string(&file_path).expect("read file");
        assert_eq!(content, test_url, "One file contains the exact URL");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&file_path).expect("metadata");
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "File permissions must be 0600"
            );
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn file_mailer_writes_billing_notice() {
        let temp_dir =
            std::env::temp_dir().join(format!("ferryx-test-mail-notice-{}", uuid::Uuid::new_v4()));
        let mailer = FileMailer::with_dir(&temp_dir);

        let msg = BillingMessage {
            to: "alice@example.com".into(),
            notice_type: BillingNoticeType::GraceStarted,
            subject: "Action Required: Grace Period Started".into(),
            body_text: "Your grace period has started.".into(),
            body_html: "<p>Your grace period has started.</p>".into(),
            deadline: Some(1700000000),
            portal_url: Some("https://portal.example.com".into()),
        };

        let res = mailer.send_billing_notice(&msg);
        assert!(res.is_ok(), "send_billing_notice should succeed");

        let entries: Vec<_> = std::fs::read_dir(&temp_dir)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .collect();

        assert_eq!(
            entries.len(),
            1,
            "Exactly one notice file should be created"
        );
        let file_path = entries[0].path();
        let file_name = file_path.file_name().unwrap().to_string_lossy();
        assert!(
            file_name.starts_with("billing-notice-grace_started-"),
            "File name must include notice type prefix"
        );

        let content = std::fs::read_to_string(&file_path).expect("read file");
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("parse json");
        assert_eq!(parsed["to"], "alice@example.com");
        assert_eq!(parsed["noticeType"], "grace_started");
        assert_eq!(parsed["deadline"], 1700000000);
        assert_eq!(parsed["portalUrl"], "https://portal.example.com");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&file_path).expect("metadata");
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "File permissions must be 0600"
            );
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn file_mailer_writes_link_env_dir() {
        let _guard = lock_mail_dir_env();
        let temp_dir =
            std::env::temp_dir().join(format!("ferryx-test-mail-env-{}", uuid::Uuid::new_v4()));
        std::env::set_var("FERRYX_MAIL_DIR", &temp_dir);

        let mailer = FileMailer::new();
        let test_url = "https://ferryx.dev/auth/magic?token=envtest987654";
        let res = mailer.send_magic_link("bob@example.com", test_url);
        assert!(res.is_ok(), "send_magic_link with env var should succeed");

        let entries: Vec<_> = std::fs::read_dir(&temp_dir)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .collect();

        assert_eq!(entries.len(), 1, "Exactly one file should be created");
        let content = std::fs::read_to_string(entries[0].path()).expect("read file");
        assert_eq!(content, test_url);

        let _ = std::fs::remove_dir_all(&temp_dir);
        std::env::remove_var("FERRYX_MAIL_DIR");
    }

    #[test]
    fn file_mailer_writes_link_missing_parent_returns_mail_failed() {
        let _guard = lock_mail_dir_env();
        let missing_parent = std::env::temp_dir()
            .join(format!("nonexistent-parent-{}", uuid::Uuid::new_v4()))
            .join("sub")
            .join("mail");
        std::env::set_var("FERRYX_MAIL_DIR", &missing_parent);

        let mailer = FileMailer::new();
        let res = mailer.send_magic_link(
            "charlie@example.com",
            "https://ferryx.dev/auth/magic?token=fail",
        );
        assert!(res.is_err(), "Must fail when parent directory is missing");
        let err = res.unwrap_err();
        assert_eq!(err.code(), "MAIL_FAILED", "Error code must be MAIL_FAILED");
        std::env::remove_var("FERRYX_MAIL_DIR");
    }

    #[test]
    fn file_mailer_writes_link_failing_double_creates_no_session() {
        struct FailingMailerDouble;
        impl Mailer for FailingMailerDouble {
            fn send_magic_link(&self, _to: &str, _url: &str) -> Result<(), MailerError> {
                Err(MailerError::mail_failed("Simulated mail transport failure"))
            }
        }

        struct LoginRequestService<M: Mailer> {
            mailer: M,
            sessions_created: AtomicUsize,
        }

        impl<M: Mailer> LoginRequestService<M> {
            fn request_login(&self, email: &str, url: &str) -> Result<(), MailerError> {
                self.mailer.send_magic_link(email, url)?;
                self.sessions_created.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let service = LoginRequestService {
            mailer: FailingMailerDouble,
            sessions_created: AtomicUsize::new(0),
        };

        let result = service.request_login(
            "dave@example.com",
            "https://ferryx.dev/auth/magic?token=xyz",
        );
        assert!(
            result.is_err(),
            "Service request_login should fail on failing mailer"
        );
        let err = result.unwrap_err();
        assert_eq!(err.code(), "MAIL_FAILED", "Error code must be MAIL_FAILED");
        assert_eq!(
            service.sessions_created.load(Ordering::SeqCst),
            0,
            "A failing mailer double returns MAIL_FAILED and creates no session"
        );
    }

    #[test]
    fn resend_payload_generation() {
        let url = "https://relay.ferryx.dev/auth/magic?token=deadbeef12345678";
        let payload = resend_payload("Ferryx <login@ferryx.dev>", "alice@example.com", url);

        assert_eq!(payload["from"], "Ferryx <login@ferryx.dev>");
        assert_eq!(payload["to"], serde_json::json!(["alice@example.com"]));
        assert_eq!(payload["subject"], "Sign in to Ferryx");

        let html = payload["html"].as_str().expect("html must be a string");
        assert!(html.contains(url), "html must embed the magic link URL");
        assert!(
            html.contains("Authorize Machine"),
            "html must contain the authorize button label"
        );
        assert!(
            html.contains("background:#10b981"),
            "html must contain the button styling"
        );
    }

    #[test]
    fn resend_approval_payload_is_not_sign_in_copy() {
        let url =
            "https://relay.ferryx.dev/api/account/v1/device/approve?code=ABCD-EFGH&token=deadbeef";
        let payload =
            resend_approval_payload("Ferryx <login@ferryx.dev>", "alice@example.com", url);

        // Approving a machine never signs the browser in, so the copy must not promise a sign-in.
        assert_eq!(payload["subject"], "Approve this computer for Ferryx");
        let html = payload["html"].as_str().expect("html must be a string");
        assert!(html.contains(url), "html must embed the approval URL");
        assert!(
            html.contains("Approve this computer"),
            "the button names the real action"
        );
        assert!(
            html.contains("does not sign you in"),
            "the copy must say approving is not signing in"
        );
        assert!(
            !html.contains("Sign in to Ferryx"),
            "the approval email must not reuse the sign-in heading"
        );
    }

    #[test]
    fn webhook_approval_payload_is_tagged_as_approval() {
        let payload = webhook_approval_payload(
            "bob@example.com",
            "https://relay.test/approve?code=ABCD-EFGH",
        );
        assert_eq!(payload["kind"], "approval");
        assert_eq!(payload["to"], "bob@example.com");
    }

    #[test]
    fn resend_billing_payload_generation() {
        let msg = BillingMessage {
            to: "bob@example.com".into(),
            notice_type: BillingNoticeType::DayBefore,
            subject: "Urgent: 24 Hours Remaining".into(),
            body_text: "Notice body plain text".into(),
            body_html: "<p>Notice body html</p>".into(),
            deadline: Some(1700000000),
            portal_url: Some("https://portal.example.com".into()),
        };
        let payload = resend_billing_payload("Ferryx <billing@ferryx.dev>", &msg);
        assert_eq!(payload["from"], "Ferryx <billing@ferryx.dev>");
        assert_eq!(payload["to"], serde_json::json!(["bob@example.com"]));
        assert_eq!(payload["subject"], "Urgent: 24 Hours Remaining");
        assert_eq!(payload["text"], "Notice body plain text");
        assert_eq!(payload["html"], "<p>Notice body html</p>");
    }

    #[test]
    fn webhook_payload_generation() {
        let payload = webhook_payload(
            "bob@example.com",
            "https://relay.ferryx.dev/auth/magic?token=xyz",
        );
        assert_eq!(payload["to"], "bob@example.com");
        assert_eq!(
            payload["url"],
            "https://relay.ferryx.dev/auth/magic?token=xyz"
        );
    }

    #[test]
    fn webhook_billing_payload_generation() {
        let msg = BillingMessage {
            to: "carol@example.com".into(),
            notice_type: BillingNoticeType::Stopped,
            subject: "Account Suspended".into(),
            body_text: "Service suspended text".into(),
            body_html: "<p>Service suspended html</p>".into(),
            deadline: None,
            portal_url: Some("https://portal.example.com/manage".into()),
        };
        let payload = webhook_billing_payload(&msg);
        assert_eq!(payload["event"], "billing_notice");
        assert_eq!(payload["to"], "carol@example.com");
        assert_eq!(payload["noticeType"], "stopped");
        assert_eq!(payload["subject"], "Account Suspended");
        assert_eq!(payload["bodyText"], "Service suspended text");
        assert_eq!(payload["bodyHtml"], "<p>Service suspended html</p>");
        assert_eq!(payload["deadline"], serde_json::Value::Null);
        assert_eq!(payload["portalUrl"], "https://portal.example.com/manage");
    }

    #[test]
    fn create_production_mailer_falls_back_to_file_mailer() {
        const KEYS: [&str; 3] = [
            "RESEND_API_KEY",
            "FERRYX_MAIL_WEBHOOK_URL",
            "FERRYX_MAIL_WEBHOOK_TOKEN",
        ];
        // Never select a real provider inherited from the developer's environment.
        // Keep the guard alive through every assertion, including panic unwinding.
        let _env_lock = lock_mail_dir_env();
        struct RestoreProviderEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for RestoreProviderEnv {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
        let _restore = RestoreProviderEnv(
            KEYS.iter()
                .map(|&key| (key, std::env::var_os(key)))
                .collect(),
        );
        for key in KEYS {
            std::env::remove_var(key);
        }
        assert!(KEYS.iter().all(|key| std::env::var_os(key).is_none()));

        let temp_dir =
            std::env::temp_dir().join(format!("ferryx-test-prod-mail-{}", uuid::Uuid::new_v4()));
        let mailer = create_production_mailer(Some(temp_dir.clone()));
        let url = "https://ferryx.dev/auth/magic?token=prodtest987654";
        let res = mailer.send_magic_link("erin@example.com", url);
        assert!(
            res.is_ok(),
            "fallback FileMailer should write the link: {res:?}"
        );

        let entries: Vec<_> = std::fs::read_dir(&temp_dir)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(entries.len(), 1, "Exactly one file should be created");
        let content = std::fs::read_to_string(entries[0].path()).expect("read file");
        assert_eq!(content, url);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
