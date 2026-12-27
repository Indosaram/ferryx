//! What the store keeps for backends that name messages by an opaque id: the numeric
//! UID given to each id, and each folder's sync cursor.
//!
//! A `remote_uids` row outlives the message, so a UID is never reused and a message
//! that was removed or relocated locally keeps its identity.

use rusqlite::{params, Connection, OptionalExtension as _};

use crate::error::AppError;
use crate::imap_client::ImapEnvelope;

/// Where a folder's incremental listing resumes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncCursor {
    pub state: Option<String>,
    /// Remote ids already stored and still on the server.
    pub known_remote_ids: Vec<String>,
}

pub fn load_cursor(conn: &Connection, folder_id: &str) -> Result<SyncCursor, AppError> {
    let known_remote_ids = conn
        .prepare(
            "SELECT remote_id FROM remote_uids WHERE folder_id = ?1 AND gone = 0 ORDER BY uid",
        )?
        .query_map([folder_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(SyncCursor {
        state: sync_state(conn, folder_id)?,
        known_remote_ids,
    })
}

fn sync_state(conn: &Connection, folder_id: &str) -> Result<Option<String>, AppError> {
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

/// Marks the state of a folder whose first listing is stored only up to `link`.
const PARTIAL: &str = "partial:";

pub fn partial_state(link: &str) -> String {
    format!("{PARTIAL}{link}")
}

/// Where an unfinished first listing resumes.
pub fn partial_link(state: &str) -> Option<&str> {
    state.strip_prefix(PARTIAL)
}

/// Makes the folder's next listing name everything it holds, not only what changed.
pub fn require_full_listing(
    conn: &Connection,
    account_id: &str,
    folder_path: &str,
) -> Result<(), AppError> {
    conn.execute(
        "DELETE FROM folder_sync_state
          WHERE folder_id IN (SELECT id FROM folders WHERE account_id = ?1 AND path = ?2)",
        params![account_id, folder_path],
    )?;
    Ok(())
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
                AND r.remote_id = ?4 AND r.gone = 0",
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
}
