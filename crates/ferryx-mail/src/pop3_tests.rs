use super::*;
use ferryx_mail_core::db::init_database_pool;
use ferryx_mail_core::mailbox::ListRange;

const MAIL: &[u8] = b"From: ann@example.com\r\nSubject: Hi\r\n\r\nbody\r\n";

#[derive(Default)]
struct FakeServer {
    messages: Vec<String>,
    /// Ids whose retrieval finds the connection gone.
    lost: Vec<String>,
    broken: bool,
    /// Ids the server answers `-ERR` for.
    refused: Vec<String>,
    deleted: Vec<String>,
    quit_fails: bool,
}

impl MailboxBackend for FakeServer {
    fn capabilities(&self) -> Capabilities {
        Capabilities::POP3
    }
    fn connect(&mut self) -> Result<(), AppError> {
        self.broken = false;
        Ok(())
    }
    fn disconnect(&mut self) -> Result<(), AppError> {
        Ok(())
    }
    fn is_connection_broken(&self) -> bool {
        self.broken
    }
    fn list_folders(&mut self) -> Result<Vec<FolderMetadata>, AppError> {
        Ok(Vec::new())
    }
    fn folder_epoch(&mut self, _folder: &str) -> Result<u32, AppError> {
        Ok(1)
    }
    fn list_messages(&mut self, _: &str, _: ListRequest<'_>) -> Result<MessageList, AppError> {
        unreachable!("the mailbox lists from its store")
    }
    fn fetch_body(
        &mut self,
        _: &str,
        _: &MessageRef,
    ) -> Result<Option<BodyFetchWithMdn>, AppError> {
        unreachable!("bodies come from the store")
    }
    fn fetch_attachment(&mut self, _: &str, _: &MessageRef, _: &str) -> Result<Vec<u8>, AppError> {
        unreachable!("attachments come from the store")
    }
}

impl Pop3Server for FakeServer {
    fn unique_ids(&self) -> Vec<String> {
        self.messages.clone()
    }
    fn retrieve_raw(&mut self, uidl: &str) -> Result<Option<Vec<u8>>, AppError> {
        if self.lost.iter().any(|id| id == uidl) {
            self.broken = true;
            return Err(AppError::Network("POP3 connection closed".into()));
        }
        if self.refused.iter().any(|id| id == uidl) {
            return Err(AppError::Network("POP3 RETR refused".into()));
        }
        Ok(Some(MAIL.to_vec()))
    }
    fn retrieve_headers(&mut self, _uidl: &str) -> Result<Option<Vec<u8>>, AppError> {
        Ok(Some(MAIL.to_vec()))
    }
    fn delete_committed(&mut self, uidls: &[String]) -> Result<(), AppError> {
        if self.quit_fails {
            return Err(AppError::Network("POP3 connection closed".into()));
        }
        self.deleted.extend_from_slice(uidls);
        Ok(())
    }
    fn is_connected(&self) -> bool {
        true
    }
}

struct Fixture {
    mailbox: Pop3Mailbox<FakeServer>,
    _directory: tempfile::TempDir,
}

fn fixture(delete_after_download: bool, ids: &[&str]) -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let pool = init_database_pool(&directory.path().join("mail.db")).unwrap();
    {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption,
                 smtp_host, smtp_port, smtp_encryption, username, protocol, pop3_delete_after_download)
             VALUES ('a','a@x.test','A','pop.x.test',995,'tls','smtp.x.test',465,'tls','a@x.test','pop3',?1)",
            [delete_after_download],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type) VALUES ('f','a','INBOX','INBOX','inbox')",
            [],
        )
        .unwrap();
    }
    let server = FakeServer {
        messages: ids.iter().map(|id| id.to_string()).collect(),
        ..FakeServer::default()
    };
    Fixture {
        mailbox: Pop3Mailbox::new(server, pool, "a".into()),
        _directory: directory,
    }
}

/// A pass over a folder that already had a commit.
fn sync(
    mailbox: &mut Pop3Mailbox<FakeServer>,
    committed: &[&str],
) -> Result<Vec<String>, AppError> {
    list(mailbox, 1, committed)
}

