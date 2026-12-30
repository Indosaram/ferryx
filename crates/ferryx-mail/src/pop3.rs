//! The POP3 mailbox the engine sees: the server's Inbox plus folders that exist only
//! here. Each message is retrieved once into `pop3_messages`; bodies and attachments are
//! read from there, and read or folder changes stay local.
//!
//! The engine numbers the unique ids and passes back the committed ones as
//! `known_remote_ids`, so "delete after download" removes a server copy only after
//! its local row was committed, on a later listing.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use ferryx_mail_core::db::SqlitePool;
use ferryx_mail_core::error::AppError;
use ferryx_mail_core::folder_normalize::FolderMetadata;
use ferryx_mail_core::imap_client::{
    socket_deadline, with_socket_deadline, BodyFetchWithMdn, ImapEnvelope,
};
use ferryx_mail_core::mailbox::pop3::{self, POP3_INBOX};
use ferryx_mail_core::mailbox::{
    store, Capabilities, ListRange, ListRequest, MailboxBackend, MessageFlag, MessageList,
    MessageRef, OutgoingMessage, Pop3Backend,
};
use rusqlite::{params, OptionalExtension};

/// The server operations this mailbox needs beyond [`MailboxBackend`].
pub(crate) trait Pop3Server: MailboxBackend {
    fn unique_ids(&self) -> Vec<String>;
    fn retrieve_raw(&mut self, uidl: &str) -> Result<Option<Vec<u8>>, AppError>;
    fn retrieve_headers(&mut self, uidl: &str) -> Result<Option<Vec<u8>>, AppError>;
    fn delete_committed(&mut self, uidls: &[String]) -> Result<(), AppError>;
    fn is_connected(&self) -> bool;
}

impl Pop3Server for Pop3Backend {
    fn unique_ids(&self) -> Vec<String> {
        self.server_ids().map(str::to_string).collect()
    }
    fn retrieve_raw(&mut self, uidl: &str) -> Result<Option<Vec<u8>>, AppError> {
        self.retrieve(uidl)
    }
    fn retrieve_headers(&mut self, uidl: &str) -> Result<Option<Vec<u8>>, AppError> {
        self.headers(uidl)
    }
    fn delete_committed(&mut self, uidls: &[String]) -> Result<(), AppError> {
        self.delete_and_quit(uidls)
    }
    fn is_connected(&self) -> bool {
        self.has_session()
    }
}

/// Folders kept only on this device, with the special use that classifies them.
const LOCAL_FOLDERS: [(&str, &str); 5] = [
    ("Sent", "\\Sent"),
    ("Drafts", "\\Drafts"),
    ("Archive", "\\Archive"),
    ("Spam", "\\Junk"),
    ("Trash", "\\Trash"),
];

pub(crate) struct Pop3Mailbox<S> {
    server: S,
    pool: SqlitePool,
    account_id: String,
    /// The caller's [`with_socket_deadline`] at creation; the listing runs outside it.
    deadline: Option<Instant>,
}

fn database(error: impl std::fmt::Display) -> AppError {
    AppError::Internal(format!("POP3 store: {error}"))
}

impl<S: Pop3Server> Pop3Mailbox<S> {
    pub(crate) fn new(server: S, pool: SqlitePool, account_id: String) -> Self {
        Self {
            server,
            pool,
            account_id,
            deadline: socket_deadline(),
        }
    }

    /// Runs `work` on a short database lease, never held across a server call.
    fn with_db<T>(
        &self,
        work: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>,
    ) -> Result<T, AppError> {
        let conn = self.pool.get().map_err(database)?;
        Ok(work(&conn)?)
    }

