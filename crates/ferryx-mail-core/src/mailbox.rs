//! The one seam between the mail engine and a mail server.
//!
//! The engine opens a [`MailboxBackend`] through [`create_backend`], selected by the
//! account's `protocol` column. Folders are named by the opaque string the backend
//! listed them with; messages by a [`MessageRef`]. Calls block.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::folder_normalize::FolderMetadata;
use crate::imap_client::{
    BodyFetchWithMdn, FolderStatus, ImapEnvelope, ImapSearchCriteria, UidFlagsSnapshot,
};
use crate::models::account::Encryption;
use crate::smtp_client::{CalendarAlternativePart, ComposeAttachment};

mod imap_smtp;
pub mod pop3;
pub mod store;
pub use imap_smtp::ImapSmtpBackend;
pub use pop3::Pop3Backend;

/// Value of `accounts.protocol`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailProtocol {
    #[default]
    Imap,
    Pop3,
    Graph,
    Ews,
    /// Written by a newer build; nothing can be done with the account here.
    Unknown,
}

impl MailProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            MailProtocol::Imap => "imap",
            MailProtocol::Pop3 => "pop3",
            MailProtocol::Graph => "graph",
            MailProtocol::Ews => "ews",
            MailProtocol::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "imap" => MailProtocol::Imap,
            "pop3" => MailProtocol::Pop3,
            "graph" => MailProtocol::Graph,
            "ews" => MailProtocol::Ews,
            _ => MailProtocol::Unknown,
        }
    }

    /// What this build can do for the protocol, known without connecting. A protocol
    /// without a backend can do nothing.
    pub fn capabilities(self) -> Capabilities {
        match self {
            MailProtocol::Imap => Capabilities::ALL,
            MailProtocol::Pop3 => Capabilities::POP3,
            // Graph has no IDLE; change notifications need a public endpoint.
            MailProtocol::Graph => Capabilities {
                watch: false,
                ..Capabilities::ALL
            },
            // EWS notifications need a long-lived subscription; folder management and
            // server search are not implemented.
            MailProtocol::Ews => Capabilities {
                manage_folders: false,
                search: false,
                watch: false,
                ..Capabilities::ALL
            },
            MailProtocol::Unknown => Capabilities::NONE,
        }
    }
}

/// The operations a backend may lack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxOperation {
    /// Open or read the mailbox at all.
    Access,
    ManageFolders,
    Flags,
    Move,
    Delete,
    Append,
    Search,
    Watch,
    Send,
}

impl std::fmt::Display for MailboxOperation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            MailboxOperation::Access => "mailbox access",
            MailboxOperation::ManageFolders => "folder management",
            MailboxOperation::Flags => "flag changes",
            MailboxOperation::Move => "moving messages",
            MailboxOperation::Delete => "deleting messages",
            MailboxOperation::Append => "adding messages",
            MailboxOperation::Search => "server search",
            MailboxOperation::Watch => "waiting for new mail",
            MailboxOperation::Send => "sending",
        })
    }
}

/// Which optional operations reach the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub manage_folders: bool,
    pub flags: bool,
    pub move_messages: bool,
    pub delete: bool,
    pub append: bool,
    pub search: bool,
    pub watch: bool,
    pub send: bool,
}

impl Capabilities {
    pub const ALL: Self = Self {
        manage_folders: true,
        flags: true,
        move_messages: true,
        delete: true,
        append: true,
        search: true,
        watch: true,
        send: true,
    };
    pub const NONE: Self = Self {
        manage_folders: false,
        flags: false,
        move_messages: false,
        delete: false,
        append: false,
        search: false,
        watch: false,
        send: false,
    };
    /// POP3 has no server-side state to change; mail is submitted over SMTP, and
    /// appended messages are filed in local folders.
    pub const POP3: Self = Self {
        append: true,
        send: true,
        ..Self::NONE
    };
}

/// How the account proves itself to its server.
#[derive(Clone)]
pub enum MailboxAuth {
    Password(String),
    OAuth2 { access_token: String },
}

/// One server message. `uid` is the numeric id of the local row; `remote_id` is the
/// backend's opaque id (`emails.remote_id`), absent for IMAP where the UID is enough.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRef {
    pub uid: u32,
    pub remote_id: Option<String>,
}

