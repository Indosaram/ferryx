//! POP3 for reading and SMTP for sending. POP3 has one mailbox and no server-side
//! read state or folders, so only access and sending are offered.

use mail_parser::{Message, MimeHeaders};

use super::{
    Capabilities, ImapSmtpBackend, ListRequest, MailboxAuth, MailboxBackend, MailboxConfig,
    MessageList, MessageRef, OutgoingMessage,
};
use crate::error::AppError;
use crate::folder_normalize::FolderMetadata;
use crate::imap_client::{BodyFetchWithMdn, ImapAttachmentMeta, ImapEnvelope};
use crate::pop3_client::Pop3Client;

/// The only folder a POP3 server has.
pub const POP3_INBOX: &str = "INBOX";

pub struct Pop3Backend {
    config: MailboxConfig,
    client: Option<Pop3Client>,
    /// `(number, unique id)` of this session.
    listing: Vec<(u32, String)>,
}

impl Pop3Backend {
    pub fn new(config: MailboxConfig) -> Self {
        Self {
            config,
            client: None,
            listing: Vec::new(),
        }
    }

    fn client(&mut self) -> Result<&mut Pop3Client, AppError> {
        self.client
            .as_mut()
            .ok_or_else(|| AppError::Internal("POP3 session is not open".into()))
    }

    #[cfg(test)]
    pub(crate) fn open_with(&mut self, mut client: Pop3Client) -> Result<(), AppError> {
        self.listing = client.uidl()?;
        self.client = Some(client);
        Ok(())
    }

    pub fn has_session(&self) -> bool {
        self.client.is_some()
    }

    /// Unique ids the server holds, oldest first.
    pub fn server_ids(&self) -> impl Iterator<Item = &str> {
        self.listing.iter().map(|(_, uidl)| uidl.as_str())
    }

    fn number(&self, uidl: &str) -> Option<u32> {
        self.listing
            .iter()
            .find(|(_, id)| id == uidl)
            .map(|(number, _)| *number)
    }

    /// The whole message, or `None` when the server no longer has that unique id.
    pub fn retrieve(&mut self, uidl: &str) -> Result<Option<Vec<u8>>, AppError> {
        match self.number(uidl) {
            Some(number) => self.client()?.retr(number).map(Some),
            None => Ok(None),
        }
    }

    /// The headers only, for a message too large to retrieve.
    pub fn headers(&mut self, uidl: &str) -> Result<Option<Vec<u8>>, AppError> {
        match self.number(uidl) {
            Some(number) => self.client()?.top(number, 0).map(Some),
            None => Ok(None),
        }
    }

    /// Deletes those of `uidls` the server still has and ends the session, which is
    /// what commits the deletion. A session lost before that keeps every message.
    pub fn delete_and_quit(&mut self, uidls: &[String]) -> Result<(), AppError> {
        for uidl in uidls {
            if let Some(number) = self.number(uidl) {
                self.client()?.dele(number)?;
            }
        }
        self.disconnect()
    }
}

