//! IMAP for reading and SMTP for sending, over the existing clients.

use std::time::Duration;

use super::{
    Capabilities, ListRange, ListRequest, MailboxAuth, MailboxBackend, MailboxConfig, MessageFlag,
    MessageList, MessageRef, OutgoingMessage,
};
use crate::error::AppError;
use crate::folder_normalize::FolderMetadata;
use crate::imap_client::{
    BodyFetchWithMdn, FolderStatus, ImapClient, ImapEnvelope, ImapSearchCriteria, UidFlagsSnapshot,
};

pub struct ImapSmtpBackend {
    /// Absent when built around a session that is already open.
    config: Option<MailboxConfig>,
    client: Option<ImapClient>,
}

impl From<ImapClient> for Box<dyn MailboxBackend> {
    fn from(client: ImapClient) -> Self {
        Box::new(ImapSmtpBackend {
            config: None,
            client: Some(client),
        })
    }
}

fn flag_name(flag: MessageFlag) -> &'static str {
    match flag {
        MessageFlag::Seen => "\\Seen",
        MessageFlag::Flagged => "\\Flagged",
        MessageFlag::Draft => "\\Draft",
    }
}

fn uids(messages: &[MessageRef]) -> Vec<u32> {
    messages.iter().map(|message| message.uid).collect()
}

impl ImapSmtpBackend {
    pub fn new(config: MailboxConfig) -> Self {
        Self {
            config: Some(config),
            client: None,
        }
    }

    fn client(&mut self) -> Result<&mut ImapClient, AppError> {
        self.client
            .as_mut()
            .ok_or_else(|| AppError::Internal("IMAP session is not open".into()))
    }
}