/// `last_uid` 0 is what the engine passes until the folder's first commit, and
/// `committed` the ids whose local rows it committed.
fn list(
    mailbox: &mut Pop3Mailbox<FakeServer>,
    last_uid: u32,
    committed: &[&str],
) -> Result<Vec<String>, AppError> {
    let known: Vec<String> = committed.iter().map(|id| id.to_string()).collect();
    let request = ListRequest {
        range: ListRange::After(last_uid),
        sync_state: None,
        known_remote_ids: &known,
    };
    Ok(mailbox
        .list_messages(POP3_INBOX, request)?
        .messages
        .into_iter()
        .filter_map(|envelope| envelope.remote_id)
        .collect())
}

#[test]
fn nothing_is_deleted_until_the_local_row_is_committed() {
    let mut fixture = fixture(true, &["one"]);
    assert_eq!(sync(&mut fixture.mailbox, &[]).unwrap(), ["one"]);
    // The engine failed to commit: listed again, still on the server.
    assert_eq!(sync(&mut fixture.mailbox, &[]).unwrap(), ["one"]);
    assert!(fixture.mailbox.server.deleted.is_empty());
    assert!(sync(&mut fixture.mailbox, &["one"]).unwrap().is_empty());
    assert_eq!(fixture.mailbox.server.deleted, ["one"]);
}

#[test]
fn mail_is_left_on_the_server_by_default() {
    let mut fixture = fixture(false, &["one"]);
    sync(&mut fixture.mailbox, &[]).unwrap();
    sync(&mut fixture.mailbox, &["one"]).unwrap();
    assert!(fixture.mailbox.server.deleted.is_empty());
}

#[test]
fn an_interrupted_retr_keeps_earlier_messages_and_fetches_the_rest_later() {
    let mut fixture = fixture(false, &["one", "two"]);
    fixture.mailbox.server.lost = vec!["two".into()];
    assert_eq!(sync(&mut fixture.mailbox, &[]).unwrap(), ["one"]);
    fixture.mailbox.server.lost.clear();
    assert_eq!(sync(&mut fixture.mailbox, &["one"]).unwrap(), ["two"]);
}

#[test]
fn a_failed_quit_keeps_the_message_due_for_deletion() {
    let mut fixture = fixture(true, &["one"]);
    sync(&mut fixture.mailbox, &[]).unwrap();
    fixture.mailbox.server.quit_fails = true;
    sync(&mut fixture.mailbox, &["one"]).unwrap();
    fixture.mailbox.server.quit_fails = false;
    sync(&mut fixture.mailbox, &["one"]).unwrap();
    assert_eq!(fixture.mailbox.server.deleted, ["one"]);
}

#[test]
fn an_interrupted_first_download_commits_nothing_until_it_resumes_to_the_end() {
    let mut fixture = fixture(false, &["one", "two"]);
    fixture.mailbox.server.lost = vec!["two".into()];
    assert!(list(&mut fixture.mailbox, 0, &[]).is_err());
    fixture.mailbox.server.lost.clear();
    // "one" was stored by the failed pass and is not retrieved again.
    fixture.mailbox.server.refused = vec!["one".into()];
    assert_eq!(list(&mut fixture.mailbox, 0, &[]).unwrap(), ["one", "two"]);
}

#[test]
fn a_refused_message_does_not_block_the_ones_behind_it() {
    let mut fixture = fixture(false, &["one", "two"]);
    fixture.mailbox.server.refused = vec!["one".into()];
    assert_eq!(list(&mut fixture.mailbox, 0, &[]).unwrap(), ["two"]);
}

#[test]
fn a_passed_deadline_stops_before_the_next_retrieval() {
    let mut fixture = fixture(false, &["one"]);
    fixture.mailbox.deadline = Some(Instant::now());
    assert!(list(&mut fixture.mailbox, 0, &[]).is_err());
    fixture.mailbox.deadline = None;
    assert_eq!(list(&mut fixture.mailbox, 0, &[]).unwrap(), ["one"]);
}

#[test]
fn an_id_listed_twice_is_never_deleted() {
    let mut fixture = fixture(true, &["same", "same"]);
    sync(&mut fixture.mailbox, &[]).unwrap();
    sync(&mut fixture.mailbox, &["same"]).unwrap();
    assert!(fixture.mailbox.server.deleted.is_empty());
}

#[test]
fn an_empty_message_does_not_block_the_folder() {
    let mut fixture = fixture(false, &["one"]);
    fixture
        .mailbox
        .store("empty", POP3_INBOX, b"", true)
        .unwrap();
    assert_eq!(sync(&mut fixture.mailbox, &[]).unwrap(), ["empty", "one"]);
}
