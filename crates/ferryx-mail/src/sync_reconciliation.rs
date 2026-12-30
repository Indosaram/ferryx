use super::*;
use ferryx_mail_core::mailbox::MessageRef;

pub(super) struct Selection {
    cursor: u32,
    version: i64,
    messages: Vec<MessageRef>,
}

pub(super) struct Snapshot {
    selection: Selection,
    flags: Vec<(u32, bool, bool)>,
}

pub(super) fn select(conn: &rusqlite::Connection, folder: &FolderSyncTarget) -> Result<Selection> {
    let (cursor, version) = conn.query_row(
        "SELECT reconciliation_uid, reconciliation_version FROM folders WHERE id=?1",
        [&folder.id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut statement = conn.prepare(
        "SELECT uid, remote_id FROM emails WHERE folder_id=?1 AND uid>?2 ORDER BY uid LIMIT 500",
    )?;
    let message = |row: &rusqlite::Row<'_>| -> rusqlite::Result<MessageRef> {
        Ok(MessageRef {
            uid: row.get(0)?,
            remote_id: row.get(1)?,
        })
    };
    let mut messages = statement
        .query_map(params![folder.id, cursor], message)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if messages.is_empty() && cursor != 0 {
        messages = statement
            .query_map(params![folder.id, 0], message)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    Ok(Selection {
        cursor,
        version,
        messages,
    })
}

pub(super) fn fetch(
    mailbox: &mut dyn MailboxBackend,
    folder: &FolderSyncTarget,
    epoch: u32,
    selection: Selection,
) -> Result<Snapshot> {
    let (flags, selected_epoch) = mailbox.message_flags(&folder.path, &selection.messages)?;
    if selected_epoch != epoch {
        return Err(MailFfiError::Internal(
            "mailbox epoch changed during flag reconciliation".into(),
        ));
    }
    Ok(Snapshot { selection, flags })
}

pub(super) fn is_current(
    conn: &rusqlite::Connection,
    folder: &FolderSyncTarget,
    snapshot: &Snapshot,
) -> Result<bool> {
    let version: i64 = conn.query_row(
        "SELECT reconciliation_version FROM folders WHERE id=?1",
        [&folder.id],
        |r| r.get(0),
    )?;
    Ok(version == snapshot.selection.version)
}

pub(super) fn apply(
    conn: &rusqlite::Connection,
    folder: &FolderSyncTarget,
    snapshot: &Snapshot,
) -> Result<()> {
    apply_with_options(conn, folder, snapshot, None, true)
}

pub(super) fn apply_with_options(
    conn: &rusqlite::Connection,
    folder: &FolderSyncTarget,
    snapshot: &Snapshot,
    preloaded_pending_uids: Option<&std::collections::HashSet<u32>>,
    update_counts: bool,
) -> Result<()> {
    let (current_cursor, current_version, account): (u32, i64, String) = conn.query_row(
        "SELECT reconciliation_uid, reconciliation_version, account_id FROM folders WHERE id=?1",
        [&folder.id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if current_cursor != snapshot.selection.cursor || current_version != snapshot.selection.version
    {
        return Ok(());
    }
    let owned_pending_uids;
    let pending_uids = match preloaded_pending_uids {
        Some(set) => set,
        None => {
            owned_pending_uids =
                ferryx_mail_core::services::offline_queue::pending_mail_mutation_uids(
                    conn,
                    &account,
                    &folder.path,
                )?;
            &owned_pending_uids
        }
    };
    let flags: HashMap<u32, (bool, bool)> = snapshot
        .flags
        .iter()
        .map(|(uid, read, starred)| (*uid, (*read, *starred)))
        .collect();
    for MessageRef { uid, .. } in &snapshot.selection.messages {
        if pending_uids.contains(uid) {
            continue;
        }
        if let Some((read, starred)) = flags.get(uid) {
            conn.execute(
                "UPDATE emails SET is_read=?1, is_starred=?2
                 WHERE folder_id=?3 AND uid=?4 AND (is_read != ?1 OR is_starred != ?2)",
                params![read, starred, folder.id, uid],
            )?;
        } else {
            conn.execute(
                "DELETE FROM emails WHERE folder_id=?1 AND uid=?2",
                params![folder.id, uid],
            )?;
        }
    }
    let cursor = snapshot
        .selection
        .messages
        .last()
        .map_or(0, |last| last.uid);
    if update_counts {
        conn.execute(
            "UPDATE folders SET reconciliation_uid=?1, reconciliation_version=reconciliation_version+1,
            total_count=(SELECT count(*) FROM emails WHERE folder_id=?2),
            unread_count=(SELECT count(*) FROM emails WHERE folder_id=?2 AND is_read=0) WHERE id=?2",
            params![cursor, folder.id],
        )?;
    } else {
        conn.execute(
            "UPDATE folders SET reconciliation_uid=?1, reconciliation_version=reconciliation_version+1
             WHERE id=?2",
            params![cursor, folder.id],
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "sync_reconciliation_tests.rs"]
mod tests;
