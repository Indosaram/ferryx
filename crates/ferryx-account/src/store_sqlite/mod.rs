pub mod codec;
pub mod migration;
pub mod schema;

use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::store::{now_secs, AccountStore};

pub const STORE_SQLITE_FILENAME: &str = "account-store.sqlite3";
pub const STORE_JSON_FILENAME: &str = "account-store.json";

/// Marker file that turns this data directory into a read-only replica.
///
/// A warm-standby relay restores the primary's account database from the Litestream replica
/// and must never write it: two writable account databases would fork the account state.
/// The marker is created before the first restore and removed only by a promotion, so the
/// read-only state survives restarts and needs no environment variable to stay in force.
pub const STANDBY_MARKER_FILENAME: &str = "standby.readonly";

/// Prefix of the error every refused write returns, so callers can branch on it.
pub const READ_ONLY_ERROR_CODE: &str = "ACCOUNT_STORE_READ_ONLY";

/// Prefix of the error returned for a store whose schema is newer than this binary knows.
/// Migrations are forward-only, so an older relay must refuse such a store instead of
/// reading or writing it.
pub const SCHEMA_TOO_NEW_ERROR_CODE: &str = "ACCOUNT_STORE_SCHEMA_TOO_NEW";

/// Startup check for the relay: refuses an existing store whose schema version is newer than
/// [`schema::CURRENT_SCHEMA_VERSION`]. It opens the file read-only and never creates it, so a
/// warm standby waiting for its first restore is left untouched.
pub fn check_schema_version(dir: &Path) -> Result<(), String> {
    let db_path = sqlite_store_path(dir);
    if !db_path.exists() {
        return Ok(());
    }
    let conn = Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| {
            format!(
                "Failed to open sqlite database {}: {error}",
                db_path.display()
            )
        })?;
    let user_version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| format!("Failed to query PRAGMA user_version: {error}"))?;
    schema::refuse_newer_schema(user_version)
}

pub fn is_read_only(dir: &Path) -> bool {
    dir.join(STANDBY_MARKER_FILENAME).exists()
}

fn ensure_writable(dir: &Path) -> Result<(), String> {
    if is_read_only(dir) {
        return Err(format!(
            "{READ_ONLY_ERROR_CODE}: this relay is a warm standby; its account store is a \
             read-only replica until a failover promotes it"
        ));
    }
    Ok(())
}

pub fn sqlite_store_path(dir: &Path) -> PathBuf {
    dir.join(STORE_SQLITE_FILENAME)
}

/// Serializes this process's writers of one account store.
///
/// Every write rewrites the whole store inside `BEGIN IMMEDIATE`, so concurrent writers of one
/// relay used to queue on SQLite's busy handler, and under slow disk commits a waiter gave up
/// after the busy timeout with "database is locked" (a sign-in poll failed that way in
/// production). Writers of this process now wait here instead, without a deadline; the busy
/// timeout only covers other processes. Stores in different directories never wait on each other.
fn store_write_lock(dir: &Path) -> std::sync::Arc<parking_lot::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<
        parking_lot::Mutex<
            std::collections::HashMap<PathBuf, std::sync::Arc<parking_lot::Mutex<()>>>,
        >,
    > = std::sync::LazyLock::new(Default::default);
    std::sync::Arc::clone(LOCKS.lock().entry(dir.to_path_buf()).or_default())
}

pub fn json_store_path(dir: &Path) -> PathBuf {
    dir.join(STORE_JSON_FILENAME)
}

/// Maximum warm read-only connections retained per store directory.
const READ_POOL_MAX_CONNS_PER_STORE: usize = 16;

/// Soft cap on distinct store paths cached in process-global init/pool maps before pruning
/// deleted or replaced directories (primarily keeps test suites bounded).
const MAX_CACHED_STORES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
struct DbFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