impl MessageRef {
    pub fn from_uid(uid: u32) -> Self {
        Self {
            uid,
            remote_id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageFlag {
    Seen,
    Flagged,
    Draft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRange {
    /// Messages newer than this UID; 0 asks for the newest page.
    After(u32),
    /// The newest page, with the mailbox's message count.
    Recent,
    /// The page preceding this UID.
    Before(u32),
}

#[derive(Debug, Clone, Copy)]
pub struct ListRequest<'a> {
    pub range: ListRange,
    /// The cursor a previous [`MessageList`] returned (a delta link or sync state).
    pub sync_state: Option<&'a str>,
    /// Remote ids already stored, for servers that can only list every id.
    pub known_remote_ids: &'a [String],
}

impl ListRequest<'_> {
    pub fn range(range: ListRange) -> Self {
        Self {
            range,
            sync_state: None,
            known_remote_ids: &[],
        }
    }
}

pub struct MessageList {
    pub messages: Vec<ImapEnvelope>,
    /// Nonzero and stable while message ids keep their meaning (IMAP UIDVALIDITY).
    pub epoch: u32,
    /// Messages in the folder; reported for [`ListRange::Recent`].
    pub exists: u32,
    pub sync_state: Option<String>,
    /// Remote ids the server reports as gone since `sync_state`.
    pub removed: Vec<String>,
}

/// A message to submit. The backend returns the RFC 5322 bytes the server accepted.
pub struct OutgoingMessage<'a> {
    /// Authenticate with the OAuth2 access token rather than a password.
    pub use_xoauth2: bool,
    pub from: &'a str,
    pub to: &'a [String],
    pub cc: &'a [String],
    pub bcc: &'a [String],
    pub subject: &'a str,
    pub body_text: Option<&'a str>,
    pub body_html: Option<&'a str>,
    pub in_reply_to: Option<&'a str>,
    pub references: Option<&'a str>,
    pub read_receipt_to: Option<&'a str>,
    pub attachments: &'a [ComposeAttachment],
    pub calendar_alternative: Option<&'a CalendarAlternativePart>,
}

fn unsupported<T>(operation: MailboxOperation) -> Result<T, AppError> {
    Err(AppError::Unsupported(operation))
}

/// Optional operations default to [`AppError::Unsupported`]; a backend overrides the
/// ones its [`Capabilities`] advertise.
pub trait MailboxBackend: Send {
    fn capabilities(&self) -> Capabilities;

    /// Opens and authenticates the reading session. Sending does not need it.
    fn connect(&mut self) -> Result<(), AppError>;

    /// Ends the session, committing whatever the protocol commits on exit.
    fn disconnect(&mut self) -> Result<(), AppError>;

    /// True once the transport dropped and no further call can succeed.
    fn is_connection_broken(&self) -> bool;

    /// True when UIDs are the server's own and ascending, so the engine pages by
    /// [`ListRange`] and reconciles by UID. Otherwise it asks once for what changed
    /// since the stored cursor, and the store numbers each remote id.
    fn lists_by_uid(&self) -> bool {
        false
    }

    fn list_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError>;

    fn folder_epoch(&mut self, folder: &str) -> Result<u32, AppError>;

    /// Lightweight folder status (`UIDVALIDITY`, `UIDNEXT`, `MESSAGES`, `HIGHESTMODSEQ`),
    /// when supported by the backend, used to skip redundant envelope re-fetches.
    fn folder_status(&mut self, _folder: &str) -> Result<Option<FolderStatus>, AppError> {
        Ok(None)
    }

    /// Verifies the epoch before a mutation addresses messages by id.
    fn validate_epoch(&mut self, folder: &str, expected: u32) -> Result<(), AppError> {
        if expected == 0 || self.folder_epoch(folder)? != expected {
            return Err(AppError::Validation(
                "Mailbox UIDVALIDITY changed; resync required".into(),
            ));
        }
        Ok(())
    }

    fn list_messages(
        &mut self,
        folder: &str,
        request: ListRequest<'_>,
    ) -> Result<MessageList, AppError>;

    /// `None` when the server no longer has the message or returns no body.
    fn fetch_body(
        &mut self,
        folder: &str,
        message: &MessageRef,
    ) -> Result<Option<BodyFetchWithMdn>, AppError>;