    fn store(&self, uidl: &str, folder: &str, raw: &[u8], complete: bool) -> Result<(), AppError> {
        let on_server = folder == POP3_INBOX;
        self.with_db(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO pop3_messages (account_id, uidl, folder, raw, complete, on_server)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![self.account_id, uidl, folder, raw, complete, on_server],
            )
            .map(drop)
        })
    }

    fn store_batch(&self, folder: &str, items: &[(String, Vec<u8>, bool)]) -> Result<(), AppError> {
        if items.is_empty() {
            return Ok(());
        }
        let on_server = folder == POP3_INBOX;
        let mut conn = self.pool.get().map_err(database)?;
        let tx = conn.transaction().map_err(database)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO pop3_messages (account_id, uidl, folder, raw, complete, on_server)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .map_err(database)?;
            for (uidl, raw, complete) in items {
                stmt.execute(params![
                    self.account_id,
                    uidl,
                    folder,
                    raw,
                    complete,
                    on_server
                ])
                .map_err(database)?;
            }
        }
        tx.commit().map_err(database)?;
        Ok(())
    }

    /// The message, or only its headers (`false`) when it is too large to keep; a large
    /// one stays on the server. An over-limit response ends the session, so it is reopened.
    fn retrieve(&mut self, uidl: &str) -> Result<Option<(Vec<u8>, bool)>, AppError> {
        match self.server.retrieve_raw(uidl) {
            Err(AppError::Validation(_)) => {
                self.server.disconnect()?;
                // Without a session nothing later can be listed, so this is not a
                // refusal of one message.
                self.server
                    .connect()
                    .map_err(|error| AppError::Network(error.to_string()))?;
                Ok(self.server.retrieve_headers(uidl)?.map(|raw| (raw, false)))
            }
            other => Ok(other?.map(|raw| (raw, true))),
        }
    }

    /// Retrieves every message not yet stored, batching SQLite commits every 200 rows (and
    /// flushing before returning on error or deadline). Returns why it stopped early; a later
    /// pass resumes there. A message the server refuses is passed over so it cannot block the
    /// ones behind it.
    fn download(&mut self) -> Result<Option<AppError>, AppError> {
        const STORE_BATCH_SIZE: usize = 200;
        self.server.connect()?;
        let mut known: HashSet<String> = self.with_db(|conn| {
            conn.prepare("SELECT uidl FROM pop3_messages WHERE account_id = ?1")?
                .query_map([&self.account_id], |row| row.get(0))?
                .collect()
        })?;
        let mut pending: Vec<(String, Vec<u8>, bool)> = Vec::new();
        for uidl in self.server.unique_ids() {
            if !known.insert(uidl.clone()) {
                continue;
            }
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.store_batch(POP3_INBOX, &pending)?;
                return Ok(Some(AppError::Network("POP3 deadline reached".into())));
            }
            match self.retrieve(&uidl) {
                Ok(Some((raw, complete))) => {
                    pending.push((uidl, raw, complete));
                    if pending.len() >= STORE_BATCH_SIZE {
                        self.store_batch(POP3_INBOX, &pending)?;
                        pending.clear();
                    }
                }
                Ok(None) => {}
                // A refusal that left the session usable.
                Err(error @ AppError::Network(_))
                    if !self.server.is_connection_broken() && self.server.is_connected() =>
                {
                    log::warn!("POP3 message could not be retrieved: {error}");
                }
                Err(error) => {
                    self.store_batch(POP3_INBOX, &pending)?;
                    return Ok(Some(error));
                }
            }
        }
        self.store_batch(POP3_INBOX, &pending)?;
        Ok(None)
    }

    /// Applies "delete after download" to the `committed` messages.
    fn delete_downloaded(&mut self, committed: &HashSet<&str>) -> Result<(), AppError> {
        if self.server.is_connection_broken() {
            return Ok(());
        }
        // An id the server lists twice does not say which copy was stored: keep both.
        let mut present: HashMap<String, u32> = HashMap::new();
        for uidl in self.server.unique_ids() {
            *present.entry(uidl).or_default() += 1;
        }
        let due: Vec<String> = self.with_db(|conn| {
            conn.prepare(
                "SELECT m.uidl FROM pop3_messages m JOIN accounts a ON a.id = m.account_id
                 WHERE m.account_id = ?1 AND a.pop3_delete_after_download = 1
                   AND m.complete = 1 AND m.on_server = 1",
            )?
            .query_map([&self.account_id], |row| row.get(0))?
            .collect()
        })?;
        let due: Vec<String> = due
            .into_iter()
            .filter(|uidl| present.get(uidl) == Some(&1) && committed.contains(uidl.as_str()))
            .collect();
        if due.is_empty() {
            return Ok(());
        }
        // A failure keeps every message on the server, to be deleted next time.
        if let Err(error) = self.server.delete_committed(&due) {
            log::warn!("POP3 delete after download did not complete: {error}");
            return Ok(());
        }
        let mut conn = self.pool.get().map_err(database)?;
        let tx = conn.transaction().map_err(database)?;
        {
            let mut stmt = tx
                .prepare(
                    "UPDATE pop3_messages SET on_server = 0 WHERE account_id = ?1 AND uidl = ?2",
                )
                .map_err(database)?;
            for uidl in &due {
                stmt.execute(params![self.account_id, uidl])
                    .map_err(database)?;
            }
        }
        tx.commit().map_err(database)?;
        Ok(())
    }

    /// Stored messages of `folder` that have no committed local row yet.
    fn uncommitted(
        &self,
        folder: &str,
        committed: &HashSet<&str>,
    ) -> Result<Vec<ImapEnvelope>, AppError> {
        let ids: Vec<(i64, String)> = self.with_db(|conn| {
            conn.prepare(
                "SELECT seq, uidl FROM pop3_messages
                 WHERE account_id = ?1 AND folder = ?2 AND raw IS NOT NULL ORDER BY seq",
            )?
            .query_map(params![self.account_id, folder], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect()
        })?;
        let mut envelopes = Vec::new();
        for (seq, uidl) in ids {
            if committed.contains(uidl.as_str()) {
                continue;
            }
            let Some(raw) = self.raw(&uidl)? else {
                continue;
            };
            let mut envelope = pop3::envelope(&uidl, &raw)?;
            // A later move is resolved by Message-ID, so every row needs one.
            if envelope.message_id.is_empty() {
                envelope.message_id = format!("<{seq}.{}@pop3.invalid>", self.account_id);
            }
            if folder != POP3_INBOX {
                envelope.flags.push("Seen".to_string());
            }
            envelopes.push(envelope);
        }
        Ok(envelopes)
    }

    fn raw(&self, uidl: &str) -> Result<Option<Vec<u8>>, AppError> {
        self.with_db(|conn| {
            conn.query_row(
                "SELECT raw FROM pop3_messages WHERE account_id = ?1 AND uidl = ?2",
                params![self.account_id, uidl],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()
            .map(Option::flatten)
        })
    }

    /// The stored row of `folder` whose `column` is `value`, numbered in that folder.
    fn moved_row(
        &self,
        folder: &str,
        column: &str,
        value: &str,
    ) -> Result<Option<MessageRef>, AppError> {
        let conn = self.pool.get().map_err(database)?;
        let found: Option<(String, String)> = conn
            .query_row(
                &format!(
                    "SELECT f.id, e.remote_id FROM emails e JOIN folders f ON f.id = e.folder_id
                     WHERE e.account_id = ?1 AND f.path = ?2 AND e.{column} = ?3
                       AND e.remote_id IS NOT NULL LIMIT 1"
                ),
                params![self.account_id, folder, value],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        found
            .map(|(folder_id, remote_id)| {
                Ok(MessageRef {
                    uid: store::assign_uid(&conn, &folder_id, &remote_id)?,
                    remote_id: Some(remote_id),
                })
            })
            .transpose()
    }
}

impl<S: Pop3Server> MailboxBackend for Pop3Mailbox<S> {
    fn capabilities(&self) -> Capabilities {
        Capabilities::POP3
    }

    /// The server is reached only to list and download, so stored mail opens offline.
    fn connect(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), AppError> {
        self.server.disconnect()
    }

    fn is_connection_broken(&self) -> bool {
        self.server.is_connection_broken()
    }

    /// The folders are fixed, so no session is opened: a second sign-in right after it
    /// would be refused by servers that impose a login delay.
    fn list_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError> {
        let mut folders = self.server.list_folders()?;
        folders.extend(LOCAL_FOLDERS.iter().map(|(name, special)| FolderMetadata {
            raw_path: name.to_string(),
            display_name: name.to_string(),
            attributes: vec![special.to_string()],
            is_selectable: true,
            is_canonical: true,
            delimiter: None,
        }));
        Ok(folders)
    }

    fn folder_epoch(&mut self, _folder: &str) -> Result<u32, AppError> {
        Ok(1)
    }

    fn list_messages(
        &mut self,
        folder: &str,
        request: ListRequest<'_>,
    ) -> Result<MessageList, AppError> {
        let committed: HashSet<&str> = request
            .known_remote_ids
            .iter()
            .map(String::as_str)
            .collect();
        if folder == POP3_INBOX {
            if let Some(error) = with_socket_deadline(self.deadline, || self.download())? {
                // Until the folder's first commit, a partial listing would make the rest
                // of the old mail arrive as new mail. What was fetched stays stored.
                if request.range == ListRange::After(0) {
                    return Err(error);
                }
                log::warn!("POP3 download stopped, the rest follows later: {error}");
            }
            with_socket_deadline(self.deadline, || self.delete_downloaded(&committed))?;
        }
        let messages = self.uncommitted(folder, &committed)?;
        Ok(MessageList {
            exists: u32::try_from(messages.len()).unwrap_or(u32::MAX),
            messages,
            epoch: 1,
            sync_state: None,
            // Local mail is never removed because the server no longer has it.
            removed: Vec::new(),
        })
    }

    fn fetch_body(
        &mut self,
        _folder: &str,
        message: &MessageRef,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        let uidl = message.remote_id.as_deref().unwrap_or_default();
        self.raw(uidl)?.map(|raw| pop3::body(&raw)).transpose()
    }

    fn fetch_attachment(
        &mut self,
        _folder: &str,
        message: &MessageRef,
        part_id: &str,
    ) -> Result<Vec<u8>, AppError> {
        let raw = self
            .raw(message.remote_id.as_deref().unwrap_or_default())?
            .ok_or_else(|| AppError::NotFound("stored POP3 message".into()))?;
        pop3::attachment(&raw, part_id)
    }

    // Flags, moves and deletions are local by design: the queued change has no
    // server side, so delivering it is complete at once.
    fn set_flag(
        &mut self,
        _folder: &str,
        _messages: &[MessageRef],
        _flag: MessageFlag,
        _value: bool,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn move_messages(
        &mut self,
        _folder: &str,
        _messages: &[MessageRef],
        _target: &str,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn delete_messages(&mut self, _folder: &str, _messages: &[MessageRef]) -> Result<(), AppError> {
        Ok(())
    }

    /// Files a sent message or draft in a local folder.
    fn append(
        &mut self,
        folder: &str,
        content: &[u8],
        _flags: &[MessageFlag],
    ) -> Result<(), AppError> {
        let id = format!("local:{}", uuid::Uuid::new_v4());
        self.store(&id, folder, content, true)
    }

    /// The UID a locally moved row takes in its target folder.
    fn find_by_message_id(
        &mut self,
        folder: &str,
        message_id: &str,
    ) -> Result<Option<MessageRef>, AppError> {
        self.moved_row(folder, "message_id", message_id)
    }

    /// A local move keeps the unique id, which copies of one message do not share.
    fn find_moved(
        &mut self,
        folder: &str,
        message_id: &str,
        remote_id: Option<&str>,
    ) -> Result<Option<MessageRef>, AppError> {
        match remote_id {
            Some(uidl) => self.moved_row(folder, "remote_id", uidl),
            None => self.find_by_message_id(folder, message_id),
        }
    }

    fn wait_for_changes(&mut self, folder: &str, timeout: Duration) -> Result<bool, AppError> {
        self.server.wait_for_changes(folder, timeout)
    }

    fn send(&mut self, message: &OutgoingMessage<'_>) -> Result<Vec<u8>, AppError> {
        self.server.send(message)
    }
}

#[cfg(test)]
#[path = "pop3_tests.rs"]
mod tests;
