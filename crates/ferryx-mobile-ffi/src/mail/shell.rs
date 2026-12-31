//! What mail and push leave to the app around them: the share sheet and the push permission, which
//! need the app's window and its notification delegate, and the app's own event channel.

use crate::push::registration::PushEnableResult;

use super::attachments::Handoff;

/// A refusal of the app. `code` is a code the phone's bridge defines, such as
/// `ATTACHMENT_NO_APP`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum ShellError {
    #[error("{message}")]
    Refused {
        code: Option<String>,
        message: String,
    },
}

impl From<uniffi::UnexpectedUniFFICallbackError> for ShellError {
    fn from(error: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Refused {
            code: None,
            message: error.to_string(),
        }
    }
}

#[uniffi::export(with_foreign)]
#[async_trait::async_trait]
pub trait MailShell: Send + Sync {
    /// Hands the attachment at `path` to the user as `name`; `false` when the user dismissed the
    /// sheet. `path` stays readable until this resolves.
    async fn hand_off(
        &self,
        path: String,
        name: String,
        action: Handoff,
    ) -> Result<bool, ShellError>;

    /// iOS: shows the permission prompt and registers with APNs. The token itself goes to
    /// `push::ios::store_token`. Android asks through its own bridge and never calls this.
    async fn enable_push(&self) -> Result<PushEnableResult, ShellError>;

    /// A sign-in that no call was waiting for has finished, well or badly.
    fn sign_in_finished(&self);
}