fn db_file_identity(db_path: &Path) -> Option<DbFileIdentity> {
    let meta = std::fs::metadata(db_path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(DbFileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(DbFileIdentity {
            created: meta.created().ok(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InitializedStore {
    identity: DbFileIdentity,
    read_only: bool,
}

struct ReadPoolEntry {
    identity: DbFileIdentity,
    read_only: bool,
    conns: Vec<Connection>,
}

static INITIALIZED_STORES: LazyLock<parking_lot::Mutex<HashMap<PathBuf, InitializedStore>>> =
    LazyLock::new(Default::default);

static READ_POOLS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, ReadPoolEntry>>> =
    LazyLock::new(Default::default);

fn configure_fast_connection(conn: &Connection, query_only: bool) -> Result<(), String> {
    conn.busy_timeout(schema::BUSY_TIMEOUT)
        .map_err(|error| format!("Failed to set busy timeout: {error}"))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|error| format!("Failed to enable foreign_keys: {error}"))?;
    if query_only {
        conn.pragma_update(None, "query_only", "ON")
            .map_err(|error| format!("Failed to enable query_only: {error}"))?;
    }
    Ok(())
}

fn is_initialized_for(dir: &Path, identity: &DbFileIdentity, read_only: bool) -> bool {
    INITIALIZED_STORES
        .lock()
        .get(dir)
        .is_some_and(|entry| entry.identity == *identity && entry.read_only == read_only)
}

fn record_initialized(dir: &Path, identity: DbFileIdentity, read_only: bool) {
    let mut stores = INITIALIZED_STORES.lock();
    if stores.len() >= MAX_CACHED_STORES {
        stores.retain(|path, entry| {
            db_file_identity(&sqlite_store_path(path)).as_ref() == Some(&entry.identity)
        });
    }
    stores.insert(
        dir.to_path_buf(),
        InitializedStore {
            identity: identity.clone(),
            read_only,
        },
    );
    drop(stores);

    // Drop any stale pooled connections that belonged to a replaced file or prior standby mode.
    let mut pools = READ_POOLS.lock();
    if let Some(entry) = pools.get(dir) {
        if entry.identity != identity || entry.read_only != read_only {
            pools.remove(dir);
        }
    }
}

fn initialize_store_once(
    dir: &Path,
    read_only: bool,
) -> Result<(Connection, DbFileIdentity), String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("Failed to create account store directory: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|error| {
            format!("Failed to set permissions on account store directory: {error}")
        })?;
    }

    // Serialize the one-time initialization window (the rollback-journal to WAL transition plus
    // the initial schema DDL) across threads of this process and across processes;
    // `schema::lock_initialization` documents why SQLite cannot serialize it for us. Every
    // uninitialized store takes this lock once per file identity, so no other connection can hold
    // a lock against this connection's WAL transition either.
    let init_lock = schema::lock_initialization(dir)?;

    let db_path = sqlite_store_path(dir);
    let mut conn = Connection::open(&db_path).map_err(|error| {
        format!(
            "Failed to open sqlite database {}: {error}",
            db_path.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| format!("Failed to set permissions on sqlite database file: {error}"),
        )?;
    }

    schema::configure_connection(&conn)?;
    schema::init_schema(&mut conn, read_only)?;

    let identity = db_file_identity(&db_path).ok_or_else(|| {
        format!(
            "Failed to inspect sqlite database metadata after init: {}",
            db_path.display()
        )
    })?;

    // The connection outlives the initialization window, so the lock is released explicitly
    // (an error above drops it on the way out).
    drop(init_lock);

    record_initialized(dir, identity.clone(), read_only);
    Ok((conn, identity))
}

fn checkout_read_connection(
    dir: &Path,
    read_only: bool,
) -> Result<(DbFileIdentity, Connection), String> {
    let db_path = sqlite_store_path(dir);
    if let Some(current_id) = db_file_identity(&db_path) {
        if is_initialized_for(dir, &current_id, read_only) {
            let pooled = {
                let mut pools = READ_POOLS.lock();
                if let Some(entry) = pools.get_mut(dir) {
                    if entry.identity == current_id && entry.read_only == read_only {
                        entry.conns.pop()
                    } else {
                        pools.remove(dir);
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(conn) = pooled {
                let user_version: u32 = conn
                    .query_row("PRAGMA user_version", [], |row| row.get(0))
                    .map_err(|error| format!("Failed to query PRAGMA user_version: {error}"))?;
                schema::refuse_newer_schema(user_version)?;
                if read_only || user_version == schema::CURRENT_SCHEMA_VERSION {
                    return Ok((current_id, conn));
                }
            } else {
                let conn = Connection::open(&db_path).map_err(|error| {
                    format!(
                        "Failed to open sqlite database {}: {error}",
                        db_path.display()
                    )
                })?;
                configure_fast_connection(&conn, read_only)?;
                let user_version: u32 = conn
                    .query_row("PRAGMA user_version", [], |row| row.get(0))
                    .map_err(|error| format!("Failed to query PRAGMA user_version: {error}"))?;
                schema::refuse_newer_schema(user_version)?;
                if read_only || user_version == schema::CURRENT_SCHEMA_VERSION {
                    return Ok((current_id, conn));
                }
            }
        }
    }

    let (conn, identity) = initialize_store_once(dir, read_only)?;
    if read_only {
        conn.pragma_update(None, "query_only", "ON")
            .map_err(|error| format!("Failed to enable query_only: {error}"))?;
    }
    Ok((identity, conn))
}

fn return_read_connection(dir: &Path, identity: DbFileIdentity, read_only: bool, conn: Connection) {
    if !is_initialized_for(dir, &identity, read_only) {
        return;
    }
    let mut pools = READ_POOLS.lock();
    if pools.len() >= MAX_CACHED_STORES && !pools.contains_key(dir) {
        pools.retain(|path, entry| {
            db_file_identity(&sqlite_store_path(path)).as_ref() == Some(&entry.identity)
        });
    }
    let entry = pools
        .entry(dir.to_path_buf())
        .or_insert_with(|| ReadPoolEntry {
            identity: identity.clone(),
            read_only,
            conns: Vec::new(),
        });
    if entry.identity == identity
        && entry.read_only == read_only
        && entry.conns.len() < READ_POOL_MAX_CONNS_PER_STORE
    {
        entry.conns.push(conn);
    }
}

pub fn open_sqlite_connection(dir: &Path) -> Result<Connection, String> {
    let read_only = is_read_only(dir);
    let db_path = sqlite_store_path(dir);
    if let Some(current_id) = db_file_identity(&db_path) {
        if is_initialized_for(dir, &current_id, read_only) {
            let conn = Connection::open(&db_path).map_err(|error| {
                format!(
                    "Failed to open sqlite database {}: {error}",
                    db_path.display()
                )
            })?;
            configure_fast_connection(&conn, false)?;
            let user_version: u32 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .map_err(|error| format!("Failed to query PRAGMA user_version: {error}"))?;
            schema::refuse_newer_schema(user_version)?;
            if read_only || user_version == schema::CURRENT_SCHEMA_VERSION {
                return Ok(conn);
            }
        }
    }

    let (conn, _identity) = initialize_store_once(dir, read_only)?;
    Ok(conn)
}

pub fn mutate_transaction<T, E, F>(dir: &Path, mutate_fn: F) -> Result<T, E>
where
    E: From<String>,
    F: FnOnce(&mut AccountStore) -> Result<T, E>,
{
    ensure_writable(dir).map_err(E::from)?;
    let write_lock = store_write_lock(dir);
    let _writer = write_lock.lock();
    let mut conn = open_sqlite_connection(dir).map_err(E::from)?;
    migration::maybe_import_legacy_json(&mut conn, dir).map_err(E::from)?;

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| E::from(format!("Failed to begin immediate transaction: {error}")))?;

    let mut store = codec::load_store_from_connection(&tx).map_err(E::from)?;
    let now = now_secs();
    store.purge_expired(now);

    let result = mutate_fn(&mut store)?;

    codec::save_store_to_transaction(&tx, &store).map_err(E::from)?;

    tx.commit()
        .map_err(|error| E::from(format!("Failed to commit mutate transaction: {error}")))?;

    Ok(result)
}

/// Runs `lease_fn` inside one `BEGIN IMMEDIATE` transaction without loading or saving the
/// account store: supervisor lease writes are targeted SQL on the lease tables only, so a renew
/// every few seconds per machine never rewrites the whole store. Refusals returned by
/// `lease_fn` roll the transaction back. A read-only replica refuses like every other write.
pub fn lease_transaction<T, E, F>(dir: &Path, lease_fn: F) -> Result<T, E>
where
    E: From<String>,
    F: FnOnce(&rusqlite::Transaction<'_>) -> Result<T, E>,
{
    ensure_writable(dir).map_err(E::from)?;
    let write_lock = store_write_lock(dir);
    let _writer = write_lock.lock();
    let mut conn = open_sqlite_connection(dir).map_err(E::from)?;
    migration::maybe_import_legacy_json(&mut conn, dir).map_err(E::from)?;

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| {
            E::from(format!(
                "Failed to begin immediate lease transaction: {error}"
            ))
        })?;
    let result = lease_fn(&tx)?;
    tx.commit()
        .map_err(|error| E::from(format!("Failed to commit lease transaction: {error}")))?;
    Ok(result)
}

/// Runs a read on a pooled warm connection (`PRAGMA query_only = ON` on read-only replicas).
pub fn lease_read<T, E, F>(dir: &Path, read_fn: F) -> Result<T, E>
where
    E: From<String>,
    F: FnOnce(&Connection) -> Result<T, E>,
{
    let read_only = is_read_only(dir);
    if !read_only && json_store_path(dir).exists() {
        let write_lock = store_write_lock(dir);
        let _writer = write_lock.lock();
        let mut conn = open_sqlite_connection(dir).map_err(E::from)?;
        migration::maybe_import_legacy_json(&mut conn, dir).map_err(E::from)?;
    }

    let (identity, conn) = checkout_read_connection(dir, read_only).map_err(E::from)?;
    let result = read_fn(&conn);
    if result.is_ok() {
        return_read_connection(dir, identity, read_only, conn);
    }
    result
}

pub fn load_sqlite_store(dir: &Path) -> Result<AccountStore, String> {
    let mut conn = open_sqlite_connection(dir)?;
    migration::maybe_import_legacy_json(&mut conn, dir)?;
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin read transaction: {error}"))?;
    let store = codec::load_store_from_connection(&tx)?;
    tx.commit()
        .map_err(|error| format!("Failed to commit read transaction: {error}"))?;
    Ok(store)
}

pub fn save_sqlite_store(dir: &Path, store: &AccountStore) -> Result<(), String> {
    ensure_writable(dir)?;
    let write_lock = store_write_lock(dir);
    let _writer = write_lock.lock();
    let mut conn = open_sqlite_connection(dir)?;
    migration::maybe_import_legacy_json(&mut conn, dir)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| format!("Failed to begin immediate transaction: {error}"))?;
    codec::save_store_to_transaction(&tx, store)?;
    tx.commit()
        .map_err(|error| format!("Failed to commit store save: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::entitlement::{EntitlementStatus, GRACE_SECS};
    use crate::billing::routes::{
        entitlement_for_user, entitlement_for_user_in_store, evaluate_machines_for_suspension,
        evaluate_owners_batch, KIND_BASE, KIND_HOSTPACK, ROLE_MEMBER, ROLE_OWNER,
    };
    use crate::mailer::FileMailer;
    use crate::service::{
        authenticate_user, owner_stopped_at, try_enrolled_machine_by_id, try_machine_for_owner,
        AccountState,
    };
    use crate::store::{
        token_hash, BillingStateRecord, MachineRecord, OrgMemberRecord, OrgRecord, SessionRecord,
        SubscriptionRecord, UserRecord,
    };
    use axum::http::{header::AUTHORIZATION, HeaderMap, HeaderValue};
    use rusqlite::params;
    use std::sync::Arc;
    use std::time::Instant;

    fn test_state(dir: &Path) -> AccountState {
        let mailer = Arc::new(FileMailer::with_dir(dir.join("mail")));
        AccountState::new(dir, "https://relay.test", mailer)
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        headers
    }

    fn sample_machine(record_id: &str, owner: &str, machine_id: &str) -> MachineRecord {
        MachineRecord {
            machine_record_id: record_id.to_string(),
            owner_user_id: owner.to_string(),
            machine_id: machine_id.to_string(),
            display_name: format!("Host {machine_id}"),
            public_key: format!("pk-{machine_id}"),
            attach_public_key: format!("apk-{machine_id}"),
            relay_origin: "https://relay.test".to_string(),
            platform: "linux".to_string(),
            enrollment_epoch: 1,
            enrolled_at: 1_700_000_000,
            last_seen_at: 1_700_000_100,
            device_key: Some(format!("dk-{machine_id}")),
        }
    }

    #[test]
    fn targeted_auth_and_machine_lookups_match_full_store_across_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path());
        let now = now_secs();

        let mut store = AccountStore::default();
        store.users.insert(
            "u-active".into(),
            UserRecord {
                user_id: "u-active".into(),
                email: "active@test.local".into(),
                created_at: now - 100,
            },
        );
        store.users.insert(
            "u-other".into(),
            UserRecord {
                user_id: "u-other".into(),
                email: "other@test.local".into(),
                created_at: now - 100,
            },
        );
        store.sessions.insert(
            token_hash("valid-tok"),
            SessionRecord {
                user_id: "u-active".into(),
                expires_at: now + 3600,
            },
        );
        store.sessions.insert(
            token_hash("expired-tok"),
            SessionRecord {
                user_id: "u-active".into(),
                expires_at: now.saturating_sub(1),
            },
        );
        let m1 = sample_machine("rec-1", "u-active", "mach-1");
        let m2 = sample_machine("rec-2", "u-other", "mach-2");
        store
            .machines
            .insert(m1.machine_record_id.clone(), m1.clone());
        store
            .machines
            .insert(m2.machine_record_id.clone(), m2.clone());
        save_sqlite_store(dir.path(), &store).unwrap();

        // Valid session matches full-store user_for_session.
        let authed = authenticate_user(&state, &bearer_headers("valid-tok")).unwrap();
        assert_eq!(Some(&authed), store.user_for_session("valid-tok", now));

        // Expired session, unknown token, missing header all return UNAUTHORIZED.
        assert_eq!(
            authenticate_user(&state, &bearer_headers("expired-tok"))
                .unwrap_err()
                .code,
            "UNAUTHORIZED"
        );
        assert_eq!(
            authenticate_user(&state, &bearer_headers("unknown-tok"))
                .unwrap_err()
                .code,
            "UNAUTHORIZED"
        );
        assert_eq!(
            authenticate_user(&state, &HeaderMap::new())
                .unwrap_err()
                .code,
            "UNAUTHORIZED"
        );

        // Machine lookups match full store including wrong-owner and missing/revoked machine.
        assert_eq!(
            try_enrolled_machine_by_id(&state, "mach-1").unwrap(),
            Some(m1.clone())
        );
        assert_eq!(
            try_enrolled_machine_by_id(&state, "mach-missing").unwrap(),
            None
        );
        assert_eq!(
            try_machine_for_owner(&state, "u-active", "mach-1").unwrap(),
            Some(m1)
        );
        assert_eq!(
            try_machine_for_owner(&state, "u-other", "mach-1").unwrap(),
            None
        );
        assert_eq!(
            try_machine_for_owner(&state, "u-other", "mach-2").unwrap(),
            Some(m2)
        );
    }

    #[test]
    fn targeted_entitlement_matches_full_store_and_skips_writes_when_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path());
        let t0: u64 = 1_767_000_000;

        let mut store = AccountStore::default();
        for (uid, email) in [
            ("u-free-ok", "freeok@test.local"),
            ("u-pastdue", "pastdue@test.local"),
            ("u-org-owner", "orgowner@test.local"),
            ("u-org-member", "orgmember@test.local"),
        ] {
            store.users.insert(
                uid.into(),
                UserRecord {
                    user_id: uid.into(),
                    email: email.into(),
                    created_at: t0 - 1000,
                },
            );
        }
        // Free user within limit (1 machine).
        store.machines.insert(
            "rec-free-1".into(),
            sample_machine("rec-free-1", "u-free-ok", "mach-free-1"),
        );
        // Pro user with past_due subscription and an existing last_notice marker.
        store.machines.insert(
            "rec-pd-1".into(),
            sample_machine("rec-pd-1", "u-pastdue", "mach-pd-1"),
        );
        store.subscriptions.insert(
            "sub-pd".into(),
            SubscriptionRecord {
                subscription_id: "sub-pd".into(),
                owner_user_id: "u-pastdue".into(),
                org_id: None,
                plan_key: "pro_monthly".into(),
                seats: 0,
                host_packs: 0,
                kind: KIND_BASE.into(),
                status: "past_due".into(),
                ends_at: None,
                ls_customer_id: Some("cust-1".into()),
                ls_updated_at: t0 - 10,
                manage_url: Some("https://portal.test/1".into()),
            },
        );
        store.billing_states.insert(
            "u-pastdue".into(),
            BillingStateRecord {
                owner_key: "u-pastdue".into(),
                grace_started_at: None,
                stopped_at: None,
                last_notice: Some("prev-marker".into()),
            },
        );
        // Team org with 2 members, base TeamAnnual + active hostpack + 4 machines.
        store.orgs.insert(
            "org-1".into(),
            OrgRecord {
                org_id: "org-1".into(),
                owner_user_id: "u-org-owner".into(),
                name: "Acme".into(),
                created_at: t0 - 500,
            },
        );
        store.org_members.insert(
            "org-1:u-org-owner".into(),
            OrgMemberRecord {
                org_id: "org-1".into(),
                user_id: "u-org-owner".into(),
                role: ROLE_OWNER.into(),
                joined_at: t0 - 500,
            },
        );
        store.org_members.insert(
            "org-1:u-org-member".into(),
            OrgMemberRecord {
                org_id: "org-1".into(),
                user_id: "u-org-member".into(),
                role: ROLE_MEMBER.into(),
                joined_at: t0 - 400,
            },
        );
        store.subscriptions.insert(
            "sub-team-base".into(),
            SubscriptionRecord {
                subscription_id: "sub-team-base".into(),
                owner_user_id: "u-org-owner".into(),
                org_id: Some("org-1".into()),
                plan_key: "team_annual".into(),
                seats: 3,
                host_packs: 0,
                kind: KIND_BASE.into(),
                status: "active".into(),
                ends_at: None,
                ls_customer_id: Some("cust-team".into()),
                ls_updated_at: t0 - 20,
                manage_url: Some("https://portal.test/team".into()),
            },
        );
        store.subscriptions.insert(
            "sub-team-pack".into(),
            SubscriptionRecord {
                subscription_id: "sub-team-pack".into(),
                owner_user_id: "u-org-owner".into(),
                org_id: Some("org-1".into()),
                plan_key: "team_annual".into(),
                seats: 0,
                host_packs: 1,
                kind: KIND_HOSTPACK.into(),
                status: "active".into(),
                ends_at: None,
                ls_customer_id: Some("cust-team".into()),
                ls_updated_at: t0 - 15,
                manage_url: None,
            },
        );
        store.machines.insert(
            "rec-org-1".into(),
            sample_machine("rec-org-1", "u-org-owner", "mach-org-1"),
        );
        store.machines.insert(
            "rec-org-2".into(),
            sample_machine("rec-org-2", "u-org-member", "mach-org-2"),
        );
        save_sqlite_store(dir.path(), &store).unwrap();

        // Parity check against in-memory full-store evaluation for healthy Free and Team member.
        let mut full_clone = store.clone();
        let expected_free = entitlement_for_user_in_store(&mut full_clone, "u-free-ok", t0);
        let actual_free = entitlement_for_user(&state, "u-free-ok", t0).unwrap();
        assert_eq!(actual_free, expected_free);
        assert_eq!(actual_free.status, EntitlementStatus::Ok);

        // Verify 0 writes for unchanged healthy Free user (no billing_states row created).
        let free_bs = lease_read(dir.path(), |conn| {
            codec::load_billing_state(conn, "u-free-ok")
        })
        .unwrap();
        assert!(
            free_bs.is_none(),
            "healthy user must not write billing_states"
        );

        let expected_team = entitlement_for_user_in_store(&mut full_clone, "u-org-member", t0);
        let actual_team = entitlement_for_user(&state, "u-org-member", t0).unwrap();
        assert_eq!(actual_team, expected_team);
        assert_eq!(actual_team.status, EntitlementStatus::Ok);

        // PastDue transition: starts grace at t0 and preserves last_notice.
        let expected_pd_t0 = entitlement_for_user_in_store(&mut full_clone, "u-pastdue", t0);
        let actual_pd_t0 = entitlement_for_user(&state, "u-pastdue", t0).unwrap();
        assert_eq!(actual_pd_t0, expected_pd_t0);
        assert_eq!(actual_pd_t0.status, EntitlementStatus::PastDue);
        let bs_t0 = lease_read(dir.path(), |conn| {
            codec::load_billing_state(conn, "u-pastdue")
        })
        .unwrap()
        .expect("grace transition must persist billing_states");
        assert_eq!(bs_t0.grace_started_at, Some(t0));
        assert_eq!(bs_t0.stopped_at, None);
        assert_eq!(bs_t0.last_notice.as_deref(), Some("prev-marker"));

        // Past grace period: transitions to Stopped via evaluate_machines_for_suspension.
        let t_stopped = t0 + GRACE_SECS + 10;
        let (stopped_owners, stopped_machines) = evaluate_machines_for_suspension(
            &state,
            &[
                "mach-free-1".into(),
                "mach-pd-1".into(),
                "mach-org-2".into(),
                "mach-unregistered".into(),
            ],
            t_stopped,
        )
        .unwrap();
        assert!(stopped_owners.contains("u-pastdue"));
        assert_eq!(stopped_owners.len(), 1);
        assert!(stopped_machines.contains("mach-pd-1"));
        assert_eq!(stopped_machines.len(), 1);
        assert_eq!(owner_stopped_at(&state, "u-pastdue"), Some(t_stopped));
        assert_eq!(owner_stopped_at(&state, "u-free-ok"), None);

        // Batch owner evaluation matches stopped_at & status.
        let batch = evaluate_owners_batch(
            &state,
            &[
                "u-free-ok".into(),
                "u-pastdue".into(),
                "u-org-member".into(),
            ],
            t_stopped,
        )
        .unwrap();
        assert_eq!(batch["u-free-ok"].0.status, EntitlementStatus::Ok);
        assert_eq!(batch["u-pastdue"].0.status, EntitlementStatus::Stopped);
        assert_eq!(batch["u-pastdue"].1, Some(t_stopped));
        assert_eq!(batch["u-org-member"].0.status, EntitlementStatus::Ok);
    }

    #[test]
    fn concurrent_lease_read_16_threads_and_query_only_enforcement() {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        lease_transaction(dir.path(), |tx| {
            tx.execute(
                "INSERT INTO users (user_id, email, created_at) VALUES ('u1', 'u1@test.local', 1)",
                [],
            )
            .map_err(|e| e.to_string())?;
            for i in 0..200 {
                tx.execute(
                    "INSERT INTO machines (machine_record_id, user_id, machine_id, display_name, \
                     public_key, attach_public_key, relay_origin, platform, enrollment_epoch, \
                     enrolled_at, last_seen_at) VALUES (?1, 'u1', ?2, 'box', 'pk', 'apk', \
                     'https://relay.test', 'linux', 1, 1, 1)",
                    params![format!("rec-{i}"), format!("mach-{i:04}")],
                )
                .map_err(|e| e.to_string())?;
            }
            Ok::<_, String>(())
        })
        .unwrap();

        // Read-only replica connections enforce PRAGMA query_only = ON.
        let standby_marker = dir.path().join(STANDBY_MARKER_FILENAME);
        std::fs::write(&standby_marker, b"standby\n").unwrap();
        let write_err: Result<(), String> = lease_read(dir.path(), |conn| {
            conn.execute(
                "INSERT INTO users (user_id, email, created_at) VALUES ('u2', 'u2@test.local', 1)",
                [],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        });
        assert!(
            write_err.is_err(),
            "read-only replica lease_read connection must be query_only"
        );
        std::fs::remove_file(&standby_marker).unwrap();

        let handles: Vec<_> = (0..16)
            .map(|tid| {
                let d = Arc::clone(&dir);
                std::thread::spawn(move || {
                    for i in 0..50 {
                        let mid = format!("mach-{:04}", (tid * 50 + i) % 200);
                        let found =
                            lease_read(d.path(), |conn| codec::load_machine_by_id(conn, &mid))
                                .unwrap();
                        assert_eq!(found.unwrap().machine_id, mid);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn deleted_and_recreated_store_dir_invalidates_init_cache_and_read_pool() {
        let parent = tempfile::tempdir().unwrap();
        let store_dir = parent.path().join("reused-dir");

        // Create store #1 and warm the read pool.
        lease_transaction(&store_dir, |tx| {
            tx.execute(
                "INSERT INTO users (user_id, email, created_at) VALUES ('u-old', 'old@test.local', 1)",
                [],
            )
            .map_err(|e| e.to_string())?;
            Ok::<_, String>(())
        })
        .unwrap();
        let old = lease_read(&store_dir, |conn| codec::load_user_by_id(conn, "u-old")).unwrap();
        assert!(old.is_some());

        // Delete the entire directory and recreate a fresh DB at the EXACT same path.
        std::fs::remove_dir_all(&store_dir).unwrap();
        lease_transaction(&store_dir, |tx| {
            tx.execute(
                "INSERT INTO users (user_id, email, created_at) VALUES ('u-new', 'new@test.local', 2)",
                [],
            )
            .map_err(|e| e.to_string())?;
            Ok::<_, String>(())
        })
        .unwrap();

        // Pooled read must see the new DB, never the old unlinked inode.
        let old_after =
            lease_read(&store_dir, |conn| codec::load_user_by_id(conn, "u-old")).unwrap();
        let new_after =
            lease_read(&store_dir, |conn| codec::load_user_by_id(conn, "u-new")).unwrap();
        assert!(old_after.is_none());
        assert_eq!(new_after.unwrap().email, "new@test.local");
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_relay_account_sql() {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let state = test_state(dir.path());
        let now = now_secs();

        // Seed 10k users, 25k sessions, 25k machines, 10k subscriptions, 50k mail_alert rows.
        lease_transaction(dir.path(), |tx| {
            let mut u_stmt = tx
                .prepare("INSERT INTO users (user_id, email, created_at) VALUES (?1, ?2, ?3)")
                .map_err(|e| e.to_string())?;
            for i in 0..10_000u64 {
                u_stmt
                    .execute(params![
                        format!("usr_{i:06}"),
                        format!("u{i}@bench.local"),
                        now as i64 - 1000
                    ])
                    .map_err(|e| e.to_string())?;
            }
            drop(u_stmt);

            let mut s_stmt = tx
                .prepare(
                    "INSERT INTO sessions (token_hash, user_id, expires_at) VALUES (?1, ?2, ?3)",
                )
                .map_err(|e| e.to_string())?;
            for i in 0..25_000u64 {
                let raw_tok = format!("tok_{i:06}");
                s_stmt
                    .execute(params![
                        token_hash(&raw_tok),
                        format!("usr_{:06}", i % 10_000),
                        (now + 86_400) as i64
                    ])
                    .map_err(|e| e.to_string())?;
            }
            drop(s_stmt);

            let mut m_stmt = tx
                .prepare(
                    "INSERT INTO machines (machine_record_id, user_id, machine_id, display_name, \
                     public_key, attach_public_key, relay_origin, platform, enrollment_epoch, \
                     enrolled_at, last_seen_at) VALUES (?1, ?2, ?3, 'host', 'pk', 'apk', \
                     'https://relay.test', 'linux', 1, ?4, ?4)",
                )
                .map_err(|e| e.to_string())?;
            for i in 0..25_000u64 {
                m_stmt
                    .execute(params![
                        format!("mrec_{i:06}"),
                        format!("usr_{:06}", i % 10_000),
                        format!("mach_{i:06}"),
                        now as i64
                    ])
                    .map_err(|e| e.to_string())?;
            }
            drop(m_stmt);

            let mut sub_stmt = tx
                .prepare(
                    "INSERT INTO subscriptions (subscription_id, owner_user_id, org_id, plan_key, \
                     seats, host_packs, kind, status, ends_at, ls_customer_id, ls_updated_at, \
                     manage_url) VALUES (?1, ?2, NULL, 'pro_monthly', 0, 0, 'base', 'active', \
                     NULL, 'cust', ?3, NULL)",
                )
                .map_err(|e| e.to_string())?;
            for i in 0..10_000u64 {
                sub_stmt
                    .execute(params![
                        format!("sub_{i:06}"),
                        format!("usr_{i:06}"),
                        now as i64
                    ])
                    .map_err(|e| e.to_string())?;
            }
            drop(sub_stmt);

            let mut ch_stmt = tx
                .prepare(
                    "INSERT INTO mail_alert_challenges (device_id, public_key, push_platform, \
                     push_token_enc, push_token_hmac, apns_env, nonce_hash, expires_at) \
                     VALUES (?1, ?2, 'fcm', x'01', ?3, NULL, x'02', ?4)",
                )
                .map_err(|e| e.to_string())?;
            for i in 0..50_000u64 {
                let exp = if i < 500 {
                    now as i64 - 10
                } else {
                    now as i64 + 3600
                };
                ch_stmt
                    .execute(params![
                        format!("dev_{i:06}"),
                        i.to_le_bytes().as_slice(),
                        i.to_be_bytes().as_slice(),
                        exp
                    ])
                    .map_err(|e| e.to_string())?;
            }
            drop(ch_stmt);

            Ok::<_, String>(())
        })
        .unwrap();

        let headers = bearer_headers("tok_012345");
        let iters = 200;

        let t0 = Instant::now();
        for _ in 0..iters {
            let _ = authenticate_user(&state, &headers).unwrap();
        }
        let auth_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

        let t1 = Instant::now();
        for _ in 0..iters {
            let _ = try_enrolled_machine_by_id(&state, "mach_012345").unwrap();
        }
        let mach_us = t1.elapsed().as_secs_f64() * 1e6 / iters as f64;

        let t2 = Instant::now();
        for _ in 0..iters {
            let _ = entitlement_for_user(&state, "usr_002345", now).unwrap();
        }
        let ent_us = t2.elapsed().as_secs_f64() * 1e6 / iters as f64;

        let candidates: Vec<String> = (0..100).map(|i| format!("mach_{i:06}")).collect();
        let t3 = Instant::now();
        for _ in 0..20 {
            let _ = evaluate_machines_for_suspension(&state, &candidates, now).unwrap();
        }
        let sweep_ms = t3.elapsed().as_secs_f64() * 1e3 / 20.0;

        let t4 = Instant::now();
        let handles: Vec<_> = (0..16)
            .map(|tid| {
                let d = Arc::clone(&dir);
                std::thread::spawn(move || {
                    for i in 0..100 {
                        let mid = format!("mach_{:06}", (tid * 100 + i) % 25_000);
                        let _ = lease_read(d.path(), |conn| codec::load_machine_by_id(conn, &mid))
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let conc_ms = t4.elapsed().as_secs_f64() * 1e3;
        let conc_qps = 1600.0 / (conc_ms / 1000.0);

        let t5 = Instant::now();
        let deleted: usize = lease_transaction(dir.path(), |tx| {
            tx.execute(
                "DELETE FROM mail_alert_challenges WHERE expires_at < ?1",
                params![now as i64],
            )
            .map_err(|e| e.to_string())
        })
        .unwrap();
        let prune_ms = t5.elapsed().as_secs_f64() * 1e3;

        eprintln!(
            "10WH_BENCH auth={auth_us:.1}us mach={mach_us:.1}us ent={ent_us:.1}us \
             sweep100={sweep_ms:.2}ms conc16x100={conc_ms:.2}ms ({conc_qps:.0}qps) \
             mail_prune50k={prune_ms:.3}ms (deleted={deleted})"
        );
    }
}
