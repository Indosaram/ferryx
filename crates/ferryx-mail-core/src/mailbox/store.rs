//! What the store keeps for backends that name messages by an opaque id: the numeric
//! UID given to each id, and each folder's sync cursor.
//!
//! A `remote_uids` row outlives the message, so a UID is never reused and a message
//! that was removed or relocated locally keeps its identity. Its `gone` is 0 while the
//! server has the message, 1 once it is gone, and 2 when the server has it but the local
//! row no longer shows its state, so the next listing reads it again.

use rusqlite::{params, Connection, OptionalExtension as _};

use crate::error::AppError;
use crate::imap_client::ImapEnvelope;
use crate::services::offline_queue;

/// Where a folder's incremental listing resumes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncCursor {
    pub state: Option<String>,
    /// Remote ids already stored and still on the server.
    pub known_remote_ids: Vec<String>,
    /// Those of them to read again, whether or not they changed.
    pub reread: Vec<String>,
}

/// How many messages one listing reads again.
const REREAD_LIMIT: usize = 50;

pub fn load_cursor(conn: &Connection, folder_id: &str) -> Result<SyncCursor, AppError> {
    let known_remote_ids = conn
        .prepare(
            "SELECT remote_id FROM remote_uids WHERE folder_id = ?1 AND gone <> 1 ORDER BY uid",
        )?
        .query_map([folder_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(SyncCursor {
        state: sync_state(conn, folder_id)?,
        known_remote_ids,
        reread: reread_ids(conn, folder_id)?,
    })
}

/// A message with a change still to be delivered waits: a listing would skip it.
fn reread_ids(conn: &Connection, folder_id: &str) -> Result<Vec<String>, AppError> {
    let marked = conn
        .prepare(
            "SELECT f.account_id, f.path, r.uid, r.remote_id
               FROM remote_uids r JOIN folders f ON f.id = r.folder_id
              WHERE r.folder_id = ?1 AND r.gone = 2 ORDER BY r.uid DESC",
        )?
        .query_map([folder_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<(String, String, u32, String)>>>()?;
    let mut ids = Vec::new();
    for (account_id, path, uid, remote_id) in marked {
        if ids.len() == REREAD_LIMIT {
            break;
        }
        if !offline_queue::has_pending_mail_mutation(conn, &account_id, &path, uid)? {
            ids.push(remote_id);
        }
    }
    Ok(ids)
}

/// Makes the folder's next listing read this one message again.
pub fn request_reread(
    conn: &Connection,
    account_id: &str,
    folder_path: &str,
    uid: i64,
    remote_id: Option<&str>,
) -> Result<(), AppError> {
    conn.execute(
        "UPDATE remote_uids SET gone = 2
          WHERE gone = 0 AND (uid = ?3 OR remote_id = ?4)
            AND folder_id IN (SELECT id FROM folders WHERE account_id = ?1 AND path = ?2)",
        params![account_id, folder_path, uid, remote_id],
    )?;
    Ok(())
}

pub fn sync_state(conn: &Connection, folder_id: &str) -> Result<Option<String>, AppError> {
    Ok(conn
        .query_row(
            "SELECT sync_state FROM folder_sync_state WHERE folder_id = ?1",
            [folder_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Replaces the cursor a listing started from. Refused when another pass moved it in
/// the meantime, so an older listing never rewinds the folder.
pub fn save_cursor(
    conn: &Connection,
    folder_id: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(), AppError> {
    if sync_state(conn, folder_id)?.as_deref() != from {
        return Err(AppError::Validation("stale mailbox sync state".into()));
    }
    match to {
        Some(state) => conn.execute(
            "INSERT INTO folder_sync_state (folder_id, sync_state) VALUES (?1, ?2)
             ON CONFLICT(folder_id) DO UPDATE SET sync_state = excluded.sync_state",
            params![folder_id, state],
        )?,
        None => conn.execute(
            "DELETE FROM folder_sync_state WHERE folder_id = ?1",
            [folder_id],
        )?,
    };
    Ok(())
}

/// Marks the state of a folder whose first listing is not finished.
const PARTIAL: &str = "partial:";

/// A first listing that is stored only in part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartialListing<'a> {
    /// When the listing began, in Unix ms: what the server received since is not history.
    pub started_ms: i64,
    /// Where it resumes. Empty to start over, still as the folder's first listing.
    pub link: &'a str,
}

pub fn partial_state(started_ms: i64, link: &str) -> String {
    format!("{PARTIAL}{started_ms}:{link}")
}

/// The first listing `state` leaves unfinished, if it does.
pub fn partial_listing(state: &str) -> Option<PartialListing<'_>> {
    let (started_ms, link) = state.strip_prefix(PARTIAL)?.split_once(':')?;
    Some(PartialListing {
        started_ms: started_ms.parse().ok()?,
        link,
    })
}

/// Makes the folder's next listing name everything it holds, not only what changed. An
/// unfinished first listing starts over but stays the first one: the mail it has not reached
/// yet must not arrive as new.
pub fn require_full_listing(
    conn: &Connection,
    account_id: &str,
    folder_path: &str,
) -> Result<(), AppError> {
    let folder: Option<(String, String)> = conn
        .query_row(
            "SELECT s.folder_id, s.sync_state
               FROM folder_sync_state s JOIN folders f ON f.id = s.folder_id
              WHERE f.account_id = ?1 AND f.path = ?2",
            params![account_id, folder_path],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((folder_id, state)) = folder else {
        return Ok(());
    };
    let restart = partial_listing(&state).map(|partial| partial_state(partial.started_ms, ""));
    save_cursor(conn, &folder_id, Some(&state), restart.as_deref())
}

/// The folder and UID of a message the server still had there at the last listing.
pub fn known_place(
    conn: &Connection,
    account_id: &str,
    folder_path: &str,
    epoch: i64,
    remote_id: &str,
) -> Result<Option<(String, u32)>, AppError> {
    Ok(conn
        .query_row(
            "SELECT r.folder_id, r.uid FROM remote_uids r JOIN folders f ON f.id = r.folder_id
              WHERE f.account_id = ?1 AND f.path = ?2 AND f.uid_validity = ?3
                AND r.remote_id = ?4 AND r.gone <> 1",
            params![account_id, folder_path, epoch, remote_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// Forgets a folder's ids and cursor after its epoch changed.
pub fn reset_folder(conn: &Connection, folder_id: &str) -> Result<(), AppError> {
    conn.execute("DELETE FROM remote_uids WHERE folder_id = ?1", [folder_id])?;
    conn.execute(
        "DELETE FROM folder_sync_state WHERE folder_id = ?1",
        [folder_id],
    )?;
    Ok(())
}

/// The UID of `remote_id` in the folder, allocating the next one on first sight.
pub fn assign_uid(conn: &Connection, folder_id: &str, remote_id: &str) -> Result<u32, AppError> {
    conn.execute(
        "INSERT INTO remote_uids (folder_id, remote_id, uid)
         VALUES (?1, ?2, (SELECT COALESCE(MAX(uid), 0) + 1 FROM remote_uids WHERE folder_id = ?1))
         ON CONFLICT(folder_id, remote_id) DO UPDATE SET gone = 0",
        params![folder_id, remote_id],
    )?;
    Ok(conn.query_row(
        "SELECT uid FROM remote_uids WHERE folder_id = ?1 AND remote_id = ?2",
        params![folder_id, remote_id],
        |row| row.get(0),
    )?)
}

/// Numbers the envelopes a backend left at UID 0. IMAP envelopes are left alone.
pub fn assign_uids(
    conn: &Connection,
    folder_id: &str,
    envelopes: &mut [ImapEnvelope],
) -> Result<(), AppError> {
    for envelope in envelopes {
        if let (0, Some(remote_id)) = (envelope.uid, envelope.remote_id.as_deref()) {
            envelope.uid = assign_uid(conn, folder_id, remote_id)?;
        }
    }
    Ok(())
}

/// Drops the folder's cached copies of messages the server reports as gone.
pub fn remove_messages(
    conn: &Connection,
    folder_id: &str,
    remote_ids: &[String],
) -> Result<(), AppError> {
    for remote_id in remote_ids {
        conn.execute(
            "UPDATE remote_uids SET gone = 1 WHERE folder_id = ?1 AND remote_id = ?2",
            params![folder_id, remote_id],
        )?;
        conn.execute(
            "DELETE FROM emails WHERE folder_id = ?1 AND remote_id = ?2",
            params![folder_id, remote_id],
        )?;
    }
    Ok(())
}

/// The opaque id behind a UID: from the numbering, wherever the local row has since
/// been moved, or from the row of a backend that numbers its own messages.
pub fn remote_id_for(
    conn: &Connection,
    account_id: &str,
    folder_path: &str,
    uid: i64,
) -> Result<Option<String>, AppError> {
    Ok(conn
        .query_row(
            "SELECT r.remote_id FROM remote_uids r JOIN folders f ON f.id = r.folder_id
             WHERE f.account_id = ?1 AND f.path = ?2 AND r.uid = ?3
             UNION ALL
             SELECT e.remote_id FROM emails e JOIN folders f ON f.id = e.folder_id
             WHERE e.account_id = ?1 AND f.path = ?2 AND e.uid = ?3 AND e.remote_id IS NOT NULL
             LIMIT 1",
            params![account_id, folder_path, uid],
            |row| row.get(0),
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::migrations::run_migrations(&conn).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             INSERT INTO accounts (id, email, display_name, imap_host, smtp_host, username)
                 VALUES ('a', 'a@example.com', 'A', 'imap.example.com', 'smtp.example.com', 'a');
             INSERT INTO folders (id, account_id, name, path, folder_type)
                 VALUES ('inbox', 'a', 'INBOX', 'INBOX', 'inbox');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn a_uid_is_stable_and_never_reused() {
        let conn = database();
        assert_eq!(assign_uid(&conn, "inbox", "first").unwrap(), 1);
        assert_eq!(assign_uid(&conn, "inbox", "second").unwrap(), 2);
        remove_messages(&conn, "inbox", &["second".into()]).unwrap();
        assert_eq!(
            load_cursor(&conn, "inbox").unwrap().known_remote_ids,
            ["first"]
        );
        assert_eq!(assign_uid(&conn, "inbox", "third").unwrap(), 3);
        assert_eq!(assign_uid(&conn, "inbox", "second").unwrap(), 2);
        assert_eq!(
            remote_id_for(&conn, "a", "INBOX", 3).unwrap().as_deref(),
            Some("third")
        );
    }

    #[test]
    fn a_cursor_is_saved_only_over_the_one_it_started_from() {
        let conn = database();
        save_cursor(&conn, "inbox", None, Some("one")).unwrap();
        save_cursor(&conn, "inbox", Some("one"), Some("two")).unwrap();
        assert!(save_cursor(&conn, "inbox", Some("one"), Some("late")).is_err());
        assert_eq!(
            load_cursor(&conn, "inbox").unwrap().state.as_deref(),
            Some("two")
        );
        conn.execute("DELETE FROM folders WHERE id = 'inbox'", [])
            .unwrap();
        assert_eq!(load_cursor(&conn, "inbox").unwrap(), SyncCursor::default());
    }

    #[test]
    fn a_forced_full_listing_restarts_an_unfinished_first_one_as_the_first() {
        let conn = database();
        let partial = partial_state(7, "https://graph.example/next");
        save_cursor(&conn, "inbox", None, Some(&partial)).unwrap();
        // The second request finds the listing already starting over.
        for _ in 0..2 {
            require_full_listing(&conn, "a", "INBOX").unwrap();
            let state = sync_state(&conn, "inbox").unwrap().unwrap();
            assert_eq!(
                partial_listing(&state),
                Some(PartialListing {
                    started_ms: 7,
                    link: ""
                })
            );
        }

        let restarted = partial_state(7, "");
        save_cursor(&conn, "inbox", Some(&restarted), Some("delta")).unwrap();
        require_full_listing(&conn, "a", "INBOX").unwrap();
        assert_eq!(sync_state(&conn, "inbox").unwrap(), None);
    }

    #[test]
    fn a_message_is_read_again_once_and_only_when_no_change_is_queued() {
        let conn = database();
        let reread = || load_cursor(&conn, "inbox").unwrap().reread;
        assign_uid(&conn, "inbox", "first").unwrap();
        assign_uid(&conn, "inbox", "second").unwrap();
        request_reread(&conn, "a", "INBOX", 1, None).unwrap();
        assert_eq!(reread(), ["first"]);

        offline_queue::queue_mutation(&conn, "a", 1, "INBOX", "star", None).unwrap();
        assert!(reread().is_empty());
        conn.execute("DELETE FROM pending_mutations", []).unwrap();
        assert_eq!(reread(), ["first"]);

        assign_uid(&conn, "inbox", "first").unwrap();
        assert!(reread().is_empty());
        assert_eq!(
            load_cursor(&conn, "inbox").unwrap().known_remote_ids,
            ["first", "second"]
        );
    }
}