    /// Fetches bodies for multiple UID-addressed messages in one batch where the
    /// backend supports it. Defaults to calling [`fetch_body`](Self::fetch_body)
    /// one message at a time.
    fn fetch_bodies(
        &mut self,
        folder: &str,
        uids: &[u32],
    ) -> Result<std::collections::HashMap<u32, Option<BodyFetchWithMdn>>, AppError> {
        let mut out = std::collections::HashMap::with_capacity(uids.len());
        for &uid in uids {
            let body = self.fetch_body(
                folder,
                &MessageRef {
                    uid,
                    remote_id: None,
                },
            )?;
            out.insert(uid, body);
        }
        Ok(out)
    }

    /// Exports cached folder-path -> remote-folder-id mappings from a listing
    /// call so subsequent per-folder sync connections can skip re-listing folders.
    fn take_folder_ids(&mut self) -> Option<std::collections::HashMap<String, String>> {
        None
    }

    /// Seeds cached folder-path -> remote-folder-id mappings collected earlier
    /// in the same sync cycle. Backends fall back to re-listing on cache miss.
    fn seed_folder_ids(&mut self, _ids: &std::collections::HashMap<String, String>) {}

    /// Like [`Self::fetch_body`], with optional size and attachment hints from the local store
    /// so small attachment-free messages avoid an extra `BODYSTRUCTURE` probe roundtrip.
    fn fetch_body_hinted(
        &mut self,
        folder: &str,
        message: &MessageRef,
        size_hint: Option<u64>,
        has_attachments: bool,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        let _ = (size_hint, has_attachments);
        self.fetch_body(folder, message)
    }
    /// `part_id` is the one the message's envelope listed.
    fn fetch_attachment(
        &mut self,
        folder: &str,
        message: &MessageRef,
        part_id: &str,
    ) -> Result<Vec<u8>, AppError>;

    /// Read and starred state of those `messages` the server still has, keyed by
    /// [`MessageRef::uid`], with the folder's epoch.
    fn message_flags(
        &mut self,
        _folder: &str,
        _messages: &[MessageRef],
    ) -> Result<UidFlagsSnapshot, AppError> {
        unsupported(MailboxOperation::Flags)
    }

    fn set_flag(
        &mut self,
        _folder: &str,
        _messages: &[MessageRef],
        _flag: MessageFlag,
        _value: bool,
    ) -> Result<(), AppError> {
        unsupported(MailboxOperation::Flags)
    }

    fn move_messages(
        &mut self,
        _folder: &str,
        _messages: &[MessageRef],
        _target: &str,
    ) -> Result<(), AppError> {
        unsupported(MailboxOperation::Move)
    }

    /// Permanently deletes exactly `messages`.
    fn delete_messages(&mut self, _folder: &str, _messages: &[MessageRef]) -> Result<(), AppError> {
        unsupported(MailboxOperation::Delete)
    }

    fn append(
        &mut self,
        _folder: &str,
        _content: &[u8],
        _flags: &[MessageFlag],
    ) -> Result<(), AppError> {
        unsupported(MailboxOperation::Append)
    }

    /// The message a move put in `folder`; `remote_id` is the id it had in its source folder.
    fn find_moved(
        &mut self,
        folder: &str,
        message_id: &str,
        _remote_id: Option<&str>,
    ) -> Result<Option<MessageRef>, AppError> {
        self.find_by_message_id(folder, message_id)
    }

    fn find_by_message_id(
        &mut self,
        _folder: &str,
        _message_id: &str,
    ) -> Result<Option<MessageRef>, AppError> {
        unsupported(MailboxOperation::Search)
    }

    /// Matching messages, newest first and at most `limit`, with the folder's epoch.
    fn search(
        &mut self,
        _folder: &str,
        _criteria: &ImapSearchCriteria,
        _limit: usize,
    ) -> Result<(Vec<MessageRef>, u32), AppError> {
        unsupported(MailboxOperation::Search)
    }

    fn fetch_envelopes(
        &mut self,
        _folder: &str,
        _messages: &[MessageRef],
    ) -> Result<Vec<ImapEnvelope>, AppError> {
        unsupported(MailboxOperation::Search)
    }

    fn create_folder(&mut self, _folder: &str) -> Result<(), AppError> {
        unsupported(MailboxOperation::ManageFolders)
    }

    fn rename_folder(&mut self, _from: &str, _to: &str) -> Result<(), AppError> {
        unsupported(MailboxOperation::ManageFolders)
    }

    fn delete_folder(&mut self, _folder: &str) -> Result<(), AppError> {
        unsupported(MailboxOperation::ManageFolders)
    }

