use super::*;
use rusqlite::Connection;

fn store() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    store_sqlite::schema::init_schema(&mut conn, false).unwrap();
    conn.execute(
        "INSERT INTO users (user_id, email, created_at) VALUES ('u', 'u@test.local', 1)",
        [],
    )
    .unwrap();
    conn
}

fn with_tx<T>(
    conn: &mut Connection,
    run: impl FnOnce(&Transaction<'_>) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    let tx = conn.transaction().unwrap();
    let value = run(&tx)?;
    tx.commit().unwrap();
    Ok(value)
}

fn create(conn: &mut Connection, key_id: &str) -> Result<MailSyncMeta, ApiError> {
    let request = CreateMailSyncKey {
        key_id: key_id.into(),
    };
    with_tx(conn, |tx| create_key(tx, "u", &request))
}

fn write(
    conn: &mut Connection,
    key_id: &str,
    records: &[(&str, i64, &[u8], bool)],
    now: u64,
    quota: Quota,
) -> Result<MailSyncWriteResult, ApiError> {
    let batch = MailSyncBatch {
        records: records
            .iter()
            .map(|(id, expected_version, bytes, deleted)| MailSyncWrite {
                id: (*id).into(),
                expected_version: *expected_version,
                ciphertext: BASE64.encode(bytes),
                deleted: *deleted,
            })
            .collect(),
    };
    with_tx(conn, |tx| {
        write_batch(tx, "u", Some(key_id), &batch, now, quota)
    })
}

#[test]
fn the_key_is_created_once() {
    let mut conn = store();
    create(&mut conn, "first").unwrap();
    create(&mut conn, "first").expect("a repeated create is the same key");
    let refused = create(&mut conn, "second").unwrap_err();
    assert_eq!(refused.code, "MAIL_SYNC_KEY_EXISTS");
    assert_eq!(refused.status, StatusCode::CONFLICT);
    let meta = read_meta(&conn, "u", Quota::default()).unwrap();
    assert_eq!(meta.key_id.as_deref(), Some("first"));
}

#[test]
fn a_stale_version_conflicts_and_writes_nothing() {
    let mut conn = store();
    create(&mut conn, "k").unwrap();
    write(
        &mut conn,
        "k",
        &[("a", 0, b"one", false)],
        10,
        Quota::default(),
    )
    .unwrap();
    let refused = write(
        &mut conn,
        "k",
        &[("b", 0, b"new", false), ("a", 0, b"two", false)],
        11,
        Quota::default(),
    )
    .unwrap_err();
    assert_eq!(refused.code, "MAIL_SYNC_CONFLICT");
    let feed = changes(&conn, "u", 0, 10).unwrap();
    assert_eq!(feed.changes.len(), 1);
    assert_eq!(feed.changes[0].version, 1);
    let other_key = write(
        &mut conn,
        "x",
        &[("c", 0, b"c", false)],
        12,
        Quota::default(),
    );
    assert_eq!(other_key.unwrap_err().code, "MAIL_SYNC_KEY_MISMATCH");
}

#[test]
fn the_quota_refuses_growth_but_not_replacement() {
    let mut conn = store();
    create(&mut conn, "k").unwrap();
    let quota = Quota {
        bytes: 8,
        records: 2,
    };
    write(&mut conn, "k", &[("a", 0, b"1234", false)], 1, quota).unwrap();
    let too_big = write(&mut conn, "k", &[("b", 0, b"12345", false)], 2, quota);
    assert_eq!(too_big.unwrap_err().code, "MAIL_SYNC_QUOTA_EXCEEDED");
    write(&mut conn, "k", &[("b", 0, b"1", false)], 3, quota).unwrap();
    let too_many = write(&mut conn, "k", &[("c", 0, b"1", false)], 4, quota);
    assert_eq!(too_many.unwrap_err().code, "MAIL_SYNC_QUOTA_EXCEEDED");
    write(&mut conn, "k", &[("a", 1, b"12", false)], 5, quota).unwrap();
}

#[test]
fn tombstones_are_kept_ninety_days() {
    let mut conn = store();
    create(&mut conn, "k").unwrap();
    write(
        &mut conn,
        "k",
        &[("gone", 0, b"t", true)],
        1_000,
        Quota::default(),
    )
    .unwrap();
    let just_before = 1_000 + MAIL_SYNC_TOMBSTONE_SECS - 1;
    write(
        &mut conn,
        "k",
        &[("a", 0, b"a", false)],
        just_before,
        Quota::default(),
    )
    .unwrap();
    assert_eq!(changes(&conn, "u", 0, 10).unwrap().changes.len(), 2);
    write(
        &mut conn,
        "k",
        &[("b", 0, b"b", false)],
        just_before + 1,
        Quota::default(),
    )
    .unwrap();
    let ids: Vec<String> = changes(&conn, "u", 0, 10)
        .unwrap()
        .changes
        .into_iter()
        .map(|change| change.id)
        .collect();
    assert_eq!(ids, ["a", "b"]);
}

#[test]
fn browser_sync_reset_leaves_mail_sync_alone() {
    let mut conn = store();
    create(&mut conn, "k").unwrap();
    write(
        &mut conn,
        "k",
        &[("a", 0, b"a", false)],
        1,
        Quota::default(),
    )
    .unwrap();
    with_tx(&mut conn, |tx| crate::browser_sync::delete_all(tx, "u")).unwrap();
    let meta = read_meta(&conn, "u", Quota::default()).unwrap();
    assert_eq!((meta.key_id.as_deref(), meta.record_count), (Some("k"), 1));
}

#[test]
fn deleting_the_account_removes_its_mail_records() {
    let mut conn = store();
    create(&mut conn, "k").unwrap();
    write(
        &mut conn,
        "k",
        &[("a", 0, b"a", false)],
        1,
        Quota::default(),
    )
    .unwrap();
    conn.execute("DELETE FROM users WHERE user_id = 'u'", [])
        .unwrap();
    for table in ["mail_sync_accounts", "mail_sync_records"] {
        let left: u64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
}

#[test]
fn version_13_and_14_stores_migrate_to_15() {
    for version in [13_u32, 14] {
        let mut conn = store();
        conn.execute_batch("DROP TABLE mail_sync_records; DROP TABLE mail_sync_accounts;")
            .unwrap();
        if version == 13 {
            conn.execute_batch(
                "DROP TABLE mail_alert_host_watchers; DROP TABLE mail_alert_expiry_notices;",
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", version).unwrap();
        store_sqlite::schema::init_schema(&mut conn, false).unwrap();
        let now: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(now, store_sqlite::schema::CURRENT_SCHEMA_VERSION);
        create(&mut conn, "k").unwrap();
    }
}
