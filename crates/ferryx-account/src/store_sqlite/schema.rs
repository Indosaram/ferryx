use rusqlite::Connection;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

pub const CURRENT_SCHEMA_VERSION: u32 = 16;

/// Schema version written by the original table set, before the onboarding migration.
const BASE_SCHEMA_VERSION: u32 = 1;

/// Schema version written by the onboarding migration (install keys, machine requests).
const ONBOARDING_SCHEMA_VERSION: u32 = 2;

/// Schema version written by the supervisor lease migration.
const SUPERVISOR_LEASE_SCHEMA_VERSION: u32 = 3;

const CONTINUITY_SCHEMA_VERSION: u32 = 4;

/// Schema version written by the browser sync migration (ciphertext blobs, change feed, devices).
const BROWSER_SYNC_SCHEMA_VERSION: u32 = 5;

/// Schema version written by the account sidebar document migration.
const SIDEBAR_DOC_SCHEMA_VERSION: u32 = 6;

/// Schema version written by the machine device key migration.
const DEVICE_KEY_SCHEMA_VERSION: u32 = 7;
/// Who told the owner that no machine holds an account's supervisor lease, per free span.
const NO_HOLDER_REPORT_SCHEMA_VERSION: u32 = 8;
/// Supervisor lease rows keyed by (account, supervisor bot), the bot registry and the chat
/// token fingerprints.
const SUPERVISOR_BOTS_SCHEMA_VERSION: u32 = 9;
/// Schema version written by the token claim revision migration.
const TOKEN_CLAIM_REVISION_SCHEMA_VERSION: u32 = 10;
/// Schema version written by the relay nodes and machine routes migration.
const RELAY_ROUTES_SCHEMA_VERSION: u32 = 11;
/// Schema version written by the multi-bot `supervisor_hosting` migration.
const MULTI_BOT_HOSTING_SCHEMA_VERSION: u32 = 12;
/// Schema version written by the content-free mail alert registry migration.
const MAIL_ALERTS_SCHEMA_VERSION: u32 = 13;
/// Schema version written by the mail host watcher and expiry notice migration.
const MAIL_HOST_WATCH_SCHEMA_VERSION: u32 = 14;
/// Schema version written by the mail decision sync migration.
const MAIL_SYNC_SCHEMA_VERSION: u32 = 15;
/// Schema version written by the mail alert secondary indexes migration.
const MAIL_ALERTS_INDEXES_SCHEMA_VERSION: u32 = 16;

/// Dedicated lock file that serializes database initialization inside an account dir.
pub const INIT_LOCK_FILENAME: &str = "account-store.init.lock";

/// Serializes the one-time initialization window - the rollback-journal to WAL transition plus
/// the initial schema DDL - across threads of this process and across processes.
///
/// SQLite cannot be asked to serialize this window: changing into WAL is refused from inside a
/// transaction (`cannot change into wal mode from within a transaction`), and the transition
/// takes its exclusive lock through `pagerExclusiveLock`, which returns SQLITE_BUSY directly
/// instead of consulting the busy handler. Two connections that open the same *fresh* database
/// at the same time therefore fail with `database is locked` even with a busy timeout set. The
/// window is serialized here instead: a process-wide mutex for threads of this process and an
/// exclusive lock on a dedicated file for other processes. The file lock dies with its holder,
/// so a crashed process cannot wedge initialization.
///
/// Holding order: this is the innermost account-store lock. Nothing acquired inside the
/// initialization window may take `account-store.lock`.
pub fn lock_initialization(dir: &Path) -> Result<InitLockGuard, String> {
    let in_process = INIT_MUTEX.lock().map_err(|_| {
        "Account store initialization lock is poisoned: a previous initialization panicked while \
         holding it"
            .to_string()
    })?;
    let path = dir.join(INIT_LOCK_FILENAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|error| {
            format!(
                "Failed to open account store init lock {}: {error}",
                path.display()
            )
        })?;
    file.lock().map_err(|error| {
        format!(
            "Failed to lock account store init lock {}: {error}",
            path.display()
        )
    })?;
    Ok(InitLockGuard {
        _file: file,
        _in_process: in_process,
    })
}

static INIT_MUTEX: Mutex<()> = Mutex::new(());

/// Holds both initialization locks. Dropping it releases the file lock first, then the in-process
/// mutex.
///
/// The fields are private on purpose: the guard is RAII only, so a caller can hold the lock and
/// drop it, but cannot take a lock out of the struct or keep one alive past the guard.
pub struct InitLockGuard {
    /// Cross-process exclusive lock on [`INIT_LOCK_FILENAME`], released on close or drop.
    _file: File,
    /// Process-wide mutex covering threads of this process, released on drop.
    _in_process: MutexGuard<'static, ()>,
}

/// How long a connection waits for another process's write lock before SQLite reports
/// "database is locked". Writers of one process are serialized before they reach SQLite.
pub const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

pub fn configure_connection(conn: &Connection) -> Result<(), String> {
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|error| format!("Failed to set busy timeout: {error}"))?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|error| format!("Failed to set journal_mode WAL: {error}"))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|error| format!("Failed to enable foreign_keys: {error}"))?;
    Ok(())
}

/// Creates or upgrades the schema. `read_only` is true on a warm standby (`standby.readonly`):
/// a replica restored from the primary must not be rewritten by this process, so v3 and v4 are
/// skipped there. Lease readers report `LEASE_UNSUPPORTED`; continuity readers return no pointer.
/// Migrations are forward-only: a binary that does not know a newer schema must never read or
/// write it (an old relay rolled back onto a migrated store).
pub fn refuse_newer_schema(user_version: u32) -> Result<(), String> {
    if user_version > CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "{}: the account store has schema version {user_version}, newer than the \
             {CURRENT_SCHEMA_VERSION} this binary knows; run a newer relay",
            super::SCHEMA_TOO_NEW_ERROR_CODE
        ));
    }
    Ok(())
}