    /// Blocks until the folder changes (`true`) or `timeout` passes.
    fn wait_for_changes(&mut self, _folder: &str, _timeout: Duration) -> Result<bool, AppError> {
        unsupported(MailboxOperation::Watch)
    }

    fn send(&mut self, _message: &OutgoingMessage<'_>) -> Result<Vec<u8>, AppError> {
        unsupported(MailboxOperation::Send)
    }
}

#[derive(Clone)]
pub struct ServerEndpoint {
    pub host: String,
    pub port: u16,
    pub encryption: Encryption,
}

#[derive(Clone)]
pub struct MailboxConfig {
    pub protocol: MailProtocol,
    pub username: String,
    pub auth: MailboxAuth,
    /// Confirmed certificate of a server on this device.
    pub tls_pin_sha256: Option<String>,
    /// Absent when the backend is only used to send.
    pub incoming: Option<ServerEndpoint>,
    pub outgoing: Option<ServerEndpoint>,
}

/// Where a backend is chosen; Graph and EWS, built on the engine's HTTP stack, are added
/// by `ferryx_mail::account::open_backend`. Nothing is opened until a call needs it.
pub fn create_backend(config: MailboxConfig) -> Result<Box<dyn MailboxBackend>, AppError> {
    match config.protocol {
        MailProtocol::Imap => Ok(Box::new(ImapSmtpBackend::new(config))),
        MailProtocol::Pop3 => Ok(Box::new(Pop3Backend::new(config))),
        MailProtocol::Graph | MailProtocol::Ews | MailProtocol::Unknown => {
            unsupported(MailboxOperation::Access)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(protocol: MailProtocol) -> MailboxConfig {
        MailboxConfig {
            protocol,
            username: "user".into(),
            auth: MailboxAuth::Password("password".into()),
            tls_pin_sha256: None,
            incoming: None,
            outgoing: None,
        }
    }

    #[test]
    fn the_factory_refuses_a_protocol_without_a_backend() {
        for protocol in [
            MailProtocol::Graph,
            MailProtocol::Ews,
            MailProtocol::Unknown,
        ] {
            assert!(matches!(
                create_backend(config(protocol)),
                Err(AppError::Unsupported(MailboxOperation::Access))
            ));
        }
        assert_eq!(
            create_backend(config(MailProtocol::Imap))
                .unwrap()
                .capabilities(),
            Capabilities::ALL
        );
        assert_eq!(
            create_backend(config(MailProtocol::Pop3))
                .unwrap()
                .capabilities(),
            Capabilities::POP3
        );
    }

    /// Implements only what every backend must.
    struct ReadOnly;

    impl MailboxBackend for ReadOnly {
        fn capabilities(&self) -> Capabilities {
            Capabilities::NONE
        }
        fn connect(&mut self) -> Result<(), AppError> {
            Ok(())
        }
        fn disconnect(&mut self) -> Result<(), AppError> {
            Ok(())
        }
        fn is_connection_broken(&self) -> bool {
            false
        }
        fn list_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError> {
            Ok(Vec::new())
        }
        fn folder_epoch(&mut self, _folder: &str) -> Result<u32, AppError> {
            Ok(1)
        }
        fn list_messages(
            &mut self,
            _folder: &str,
            _request: ListRequest<'_>,
        ) -> Result<MessageList, AppError> {
            unsupported(MailboxOperation::Access)
        }
        fn fetch_body(
            &mut self,
            _folder: &str,
            _message: &MessageRef,
        ) -> Result<Option<BodyFetchWithMdn>, AppError> {
            Ok(None)
        }
        fn fetch_attachment(
            &mut self,
            _folder: &str,
            _message: &MessageRef,
            _part_id: &str,
        ) -> Result<Vec<u8>, AppError> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn an_absent_operation_returns_its_typed_error() {
        let message = [MessageRef::from_uid(1)];
        assert!(matches!(
            ReadOnly.set_flag("INBOX", &message, MessageFlag::Seen, true),
            Err(AppError::Unsupported(MailboxOperation::Flags))
        ));
        assert!(matches!(
            ReadOnly.move_messages("INBOX", &message, "Archive"),
            Err(AppError::Unsupported(MailboxOperation::Move))
        ));
        assert!(matches!(
            ReadOnly.create_folder("Archive"),
            Err(AppError::Unsupported(MailboxOperation::ManageFolders))
        ));
    }
}