/// The envelope of a retrieved message (or of its headers). The engine assigns the
/// local UID from `remote_id`.
pub fn envelope(uidl: &str, raw: &[u8]) -> Result<ImapEnvelope, AppError> {
    let parsed = parse(raw)?;
    let header = |name: &'static str| {
        parsed
            .header_raw(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let addresses = |list: Option<&mail_parser::Address<'_>>| -> Vec<String> {
        list.map(|list| {
            list.iter()
                .filter_map(|addr| addr.address().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
    };
    let sender = parsed.from().and_then(|list| list.first());
    let attachments: Vec<_> = parsed
        .attachments()
        .enumerate()
        .map(|(index, part)| ImapAttachmentMeta {
            part_id: (index + 1).to_string(),
            filename: part.attachment_name().map(str::to_string),
            mime_type: part.content_type().map_or_else(
                || "application/octet-stream".to_string(),
                |kind| {
                    format!(
                        "{}/{}",
                        kind.ctype(),
                        kind.subtype().unwrap_or("octet-stream")
                    )
                },
            ),
            size: part.contents().len() as i64,
            content_id: part.content_id().map(str::to_string),
        })
        .collect();
    Ok(ImapEnvelope {
        internal_date: None,
        uid: 0,
        remote_id: Some(uidl.to_string()),
        message_id: header("Message-ID").unwrap_or_default(),
        in_reply_to: header("In-Reply-To"),
        subject: parsed.subject().unwrap_or_default().to_string(),
        from_address: sender
            .and_then(|addr| addr.address())
            .unwrap_or_default()
            .to_string(),
        from_name: sender.and_then(|addr| addr.name()).map(str::to_string),
        to_addresses: addresses(parsed.to()),
        cc_addresses: addresses(parsed.cc()),
        date: header("Date").unwrap_or_default(),
        flags: Vec::new(),
        size: u32::try_from(raw.len()).unwrap_or(u32::MAX),
        has_attachments: !attachments.is_empty(),
        attachments,
    })
}

/// Stands in for a message without a single header, such as an empty one. Refusing it would
/// refuse the whole folder with it.
const UNREADABLE: &[u8] = b"Subject: \r\nMIME-Version: 1.0\r\n\r\n";

fn parse(raw: &[u8]) -> Result<Message<'_>, AppError> {
    let parser = mail_parser::MessageParser::default();
    parser
        .parse(raw)
        .or_else(|| parser.parse(UNREADABLE))
        .ok_or_else(|| AppError::Internal("Failed to parse email".to_string()))
}

pub fn body(raw: &[u8]) -> Result<BodyFetchWithMdn, AppError> {
    let parsed = parse(raw)?;
    Ok(BodyFetchWithMdn {
        body_text: parsed.body_text(0).map(|text| text.to_string()),
        body_html: parsed.body_html(0).map(|html| html.to_string()),
        mdn_requested: parsed
            .header_raw("Disposition-Notification-To")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()),
    })
}

/// The decoded attachment [`envelope`] listed as `part_id`.
pub fn attachment(raw: &[u8], part_id: &str) -> Result<Vec<u8>, AppError> {
    let parsed = parse(raw)?;
    let data = part_id
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| parsed.attachments().nth(index))
        .map(|part| part.contents().to_vec());
    data.ok_or_else(|| AppError::NotFound(format!("attachment {part_id}")))
}

fn remote_id(message: &MessageRef) -> Result<&str, AppError> {
    message
        .remote_id
        .as_deref()
        .ok_or_else(|| AppError::Validation("POP3 message has no unique id".into()))
}

impl MailboxBackend for Pop3Backend {
    fn capabilities(&self) -> Capabilities {
        Capabilities::POP3
    }

    fn connect(&mut self) -> Result<(), AppError> {
        if self.client.is_some() {
            return Ok(());
        }
        let server = self
            .config
            .incoming
            .as_ref()
            .ok_or_else(|| AppError::Validation("No incoming mail server".into()))?;
        let MailboxAuth::Password(password) = &self.config.auth else {
            return Err(AppError::Validation(
                "POP3 accounts sign in with a password".into(),
            ));
        };
        let mut client = Pop3Client::connect(
            &server.host,
            server.port,
            &server.encryption,
            &self.config.username,
            password,
            self.config.tls_pin_sha256.as_deref(),
        )?;
        self.listing = client.uidl()?;
        self.client = Some(client);
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), AppError> {
        self.listing.clear();
        match self.client.take() {
            Some(mut client) if !client.is_broken() => client.quit(),
            _ => Ok(()),
        }
    }

    fn is_connection_broken(&self) -> bool {
        self.client.as_ref().is_some_and(Pop3Client::is_broken)
    }

    fn list_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError> {
        Ok(vec![FolderMetadata {
            raw_path: POP3_INBOX.to_string(),
            display_name: POP3_INBOX.to_string(),
            attributes: vec!["\\Inbox".to_string()],
            is_selectable: true,
            is_canonical: true,
            delimiter: None,
        }])
    }

    /// UIDL ids carry their own identity, so the epoch never changes.
    fn folder_epoch(&mut self, _folder: &str) -> Result<u32, AppError> {
        Ok(1)
    }

    fn list_messages(
        &mut self,
        _folder: &str,
        request: ListRequest<'_>,
    ) -> Result<MessageList, AppError> {
        let known: std::collections::HashSet<&str> = request
            .known_remote_ids
            .iter()
            .map(String::as_str)
            .collect();
        let new: Vec<String> = self
            .server_ids()
            .filter(|uidl| !known.contains(uidl))
            .map(str::to_string)
            .collect();
        let exists = self.listing.len() as u32;
        let mut messages = Vec::new();
        for uidl in &new {
            if let Some(raw) = self.retrieve(uidl)? {
                messages.push(envelope(uidl, &raw)?);
            }
        }
        Ok(MessageList {
            messages,
            epoch: 1,
            exists,
            sync_state: None,
            // A message gone from the server stays in the local mailbox.
            removed: Vec::new(),
        })
    }