impl MailboxBackend for ImapSmtpBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities::ALL
    }

    fn connect(&mut self) -> Result<(), AppError> {
        if self.client.is_some() {
            return Ok(());
        }
        let (config, server) = self
            .config
            .as_ref()
            .and_then(|config| Some((config, config.incoming.as_ref()?)))
            .ok_or_else(|| AppError::Validation("No incoming mail server".into()))?;
        let client = match &config.auth {
            MailboxAuth::Password(password) => ImapClient::connect_pinned(
                &server.host,
                server.port,
                &server.encryption,
                &config.username,
                password,
                config.tls_pin_sha256.as_deref(),
            )?,
            MailboxAuth::OAuth2 { access_token } => ImapClient::connect_oauth2(
                &server.host,
                server.port,
                &server.encryption,
                &config.username,
                access_token,
            )?,
        };
        self.client = Some(client);
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), AppError> {
        match self.client.take() {
            Some(mut client) => client.logout(),
            None => Ok(()),
        }
    }

    fn is_connection_broken(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(ImapClient::is_connection_broken)
    }

    fn lists_by_uid(&self) -> bool {
        true
    }

    fn list_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError> {
        self.client()?.list_folders()
    }

    fn folder_epoch(&mut self, folder: &str) -> Result<u32, AppError> {
        self.client()?.get_uid_validity(folder)
    }

    fn folder_status(&mut self, folder: &str) -> Result<Option<FolderStatus>, AppError> {
        self.client()?.folder_status(folder)
    }

    fn validate_epoch(&mut self, folder: &str, expected: u32) -> Result<(), AppError> {
        self.client()?.validate_uid_validity(folder, expected)
    }

    fn list_messages(
        &mut self,
        folder: &str,
        request: ListRequest<'_>,
    ) -> Result<MessageList, AppError> {
        let client = self.client()?;
        let (messages, epoch, exists) = match request.range {
            ListRange::After(uid) => {
                let (messages, epoch) = client.fetch_envelopes_since_uid(folder, uid)?;
                (messages, epoch, 0)
            }
            ListRange::Recent => client.fetch_recent_envelopes(folder)?,
            ListRange::Before(uid) => {
                let (messages, epoch) = client.fetch_envelopes_before_uid(folder, uid)?;
                (messages, epoch, 0)
            }
        };
        Ok(MessageList {
            messages,
            epoch,
            exists,
            sync_state: None,
            removed: Vec::new(),
        })
    }

    fn fetch_body(
        &mut self,
        folder: &str,
        message: &MessageRef,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        self.client()?
            .fetch_body_with_mdn_by_uid(folder, message.uid)
    }

    fn fetch_bodies(
        &mut self,
        folder: &str,
        uids: &[u32],
    ) -> Result<std::collections::HashMap<u32, Option<BodyFetchWithMdn>>, AppError> {
        self.client()?.fetch_bodies_by_uids(folder, uids)
    }

    fn fetch_body_hinted(
        &mut self,
        folder: &str,
        message: &MessageRef,
        size_hint: Option<u64>,
        has_attachments: bool,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        self.client()?.fetch_body_with_mdn_by_uid_hinted(
            folder,
            message.uid,
            size_hint,
            has_attachments,
        )
    }

    fn fetch_attachment(
        &mut self,
        folder: &str,
        message: &MessageRef,
        part_id: &str,
    ) -> Result<Vec<u8>, AppError> {
        self.client()?
            .fetch_attachment(folder, message.uid, part_id)
    }

    fn message_flags(
        &mut self,
        folder: &str,
        messages: &[MessageRef],
    ) -> Result<UidFlagsSnapshot, AppError> {
        self.client()?.fetch_uid_flags(folder, &uids(messages))
    }

    fn set_flag(
        &mut self,
        folder: &str,
        messages: &[MessageRef],
        flag: MessageFlag,
        value: bool,
    ) -> Result<(), AppError> {
        let client = self.client()?;
        let flag = flag_name(flag);
        match (messages, value) {
            ([], _) => Ok(()),
            ([one], true) => client.set_flags(folder, one.uid, flag),
            ([one], false) => client.remove_flags(folder, one.uid, flag),
            (many, true) => {
                let uid_set = uids(many)
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                client.set_flags_bulk(folder, &uid_set, flag)
            }
            (many, false) => client.remove_flags_bulk(folder, &uids(many), flag),
        }
    }

    fn move_messages(
        &mut self,
        folder: &str,
        messages: &[MessageRef],
        target: &str,
    ) -> Result<(), AppError> {
        let client = self.client()?;
        match messages {
            [one] => client.move_email(folder, one.uid, target),
            many => client.move_emails_bulk(folder, &uids(many), target),
        }
    }

    fn delete_messages(&mut self, folder: &str, messages: &[MessageRef]) -> Result<(), AppError> {
        let client = self.client()?;
        match messages {
            [one] => client.delete_email(folder, one.uid),
            many => client.delete_emails_bulk(folder, &uids(many)),
        }
    }

    fn append(
        &mut self,
        folder: &str,
        content: &[u8],
        flags: &[MessageFlag],
    ) -> Result<(), AppError> {
        let flags: Vec<_> = flags
            .iter()
            .map(|flag| match flag {
                MessageFlag::Seen => imap::types::Flag::Seen,
                MessageFlag::Flagged => imap::types::Flag::Flagged,
                MessageFlag::Draft => imap::types::Flag::Draft,
            })
            .collect();
        self.client()?.append(folder, content, &flags)
    }

    fn find_by_message_id(
        &mut self,
        folder: &str,
        message_id: &str,
    ) -> Result<Option<MessageRef>, AppError> {
        Ok(self
            .client()?
            .find_uid_by_message_id(folder, message_id)?
            .map(MessageRef::from_uid))
    }

    fn search(
        &mut self,
        folder: &str,
        criteria: &ImapSearchCriteria,
        limit: usize,
    ) -> Result<(Vec<MessageRef>, u32), AppError> {
        let (found, epoch) = self.client()?.uid_search_folder(folder, criteria, limit)?;
        Ok((found.into_iter().map(MessageRef::from_uid).collect(), epoch))
    }

    fn fetch_envelopes(
        &mut self,
        folder: &str,
        messages: &[MessageRef],
    ) -> Result<Vec<ImapEnvelope>, AppError> {
        self.client()?
            .fetch_envelopes_by_uids(folder, &uids(messages))
    }

    fn create_folder(&mut self, folder: &str) -> Result<(), AppError> {
        self.client()?.create_folder(folder)
    }

    fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), AppError> {
        self.client()?.rename_folder(from, to)
    }

    fn delete_folder(&mut self, folder: &str) -> Result<(), AppError> {
        self.client()?.delete_folder(folder)
    }

    fn wait_for_changes(&mut self, folder: &str, timeout: Duration) -> Result<bool, AppError> {
        self.client()?.idle_wait(folder, timeout)
    }

    fn send(&mut self, message: &OutgoingMessage<'_>) -> Result<Vec<u8>, AppError> {
        let (config, server) = self
            .config
            .as_ref()
            .and_then(|config| Some((config, config.outgoing.as_ref()?)))
            .ok_or_else(|| AppError::Validation("No outgoing mail server".into()))?;
        let secret = match &config.auth {
            MailboxAuth::Password(password) => password.as_str(),
            MailboxAuth::OAuth2 { access_token } if message.use_xoauth2 => access_token.as_str(),
            MailboxAuth::OAuth2 { .. } => "",
        };
        crate::smtp_client::send_email_returning_message(
            &server.host,
            server.port,
            &server.encryption,
            &config.username,
            secret,
            message.use_xoauth2,
            message.from,
            message.to,
            message.cc,
            message.bcc,
            message.subject,
            message.body_text,
            message.body_html,
            message.in_reply_to,
            message.references,
            message.read_receipt_to,
            message.attachments,
            message.calendar_alternative,
            config.tls_pin_sha256.as_deref(),
        )
    }
}