pub fn init_schema(conn: &mut Connection, read_only: bool) -> Result<(), String> {
    let user_version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| format!("Failed to query PRAGMA user_version: {error}"))?;
    refuse_newer_schema(user_version)?;

    if user_version == 0 {
        let tx = conn
            .transaction()
            .map_err(|error| format!("Failed to begin schema transaction: {error}"))?;

        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS schema_migrations (
                migration_key TEXT PRIMARY KEY,
                applied_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS users (
                user_id TEXT PRIMARY KEY,
                email TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE UNIQUE INDEX IF NOT EXISTS users_email_unique ON users(email);

            CREATE TABLE IF NOT EXISTS sessions (
                token_hash TEXT PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                expires_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS sessions_user_id ON sessions(user_id);
            CREATE INDEX IF NOT EXISTS sessions_expires_at ON sessions(expires_at);

            CREATE TABLE IF NOT EXISTS login_codes (
                code_hash TEXT PRIMARY KEY,
                email TEXT NOT NULL,
                expires_at INTEGER NOT NULL,
                consumed_at INTEGER,
                login_handle_hash TEXT
            );
            CREATE INDEX IF NOT EXISTS login_codes_expires_at ON login_codes(expires_at);

            CREATE TABLE IF NOT EXISTS enrollment_codes (
                code_hash TEXT PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                account_origin TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS enrollment_codes_expires_at ON enrollment_codes(expires_at);

            CREATE TABLE IF NOT EXISTS machines (
                machine_record_id TEXT PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                machine_id TEXT NOT NULL,
                display_name TEXT NOT NULL,
                public_key TEXT NOT NULL,
                attach_public_key TEXT NOT NULL,
                relay_origin TEXT NOT NULL,
                platform TEXT NOT NULL,
                enrollment_epoch INTEGER NOT NULL,
                enrolled_at INTEGER NOT NULL,
                last_seen_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE UNIQUE INDEX IF NOT EXISTS machines_machine_id_unique ON machines(machine_id);
            CREATE INDEX IF NOT EXISTS machines_user_id ON machines(user_id);

            CREATE TABLE IF NOT EXISTS grants (
                grant_id TEXT PRIMARY KEY,
                machine_record_id TEXT NOT NULL REFERENCES machines(machine_record_id) ON DELETE CASCADE,
                owner_user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                pairing_token_hash TEXT NOT NULL,
                grant_scope TEXT NOT NULL,
                device_attach_public_key TEXT NOT NULL,
                installation_id TEXT NOT NULL,
                issued_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS grants_expires_at ON grants(expires_at);

            CREATE TABLE IF NOT EXISTS device_auths (
                device_code_hash TEXT PRIMARY KEY,
                user_code TEXT NOT NULL,
                email TEXT NOT NULL,
                email_token_hash TEXT NOT NULL,
                enrollment_code TEXT,
                expires_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS device_auths_user_code ON device_auths(user_code);

            CREATE TABLE IF NOT EXISTS subscriptions (
                subscription_id TEXT PRIMARY KEY,
                owner_user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                org_id TEXT,
                plan_key TEXT NOT NULL,
                seats INTEGER NOT NULL,
                host_packs INTEGER NOT NULL,
                kind TEXT NOT NULL,
                status TEXT NOT NULL,
                ends_at INTEGER,
                ls_customer_id TEXT,
                ls_updated_at INTEGER NOT NULL,
                manage_url TEXT
            );
            CREATE INDEX IF NOT EXISTS subscriptions_owner ON subscriptions(owner_user_id);
            CREATE INDEX IF NOT EXISTS subscriptions_org ON subscriptions(org_id);
            CREATE INDEX IF NOT EXISTS subscriptions_status ON subscriptions(status);

            CREATE TABLE IF NOT EXISTS billing_states (
                owner_key TEXT PRIMARY KEY,
                grace_started_at INTEGER,
                stopped_at INTEGER,
                last_notice TEXT
            );

            CREATE TABLE IF NOT EXISTS payment_events (
                event_key TEXT PRIMARY KEY,
                event_name TEXT NOT NULL,
                received_at INTEGER NOT NULL,
                applied_at INTEGER,
                outcome TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS payment_events_received ON payment_events(received_at);

            CREATE TABLE IF NOT EXISTS orgs (
                org_id TEXT PRIMARY KEY,
                owner_user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                name TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS orgs_owner ON orgs(owner_user_id);

            CREATE TABLE IF NOT EXISTS org_members (
                org_id TEXT NOT NULL REFERENCES orgs(org_id) ON DELETE CASCADE,
                user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                role TEXT NOT NULL,
                joined_at INTEGER NOT NULL,
                PRIMARY KEY (org_id, user_id)
            );
            CREATE INDEX IF NOT EXISTS org_members_user ON org_members(user_id);

            CREATE TABLE IF NOT EXISTS org_invites (
                token_hash TEXT PRIMARY KEY,
                org_id TEXT NOT NULL REFERENCES orgs(org_id) ON DELETE CASCADE,
                email TEXT NOT NULL,
                expires_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS org_invites_org ON org_invites(org_id);
            CREATE INDEX IF NOT EXISTS org_invites_expires_at ON org_invites(expires_at);
            "#,
        )
        .map_err(|error| format!("Failed to create schema tables: {error}"))?;

        tx.pragma_update(None, "user_version", BASE_SCHEMA_VERSION)
            .map_err(|error| {
                format!("Failed to set user_version to {BASE_SCHEMA_VERSION}: {error}")
            })?;

        tx.commit()
            .map_err(|error| format!("Failed to commit schema initialization: {error}"))?;
    }

    let user_version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| format!("Failed to query PRAGMA user_version: {error}"))?;
    let user_version = if user_version < ONBOARDING_SCHEMA_VERSION {
        migrate_to_v2(conn)?;
        ONBOARDING_SCHEMA_VERSION
    } else {
        user_version
    };
    if user_version < SUPERVISOR_LEASE_SCHEMA_VERSION && !read_only {
        migrate_to_v3(conn)?;
    }
    if user_version < CONTINUITY_SCHEMA_VERSION && !read_only {
        migrate_to_v4(conn)?;
    }
    if user_version < BROWSER_SYNC_SCHEMA_VERSION && !read_only {
        migrate_to_v5(conn)?;
    }
    if user_version < SIDEBAR_DOC_SCHEMA_VERSION && !read_only {
        migrate_to_v6(conn)?;
    }
    if user_version < DEVICE_KEY_SCHEMA_VERSION && !read_only {
        migrate_to_v7(conn)?;
    }
    if user_version < NO_HOLDER_REPORT_SCHEMA_VERSION && !read_only {
        migrate_to_v8(conn)?;
    }
    if user_version < SUPERVISOR_BOTS_SCHEMA_VERSION && !read_only {
        migrate_to_v9(conn)?;
    }
    if user_version < TOKEN_CLAIM_REVISION_SCHEMA_VERSION && !read_only {
        migrate_to_v10(conn)?;
    }
    if user_version < RELAY_ROUTES_SCHEMA_VERSION && !read_only {
        migrate_to_v11(conn)?;
    }
    if user_version < MULTI_BOT_HOSTING_SCHEMA_VERSION && !read_only {
        migrate_to_v12(conn)?;
    }
    if user_version < MAIL_ALERTS_SCHEMA_VERSION && !read_only {
        migrate_to_v13(conn)?;
    }
    if user_version < MAIL_HOST_WATCH_SCHEMA_VERSION && !read_only {
        migrate_to_v14(conn)?;
    }
    if user_version < MAIL_SYNC_SCHEMA_VERSION && !read_only {
        migrate_to_v15(conn)?;
    }
    if user_version < MAIL_ALERTS_INDEXES_SCHEMA_VERSION && !read_only {
        migrate_to_v16(conn)?;
    }
    if !read_only {
        ensure_mail_alert_indexes(conn)?;
    }

    Ok(())
}

/// Additive onboarding migration: install-key and machine-binding columns on
/// `enrollment_codes` (existing rows become `kind = 'code'`) plus the `machine_requests` table.
fn migrate_to_v2(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v2 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        ALTER TABLE enrollment_codes ADD COLUMN kind TEXT NOT NULL DEFAULT 'code';
        ALTER TABLE enrollment_codes ADD COLUMN key_id TEXT;
        ALTER TABLE enrollment_codes ADD COLUMN label TEXT;
        ALTER TABLE enrollment_codes ADD COLUMN created_at INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE enrollment_codes ADD COLUMN consumed_at INTEGER;
        ALTER TABLE enrollment_codes ADD COLUMN consumed_machine_id TEXT;
        ALTER TABLE enrollment_codes ADD COLUMN bound_machine_id TEXT;
        ALTER TABLE enrollment_codes ADD COLUMN bound_public_key TEXT;
        CREATE INDEX IF NOT EXISTS enrollment_codes_user_kind ON enrollment_codes(user_id, kind);

        CREATE TABLE IF NOT EXISTS machine_requests (
            request_id TEXT PRIMARY KEY,
            device_code_hash TEXT NOT NULL,
            user_code TEXT NOT NULL,
            machine_id TEXT NOT NULL,
            public_key TEXT NOT NULL,
            display_name TEXT NOT NULL,
            platform TEXT NOT NULL,
            app_version TEXT NOT NULL,
            email_hint TEXT,
            requester_ip TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            status TEXT NOT NULL,
            decided_by TEXT,
            decided_at INTEGER,
            enrollment_code TEXT,
            last_polled_at INTEGER
        );
        CREATE UNIQUE INDEX IF NOT EXISTS machine_requests_device_code ON machine_requests(device_code_hash);
        CREATE INDEX IF NOT EXISTS machine_requests_user_code ON machine_requests(user_code);
        CREATE INDEX IF NOT EXISTS machine_requests_expires_at ON machine_requests(expires_at);
        "#,
    )
    .map_err(|error| format!("Failed to apply v2 onboarding migration: {error}"))?;
    tx.pragma_update(None, "user_version", ONBOARDING_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {ONBOARDING_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v2 onboarding migration: {error}"))
}

/// Additive supervisor lease migration: the per-account lease row, the per-account fence
/// high-water mark (never decreases) and the single-row relay epoch, seeded with 0. Lease rows
/// are never deleted, only marked released; `account::supervisor_lease` owns every write.
fn migrate_to_v3(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v3 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS supervisor_leases (
            user_id TEXT PRIMARY KEY,
            holder_machine_id TEXT NOT NULL,
            fence INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            checkpoint_id TEXT,
            checkpoint_at INTEGER,
            released INTEGER NOT NULL DEFAULT 0,
            reserved_for TEXT,
            reserved_fence INTEGER,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS supervisor_lease_fences (
            user_id TEXT PRIMARY KEY,
            last_fence INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS supervisor_relay_epoch (
            epoch INTEGER NOT NULL
        );
        INSERT INTO supervisor_relay_epoch (epoch)
            SELECT 0 WHERE NOT EXISTS (SELECT 1 FROM supervisor_relay_epoch);
        "#,
    )
    .map_err(|error| format!("Failed to apply v3 supervisor lease migration: {error}"))?;
    tx.pragma_update(None, "user_version", SUPERVISOR_LEASE_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {SUPERVISOR_LEASE_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v3 supervisor lease migration: {error}"))
}

/// Target columns are nullable so clearing preserves the revision high-water mark.
fn migrate_to_v4(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v4 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS continuity_pointers (
            user_id TEXT PRIMARY KEY REFERENCES users(user_id) ON DELETE CASCADE,
            machine_id TEXT,
            workspace_id TEXT,
            worktree_slug TEXT,
            session_id TEXT,
            revision INTEGER NOT NULL CHECK (revision > 0),
            updated_at INTEGER NOT NULL,
            CHECK ((machine_id IS NULL AND workspace_id IS NULL AND worktree_slug IS NULL AND session_id IS NULL)
                OR (machine_id IS NOT NULL AND workspace_id IS NOT NULL AND session_id IS NOT NULL))
        );
        "#,
    )
    .map_err(|error| format!("Failed to apply v4 continuity migration: {error}"))?;
    tx.pragma_update(None, "user_version", CONTINUITY_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {CONTINUITY_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v4 continuity migration: {error}"))
}

/// Additive browser sync migration. The service stores only ciphertext it cannot read: one row
/// per (account, collection, record id) with a client-chosen version for optimistic concurrency,
/// and a per-account sequence that orders the change feed. Every table cascades from `users`, so
/// deleting an account deletes its sync data.
fn migrate_to_v5(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v5 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS sync_accounts (
            user_id TEXT PRIMARY KEY REFERENCES users(user_id) ON DELETE CASCADE,
            key_id TEXT,
            seq INTEGER NOT NULL DEFAULT 0,
            used_bytes INTEGER NOT NULL DEFAULT 0,
            record_count INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS sync_records (
            user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
            collection TEXT NOT NULL,
            record_id TEXT NOT NULL,
            version INTEGER NOT NULL CHECK (version > 0),
            seq INTEGER NOT NULL,
            ciphertext BLOB NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (user_id, collection, record_id)
        );
        CREATE INDEX IF NOT EXISTS sync_records_feed ON sync_records(user_id, seq);
        CREATE TABLE IF NOT EXISTS sync_devices (
            user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
            device_id TEXT NOT NULL,
            name TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            last_seen_at INTEGER NOT NULL,
            PRIMARY KEY (user_id, device_id)
        );
        "#,
    )
    .map_err(|error| format!("Failed to apply v5 browser sync migration: {error}"))?;
    tx.pragma_update(None, "user_version", BROWSER_SYNC_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {BROWSER_SYNC_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v5 browser sync migration: {error}"))
}

/// Additive account sidebar migration: one JSON document per account, written only through
/// `account::sidebar_doc` with a compare-and-set revision. It cascades from `users`, so deleting
/// an account deletes its sidebar document.
fn migrate_to_v6(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v6 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS account_sidebar_docs (
            user_id TEXT PRIMARY KEY REFERENCES users(user_id) ON DELETE CASCADE,
            revision INTEGER NOT NULL CHECK (revision > 0),
            body TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            updated_by_machine TEXT
        );
        "#,
    )
    .map_err(|error| format!("Failed to apply v6 sidebar migration: {error}"))?;
    tx.pragma_update(None, "user_version", SIDEBAR_DOC_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {SIDEBAR_DOC_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v6 sidebar migration: {error}"))
}

/// Additive device key migration: a nullable `machines.device_key` column plus an index on
/// (owner, key) for the enroll takeover lookup. Synthetic pre-v7 databases may lack the
/// `machines` table, and a column added by hand must not be added twice, so both statements
/// are guarded.
fn migrate_to_v7(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v7 migration transaction: {error}"))?;
    if super::codec::table_exists(&tx, "machines")? {
        if !super::codec::column_exists(&tx, "machines", "device_key")? {
            tx.execute_batch("ALTER TABLE machines ADD COLUMN device_key TEXT;")
                .map_err(|error| format!("Failed to add machines.device_key: {error}"))?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS machines_user_device_key ON machines(user_id, device_key);",
        )
        .map_err(|error| format!("Failed to index machines.device_key: {error}"))?;
    }
    tx.pragma_update(None, "user_version", DEVICE_KEY_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {DEVICE_KEY_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v7 device key migration: {error}"))
}

/// Additive no-holder report migration: per account, the first machine that told the owner
/// that no machine holds the supervisor lease, and the free lease row (fence, expiry) that
/// span is about. `account::supervisor_lease` owns every read and write.
fn migrate_to_v8(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v8 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS supervisor_lease_no_holder_reports (
            user_id TEXT PRIMARY KEY,
            machine_id TEXT NOT NULL,
            reported_at INTEGER NOT NULL,
            fence INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        "#,
    )
    .map_err(|error| format!("Failed to apply v8 no-holder report migration: {error}"))?;
    tx.pragma_update(None, "user_version", NO_HOLDER_REPORT_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {NO_HOLDER_REPORT_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v8 no-holder report migration: {error}"))
}

/// Supervisor bot migration. The three lease tables are rebuilt (create, copy, drop, rename)
/// with primary key `(user_id, supervisor_id)`; every existing row becomes bot `default`, the
/// only supervisor an account had. No other row is rewritten. It also adds the bot registry
/// (`default` is implicit and never stored until renamed), the per-account HMAC key for chat
/// token fingerprints and the fingerprints themselves. `account::supervisor_lease` and
/// `account::supervisor_bots` own every read and write.
fn migrate_to_v9(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v9 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        CREATE TABLE supervisor_leases_v9 (
            user_id TEXT NOT NULL,
            supervisor_id TEXT NOT NULL DEFAULT 'default',
            holder_machine_id TEXT NOT NULL,
            fence INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            checkpoint_id TEXT,
            checkpoint_at INTEGER,
            released INTEGER NOT NULL DEFAULT 0,
            reserved_for TEXT,
            reserved_fence INTEGER,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (user_id, supervisor_id)
        );
        INSERT INTO supervisor_leases_v9 (user_id, supervisor_id, holder_machine_id, fence,
            expires_at, checkpoint_id, checkpoint_at, released, reserved_for, reserved_fence,
            updated_at)
            SELECT user_id, 'default', holder_machine_id, fence, expires_at, checkpoint_id,
            checkpoint_at, released, reserved_for, reserved_fence, updated_at
            FROM supervisor_leases;
        DROP TABLE supervisor_leases;
        ALTER TABLE supervisor_leases_v9 RENAME TO supervisor_leases;

        CREATE TABLE supervisor_lease_fences_v9 (
            user_id TEXT NOT NULL,
            supervisor_id TEXT NOT NULL DEFAULT 'default',
            last_fence INTEGER NOT NULL,
            PRIMARY KEY (user_id, supervisor_id)
        );
        INSERT INTO supervisor_lease_fences_v9 (user_id, supervisor_id, last_fence)
            SELECT user_id, 'default', last_fence FROM supervisor_lease_fences;
        DROP TABLE supervisor_lease_fences;
        ALTER TABLE supervisor_lease_fences_v9 RENAME TO supervisor_lease_fences;

        CREATE TABLE supervisor_lease_no_holder_reports_v9 (
            user_id TEXT NOT NULL,
            supervisor_id TEXT NOT NULL DEFAULT 'default',
            machine_id TEXT NOT NULL,
            reported_at INTEGER NOT NULL,
            fence INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            PRIMARY KEY (user_id, supervisor_id)
        );
        INSERT INTO supervisor_lease_no_holder_reports_v9 (user_id, supervisor_id, machine_id,
            reported_at, fence, expires_at)
            SELECT user_id, 'default', machine_id, reported_at, fence, expires_at
            FROM supervisor_lease_no_holder_reports;
        DROP TABLE supervisor_lease_no_holder_reports;
        ALTER TABLE supervisor_lease_no_holder_reports_v9
            RENAME TO supervisor_lease_no_holder_reports;

        CREATE TABLE IF NOT EXISTS supervisor_registry (
            user_id TEXT NOT NULL,
            supervisor_id TEXT NOT NULL,
            name TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            deleted_at INTEGER,
            PRIMARY KEY (user_id, supervisor_id)
        );

        CREATE TABLE IF NOT EXISTS supervisor_token_keys (
            user_id TEXT PRIMARY KEY,
            hmac_key BLOB NOT NULL,
            created_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS supervisor_token_fingerprints (
            user_id TEXT NOT NULL,
            supervisor_id TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            platform TEXT NOT NULL,
            PRIMARY KEY (user_id, fingerprint)
        );

        CREATE TABLE IF NOT EXISTS supervisor_hosting (
            user_id TEXT NOT NULL,
            machine_id TEXT NOT NULL,
            supervisor_id TEXT NOT NULL,
            PRIMARY KEY (user_id, machine_id)
        );
        "#,
    )
    .map_err(|error| format!("Failed to apply v9 supervisor bot migration: {error}"))?;
    tx.pragma_update(None, "user_version", SUPERVISOR_BOTS_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {SUPERVISOR_BOTS_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v9 supervisor bot migration: {error}"))
}

/// Adds per-account claim revision tracking so a delayed holder release cannot delete claims
/// recorded after the round's snapshot. As in v7, an existing column is not added twice.
fn migrate_to_v10(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v10 migration transaction: {error}"))?;
    for (table, column) in [
        ("supervisor_token_keys", "last_revision"),
        ("supervisor_token_fingerprints", "claim_revision"),
    ] {
        if !super::codec::column_exists(&tx, table, column)? {
            tx.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0;"
            ))
            .map_err(|error| format!("Failed to add {table}.{column}: {error}"))?;
        }
    }
    tx.pragma_update(None, "user_version", TOKEN_CLAIM_REVISION_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {TOKEN_CLAIM_REVISION_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v10 token claim revision migration: {error}"))
}

fn migrate_to_v11(conn: &mut Connection) -> Result<(), String> {
    let tx = conn.transaction().map_err(|error| {
        format!("Failed to begin v11 relay routes migration transaction: {error}")
    })?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS relay_nodes (
            node_id TEXT PRIMARY KEY,
            origin TEXT NOT NULL,
            token_hash TEXT NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('active', 'draining', 'down')),
            last_heartbeat INTEGER NOT NULL DEFAULT 0,
            drain_target TEXT,
            drain_started_at INTEGER,
            -- A node that went down during a drain keeps the order.
            CHECK (state = 'down' OR (state = 'draining') = (drain_target IS NOT NULL)),
            CHECK ((drain_target IS NULL) = (drain_started_at IS NULL))
        );
        CREATE TABLE IF NOT EXISTS machine_routes (
            machine_id TEXT PRIMARY KEY,
            node_id TEXT NOT NULL,
            route_epoch INTEGER NOT NULL CHECK (route_epoch > 0),
            updated_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS machine_routes_epoch ON machine_routes(route_epoch);
        "#,
    )
    .map_err(|error| format!("Failed to create relay routes tables: {error}"))?;
    tx.pragma_update(None, "user_version", RELAY_ROUTES_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {RELAY_ROUTES_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v11 relay routes migration: {error}"))
}

/// Rebuilds `supervisor_hosting` with primary key `(user_id, machine_id, supervisor_id)` so one
/// machine can host multiple supervisor bots simultaneously. Existing rows with a non-null
/// `supervisor_id` survive unchanged.
fn migrate_to_v12(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v12 migration transaction: {error}"))?;
    if super::codec::table_exists(&tx, "supervisor_hosting")? {
        tx.execute_batch(
            r#"
            CREATE TABLE supervisor_hosting_v12 (
                user_id TEXT NOT NULL,
                machine_id TEXT NOT NULL,
                supervisor_id TEXT NOT NULL,
                PRIMARY KEY (user_id, machine_id, supervisor_id)
            );
            INSERT OR IGNORE INTO supervisor_hosting_v12 (user_id, machine_id, supervisor_id)
                SELECT user_id, machine_id, supervisor_id
                FROM supervisor_hosting
                WHERE supervisor_id IS NOT NULL;
            DROP TABLE supervisor_hosting;
            ALTER TABLE supervisor_hosting_v12 RENAME TO supervisor_hosting;
            "#,
        )
        .map_err(|error| format!("Failed to apply v12 multi-bot hosting migration: {error}"))?;
    } else {
        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS supervisor_hosting (
                user_id TEXT NOT NULL,
                machine_id TEXT NOT NULL,
                supervisor_id TEXT NOT NULL,
                PRIMARY KEY (user_id, machine_id, supervisor_id)
            );
            "#,
        )
        .map_err(|error| format!("Failed to create v12 supervisor_hosting table: {error}"))?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS supervisor_hosting_user_bot \
         ON supervisor_hosting(user_id, supervisor_id);",
    )
    .map_err(|error| format!("Failed to index v12 supervisor_hosting: {error}"))?;
    tx.pragma_update(None, "user_version", MULTI_BOT_HOSTING_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {MULTI_BOT_HOSTING_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v12 multi-bot hosting migration: {error}"))
}

/// Adds the content-free mail alert registry tables (`mail_alert_devices`,
/// `mail_alert_challenges`, `mail_alert_mailboxes`, `mail_alert_nonces`, `mail_alert_pending_watcher_deletions`).
fn migrate_to_v13(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v13 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS mail_alert_devices (
            device_id TEXT PRIMARY KEY,
            public_key BLOB NOT NULL UNIQUE,
            push_platform TEXT NOT NULL CHECK (push_platform IN ('apns', 'fcm')),
            push_token_enc BLOB NOT NULL,
            push_token_hmac BLOB NOT NULL,
            apns_env TEXT CHECK (apns_env IS NULL OR apns_env IN ('sandbox', 'production')),
            last_checkin_at INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS mail_alert_devices_token
            ON mail_alert_devices(push_token_hmac);

        -- Registrations not yet proven to reach their push token.
        CREATE TABLE IF NOT EXISTS mail_alert_challenges (
            device_id TEXT PRIMARY KEY,
            public_key BLOB NOT NULL,
            push_platform TEXT NOT NULL CHECK (push_platform IN ('apns', 'fcm')),
            push_token_enc BLOB NOT NULL,
            push_token_hmac BLOB NOT NULL,
            apns_env TEXT CHECK (apns_env IS NULL OR apns_env IN ('sandbox', 'production')),
            nonce_hash BLOB NOT NULL,
            expires_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS mail_alert_mailboxes (
            mailbox_handle TEXT PRIMARY KEY,
            device_id TEXT NOT NULL REFERENCES mail_alert_devices(device_id) ON DELETE CASCADE,
            provider TEXT NOT NULL,
            gmail_address_hmac BLOB,
            client_state_hash BLOB,
            watcher_capability_hash BLOB,
            server_watch_state TEXT,
            server_watch_state_num INTEGER NOT NULL DEFAULT 0,
            collapse_id TEXT,
            provider_subscription_id TEXT,
            expires_at INTEGER,
            pulse_flag INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS mail_alert_mailboxes_device
            ON mail_alert_mailboxes(device_id);
        CREATE INDEX IF NOT EXISTS mail_alert_mailboxes_gmail_hmac
            ON mail_alert_mailboxes(gmail_address_hmac)
            WHERE gmail_address_hmac IS NOT NULL;
        CREATE INDEX IF NOT EXISTS mail_alert_mailboxes_sub
            ON mail_alert_mailboxes(provider_subscription_id)
            WHERE provider_subscription_id IS NOT NULL;

        CREATE TABLE IF NOT EXISTS mail_alert_nonces (
            device_id TEXT NOT NULL REFERENCES mail_alert_devices(device_id) ON DELETE CASCADE,
            nonce TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            PRIMARY KEY (device_id, nonce)
        );
        CREATE INDEX IF NOT EXISTS mail_alert_nonces_expires
            ON mail_alert_nonces(expires_at);

        CREATE TABLE IF NOT EXISTS mail_alert_pending_watcher_deletions (
            deletion_id TEXT PRIMARY KEY,
            mailbox_handle TEXT NOT NULL,
            watcher_capability_hash BLOB NOT NULL,
            created_at INTEGER NOT NULL
        );
        "#,
    )
    .map_err(|error| format!("Failed to create v13 mail alert registry tables: {error}"))?;
    tx.pragma_update(None, "user_version", MAIL_ALERTS_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {MAIL_ALERTS_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v13 mail alert registry migration: {error}"))
}

/// Adds `mail_alert_host_watchers` (a user's own computer watching a mailbox) and
/// `mail_alert_expiry_notices` (the subscription expiry already announced).
fn migrate_to_v14(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v14 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS mail_alert_host_watchers (
            mailbox_handle TEXT PRIMARY KEY
                REFERENCES mail_alert_mailboxes(mailbox_handle) ON DELETE CASCADE,
            capability_hash BLOB NOT NULL,
            last_seen_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS mail_alert_expiry_notices (
            mailbox_handle TEXT PRIMARY KEY
                REFERENCES mail_alert_mailboxes(mailbox_handle) ON DELETE CASCADE,
            expires_at INTEGER NOT NULL
        );
        "#,
    )
    .map_err(|error| format!("Failed to create v14 mail host watcher tables: {error}"))?;
    tx.pragma_update(None, "user_version", MAIL_HOST_WATCH_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {MAIL_HOST_WATCH_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v14 mail host watcher migration: {error}"))
}

/// Adds the end-to-end encrypted mail decision store (`mail_sync_accounts`,
/// `mail_sync_records`), separate from browser sync.
fn migrate_to_v15(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v15 migration transaction: {error}"))?;
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS mail_sync_accounts (
            user_id TEXT PRIMARY KEY REFERENCES users(user_id) ON DELETE CASCADE,
            key_id TEXT,
            seq INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS mail_sync_records (
            user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
            record_id TEXT NOT NULL,
            version INTEGER NOT NULL CHECK (version > 0),
            seq INTEGER NOT NULL,
            ciphertext BLOB NOT NULL,
            deleted INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (user_id, record_id)
        );
        CREATE INDEX IF NOT EXISTS mail_sync_records_feed ON mail_sync_records(user_id, seq);
        "#,
    )
    .map_err(|error| format!("Failed to apply v15 mail sync migration: {error}"))?;
    tx.pragma_update(None, "user_version", MAIL_SYNC_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {MAIL_SYNC_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v15 mail sync migration: {error}"))
}

/// Covering and partial indexes for `mail_alert_*` scheduler, expiry, pruning, challenge lookup,
/// and watcher queries.
const MAIL_ALERT_INDEXES: [(&str, &str, &str); 7] = [
    (
        "mail_alert_devices",
        "mail_alert_devices_last_checkin",
        "CREATE INDEX IF NOT EXISTS mail_alert_devices_last_checkin \
         ON mail_alert_devices(last_checkin_at, device_id);",
    ),
    (
        "mail_alert_challenges",
        "mail_alert_challenges_expires",
        "CREATE INDEX IF NOT EXISTS mail_alert_challenges_expires \
         ON mail_alert_challenges(expires_at);",
    ),
    (
        "mail_alert_challenges",
        "mail_alert_challenges_token",
        "CREATE INDEX IF NOT EXISTS mail_alert_challenges_token \
         ON mail_alert_challenges(push_token_hmac);",
    ),
    (
        "mail_alert_mailboxes",
        "mail_alert_mailboxes_expires",
        "CREATE INDEX IF NOT EXISTS mail_alert_mailboxes_expires \
         ON mail_alert_mailboxes(expires_at, mailbox_handle, device_id) \
         WHERE expires_at IS NOT NULL;",
    ),
    (
        "mail_alert_pending_watcher_deletions",
        "mail_alert_pending_watcher_deletions_handle",
        "CREATE INDEX IF NOT EXISTS mail_alert_pending_watcher_deletions_handle \
         ON mail_alert_pending_watcher_deletions(mailbox_handle);",
    ),
    (
        "mail_alert_pending_watcher_deletions",
        "mail_alert_pending_watcher_deletions_created",
        "CREATE INDEX IF NOT EXISTS mail_alert_pending_watcher_deletions_created \
         ON mail_alert_pending_watcher_deletions(created_at, deletion_id);",
    ),
    (
        "mail_alert_host_watchers",
        "mail_alert_host_watchers_last_seen",
        "CREATE INDEX IF NOT EXISTS mail_alert_host_watchers_last_seen \
         ON mail_alert_host_watchers(last_seen_at, mailbox_handle);",
    ),
];

/// Adds secondary covering/partial indexes on `mail_alert_*` hot predicate columns and bumps
/// `user_version` to [`MAIL_ALERTS_INDEXES_SCHEMA_VERSION`].
fn migrate_to_v16(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin v16 migration transaction: {error}"))?;
    for (table, _index_name, ddl) in MAIL_ALERT_INDEXES {
        if super::codec::table_exists(&tx, table)? {
            tx.execute_batch(ddl).map_err(|error| {
                format!("Failed to apply v16 mail_alert index on {table}: {error}")
            })?;
        }
    }
    tx.pragma_update(None, "user_version", MAIL_ALERTS_INDEXES_SCHEMA_VERSION)
        .map_err(|error| {
            format!("Failed to set user_version to {MAIL_ALERTS_INDEXES_SCHEMA_VERSION}: {error}")
        })?;
    tx.commit()
        .map_err(|error| format!("Failed to commit v16 mail alert indexes migration: {error}"))
}

/// Idempotently creates any missing covering/partial indexes in [`MAIL_ALERT_INDEXES`] for
/// existing v15/v16 databases (for example, databases upgraded to v16 before all 7 indexes were
/// unified). Checks `sqlite_master` first so already-indexed databases avoid taking a write lock
/// on open, and guards each index with `table_exists` for synthetic/partial test schemas.
fn ensure_mail_alert_indexes(conn: &mut Connection) -> Result<(), String> {
    let existing: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name IN (\
             'mail_alert_devices_last_checkin',\
             'mail_alert_challenges_expires',\
             'mail_alert_challenges_token',\
             'mail_alert_mailboxes_expires',\
             'mail_alert_pending_watcher_deletions_handle',\
             'mail_alert_pending_watcher_deletions_created',\
             'mail_alert_host_watchers_last_seen')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("Failed to inspect mail_alert indexes: {error}"))?;
    if existing as usize == MAIL_ALERT_INDEXES.len() {
        return Ok(());
    }
    let tx = conn
        .transaction()
        .map_err(|error| format!("Failed to begin mail_alert index migration: {error}"))?;
    for (table, _index_name, ddl) in MAIL_ALERT_INDEXES {
        if super::codec::table_exists(&tx, table)? {
            tx.execute_batch(ddl).map_err(|error| {
                format!("Failed to create mail_alert index on {table}: {error}")
            })?;
        }
    }
    tx.commit()
        .map_err(|error| format!("Failed to commit mail_alert index migration: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::sync::TryLockError;

    /// Env vars that turn this test binary into the cross-process probe helper.
    const PROBE_PATH_VAR: &str = "FERRYX_INIT_LOCK_PROBE_PATH";
    const PROBE_WANT_VAR: &str = "FERRYX_INIT_LOCK_PROBE_WANT";
    /// Verdict sentinel the helper prints. The parent asserts on it, so a test filter that matches
    /// nothing (no verdict) can never look like a pass.
    const PROBE_SENTINEL: &str = "FERRYX_INIT_LOCK_PROBE:";

    /// Bound for every wait in these tests: event waits only, never sleeps or polling.
    const WAIT_LIMIT: Duration = Duration::from_secs(10);

    #[test]
    fn continuity_migration_from_fresh_v1_v2_and_v3_preserves_users() {
        for version in 0..=3 {
            let mut conn = Connection::open_in_memory().unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            if version > 0 {
                conn.execute_batch(
                    "CREATE TABLE users (user_id TEXT PRIMARY KEY, email TEXT NOT NULL, created_at INTEGER NOT NULL);
                     CREATE TABLE enrollment_codes (code_hash TEXT PRIMARY KEY,
                        user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                        account_origin TEXT NOT NULL, expires_at INTEGER NOT NULL);
                     INSERT INTO users VALUES ('u', 'u@test.local', 1);
                     PRAGMA user_version = 1;",
                ).unwrap();
                if version >= 2 {
                    migrate_to_v2(&mut conn).unwrap();
                }
                if version >= 3 {
                    migrate_to_v3(&mut conn).unwrap();
                }
            }
            init_schema(&mut conn, false).unwrap();
            init_schema(&mut conn, false).unwrap();
            assert_eq!(
                conn.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
                    .unwrap(),
                CURRENT_SCHEMA_VERSION
            );
            assert_eq!(
                conn.query_row("SELECT count(*) FROM continuity_pointers", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            let expected_users = if version == 0 { 0 } else { 1 };
            assert_eq!(
                conn.query_row("SELECT count(*) FROM users", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                expected_users
            );
        }
    }

    #[test]
    fn continuity_migration_is_skipped_on_v2_and_v3_standby() {
        for version in [2, 3] {
            let mut conn = Connection::open_in_memory().unwrap();
            init_schema(&mut conn, true).unwrap();
            if version == 3 {
                migrate_to_v3(&mut conn).unwrap();
            }
            init_schema(&mut conn, true).unwrap();
            assert_eq!(
                conn.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
                    .unwrap(),
                version
            );
            assert!(!super::super::codec::table_exists(&conn, "continuity_pointers").unwrap());
            init_schema(&mut conn, false).unwrap();
            assert!(super::super::codec::table_exists(&conn, "continuity_pointers").unwrap());
        }
    }

    #[test]
    fn browser_sync_migration_from_v4_keeps_users_and_cascades_on_account_delete() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(
            "CREATE TABLE users (user_id TEXT PRIMARY KEY, email TEXT NOT NULL, created_at INTEGER NOT NULL);
             CREATE TABLE enrollment_codes (code_hash TEXT PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                account_origin TEXT NOT NULL, expires_at INTEGER NOT NULL);
             INSERT INTO users VALUES ('u', 'u@test.local', 1);
             PRAGMA user_version = 1;",
        ).unwrap();
        migrate_to_v2(&mut conn).unwrap();
        migrate_to_v3(&mut conn).unwrap();
        migrate_to_v4(&mut conn).unwrap();
        init_schema(&mut conn, false).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
                .unwrap(),
            CURRENT_SCHEMA_VERSION
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM users", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        conn.execute_batch(
            "INSERT INTO sync_accounts (user_id, key_id, seq) VALUES ('u', 'k', 1);
             INSERT INTO sync_records VALUES ('u', 'bookmarks', 'r', 1, 1, x'00', 1);
             INSERT INTO sync_devices VALUES ('u', 'd', 'Mac', 1, 1);
             DELETE FROM users WHERE user_id = 'u';",
        )
        .unwrap();
        for table in ["sync_accounts", "sync_records", "sync_devices"] {
            let count: i64 = conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table} must cascade from users");
        }
    }

    #[test]
    fn browser_sync_migration_is_skipped_on_a_v4_standby() {
        let mut conn = Connection::open_in_memory().unwrap();
        init_schema(&mut conn, true).unwrap();
        migrate_to_v3(&mut conn).unwrap();
        migrate_to_v4(&mut conn).unwrap();
        init_schema(&mut conn, true).unwrap();
        assert!(!super::super::codec::table_exists(&conn, "sync_records").unwrap());
        init_schema(&mut conn, false).unwrap();
        assert!(super::super::codec::table_exists(&conn, "sync_records").unwrap());
    }

    /// A v6 account database on disk (every migration up to the sidebar documents) holding one
    /// user and one machine row written without the device key column.
    fn seed_v6_database(dir: &Path) {
        let mut conn =
            Connection::open(dir.join(super::super::STORE_SQLITE_FILENAME)).expect("open raw db");
        init_schema(&mut conn, true).unwrap();
        migrate_to_v3(&mut conn).unwrap();
        migrate_to_v4(&mut conn).unwrap();
        migrate_to_v5(&mut conn).unwrap();
        migrate_to_v6(&mut conn).unwrap();
        conn.execute_batch(
            r#"
            INSERT INTO users (user_id, email, created_at) VALUES ('u1', 'u1@test.local', 1);
            INSERT INTO machines (machine_record_id, user_id, machine_id, display_name,
                public_key, attach_public_key, relay_origin, platform, enrollment_epoch,
                enrolled_at, last_seen_at)
                VALUES ('rec-1', 'u1', 'mach-1', 'box', 'pk', 'apk', 'https://relay.test',
                'linux', 1, 2, 3);
            "#,
        )
        .expect("seed v6 rows");
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SIDEBAR_DOC_SCHEMA_VERSION);
        assert!(!super::super::codec::column_exists(&conn, "machines", "device_key").unwrap());
    }

    #[test]
    fn v6_database_upgrades_additively_to_v7_and_a_fresh_one_has_the_column() {
        let dir = tempfile::tempdir().expect("temp");
        seed_v6_database(dir.path());

        let conn = crate::store::store_sqlite::open_sqlite_connection(dir.path())
            .expect("open upgrades the schema");
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, CURRENT_SCHEMA_VERSION);
        assert!(super::super::codec::column_exists(&conn, "machines", "device_key").unwrap());
        drop(conn);
        let store = crate::store::AccountStore::load(dir.path()).expect("load v7");
        let machine = &store.machines["rec-1"];
        assert_eq!(machine.machine_id, "mach-1");
        assert_eq!(machine.last_seen_at, 3);
        assert_eq!(machine.device_key, None);

        let fresh = tempfile::tempdir().expect("temp");
        let conn = crate::store::store_sqlite::open_sqlite_connection(fresh.path())
            .expect("open a fresh store");
        assert!(super::super::codec::column_exists(&conn, "machines", "device_key").unwrap());
    }

    #[test]
    fn v6_standby_reads_and_writes_machines_without_the_device_key_column() {
        let dir = tempfile::tempdir().expect("temp");
        seed_v6_database(dir.path());
        std::fs::write(dir.path().join(super::super::STANDBY_MARKER_FILENAME), b"")
            .expect("standby marker");

        let store = crate::store::AccountStore::load(dir.path()).expect("a standby loads v6");
        assert_eq!(store.machines["rec-1"].device_key, None);
        let mut conn = Connection::open(dir.path().join(super::super::STORE_SQLITE_FILENAME))
            .expect("open raw db");
        assert!(!super::super::codec::column_exists(&conn, "machines", "device_key").unwrap());

        // The codec's write path must also accept a pre-v7 table, dropping the key it cannot hold.
        let mut keyed = store.clone();
        keyed.machines.get_mut("rec-1").unwrap().device_key = Some("a".repeat(64));
        let tx = conn.transaction().unwrap();
        super::super::codec::save_store_to_transaction(&tx, &keyed).expect("save to v6");
        tx.commit().unwrap();
        let reread = super::super::codec::load_store_from_connection(&conn).unwrap();
        assert_eq!(reread.machines["rec-1"].device_key, None);
        assert_eq!(reread.machines["rec-1"].machine_id, "mach-1");
    }

    fn run_probe(lock_path: &Path, want: &str) -> String {
        let exe = std::env::current_exe().expect("test binary path");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("probe runtime");
        let mut command = tokio::process::Command::new(exe);
        command
            .args(["init_lock_probe_helper", "--nocapture"])
            .env(PROBE_PATH_VAR, lock_path)
            .env(PROBE_WANT_VAR, want)
            // A helper that wedges must not hang the suite: when the timeout drops the `output`
            // future, the child is killed instead of being waited on forever.
            .kill_on_drop(true);
        let output = runtime
            .block_on(async { tokio::time::timeout(WAIT_LIMIT, command.output()).await })
            .unwrap_or_else(|_| {
                panic!(
                    "the init lock probe helper must finish within {:?}",
                    WAIT_LIMIT
                )
            })
            .expect("run the init lock probe helper");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(
            output.status.success(),
            "init lock probe helper failed (want={want}): status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        assert!(
            stdout.contains(PROBE_SENTINEL),
            "init lock probe helper printed no verdict (want={want}): check the test filter\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        stdout
    }

    /// Helper half of `initialization_lock_excludes_a_contending_process`: the parent runs this same
    /// test binary with the probe env vars set. Without them this test is a no-op.
    #[test]
    fn init_lock_probe_helper() {
        let Ok(lock_path) = std::env::var(PROBE_PATH_VAR) else {
            return;
        };
        let want = std::env::var(PROBE_WANT_VAR).expect("probe expectation");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("helper opens the init lock file");
        // `WouldBlock` is matched exactly: any other error (a real I/O or permission failure) must
        // fail the helper loudly instead of being reported as contention. Dropping `file` releases
        // the probe lock.
        match file.try_lock() {
            Ok(()) => {
                println!("{}acquired", PROBE_SENTINEL);
                assert_eq!(
                    want, "acquired",
                    "helper took the init lock while it was held"
                );
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                println!("{}blocked", PROBE_SENTINEL);
                assert_eq!(want, "blocked", "helper could not take the free init lock");
            }
            Err(std::fs::TryLockError::Error(error)) => {
                panic!("init lock probe failed with a non-contention error: {error}");
            }
        }
    }

    /// Cross-process half of the exclusion proof: while this process holds the production guard, a
    /// real second process must not be able to take the lock file, and must be able to take it once
    /// the guard is dropped. `try_lock` means no sleeps anywhere.
    #[test]
    fn initialization_lock_excludes_a_contending_process() {
        if std::env::var(PROBE_PATH_VAR).is_ok() {
            // Running inside the helper process: never spawn another probe from here.
            return;
        }
        let dir = tempfile::tempdir().expect("temp");
        let lock_path = dir.path().join(INIT_LOCK_FILENAME);
        let guard = lock_initialization(dir.path()).expect("hold the init lock");

        let held = run_probe(&lock_path, "blocked");
        assert!(
            held.contains("blocked"),
            "a contending process took the init lock while it was held:\n{held}"
        );

        drop(guard);
        let released = run_probe(&lock_path, "acquired");
        assert!(
            released.contains("acquired"),
            "a contending process could not take the init lock after the guard was dropped:\n{released}"
        );
    }

    /// A database created by the v1 schema (enrollment code rows without the onboarding columns)
    /// must upgrade in place: old rows read back as `kind = 'code'` and the new table exists.
    #[test]
    fn v1_database_upgrades_additively_to_v2() {
        let dir = tempfile::tempdir().expect("temp");
        {
            let conn = Connection::open(dir.path().join(super::super::STORE_SQLITE_FILENAME))
                .expect("open raw v1 db");
            conn.execute_batch(
                r#"
                CREATE TABLE schema_migrations (migration_key TEXT PRIMARY KEY, applied_at INTEGER NOT NULL);
                CREATE TABLE users (user_id TEXT PRIMARY KEY, email TEXT NOT NULL, created_at INTEGER NOT NULL);
                CREATE TABLE enrollment_codes (
                    code_hash TEXT PRIMARY KEY,
                    user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
                    account_origin TEXT NOT NULL,
                    expires_at INTEGER NOT NULL
                );
                INSERT INTO users (user_id, email, created_at) VALUES ('u1', 'u1@test.local', 1);
                INSERT INTO enrollment_codes (code_hash, user_id, account_origin, expires_at)
                    VALUES ('legacy-hash', 'u1', 'https://relay.test', 4000000000);
                PRAGMA user_version = 1;
                "#,
            )
            .expect("seed v1 schema");
        }
        let conn = crate::store::store_sqlite::open_sqlite_connection(dir.path())
            .expect("open upgrades the schema");
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, CURRENT_SCHEMA_VERSION);
        let kind: String = conn
            .query_row(
                "SELECT kind FROM enrollment_codes WHERE code_hash = 'legacy-hash'",
                [],
                |row| row.get(0),
            )
            .expect("legacy row keeps its data and gains kind");
        assert_eq!(kind, "code");
        let requests: i64 = conn
            .query_row("SELECT count(*) FROM machine_requests", [], |row| {
                row.get(0)
            })
            .expect("machine_requests table exists");
        assert_eq!(requests, 0);
    }

    /// A v2 database (onboarding schema, no lease tables) must upgrade in place to v3: every
    /// existing row survives, the lease tables exist and the relay epoch is seeded with 0.
    #[test]
    fn v2_database_upgrades_additively_to_v3() {
        let dir = tempfile::tempdir().expect("temp");
        let marker = dir.path().join(super::super::STANDBY_MARKER_FILENAME);
        std::fs::write(&marker, b"").expect("standby marker");
        {
            // A read-only open stops at v2, which is exactly a v2 database.
            let conn = crate::store::store_sqlite::open_sqlite_connection(dir.path())
                .expect("open v2 replica");
            let version: u32 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .expect("version");
            assert_eq!(version, ONBOARDING_SCHEMA_VERSION);
            conn.execute_batch(
                r#"
                INSERT INTO users (user_id, email, created_at) VALUES ('u1', 'u1@test.local', 1);
                INSERT INTO machines (machine_record_id, user_id, machine_id, display_name,
                    public_key, attach_public_key, relay_origin, platform, enrollment_epoch,
                    enrolled_at, last_seen_at)
                    VALUES ('rec-1', 'u1', 'mach-1', 'box', 'pk', 'apk', 'https://relay.test',
                    'linux', 1, 2, 3);
                INSERT INTO enrollment_codes (code_hash, user_id, account_origin, expires_at)
                    VALUES ('code-hash', 'u1', 'https://relay.test', 4000000000);
                "#,
            )
            .expect("seed v2 rows");
        }
        std::fs::remove_file(&marker).expect("promote: remove marker");

        let conn = crate::store::store_sqlite::open_sqlite_connection(dir.path())
            .expect("open upgrades the schema");
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, CURRENT_SCHEMA_VERSION);
        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count rows")
        };
        assert_eq!(count("users"), 1);
        assert_eq!(count("machines"), 1);
        assert_eq!(count("enrollment_codes"), 1);
        assert_eq!(count("supervisor_leases"), 0);
        assert_eq!(count("supervisor_lease_fences"), 0);
        let epoch: i64 = conn
            .query_row("SELECT epoch FROM supervisor_relay_epoch", [], |row| {
                row.get(0)
            })
            .expect("relay epoch row");
        assert_eq!(epoch, 0);
        drop(conn);

        let store = crate::store::AccountStore::load(dir.path()).expect("load v3 store");
        assert_eq!(store.users.len(), 1);
        assert_eq!(store.machines.len(), 1);
        assert!(store.supervisor_leases.is_empty());
    }

    /// Same-process regression: the production initialization lock must keep a contender out of
    /// `open_sqlite_connection` until the guard is dropped. The "still blocked" half is asserted
    /// through the exact lock API (a non-blocking second acquisition that must be refused), never by
    /// waiting for silence.
    #[test]
    fn initialization_lock_blocks_a_contender_until_release() {
        let dir = tempfile::tempdir().expect("temp");
        let path = dir.path().to_path_buf();

        // The guard is taken before the contender exists, so the contender cannot have reached the
        // store before the lock is held.
        let guard = lock_initialization(&path).expect("hold the init lock");

        // Both channels are armed before the contender can start, so neither event can be missed.
        let (attempting_tx, attempting_rx) = mpsc::channel::<()>();
        let (opened_tx, opened_rx) = mpsc::channel::<()>();
        let contender_path = path.clone();
        let contender = std::thread::spawn(move || {
            attempting_tx
                .send(())
                .expect("contender announces its attempt");
            let conn = crate::store::store_sqlite::open_sqlite_connection(&contender_path)
                .expect("contender opens the store once the init lock is released");
            let version: u32 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .expect("contender reads the schema version");
            assert_eq!(version, CURRENT_SCHEMA_VERSION);
            opened_tx.send(()).expect("contender announces the open");
            drop(conn);
        });

        attempting_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("the contender must reach its open attempt within 10 s");

        // Exact-API sentinel: this thread owns the production mutex through the guard, so a second
        // acquisition must be refused with WouldBlock - std's `Mutex` is not reentrant and its
        // `try_lock` returns WouldBlock (never a deadlock, never Poisoned) for an already-locked
        // mutex. While the mutex is owned here, no other thread can be inside the window, so the
        // contender cannot have opened the store: that is the blocking claim, with no timing in it.
        match INIT_MUTEX.try_lock() {
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Poisoned(_)) => panic!("the init mutex must not be poisoned here"),
            Ok(_) => panic!("the init mutex must be held by the guard while the guard is alive"),
        }

        drop(guard);
        opened_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("the contender must open the store once the init lock is released");
        contender.join().expect("contender thread joins");

        // The lock stays usable afterwards; this is a blocking acquire, so another test holding the
        // mutex for a moment cannot be misread as a failure.
        let guard_again = lock_initialization(&path).expect("the init lock is reusable");
        drop(guard_again);
    }

    /// The v8 lease tables, keyed by account only, as `migrate_to_v3`/`migrate_to_v8` made them.
    const V8_LEASE_TABLES: &str = r#"
        CREATE TABLE supervisor_leases (
            user_id TEXT PRIMARY KEY,
            holder_machine_id TEXT NOT NULL,
            fence INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            checkpoint_id TEXT,
            checkpoint_at INTEGER,
            released INTEGER NOT NULL DEFAULT 0,
            reserved_for TEXT,
            reserved_fence INTEGER,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE supervisor_lease_fences (
            user_id TEXT PRIMARY KEY,
            last_fence INTEGER NOT NULL
        );
        CREATE TABLE supervisor_lease_no_holder_reports (
            user_id TEXT PRIMARY KEY,
            machine_id TEXT NOT NULL,
            reported_at INTEGER NOT NULL,
            fence INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        INSERT INTO supervisor_leases (user_id, holder_machine_id, fence, expires_at,
            checkpoint_id, checkpoint_at, released, reserved_for, reserved_fence, updated_at)
            VALUES ('u1', 'mach-a', 7, 1000, 'ckpt', 900, 0, 'mach-b', 8, 950),
                   ('u2', 'mach-c', 3, 500, NULL, NULL, 1, NULL, NULL, 400);
        INSERT INTO supervisor_lease_fences (user_id, last_fence) VALUES ('u1', 8), ('u2', 3);
        INSERT INTO supervisor_lease_no_holder_reports (user_id, machine_id, reported_at, fence,
            expires_at) VALUES ('u2', 'mach-d', 600, 3, 700);
        PRAGMA user_version = 8;
    "#;

    /// A v8 store keyed by account only migrates every lease, fence and no-holder row to
    /// supervisor `default` without changing a value, and the rebuilt tables take a second
    /// supervisor of the same account.
    #[test]
    fn v8_lease_rows_migrate_to_supervisor_default() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(V8_LEASE_TABLES).unwrap();
        init_schema(&mut conn, false).expect("migrate v8 to v9");
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, CURRENT_SCHEMA_VERSION);

        #[allow(clippy::type_complexity)]
        let leases: Vec<(
            String,
            String,
            String,
            i64,
            i64,
            Option<String>,
            i64,
            Option<i64>,
        )> = conn
            .prepare(
                "SELECT user_id, supervisor_id, holder_machine_id, fence, expires_at, \
                 checkpoint_id, released, reserved_fence FROM supervisor_leases ORDER BY user_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            leases,
            vec![
                (
                    "u1".into(),
                    "default".into(),
                    "mach-a".into(),
                    7,
                    1000,
                    Some("ckpt".into()),
                    0,
                    Some(8)
                ),
                (
                    "u2".into(),
                    "default".into(),
                    "mach-c".into(),
                    3,
                    500,
                    None,
                    1,
                    None
                ),
            ]
        );
        let fences: Vec<(String, String, i64)> = conn
            .prepare(
                "SELECT user_id, supervisor_id, last_fence FROM supervisor_lease_fences \
                 ORDER BY user_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            fences,
            vec![
                ("u1".into(), "default".into(), 8),
                ("u2".into(), "default".into(), 3)
            ]
        );
        let report: (String, String, i64) = conn
            .query_row(
                "SELECT supervisor_id, machine_id, reported_at \
                 FROM supervisor_lease_no_holder_reports WHERE user_id = 'u2'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(report, ("default".into(), "mach-d".into(), 600));

        conn.execute(
            "INSERT INTO supervisor_leases (user_id, supervisor_id, holder_machine_id, fence, \
             expires_at, updated_at) VALUES ('u1', 'work', 'mach-b', 1, 1000, 950)",
            [],
        )
        .expect("a second supervisor of the same account fits the new key");
        for table in [
            "supervisor_registry",
            "supervisor_token_keys",
            "supervisor_token_fingerprints",
            "supervisor_hosting",
        ] {
            let count: i64 = conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table} starts empty");
        }
    }

    /// A store written by a newer relay is refused with the typed error, both by
    /// `init_schema` and by the read-only startup check, and is left unmodified.
    #[test]
    fn relay_refuses_a_newer_schema() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .unwrap();
        let error = init_schema(&mut conn, false).expect_err("newer schema refused");
        assert!(
            error.starts_with(super::super::SCHEMA_TOO_NEW_ERROR_CODE),
            "{error}"
        );
        let tables: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tables, 0, "nothing was created on the refused store");

        let dir = tempfile::tempdir().expect("temp");
        super::super::check_schema_version(dir.path()).expect("a missing store is fine");
        assert!(
            !super::super::sqlite_store_path(dir.path()).exists(),
            "the startup check never creates the store"
        );
        drop(crate::store::store_sqlite::open_sqlite_connection(dir.path()).unwrap());
        super::super::check_schema_version(dir.path()).expect("current schema accepted");
        {
            let conn = Connection::open(super::super::sqlite_store_path(dir.path())).unwrap();
            conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
                .unwrap();
        }
        let error = super::super::check_schema_version(dir.path()).expect_err("refused");
        assert!(
            error.starts_with(super::super::SCHEMA_TOO_NEW_ERROR_CODE),
            "{error}"
        );
        let error = crate::store::store_sqlite::open_sqlite_connection(dir.path())
            .expect_err("open refuses too");
        assert!(
            error.starts_with(super::super::SCHEMA_TOO_NEW_ERROR_CODE),
            "{error}"
        );
    }

    /// A v10 store with single-bot `supervisor_hosting` rows upgrades to v12 preserving every
    /// existing row and then accepts multiple hosted bots on the same `(user_id, machine_id)`.
    #[test]
    fn v10_supervisor_hosting_upgrades_to_v12_preserving_rows_for_multi_bot() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(V8_LEASE_TABLES).unwrap();
        migrate_to_v9(&mut conn).unwrap();
        migrate_to_v10(&mut conn).unwrap();
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, TOKEN_CLAIM_REVISION_SCHEMA_VERSION);

        conn.execute_batch(
            "INSERT INTO supervisor_hosting (user_id, machine_id, supervisor_id) VALUES \
                 ('u1', 'mach-a', 'default'), \
                 ('u1', 'mach-b', 'work');",
        )
        .unwrap();

        init_schema(&mut conn, false).expect("migrate v10 to v12");
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, CURRENT_SCHEMA_VERSION);

        // One machine can now host a second bot alongside its migrated row.
        conn.execute(
            "INSERT INTO supervisor_hosting (user_id, machine_id, supervisor_id) \
             VALUES ('u1', 'mach-a', 'work')",
            [],
        )
        .expect("v12 primary key allows multiple bots per machine");

        let rows: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT user_id, machine_id, supervisor_id FROM supervisor_hosting \
                 ORDER BY user_id, machine_id, supervisor_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("u1".into(), "mach-a".into(), "default".into()),
                ("u1".into(), "mach-a".into(), "work".into()),
                ("u1".into(), "mach-b".into(), "work".into()),
            ]
        );
    }

    #[test]
    fn mail_alert_indexes_are_created_idempotently_and_used_by_query_planner() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        init_schema(&mut conn, false).unwrap();
        // Second call hits the fast already-indexed path without error.
        init_schema(&mut conn, false).unwrap();

        let count_indexes = |c: &Connection| -> i64 {
            c.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name IN (\
                 'mail_alert_devices_last_checkin',\
                 'mail_alert_challenges_expires',\
                 'mail_alert_challenges_token',\
                 'mail_alert_mailboxes_expires',\
                 'mail_alert_pending_watcher_deletions_handle',\
                 'mail_alert_pending_watcher_deletions_created',\
                 'mail_alert_host_watchers_last_seen')",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(count_indexes(&conn), 7);

        // Simulate an existing v16 database from before the index migration: drop all 7 indexes,
        // verify standby skips them, then verify primary recreates all 7 idempotently.
        for (_, idx, _) in MAIL_ALERT_INDEXES {
            conn.execute_batch(&format!("DROP INDEX {idx};")).unwrap();
        }
        assert_eq!(count_indexes(&conn), 0);
        init_schema(&mut conn, true).unwrap();
        assert_eq!(count_indexes(&conn), 0, "standby must not write indexes");
        init_schema(&mut conn, false).unwrap();
        assert_eq!(
            count_indexes(&conn),
            7,
            "existing v16 db gains all 7 indexes"
        );

        // Verify EXPLAIN QUERY PLAN uses every single index.
        let plan_for = |sql: &str| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let details: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            details.join(" | ")
        };

        let cases = [
            (
                "SELECT device_id FROM mail_alert_devices WHERE last_checkin_at >= 1000",
                "mail_alert_devices_last_checkin",
            ),
            (
                "DELETE FROM mail_alert_challenges WHERE expires_at < 1000",
                "mail_alert_challenges_expires",
            ),
            (
                "DELETE FROM mail_alert_challenges WHERE push_token_hmac = x'00'",
                "mail_alert_challenges_token",
            ),
            (
                "SELECT m.device_id, m.mailbox_handle, m.expires_at \
                 FROM mail_alert_mailboxes m \
                 LEFT JOIN mail_alert_expiry_notices n ON n.mailbox_handle = m.mailbox_handle \
                 WHERE m.expires_at IS NOT NULL AND m.expires_at < 1000 \
                   AND n.expires_at IS NOT m.expires_at",
                "mail_alert_mailboxes_expires",
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM mail_alert_pending_watcher_deletions \
                 WHERE mailbox_handle = 'mbx-1')",
                "mail_alert_pending_watcher_deletions_handle",
            ),
            (
                "SELECT deletion_id, mailbox_handle, watcher_capability_hash, created_at \
                 FROM mail_alert_pending_watcher_deletions \
                 ORDER BY created_at ASC, deletion_id ASC LIMIT 500",
                "mail_alert_pending_watcher_deletions_created",
            ),
            (
                "SELECT h.mailbox_handle FROM mail_alert_host_watchers h \
                 JOIN mail_alert_mailboxes m ON m.mailbox_handle = h.mailbox_handle \
                 WHERE h.last_seen_at <= 1000 AND m.server_watch_state IS 'active'",
                "mail_alert_host_watchers_last_seen",
            ),
        ];
        for (sql, expected_index) in cases {
            let plan = plan_for(sql);
            assert!(
                plan.contains(expected_index),
                "expected query plan to use {expected_index}, got: {plan}"
            );
        }

        // Bad-condition: synthetic v16 database missing mail_alert_* tables must not fail.
        let mut synthetic = Connection::open_in_memory().unwrap();
        synthetic
            .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
            .unwrap();
        init_schema(&mut synthetic, false).unwrap();
    }

    /// A v15 store upgrades additively to v16, creating all 7 `mail_alert_*` secondary indexes
    /// (and skipping on a read-only standby), and SQLite's query planner uses each index.
    #[test]
    fn v15_upgrades_to_v16_adding_mail_alert_indexes_and_skips_standby() {
        let mut conn = Connection::open_in_memory().unwrap();
        init_schema(&mut conn, false).unwrap();
        // Roll back to a v15 database (drop v16 indexes and set user_version = 15).
        for (_, idx, _) in MAIL_ALERT_INDEXES {
            conn.execute_batch(&format!("DROP INDEX IF EXISTS {idx};"))
                .unwrap();
        }
        conn.pragma_update(None, "user_version", MAIL_SYNC_SCHEMA_VERSION)
            .unwrap();

        let index_exists = |conn: &Connection, name: &str| -> bool {
            conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [name],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
                > 0
        };

        // Standby skips v16 migration.
        init_schema(&mut conn, true).unwrap();
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, MAIL_SYNC_SCHEMA_VERSION);
        for (_, idx, _) in MAIL_ALERT_INDEXES {
            assert!(
                !index_exists(&conn, idx),
                "standby must not create index {idx}"
            );
        }

        // Writable open upgrades v15 -> v16 idempotently and creates all 7 indexes.
        init_schema(&mut conn, false).unwrap();
        init_schema(&mut conn, false).unwrap();
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, CURRENT_SCHEMA_VERSION);
        for (_, idx, _) in MAIL_ALERT_INDEXES {
            assert!(index_exists(&conn, idx), "v16 must create index {idx}");
        }

        // Verify SQLite uses each index in EXPLAIN QUERY PLAN.
        let plan_for = |sql: &str| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let details: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            details.join(" | ")
        };
        assert!(
            plan_for("DELETE FROM mail_alert_challenges WHERE expires_at < 100")
                .contains("mail_alert_challenges_expires")
        );
        assert!(
            plan_for("DELETE FROM mail_alert_challenges WHERE push_token_hmac = x'00'")
                .contains("mail_alert_challenges_token")
        );
        assert!(
            plan_for("SELECT device_id FROM mail_alert_devices WHERE last_checkin_at < 100")
                .contains("mail_alert_devices_last_checkin")
        );
        assert!(
            plan_for(
                "SELECT EXISTS(SELECT 1 FROM mail_alert_pending_watcher_deletions WHERE mailbox_handle = 'h')"
            )
            .contains("mail_alert_pending_watcher_deletions_handle")
        );
        assert!(
            plan_for(
                "SELECT mailbox_handle FROM mail_alert_mailboxes WHERE expires_at IS NOT NULL AND expires_at < 100"
            )
            .contains("mail_alert_mailboxes_expires")
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_mail_alert_indexes_10wh() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        init_schema(&mut conn, false).unwrap();

        let tx = conn.transaction().unwrap();
        for i in 0..10_000i64 {
            let dev = format!("dev-{i:06}");
            let pk = vec![(i & 0xff) as u8; 32];
            let mut pk_unique = pk;
            pk_unique[..8].copy_from_slice(&i.to_be_bytes());
            tx.execute(
                "INSERT INTO mail_alert_devices \
                 (device_id, public_key, push_platform, push_token_enc, push_token_hmac, \
                  apns_env, last_checkin_at, created_at, updated_at) \
                 VALUES (?1, ?2, 'apns', x'01', ?2, 'production', ?3, 1, 1)",
                rusqlite::params![dev, pk_unique, if i < 100 { 100 } else { 1_000_000 }],
            )
            .unwrap();
            let mbx = format!("mbx-{i:06}");
            let expires: Option<i64> = if i < 50 { Some(500) } else { None };
            tx.execute(
                "INSERT INTO mail_alert_mailboxes \
                 (mailbox_handle, device_id, provider, server_watch_state, expires_at, \
                  created_at, updated_at) \
                 VALUES (?1, ?2, 'gmail', 'active', ?3, 1, 1)",
                rusqlite::params![mbx, dev, expires],
            )
            .unwrap();
            if i < 5_000 {
                tx.execute(
                    "INSERT INTO mail_alert_pending_watcher_deletions \
                     (deletion_id, mailbox_handle, watcher_capability_hash, created_at) \
                     VALUES (?1, ?2, x'aa', ?3)",
                    rusqlite::params![format!("del-{i:06}"), mbx, i],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO mail_alert_host_watchers \
                     (mailbox_handle, capability_hash, last_seen_at) \
                     VALUES (?1, x'bb', ?2)",
                    rusqlite::params![mbx, if i < 20 { 100 } else { 1_000_000 }],
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();

        let started = std::time::Instant::now();
        let iters = 500u32;
        for _ in 0..iters {
            let _: i64 = conn
                .query_row(
                    "SELECT count(*) FROM mail_alert_devices WHERE last_checkin_at < 500",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let _: i64 = conn
                .query_row(
                    "SELECT count(*) FROM mail_alert_mailboxes m \
                     LEFT JOIN mail_alert_expiry_notices n ON n.mailbox_handle = m.mailbox_handle \
                     WHERE m.expires_at IS NOT NULL AND m.expires_at < 1000 \
                       AND n.expires_at IS NOT m.expires_at",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let _: i64 = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM mail_alert_pending_watcher_deletions \
                     WHERE mailbox_handle = 'mbx-004999')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let _: i64 = conn
                .query_row(
                    "SELECT count(*) FROM mail_alert_host_watchers h \
                     JOIN mail_alert_mailboxes m ON m.mailbox_handle = h.mailbox_handle \
                     WHERE h.last_seen_at <= 500 AND m.server_watch_state IS 'active'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
        }
        let elapsed = started.elapsed();
        println!(
            "10WH_BENCH ferryx-account::mail_alert_indexes iters={iters} rows=10000 total_ms={:.2} us_per_iter={:.1}",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 1_000_000.0 / f64::from(iters)
        );
    }
}