    fn fetch_body(
        &mut self,
        _folder: &str,
        message: &MessageRef,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        let uidl = remote_id(message)?;
        self.retrieve(uidl)?.map(|raw| body(&raw)).transpose()
    }

    fn fetch_attachment(
        &mut self,
        _folder: &str,
        message: &MessageRef,
        part_id: &str,
    ) -> Result<Vec<u8>, AppError> {
        let uidl = remote_id(message)?;
        let raw = self
            .retrieve(uidl)?
            .ok_or_else(|| AppError::NotFound("message is no longer on the server".into()))?;
        attachment(&raw, part_id)
    }

    /// Submission is the same SMTP path an IMAP account uses.
    fn send(&mut self, message: &OutgoingMessage<'_>) -> Result<Vec<u8>, AppError> {
        ImapSmtpBackend::new(self.config.clone()).send(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mailbox::{ListRange, MailProtocol};
    use crate::pop3_client::fake::{client, commands};

    const MAIL: &str = "From: Ann <ann@example.com>\r\nTo: bob@example.com\r\n\
Subject: Report\r\nMessage-ID: <1@example.com>\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n\
hello\r\n--b\r\nContent-Type: text/plain\r\n\
Content-Disposition: attachment; filename=a.txt\r\n\r\ndata\r\n--b--\r\n";

    fn backend() -> Pop3Backend {
        Pop3Backend::new(MailboxConfig {
            protocol: MailProtocol::Pop3,
            username: "u".into(),
            auth: MailboxAuth::Password("p".into()),
            tls_pin_sha256: None,
            incoming: None,
            outgoing: None,
        })
    }

    fn request(known: &[String]) -> ListRequest<'_> {
        ListRequest {
            range: ListRange::Recent,
            sync_state: None,
            known_remote_ids: known,
        }
    }

    #[test]
    fn a_changed_uidl_is_a_new_message_and_nothing_is_reported_removed() {
        let (pop, sent) = client(&format!("+OK\r\n1 new-id\r\n.\r\n+OK\r\n{MAIL}.\r\n"));
        let mut mailbox = backend();
        mailbox.open_with(pop).unwrap();
        let known = vec!["old-id".to_string()];
        let list = mailbox.list_messages(POP3_INBOX, request(&known)).unwrap();
        assert_eq!(list.messages[0].remote_id.as_deref(), Some("new-id"));
        assert!(list.removed.is_empty());
        assert!(mailbox.retrieve("old-id").unwrap().is_none());
        assert_eq!(commands(&sent), "UIDL\r\nRETR 1\r\n");
    }

    #[test]
    fn a_known_uidl_is_not_retrieved_again() {
        let (pop, sent) = client("+OK\r\n1 a\r\n.\r\n");
        let mut mailbox = backend();
        mailbox.open_with(pop).unwrap();
        let known = vec!["a".to_string()];
        let list = mailbox.list_messages(POP3_INBOX, request(&known)).unwrap();
        assert!(list.messages.is_empty());
        assert_eq!(commands(&sent), "UIDL\r\n");
    }

    #[test]
    fn a_connection_lost_before_quit_reports_failure() {
        let (pop, sent) = client("+OK\r\n1 a\r\n.\r\n+OK\r\n");
        let mut mailbox = backend();
        mailbox.open_with(pop).unwrap();
        assert!(mailbox.delete_and_quit(&["a".to_string()]).is_err());
        assert_eq!(commands(&sent), "UIDL\r\nDELE 1\r\nQUIT\r\n");
    }

    #[test]
    fn the_envelope_body_and_attachment_come_from_the_raw_message() {
        let envelope = envelope("id", MAIL.as_bytes()).unwrap();
        assert_eq!(envelope.from_address, "ann@example.com");
        assert_eq!(envelope.subject, "Report");
        assert_eq!(envelope.message_id, "<1@example.com>");
        assert_eq!(envelope.attachments[0].filename.as_deref(), Some("a.txt"));
        assert_eq!(
            body(MAIL.as_bytes())
                .unwrap()
                .body_text
                .as_deref()
                .map(str::trim),
            Some("hello")
        );
        assert_eq!(attachment(MAIL.as_bytes(), "1").unwrap(), b"data");
        assert!(attachment(MAIL.as_bytes(), "2").is_err());
    }
}
