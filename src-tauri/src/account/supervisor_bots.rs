//! Registry of an account's supervisor bots and the chat tokens each bot claimed.
//!
//! Every account has bot [`DEFAULT_SUPERVISOR_ID`], which needs no registry row until it is
//! renamed and can never be deleted. Other bots get a relay-generated id (a slug of the name,
//! plus a 4-character suffix on collision) matching `^[a-z][a-z0-9-]{0,31}$`. Registry rows are
//! never deleted: a deleted bot keeps its row with `deleted_at`, so its id is never handed out
//! again and its lease row stays (released) for the fence history.
//!
//! Chat tokens never reach the relay: a client sends the SHA-256 of each raw token and the relay
//! stores HMAC-SHA256 of that hash under a random per-account key kept only in this store. A
//! fingerprint belongs to at most one bot of the account.
//!
//! Which bots each machine hosts (`supervisor_hosting`, keyed by `(user_id, machine_id,
//! supervisor_id)`) is what the machine last reported ([`record_hosting`] /
//! [`record_hosting_bots`]), so a stopped, standby or offline host still blocks a delete.
//! Reporting another bot set or none replaces the machine's rows, and a row counts only while
//! its machine is enrolled in the account.
//!
//! Like `account::supervisor_lease`, every function takes a connection (normally the
//! `BEGIN IMMEDIATE` transaction from `lease_transaction`) and touches only its own tables plus
//! the lease row of the bot it deletes.

use hmac::{Hmac, Mac};
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::Sha256;

use crate::account::store::store_sqlite::codec::table_exists;
use crate::account::store::SupervisorBotRecord;
use crate::account::supervisor_lease::{self as lease, LeaseError};
use crate::remote::protocol::{
    SupervisorBotEntry, SupervisorBotHolder, SupervisorTokenConflict, SupervisorTokenFingerprint,
};

/// The bot every account has; leases and requests without a bot id address it.
pub const DEFAULT_SUPERVISOR_ID: &str = "default";
/// Longest bot id; also the grammar's bound.
pub const MAX_SUPERVISOR_ID_LEN: usize = 32;
/// Longest bot name, in characters.
pub const MAX_NAME_CHARS: usize = 64;
/// Live bots one account may have, `default` included.
pub const MAX_BOTS_PER_ACCOUNT: usize = 32;
/// Chat tokens one bot may claim at once.
pub const MAX_TOKEN_FINGERPRINTS: usize = 16;

const REGISTRY_TABLE: &str = "supervisor_registry";
const TOKEN_KEYS_TABLE: &str = "supervisor_token_keys";
const FINGERPRINTS_TABLE: &str = "supervisor_token_fingerprints";
const HOSTING_TABLE: &str = "supervisor_hosting";
const SUFFIX_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
const SUFFIX_LEN: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotError {
    /// The store predates the bot registry (a read-only replica before schema v9).
    Unsupported,
    /// The id does not match `^[a-z][a-z0-9-]{0,31}$`.
    InvalidId,
    /// Empty (after trimming), too long, or containing control characters.
    InvalidName,
    /// Another live bot of the account has this name.
    NameTaken,
    /// No live bot of the account has this id.
    Unknown,
    /// `default` cannot be deleted.
    DefaultProtected,
    /// A machine holds the bot's lease (live, or un-released within expiry plus grace in any
    /// epoch) or hosts the bot without one.
    Hosted {
        holder_machine_id: String,
    },
    /// A move released the bot's lease to `reserved_for`, and the reservation has not lapsed.
    MovePending {
        reserved_for: String,
        until: u64,
    },
    /// The account already has [`MAX_BOTS_PER_ACCOUNT`] live bots.
    LimitReached,
    /// A fingerprint is not 64 lowercase hex characters, a platform is malformed, or the claim
    /// is larger than [`MAX_TOKEN_FINGERPRINTS`].
    InvalidFingerprint,
    /// Another bot of the account already claimed one of the tokens.
    TokenInUse(SupervisorTokenConflict),
    Store(String),
}

impl BotError {
    pub fn code(&self) -> &'static str {
        match self {
            BotError::Unsupported => "SUPERVISOR_BOTS_UNSUPPORTED",
            BotError::InvalidId => "SUPERVISOR_ID_INVALID",
            BotError::InvalidName => "SUPERVISOR_NAME_INVALID",
            BotError::NameTaken => "SUPERVISOR_NAME_TAKEN",
            BotError::Unknown => lease::SUPERVISOR_UNKNOWN,
            BotError::DefaultProtected => "SUPERVISOR_DEFAULT_PROTECTED",
            BotError::Hosted { .. } => "SUPERVISOR_HOSTED",
            BotError::MovePending { .. } => "SUPERVISOR_MOVE_PENDING",
            BotError::LimitReached => "SUPERVISOR_LIMIT_REACHED",
            BotError::InvalidFingerprint => "CHAT_TOKEN_FINGERPRINT_INVALID",
            BotError::TokenInUse(_) => "CHAT_TOKEN_IN_USE",
            BotError::Store(_) => "SUPERVISOR_BOTS_STORE_ERROR",
        }
    }
}

impl std::fmt::Display for BotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BotError::Store(message) => write!(f, "{}: {message}", self.code()),
            BotError::Hosted { holder_machine_id } => {
                write!(f, "{}: held by {holder_machine_id}", self.code())
            }
            BotError::MovePending {
                reserved_for,
                until,
            } => write!(
                f,
                "{}: reserved for {reserved_for} until {until}",
                self.code()
            ),
            BotError::TokenInUse(conflict) => write!(
                f,
                "{}: the {} token is claimed by bot {} ({})",
                self.code(),
                conflict.platform,
                conflict.supervisor_id,
                conflict.name
            ),
            _ => f.write_str(self.code()),
        }
    }
}

impl From<String> for BotError {
    fn from(message: String) -> Self {
        BotError::Store(message)
    }
}

impl From<LeaseError> for BotError {
    fn from(error: LeaseError) -> Self {
        match error {
            LeaseError::Unsupported => BotError::Unsupported,
            LeaseError::UnknownSupervisor => BotError::Unknown,
            LeaseError::Store(message) => BotError::Store(message),
            other => BotError::Store(other.to_string()),
        }
    }
}

fn sql_error(context: &str) -> impl Fn(rusqlite::Error) -> BotError + '_ {
    move |error| BotError::Store(format!("{context}: {error}"))
}

/// True when `id` matches `^[a-z][a-z0-9-]{0,31}$`.
pub fn is_valid_supervisor_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_SUPERVISOR_ID_LEN
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// The trimmed name, or [`BotError::InvalidName`].
fn clean_name(name: &str) -> Result<String, BotError> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(BotError::InvalidName);
    }
    Ok(name.to_string())
}

/// The id a new bot named `name` would get without a collision: lowercase ASCII letters and
/// digits, every other run of characters one `-`, starting with a letter (`bot-` is prefixed
/// otherwise), short enough to take a `-xxxx` suffix.
fn slug(name: &str) -> String {
    let mut slug = String::new();
    for ch in name.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let mut slug = slug.trim_end_matches('-').to_string();
    if !slug.starts_with(|ch: char| ch.is_ascii_lowercase()) {
        slug.insert_str(0, "bot-");
        slug = slug.trim_end_matches('-').to_string();
    }
    slug.truncate(MAX_SUPERVISOR_ID_LEN - SUFFIX_LEN - 1);
    slug.trim_end_matches('-').to_string()
}

fn ensure_registry(conn: &Connection) -> Result<(), BotError> {
    for table in [
        REGISTRY_TABLE,
        TOKEN_KEYS_TABLE,
        FINGERPRINTS_TABLE,
        HOSTING_TABLE,
    ] {
        if !table_exists(conn, table)? {
            return Err(BotError::Unsupported);
        }
    }
    Ok(())
}

fn registry_row(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
) -> Result<Option<SupervisorBotRecord>, BotError> {
    conn.query_row(
        "SELECT user_id, supervisor_id, name, created_at, deleted_at FROM supervisor_registry \
         WHERE user_id = ?1 AND supervisor_id = ?2",
        params![user_id, supervisor_id],
        |row| {
            let deleted_at: Option<i64> = row.get(4)?;
            Ok(SupervisorBotRecord {
                user_id: row.get(0)?,
                supervisor_id: row.get(1)?,
                name: row.get(2)?,
                created_at: row.get::<_, i64>(3)? as u64,
                deleted_at: deleted_at.map(|v| v as u64),
            })
        },
    )
    .optional()
    .map_err(sql_error("Failed to read supervisor bot"))
}

/// True when the store has the bot registry (schema v9). A read-only replica that predates it
/// knows only bot `default`, so its relay must not advertise `supervisorLeaseV2`.
pub fn registry_exists(conn: &Connection) -> Result<bool, String> {
    table_exists(conn, REGISTRY_TABLE)
}

/// True when `supervisor_id` names a live bot of the account. `default` always does. On a
/// replica that predates the registry any other id is [`LeaseError::Unsupported`]: the store
/// cannot tell, and `false` would read as a deleted bot.
pub fn is_live(conn: &Connection, user_id: &str, supervisor_id: &str) -> Result<bool, LeaseError> {
    if supervisor_id == DEFAULT_SUPERVISOR_ID {
        return Ok(true);
    }
    if !is_valid_supervisor_id(supervisor_id) {
        return Ok(false);
    }
    if !registry_exists(conn)? {
        return Err(LeaseError::Unsupported);
    }
    let live: i64 = conn
        .query_row(
            "SELECT count(*) FROM supervisor_registry \
             WHERE user_id = ?1 AND supervisor_id = ?2 AND deleted_at IS NULL",
            params![user_id, supervisor_id],
            |row| row.get(0),
        )
        .map_err(|error| LeaseError::Store(format!("Failed to check supervisor bot: {error}")))?;
    Ok(live > 0)
}

/// Live bots of the account, `default` first, then by creation time and id.
fn live_bots(conn: &Connection, user_id: &str) -> Result<Vec<SupervisorBotRecord>, BotError> {
    let mut stmt = conn
        .prepare(
            "SELECT user_id, supervisor_id, name, created_at, deleted_at FROM supervisor_registry \
             WHERE user_id = ?1 AND deleted_at IS NULL ORDER BY created_at, supervisor_id",
        )
        .map_err(sql_error("Failed to prepare supervisor bot list"))?;
    let rows = stmt
        .query_map(params![user_id], |row| {
            Ok(SupervisorBotRecord {
                user_id: row.get(0)?,
                supervisor_id: row.get(1)?,
                name: row.get(2)?,
                created_at: row.get::<_, i64>(3)? as u64,
                deleted_at: None,
            })
        })
        .map_err(sql_error("Failed to list supervisor bots"))?;
    let mut bots = Vec::new();
    let mut named_default = None;
    for row in rows {
        let row = row.map_err(sql_error("Failed to read supervisor bot row"))?;
        if row.supervisor_id == DEFAULT_SUPERVISOR_ID {
            named_default = Some(row);
        } else {
            bots.push(row);
        }
    }
    bots.insert(
        0,
        named_default.unwrap_or_else(|| implicit_default(user_id)),
    );
    Ok(bots)
}

/// `default` before it has a registry row.
fn implicit_default(user_id: &str) -> SupervisorBotRecord {
    SupervisorBotRecord {
        user_id: user_id.to_string(),
        supervisor_id: DEFAULT_SUPERVISOR_ID.to_string(),
        name: DEFAULT_SUPERVISOR_ID.to_string(),
        created_at: 0,
        deleted_at: None,
    }
}

/// The machine holding the bot's lease, if the lease is live (not released and within its
/// expiry plus grace in the current epoch); `label` is that machine's display name.
fn holder(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    now: u64,
) -> Result<Option<SupervisorBotHolder>, BotError> {
    let Some(row) = lease::current(conn, user_id, supervisor_id)? else {
        return Ok(None);
    };
    let live = !row.released
        && lease::fence_epoch(row.fence) == lease::relay_epoch(conn)?
        && now < row.expires_at.saturating_add(lease::GRACE_SECS);
    if !live {
        return Ok(None);
    }
    let label = conn
        .query_row(
            "SELECT display_name FROM machines WHERE machine_id = ?1 AND user_id = ?2",
            params![row.holder_machine_id, user_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_error("Failed to read the holder machine"))?;
    Ok(Some(SupervisorBotHolder {
        machine_id: row.holder_machine_id,
        label,
        fence: row.fence,
        expires_in_secs: row.expires_at.saturating_sub(now),
    }))
}

fn entry(
    conn: &Connection,
    bot: SupervisorBotRecord,
    now: u64,
) -> Result<SupervisorBotEntry, BotError> {
    let holder = holder(conn, &bot.user_id, &bot.supervisor_id, now)?;
    Ok(SupervisorBotEntry {
        hosted_by: hosting_machines(conn, &bot.user_id, &bot.supervisor_id)?,
        created_at: (bot.created_at != 0).then_some(bot.created_at),
        supervisor_id: bot.supervisor_id,
        name: bot.name,
        holder,
    })
}

/// The account's enrolled machines that host the bot, with or without its lease.
fn hosting_machines(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
) -> Result<Vec<String>, BotError> {
    let mut stmt = conn
        .prepare(
            "SELECT hosting.machine_id FROM supervisor_hosting AS hosting \
             JOIN machines ON machines.machine_id = hosting.machine_id \
                 AND machines.user_id = hosting.user_id \
             WHERE hosting.user_id = ?1 AND hosting.supervisor_id = ?2 \
             ORDER BY hosting.machine_id",
        )
        .map_err(sql_error("Failed to prepare the hosting machines"))?;
    let machines = stmt
        .query_map(params![user_id, supervisor_id], |row| row.get(0))
        .and_then(|rows| rows.collect())
        .map_err(sql_error("Failed to read the hosting machines"))?;
    Ok(machines)
}

fn in_savepoint<T>(
    conn: &Connection,
    name: &str,
    work: impl FnOnce(&Connection) -> Result<T, BotError>,
) -> Result<T, BotError> {
    conn.execute_batch(&format!("SAVEPOINT {name};"))
        .map_err(sql_error("Failed to open savepoint"))?;
    match work(conn) {
        Ok(value) => {
            conn.execute_batch(&format!("RELEASE SAVEPOINT {name};"))
                .map_err(sql_error("Failed to release savepoint"))?;
            Ok(value)
        }
        Err(error) => {
            let _ = conn.execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name};"
            ));
            Err(error)
        }
    }
}

/// Records what single bot `machine_id` hosts now, replacing whatever it reported before: a live
/// bot, or none (`None`, empty, or a bot the account no longer has).
pub fn record_hosting(
    conn: &Connection,
    user_id: &str,
    machine_id: &str,
    supervisor_id: Option<&str>,
) -> Result<(), BotError> {
    ensure_registry(conn)?;
    let live = match supervisor_id {
        Some(bot) if !bot.is_empty() && is_live(conn, user_id, bot)? => Some(bot),
        _ => None,
    };
    in_savepoint(conn, "fx_record_hosting", |conn| {
        conn.execute(
            "DELETE FROM supervisor_hosting WHERE user_id = ?1 AND machine_id = ?2",
            params![user_id, machine_id],
        )
        .map_err(sql_error("Failed to clear the hosted supervisor bots"))?;
        if let Some(bot) = live {
            conn.execute(
                "INSERT OR IGNORE INTO supervisor_hosting (user_id, machine_id, supervisor_id) \
                 VALUES (?1, ?2, ?3)",
                params![user_id, machine_id, bot],
            )
            .map_err(sql_error("Failed to record the hosted supervisor bot"))?;
        }
        Ok(())
    })
}

/// Records the full set of supervisor bots `machine_id` hosts now, validating each id,
/// deduplicating in order, skipping any valid id that is no longer live, and atomically
/// replacing `(user_id, machine_id)` rows in `supervisor_hosting`.
pub fn record_hosting_bots(
    conn: &Connection,
    user_id: &str,
    machine_id: &str,
    supervisor_ids: &[String],
) -> Result<(), BotError> {
    ensure_registry(conn)?;
    if supervisor_ids.len() > MAX_BOTS_PER_ACCOUNT {
        return Err(BotError::LimitReached);
    }
    let mut live_ids: Vec<&str> = Vec::with_capacity(supervisor_ids.len());
    for raw in supervisor_ids {
        let id = raw.as_str();
        if !is_valid_supervisor_id(id) {
            return Err(BotError::InvalidId);
        }
        if !live_ids.contains(&id) && is_live(conn, user_id, id)? {
            live_ids.push(id);
        }
    }
    in_savepoint(conn, "fx_record_hosting_bots", |conn| {
        conn.execute(
            "DELETE FROM supervisor_hosting WHERE user_id = ?1 AND machine_id = ?2",
            params![user_id, machine_id],
        )
        .map_err(sql_error("Failed to clear the hosted supervisor bots"))?;
        for bot in live_ids {
            conn.execute(
                "INSERT OR IGNORE INTO supervisor_hosting (user_id, machine_id, supervisor_id) \
                 VALUES (?1, ?2, ?3)",
                params![user_id, machine_id, bot],
            )
            .map_err(sql_error("Failed to record a hosted supervisor bot"))?;
        }
        Ok(())
    })
}

/// Every live bot of the account with its holder, `default` first.
pub fn list(
    conn: &Connection,
    user_id: &str,
    now: u64,
) -> Result<Vec<SupervisorBotEntry>, BotError> {
    ensure_registry(conn)?;
    live_bots(conn, user_id)?
        .into_iter()
        .map(|bot| entry(conn, bot, now))
        .collect()
}

/// Read-only: the bot and its holder. Records nothing.
pub fn holder_lookup(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    now: u64,
) -> Result<SupervisorBotEntry, BotError> {
    let bot = live_bot(conn, user_id, supervisor_id)?;
    entry(conn, bot, now)
}

/// The live bot `supervisor_id`, or the typed refusal.
fn live_bot(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
) -> Result<SupervisorBotRecord, BotError> {
    ensure_registry(conn)?;
    if !is_valid_supervisor_id(supervisor_id) {
        return Err(BotError::InvalidId);
    }
    match registry_row(conn, user_id, supervisor_id)? {
        Some(row) if row.deleted_at.is_none() => Ok(row),
        None if supervisor_id == DEFAULT_SUPERVISOR_ID => Ok(implicit_default(user_id)),
        _ => Err(BotError::Unknown),
    }
}

fn ensure_name_free(
    conn: &Connection,
    user_id: &str,
    name: &str,
    except: Option<&str>,
) -> Result<(), BotError> {
    let taken = live_bots(conn, user_id)?.into_iter().any(|bot| {
        Some(bot.supervisor_id.as_str()) != except && bot.name.to_lowercase() == name.to_lowercase()
    });
    if taken {
        return Err(BotError::NameTaken);
    }
    Ok(())
}

/// Registers a new bot named `name`. Its id is the name's slug, or the slug plus `-xxxx` when
/// any bot of the account (deleted ones included) already has that id.
pub fn create(
    conn: &Connection,
    user_id: &str,
    name: &str,
    now: u64,
) -> Result<SupervisorBotRecord, BotError> {
    ensure_registry(conn)?;
    let name = clean_name(name)?;
    ensure_name_free(conn, user_id, &name, None)?;
    if live_bots(conn, user_id)?.len() >= MAX_BOTS_PER_ACCOUNT {
        return Err(BotError::LimitReached);
    }
    let base = slug(&name);
    let mut supervisor_id = base.clone();
    let mut rng = rand::thread_rng();
    while supervisor_id == DEFAULT_SUPERVISOR_ID
        || registry_row(conn, user_id, &supervisor_id)?.is_some()
    {
        let suffix: String = (0..SUFFIX_LEN)
            .map(|_| SUFFIX_ALPHABET[(rng.next_u32() as usize) % SUFFIX_ALPHABET.len()] as char)
            .collect();
        supervisor_id = format!("{base}-{suffix}");
    }
    let record = SupervisorBotRecord {
        user_id: user_id.to_string(),
        supervisor_id,
        name,
        created_at: now,
        deleted_at: None,
    };
    conn.execute(
        "INSERT INTO supervisor_registry (user_id, supervisor_id, name, created_at, deleted_at) \
         VALUES (?1, ?2, ?3, ?4, NULL)",
        params![
            record.user_id,
            record.supervisor_id,
            record.name,
            record.created_at as i64
        ],
    )
    .map_err(sql_error("Failed to register supervisor bot"))?;
    Ok(record)
}

/// Renames a live bot; the id never changes. Renaming `default` gives it a registry row.
pub fn rename(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    name: &str,
    now: u64,
) -> Result<SupervisorBotRecord, BotError> {
    let bot = live_bot(conn, user_id, supervisor_id)?;
    let name = clean_name(name)?;
    ensure_name_free(conn, user_id, &name, Some(supervisor_id))?;
    let created_at = if bot.created_at == 0 {
        now
    } else {
        bot.created_at
    };
    conn.execute(
        "INSERT INTO supervisor_registry (user_id, supervisor_id, name, created_at, deleted_at) \
         VALUES (?1, ?2, ?3, ?4, NULL) \
         ON CONFLICT(user_id, supervisor_id) DO UPDATE SET name = excluded.name",
        params![user_id, supervisor_id, name, created_at as i64],
    )
    .map_err(sql_error("Failed to rename supervisor bot"))?;
    Ok(SupervisorBotRecord {
        name,
        created_at,
        ..bot
    })
}

/// Deletes a bot no machine holds or hosts: the registry row gets `deleted_at`, the bot's lease row (if
/// any) is marked released and kept, and its token claims are dropped so another bot may claim
/// those tokens. `default` cannot be deleted. Refused while the lease row is un-released and
/// within its expiry plus grace, in any epoch (a holder from before a promotion may still run),
/// and while a move's reservation of a released row has not lapsed (its target is about to
/// host the bot), and while an enrolled machine hosts the bot without a lease (its hub is
/// stopped, on standby or offline).
pub fn delete(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    now: u64,
) -> Result<(), BotError> {
    if supervisor_id == DEFAULT_SUPERVISOR_ID {
        return Err(BotError::DefaultProtected);
    }
    let bot = live_bot(conn, user_id, supervisor_id)?;
    if let Some(row) = lease::current(conn, user_id, supervisor_id)? {
        if !row.released && now < row.expires_at.saturating_add(lease::GRACE_SECS) {
            return Err(BotError::Hosted {
                holder_machine_id: row.holder_machine_id,
            });
        }
        if let Some((target, until)) = lease::reservation(&row).filter(|(_, until)| now < *until) {
            return Err(BotError::MovePending {
                reserved_for: target.to_string(),
                until,
            });
        }
    }
    if let Some(machine) = hosting_machines(conn, user_id, supervisor_id)?
        .into_iter()
        .next()
    {
        return Err(BotError::Hosted {
            holder_machine_id: machine,
        });
    }
    lease::release_for_deleted_bot(conn, user_id, supervisor_id, now)?;
    conn.execute(
        "UPDATE supervisor_registry SET deleted_at = ?3 WHERE user_id = ?1 AND supervisor_id = ?2",
        params![bot.user_id, bot.supervisor_id, now as i64],
    )
    .map_err(sql_error("Failed to delete supervisor bot"))?;
    conn.execute(
        "DELETE FROM supervisor_token_fingerprints WHERE user_id = ?1 AND supervisor_id = ?2",
        params![user_id, supervisor_id],
    )
    .map_err(sql_error("Failed to drop the deleted bot's token claims"))?;
    Ok(())
}

/// The account's fingerprint key, created on first use.
fn token_key(conn: &Connection, user_id: &str, now: u64) -> Result<Vec<u8>, BotError> {
    let existing: Option<Vec<u8>> = conn
        .query_row(
            "SELECT hmac_key FROM supervisor_token_keys WHERE user_id = ?1",
            params![user_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error("Failed to read the token key"))?;
    if let Some(key) = existing {
        return Ok(key);
    }
    let mut key = vec![0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut key);
    conn.execute(
        "INSERT INTO supervisor_token_keys (user_id, hmac_key, created_at) VALUES (?1, ?2, ?3)",
        params![user_id, key, now as i64],
    )
    .map_err(sql_error("Failed to store the token key"))?;
    Ok(key)
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_platform(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// HMAC-SHA256 under the account key of a client-sent SHA-256, lowercase hex.
fn keyed_fingerprint(key: &[u8], sha256: &str) -> String {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts a key of any length");
    mac.update(sha256.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Adds `fingerprints` to the bot's claims: refused with [`BotError::TokenInUse`] (naming the
/// other bot), changing nothing, when another bot of the account claimed one of them. Claiming
/// the same token again succeeds. Only [`release_other_tokens`] frees a claim.
pub fn claim_tokens(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    fingerprints: &[SupervisorTokenFingerprint],
    now: u64,
) -> Result<u64, BotError> {
    live_bot(conn, user_id, supervisor_id)?;
    if fingerprints.len() > MAX_TOKEN_FINGERPRINTS
        || fingerprints
            .iter()
            .any(|claim| !is_sha256_hex(&claim.sha256) || !is_platform(&claim.platform))
    {
        return Err(BotError::InvalidFingerprint);
    }
    let key = token_key(conn, user_id, now)?;
    let claims: Vec<(String, &str)> = fingerprints
        .iter()
        .map(|claim| {
            (
                keyed_fingerprint(&key, &claim.sha256),
                claim.platform.as_str(),
            )
        })
        .collect();
    for (fingerprint, platform) in &claims {
        let owner: Option<String> = conn
            .query_row(
                "SELECT supervisor_id FROM supervisor_token_fingerprints \
                 WHERE user_id = ?1 AND fingerprint = ?2",
                params![user_id, fingerprint],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_error("Failed to read a token claim"))?;
        if let Some(owner) = owner.filter(|owner| owner != supervisor_id) {
            let name =
                registry_row(conn, user_id, &owner)?.map_or_else(|| owner.clone(), |bot| bot.name);
            return Err(BotError::TokenInUse(SupervisorTokenConflict {
                supervisor_id: owner,
                name,
                platform: (*platform).to_string(),
            }));
        }
    }
    conn.execute(
        "UPDATE supervisor_token_keys SET last_revision = last_revision + 1 WHERE user_id = ?1",
        params![user_id],
    )
    .map_err(sql_error("Failed to advance the token claim revision"))?;
    let revision: u64 = conn
        .query_row(
            "SELECT last_revision FROM supervisor_token_keys WHERE user_id = ?1",
            params![user_id],
            |row| row.get::<_, i64>(0).map(|value| value.max(0) as u64),
        )
        .map_err(sql_error("Failed to read the token claim revision"))?;
    for (fingerprint, platform) in &claims {
        conn.execute(
            "INSERT INTO supervisor_token_fingerprints (user_id, supervisor_id, fingerprint, \
             platform, claim_revision) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(user_id, fingerprint) DO UPDATE SET claim_revision = excluded.claim_revision",
            params![user_id, supervisor_id, fingerprint, platform, revision as i64],
        )
        .map_err(sql_error("Failed to record a token claim"))?;
    }
    Ok(revision)
}

/// Frees every claim of the bot that is not in `keep` and was made at or before
/// `release_before_revision`, when `machine_id` holds the bot's lease; anyone else's view may
/// be partial or stale, and `None` frees nothing so an older client never drops a newer claim.
pub fn release_other_tokens(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    keep: &[SupervisorTokenFingerprint],
    machine_id: &str,
    release_before_revision: Option<u64>,
    now: u64,
) -> Result<(), BotError> {
    let Some(max_revision) = release_before_revision else {
        return Ok(());
    };
    let holds = lease::current(conn, user_id, supervisor_id)?
        .is_some_and(|row| !row.released && row.holder_machine_id == machine_id);
    if !holds {
        return Ok(());
    }
    let key = token_key(conn, user_id, now)?;
    let keep: Vec<String> = keep
        .iter()
        .map(|claim| keyed_fingerprint(&key, &claim.sha256))
        .collect();
    let claimed: Vec<(String, u64)> = conn
        .prepare(
            "SELECT fingerprint, claim_revision FROM supervisor_token_fingerprints \
             WHERE user_id = ?1 AND supervisor_id = ?2",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![user_id, supervisor_id], |row| {
                    let fp: String = row.get(0)?;
                    let rev: i64 = row.get(1)?;
                    Ok((fp, rev.max(0) as u64))
                })?
                .collect()
        })
        .map_err(sql_error("Failed to read the bot's token claims"))?;
    for (fingerprint, _claim_revision) in claimed
        .iter()
        .filter(|(fingerprint, rev)| !keep.contains(fingerprint) && *rev <= max_revision)
    {
        conn.execute(
            "DELETE FROM supervisor_token_fingerprints WHERE user_id = ?1 AND fingerprint = ?2",
            params![user_id, fingerprint],
        )
        .map_err(sql_error("Failed to release a token claim"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::store::{
        AccountStore, MachineRecord, SupervisorLeaseRecord, SupervisorTokenKeyRecord, UserRecord,
    };
    use crate::account::supervisor_lease::lease_transaction;
    use std::path::Path;

    const USER: &str = "u1";
    const A: &str = "mach-a";
    const T0: u64 = 1_000_000;

    fn seeded() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp");
        let mut store = AccountStore::default();
        store.users.insert(
            USER.into(),
            UserRecord {
                user_id: USER.into(),
                email: "u1@test.local".into(),
                created_at: 1,
            },
        );
        store.machines.insert(
            "rec-a".into(),
            MachineRecord {
                machine_record_id: "rec-a".into(),
                owner_user_id: USER.into(),
                machine_id: A.into(),
                display_name: "Desk".into(),
                public_key: "pk-a".into(),
                attach_public_key: "apk-a".into(),
                relay_origin: "https://relay.test".into(),
                platform: "linux".into(),
                enrollment_epoch: 1,
                enrolled_at: 1,
                last_seen_at: 0,
                device_key: None,
            },
        );
        store.save(dir.path()).expect("seed store");
        dir
    }

    fn tx<T>(
        dir: &Path,
        f: impl FnOnce(&Connection) -> Result<T, BotError>,
    ) -> Result<T, BotError> {
        lease_transaction(dir, |tx| f(tx))
    }

    fn sha(byte: char) -> String {
        byte.to_string().repeat(64)
    }

    fn claim(platform: &str, sha256: String) -> SupervisorTokenFingerprint {
        SupervisorTokenFingerprint {
            platform: platform.into(),
            sha256,
        }
    }

    #[test]
    fn supervisor_id_grammar() {
        for id in ["default", "work", "a", "w0rk-2", &"a".repeat(32)] {
            assert!(is_valid_supervisor_id(id), "{id}");
        }
        for id in [
            "",
            "Work",
            "1work",
            "-work",
            "../x",
            "wo rk",
            "wörk",
            &"a".repeat(33),
        ] {
            assert!(!is_valid_supervisor_id(id), "{id}");
        }
        assert_eq!(slug("Work PC"), "work-pc");
        assert_eq!(slug("  Home!!  Lab "), "home-lab");
        assert_eq!(slug("42"), "bot-42");
        assert_eq!(slug("회사"), "bot");
        assert!(slug(&"x".repeat(80)).len() <= MAX_SUPERVISOR_ID_LEN - SUFFIX_LEN - 1);
        for name in ["Work PC", "42", "회사", &"x".repeat(64)] {
            assert!(is_valid_supervisor_id(&slug(name)), "{name}");
        }
    }

    #[test]
    fn create_list_rename_and_collisions() {
        let dir = seeded();
        let work = tx(dir.path(), |c| create(c, USER, "Work", T0)).unwrap();
        assert_eq!(work.supervisor_id, "work");
        assert_eq!(
            tx(dir.path(), |c| create(c, USER, " work ", T0)),
            Err(BotError::NameTaken)
        );
        assert_eq!(
            tx(dir.path(), |c| create(c, USER, "  ", T0)),
            Err(BotError::InvalidName)
        );
        // Another name with the same slug gets a suffixed id.
        let other = tx(dir.path(), |c| create(c, USER, "WORK!", T0 + 1)).unwrap();
        assert!(
            other.supervisor_id.starts_with("work-"),
            "{}",
            other.supervisor_id
        );
        assert_eq!(other.supervisor_id.len(), "work-".len() + SUFFIX_LEN);
        assert!(is_valid_supervisor_id(&other.supervisor_id));
        // A name whose slug is "default" never takes the default id.
        let named_default = tx(dir.path(), |c| create(c, USER, "Default!", T0 + 2)).unwrap();
        assert_ne!(named_default.supervisor_id, DEFAULT_SUPERVISOR_ID);
        assert!(named_default.supervisor_id.starts_with("default-"));
        assert_eq!(
            tx(dir.path(), |c| create(c, USER, "DEFAULT", T0 + 2)),
            Err(BotError::NameTaken),
            "the implicit default bot's name is taken"
        );

        let ids: Vec<String> = tx(dir.path(), |c| list(c, USER, T0 + 3))
            .unwrap()
            .into_iter()
            .map(|bot| bot.supervisor_id)
            .collect();
        assert_eq!(
            ids,
            vec![
                DEFAULT_SUPERVISOR_ID.to_string(),
                "work".into(),
                other.supervisor_id.clone(),
                named_default.supervisor_id.clone()
            ]
        );

        let renamed = tx(dir.path(), |c| {
            rename(c, USER, DEFAULT_SUPERVISOR_ID, "Home", T0 + 4)
        })
        .unwrap();
        assert_eq!(renamed.supervisor_id, DEFAULT_SUPERVISOR_ID);
        let bots = tx(dir.path(), |c| list(c, USER, T0 + 5)).unwrap();
        assert_eq!(bots[0].supervisor_id, DEFAULT_SUPERVISOR_ID);
        assert_eq!(bots[0].name, "Home");
        assert_eq!(
            tx(dir.path(), |c| rename(c, USER, "work", "home", T0 + 6)),
            Err(BotError::NameTaken)
        );
        assert_eq!(
            tx(dir.path(), |c| rename(c, USER, "Bad Id", "x", T0 + 6)),
            Err(BotError::InvalidId)
        );
        assert_eq!(
            tx(dir.path(), |c| rename(c, USER, "ghost", "x", T0 + 6)),
            Err(BotError::Unknown)
        );
        // Other accounts never see these bots.
        assert_eq!(tx(dir.path(), |c| list(c, "u2", T0)).unwrap().len(), 1);
    }

    #[test]
    fn delete_is_refused_while_held_and_final_afterwards() {
        let dir = seeded();
        tx(dir.path(), |c| create(c, USER, "work", T0)).unwrap();
        assert_eq!(
            tx(dir.path(), |c| delete(c, USER, DEFAULT_SUPERVISOR_ID, T0)),
            Err(BotError::DefaultProtected)
        );
        let lease = lease_transaction(dir.path(), |c| {
            lease::acquire(c, USER, "work", A, T0, None, false)
        })
        .unwrap();
        assert_eq!(
            tx(dir.path(), |c| delete(c, USER, "work", T0 + 1)),
            Err(BotError::Hosted {
                holder_machine_id: A.into()
            })
        );
        let lookup = tx(dir.path(), |c| holder_lookup(c, USER, "work", T0 + 1)).unwrap();
        assert_eq!(lookup.holder.as_ref().unwrap().machine_id, A);
        assert_eq!(lookup.holder.unwrap().label.as_deref(), Some("Desk"));

        // Lapsed past expiry plus grace: no longer hosted, so the delete goes through and the
        // lease row is kept, released.
        let lapsed = lease.expires_at + lease::GRACE_SECS;
        tx(dir.path(), |c| delete(c, USER, "work", lapsed)).unwrap();
        let row = lease::current_in(dir.path(), USER, "work")
            .unwrap()
            .unwrap();
        assert!(row.released);
        assert_eq!(row.fence, lease.fence);
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(c, USER, "work", lapsed)),
            Err(BotError::Unknown)
        );
        assert_eq!(
            tx(dir.path(), |c| delete(c, USER, "work", lapsed)),
            Err(BotError::Unknown)
        );
        // The deleted id is never handed out again.
        let again = tx(dir.path(), |c| create(c, USER, "work", lapsed + 1)).unwrap();
        assert_ne!(again.supervisor_id, "work");
        assert!(again.supervisor_id.starts_with("work-"));
    }

    /// D3: a machine that hosts the bot without a lease blocks its delete until it hosts another
    /// bot or none, or leaves the account.
    #[test]
    fn delete_is_refused_while_a_machine_hosts_the_bot_without_a_lease() {
        let dir = seeded();
        let hosts = |bot: Option<&str>| {
            tx(dir.path(), |c| record_hosting(c, USER, A, bot)).unwrap();
        };
        let hosted_by = |bot: &str| {
            tx(dir.path(), |c| holder_lookup(c, USER, bot, T0))
                .unwrap()
                .hosted_by
        };
        let hosted = Err(BotError::Hosted {
            holder_machine_id: A.into(),
        });
        for bot in ["work", "lab", "attic"] {
            tx(dir.path(), |c| create(c, USER, bot, T0)).unwrap();
        }
        hosts(Some("work"));
        assert_eq!(hosted_by("work"), [A]);
        assert_eq!(tx(dir.path(), |c| delete(c, USER, "work", T0)), hosted);
        hosts(Some("lab"));
        assert_eq!(hosted_by("work"), [""; 0], "one bot per machine");
        tx(dir.path(), |c| delete(c, USER, "work", T0)).expect("the machine hosts another bot");
        assert_eq!(tx(dir.path(), |c| delete(c, USER, "lab", T0)), hosted);
        hosts(None);
        tx(dir.path(), |c| delete(c, USER, "lab", T0)).expect("the machine hosts no bot");

        // Hosting a deleted bot records nothing, so it frees the row like hosting none.
        hosts(Some("attic"));
        hosts(Some("work"));
        assert_eq!(hosted_by("attic"), [""; 0]);

        hosts(Some("attic"));
        tx(dir.path(), |c| {
            c.execute("DELETE FROM machines WHERE machine_id = ?1", [A])
                .map_err(sql_error("remove the machine"))
        })
        .unwrap();
        tx(dir.path(), |c| delete(c, USER, "attic", T0)).expect("the machine left the account");
    }

    /// D3: a pending move reservation and an un-released row from an older relay epoch still
    /// within its expiry plus grace both block a delete until they lapse.
    #[test]
    fn delete_is_refused_during_a_move_reservation_and_for_an_older_epoch_holder() {
        let dir = seeded();
        tx(dir.path(), |c| create(c, USER, "work", T0)).unwrap();
        let held = lease_transaction(dir.path(), |c| {
            lease::acquire(c, USER, "work", A, T0, None, false)
        })
        .unwrap();
        assert!(lease_transaction(dir.path(), |c| {
            lease::release_to(c, USER, "work", A, held.fence, T0 + 1, None, "mach-b")
        })
        .unwrap());
        let until = T0 + 1 + lease::RESERVATION_SECS;
        assert_eq!(
            tx(dir.path(), |c| delete(c, USER, "work", until - 1)),
            Err(BotError::MovePending {
                reserved_for: "mach-b".into(),
                until,
            })
        );
        tx(dir.path(), |c| delete(c, USER, "work", until))
            .expect("a lapsed reservation no longer blocks");

        tx(dir.path(), |c| create(c, USER, "lab", T0)).unwrap();
        let lab = lease_transaction(dir.path(), |c| {
            lease::acquire(c, USER, "lab", A, T0, None, false)
        })
        .unwrap();
        lease_transaction(dir.path(), |c| lease::bump_relay_epoch(c)).unwrap();
        // From an older epoch the row is no live holder for a lookup, but its holder may still
        // run until its expiry plus grace.
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(c, USER, "lab", T0 + 1))
                .unwrap()
                .holder,
            None
        );
        assert_eq!(
            tx(dir.path(), |c| delete(c, USER, "lab", T0 + 1)),
            Err(BotError::Hosted {
                holder_machine_id: A.into()
            })
        );
        tx(dir.path(), |c| {
            delete(c, USER, "lab", lab.expires_at + lease::GRACE_SECS)
        })
        .expect("deleted once the old holder lapsed");
    }

    /// On a replica that predates the registry only `default` is known: any other id is
    /// unsupported, never unknown (which would read as deleted).
    #[test]
    fn a_store_without_the_registry_reports_other_bots_unsupported() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(!registry_exists(&conn).unwrap());
        assert_eq!(is_live(&conn, USER, DEFAULT_SUPERVISOR_ID), Ok(true));
        assert_eq!(is_live(&conn, USER, "work"), Err(LeaseError::Unsupported));
        assert_eq!(is_live(&conn, USER, "Bad Id"), Ok(false));
    }

    #[test]
    fn a_token_belongs_to_one_bot() {
        let dir = seeded();
        tx(dir.path(), |c| create(c, USER, "work", T0)).unwrap();
        let slack = claim("slack", sha('a'));
        tx(dir.path(), |c| {
            claim_tokens(c, USER, DEFAULT_SUPERVISOR_ID, &[slack.clone()], T0)
        })
        .unwrap();
        // Idempotent for the same bot.
        tx(dir.path(), |c| {
            claim_tokens(c, USER, DEFAULT_SUPERVISOR_ID, &[slack.clone()], T0)
        })
        .unwrap();
        assert_eq!(
            tx(dir.path(), |c| claim_tokens(
                c,
                USER,
                "work",
                &[slack.clone()],
                T0
            )),
            Err(BotError::TokenInUse(SupervisorTokenConflict {
                supervisor_id: DEFAULT_SUPERVISOR_ID.into(),
                name: DEFAULT_SUPERVISOR_ID.into(),
                platform: "slack".into(),
            }))
        );
        tx(dir.path(), |c| {
            claim_tokens(c, USER, "work", &[claim("slack", sha('b'))], T0)
        })
        .unwrap();
        for bad in [
            claim("slack", "A".repeat(64)),
            claim("slack", sha('a')[..63].to_string()),
            claim("Slack", sha('c')),
        ] {
            assert_eq!(
                tx(dir.path(), |c| claim_tokens(
                    c,
                    USER,
                    "work",
                    &[bad.clone()],
                    T0
                )),
                Err(BotError::InvalidFingerprint)
            );
        }
        assert_eq!(
            tx(dir.path(), |c| claim_tokens(c, USER, "ghost", &[], T0)),
            Err(BotError::Unknown)
        );

        // The store keeps only keyed fingerprints, never the client hash.
        let store = AccountStore::load(dir.path()).unwrap();
        let stored = &store.supervisor_token_fingerprints[USER];
        assert_eq!(stored.len(), 2);
        assert!(stored.keys().all(|fingerprint| *fingerprint != sha('a')
            && *fingerprint != sha('b')
            && is_sha256_hex(fingerprint)));
        assert_eq!(store.supervisor_token_keys[USER].hmac_key.len(), 32);
        assert!(!format!("{:?}", store.supervisor_token_keys[USER]).contains("hmac_key: ["));

        // Only the lease holder's release frees a claim; an empty claim adds nothing.
        let rev = tx(dir.path(), |c| {
            claim_tokens(c, USER, DEFAULT_SUPERVISOR_ID, &[], T0)
        })
        .unwrap();
        tx(dir.path(), |c| {
            lease::acquire(c, USER, DEFAULT_SUPERVISOR_ID, A, T0, None, false).unwrap();
            release_other_tokens(
                c,
                USER,
                DEFAULT_SUPERVISOR_ID,
                &[],
                "mach-standby",
                Some(rev),
                T0,
            )
        })
        .unwrap();
        assert!(matches!(
            tx(dir.path(), |c| claim_tokens(
                c,
                USER,
                "work",
                &[slack.clone()],
                T0
            )),
            Err(BotError::TokenInUse(_))
        ));
        tx(dir.path(), |c| {
            release_other_tokens(c, USER, DEFAULT_SUPERVISOR_ID, &[], A, Some(rev), T0)
        })
        .unwrap();
        tx(dir.path(), |c| {
            claim_tokens(c, USER, "work", &[slack.clone()], T0)
        })
        .unwrap();
        // Deleting a bot frees its tokens.
        tx(dir.path(), |c| delete(c, USER, "work", T0)).unwrap();
        tx(dir.path(), |c| {
            claim_tokens(c, USER, DEFAULT_SUPERVISOR_ID, &[slack], T0)
        })
        .unwrap();
    }

    fn lease_record(supervisor_id: &str, machine: &str, fence: u64) -> SupervisorLeaseRecord {
        SupervisorLeaseRecord {
            user_id: USER.into(),
            supervisor_id: supervisor_id.into(),
            holder_machine_id: machine.into(),
            fence,
            expires_at: T0 + 120,
            checkpoint_id: Some(format!("ck-{supervisor_id}")),
            checkpoint_at: Some(T0),
            released: false,
            reserved_for: None,
            reserved_fence: None,
            updated_at: T0,
        }
    }

    /// Two bots' leases, the registry and the token key survive a whole-store save and load
    /// unchanged.
    #[test]
    fn whole_store_save_with_two_bots_round_trips() {
        let dir = seeded();
        let mut store = AccountStore::load(dir.path()).unwrap();
        store
            .supervisor_leases
            .entry(USER.into())
            .or_default()
            .extend([
                (
                    DEFAULT_SUPERVISOR_ID.to_string(),
                    lease_record(DEFAULT_SUPERVISOR_ID, A, 3),
                ),
                ("work".to_string(), lease_record("work", "mach-b", 1)),
            ]);
        store
            .supervisor_bots
            .entry(USER.into())
            .or_default()
            .insert(
                "work".into(),
                SupervisorBotRecord {
                    user_id: USER.into(),
                    supervisor_id: "work".into(),
                    name: "Work".into(),
                    created_at: T0,
                    deleted_at: None,
                },
            );
        store.supervisor_token_keys.insert(
            USER.into(),
            SupervisorTokenKeyRecord {
                user_id: USER.into(),
                hmac_key: vec![7; 32],
                created_at: T0,
            },
        );
        store.save(dir.path()).unwrap();
        let loaded = AccountStore::load(dir.path()).unwrap();
        assert_eq!(loaded, store);
        assert_eq!(loaded.supervisor_leases[USER].len(), 2);
        assert_eq!(
            lease::current_in(dir.path(), USER, "work").unwrap(),
            Some(lease_record("work", "mach-b", 1))
        );
        assert_eq!(
            lease::current_in(dir.path(), USER, DEFAULT_SUPERVISOR_ID).unwrap(),
            Some(lease_record(DEFAULT_SUPERVISOR_ID, A, 3))
        );
        // The per-bot fence high-water marks were written too.
        let fences: Vec<(String, i64)> = lease_transaction(dir.path(), |c| {
            let mut stmt = c
                .prepare(
                    "SELECT supervisor_id, last_fence FROM supervisor_lease_fences \
                     WHERE user_id = ?1 ORDER BY supervisor_id",
                )
                .map_err(sql_error("prepare fences"))?;
            let rows = stmt
                .query_map(params![USER], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(sql_error("query fences"))?;
            let fences = rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql_error("read fences"))?;
            Ok::<_, BotError>(fences)
        })
        .unwrap();
        assert_eq!(fences, vec![("default".into(), 3), ("work".into(), 1)]);

        // A whole-store save never revives a deleted bot nor reverts a rename.
        let stale = loaded.clone();
        tx(dir.path(), |c| rename(c, USER, "work", "Office", T0 + 1)).unwrap();
        tx(dir.path(), |c| delete(c, USER, "work", T0 + 1000)).unwrap();
        stale.save(dir.path()).unwrap();
        let after = AccountStore::load(dir.path()).unwrap();
        let work = &after.supervisor_bots[USER]["work"];
        assert_eq!(work.name, "Office");
        assert_eq!(work.deleted_at, Some(T0 + 1000));
    }

    /// Token claims are written only by `claim_tokens`/`delete`: a stale whole-store snapshot
    /// that still holds a replaced or deleted bot's claims does not bring them back.
    #[test]
    fn a_stale_snapshot_never_resurrects_dropped_token_claims() {
        let dir = seeded();
        tx(dir.path(), |c| create(c, USER, "work", T0)).unwrap();
        tx(dir.path(), |c| create(c, USER, "lab", T0)).unwrap();
        tx(dir.path(), |c| {
            claim_tokens(c, USER, "work", &[claim("slack", sha('a'))], T0)
        })
        .unwrap();
        tx(dir.path(), |c| {
            claim_tokens(c, USER, "lab", &[claim("discord", sha('b'))], T0)
        })
        .unwrap();
        let stale = AccountStore::load(dir.path()).unwrap();
        assert_eq!(stale.supervisor_token_fingerprints[USER].len(), 2);

        // `work`'s holder replaces its claim set, `lab` is deleted (dropping its claim).
        tx(dir.path(), |c| {
            lease::acquire(c, USER, "work", A, T0, None, false).unwrap();
            let rev = claim_tokens(c, USER, "work", &[claim("slack", sha('c'))], T0)?;
            release_other_tokens(
                c,
                USER,
                "work",
                &[claim("slack", sha('c'))],
                A,
                Some(rev),
                T0,
            )
        })
        .unwrap();
        tx(dir.path(), |c| delete(c, USER, "lab", T0)).unwrap();
        stale.save(dir.path()).unwrap();

        let after = AccountStore::load(dir.path()).unwrap();
        let claims: Vec<(String, String)> = after.supervisor_token_fingerprints[USER]
            .values()
            .map(|claim| (claim.supervisor_id.clone(), claim.platform.clone()))
            .collect();
        assert_eq!(claims, vec![("work".to_string(), "slack".to_string())]);
        // The old `work` token is free again, so `default` may claim it.
        tx(dir.path(), |c| {
            claim_tokens(
                c,
                USER,
                DEFAULT_SUPERVISOR_ID,
                &[claim("slack", sha('a'))],
                T0,
            )
        })
        .expect("the replaced token stays released");
    }

    #[test]
    fn release_other_tokens_respects_claim_revision_and_none_frees_nothing() {
        let dir = seeded();
        tx(dir.path(), |c| create(c, USER, "work", T0)).unwrap();
        tx(dir.path(), |c| {
            lease::acquire(c, USER, "work", A, T0, None, false).unwrap();
            Ok(())
        })
        .unwrap();

        let rev_a = tx(dir.path(), |c| {
            claim_tokens(c, USER, "work", &[claim("slack", sha('a'))], T0)
        })
        .unwrap();
        let rev_b = tx(dir.path(), |c| {
            claim_tokens(c, USER, "work", &[claim("discord", sha('b'))], T0)
        })
        .unwrap();
        let rev_c = tx(dir.path(), |c| {
            claim_tokens(c, USER, "work", &[claim("telegram", sha('c'))], T0)
        })
        .unwrap();
        assert!(rev_a < rev_b && rev_b < rev_c);

        // Releasing at `rev_b` keeping `b` deletes `a` (older) and keeps `c` (newer).
        tx(dir.path(), |c| {
            release_other_tokens(
                c,
                USER,
                "work",
                &[claim("discord", sha('b'))],
                A,
                Some(rev_b),
                T0,
            )
        })
        .unwrap();
        let store = AccountStore::load(dir.path()).unwrap();
        let fps = &store.supervisor_token_fingerprints[USER];
        assert_eq!(fps.len(), 2, "only a should be released, b and c remain");

        // Re-claiming `b` bumps its revision above `rev_c`, protecting it from a release at `rev_c`.
        let rev_b2 = tx(dir.path(), |c| {
            claim_tokens(c, USER, "work", &[claim("discord", sha('b'))], T0)
        })
        .unwrap();
        assert!(rev_b2 > rev_c);
        tx(dir.path(), |c| {
            release_other_tokens(
                c,
                USER,
                "work",
                &[claim("telegram", sha('c'))],
                A,
                Some(rev_c),
                T0,
            )
        })
        .unwrap();
        let store = AccountStore::load(dir.path()).unwrap();
        assert_eq!(
            store.supervisor_token_fingerprints[USER].len(),
            2,
            "re-claimed b must survive a release at rev_c"
        );

        // A release without `release_before_revision` (`None`) frees nothing.
        tx(dir.path(), |c| {
            release_other_tokens(c, USER, "work", &[], A, None, T0)
        })
        .unwrap();
        let store = AccountStore::load(dir.path()).unwrap();
        assert_eq!(
            store.supervisor_token_fingerprints[USER].len(),
            2,
            "None release_before_revision must free nothing"
        );
    }

    /// A store serialized before bots existed (flat `userId -> lease` map, records without
    /// `supervisorId`) reads its leases as bot `default`; the current shape round-trips.
    #[test]
    fn legacy_flat_lease_json_reads_as_default() {
        let legacy = serde_json::json!({
            "supervisorLeases": {
                "u1": {
                    "userId": "u1", "holderMachineId": "mach-a", "fence": 5, "expiresAt": 10,
                    "checkpointId": null, "checkpointAt": null, "released": false,
                    "reservedFor": null, "reservedFence": null, "updatedAt": 9
                }
            }
        });
        let store: AccountStore = serde_json::from_value(legacy).unwrap();
        let lease = &store.supervisor_leases["u1"][DEFAULT_SUPERVISOR_ID];
        assert_eq!(lease.supervisor_id, DEFAULT_SUPERVISOR_ID);
        assert_eq!(lease.holder_machine_id, "mach-a");
        assert_eq!(lease.fence, 5);
        let current: AccountStore =
            serde_json::from_value(serde_json::to_value(&store).unwrap()).unwrap();
        assert_eq!(current, store);
    }

    #[test]
    fn record_hosting_bots_tracks_multiple_bots_on_one_machine_and_preserves_default_protection() {
        let dir = seeded();
        tx(dir.path(), |c| create(c, USER, "work", T0)).unwrap();
        tx(dir.path(), |c| create(c, USER, "lab", T0)).unwrap();

        // One machine hosts both `default` and `work` (with duplicate `work` deduplicated).
        tx(dir.path(), |c| {
            record_hosting_bots(
                c,
                USER,
                A,
                &[
                    DEFAULT_SUPERVISOR_ID.to_string(),
                    "work".to_string(),
                    "work".to_string(),
                ],
            )
        })
        .unwrap();

        let bots = tx(dir.path(), |c| list(c, USER, T0)).unwrap();
        let hosted_by = |id: &str| {
            bots.iter()
                .find(|entry| entry.supervisor_id == id)
                .expect("bot listed")
                .hosted_by
                .clone()
        };
        assert_eq!(hosted_by(DEFAULT_SUPERVISOR_ID), vec![A.to_string()]);
        assert_eq!(hosted_by("work"), vec![A.to_string()]);
        assert_eq!(hosted_by("lab"), Vec::<String>::new());

        // `work` is blocked from deletion while hosted; `default` always returns DefaultProtected.
        assert_eq!(
            tx(dir.path(), |c| delete(c, USER, "work", T0)),
            Err(BotError::Hosted {
                holder_machine_id: A.into()
            })
        );
        assert_eq!(
            tx(dir.path(), |c| delete(c, USER, DEFAULT_SUPERVISOR_ID, T0)),
            Err(BotError::DefaultProtected)
        );

        // An invalid id is refused atomically without disturbing existing hosted rows.
        assert_eq!(
            tx(dir.path(), |c| {
                record_hosting_bots(c, USER, A, &["lab".to_string(), "Bad Id".to_string()])
            }),
            Err(BotError::InvalidId)
        );
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(c, USER, "work", T0))
                .unwrap()
                .hosted_by,
            vec![A.to_string()]
        );

        // Replacing the set with `[lab]` frees `work` while keeping `lab` hosted.
        tx(dir.path(), |c| {
            record_hosting_bots(c, USER, A, &["lab".to_string()])
        })
        .unwrap();
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(
                c,
                USER,
                DEFAULT_SUPERVISOR_ID,
                T0
            ))
            .unwrap()
            .hosted_by,
            Vec::<String>::new()
        );
        assert_eq!(
            tx(dir.path(), |c| delete(c, USER, DEFAULT_SUPERVISOR_ID, T0)),
            Err(BotError::DefaultProtected),
            "default stays protected even when unhosted"
        );
        tx(dir.path(), |c| delete(c, USER, "work", T0)).expect("work is no longer hosted");
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(c, USER, "lab", T0))
                .unwrap()
                .hosted_by,
            vec![A.to_string()]
        );

        // Passing a deleted bot alongside a live bot records only the live one.
        tx(dir.path(), |c| {
            record_hosting_bots(
                c,
                USER,
                A,
                &[
                    DEFAULT_SUPERVISOR_ID.to_string(),
                    "work".to_string(),
                    "lab".to_string(),
                ],
            )
        })
        .unwrap();
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(
                c,
                USER,
                DEFAULT_SUPERVISOR_ID,
                T0
            ))
            .unwrap()
            .hosted_by,
            vec![A.to_string()]
        );
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(c, USER, "lab", T0))
                .unwrap()
                .hosted_by,
            vec![A.to_string()]
        );

        // Single-bot `record_hosting` replaces the multi-bot set cleanly (backward compat).
        tx(dir.path(), |c| record_hosting(c, USER, A, Some("lab"))).unwrap();
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(
                c,
                USER,
                DEFAULT_SUPERVISOR_ID,
                T0
            ))
            .unwrap()
            .hosted_by,
            Vec::<String>::new()
        );
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(c, USER, "lab", T0))
                .unwrap()
                .hosted_by,
            vec![A.to_string()]
        );

        // Empty list clears all hosted rows for the machine.
        tx(dir.path(), |c| record_hosting_bots(c, USER, A, &[])).unwrap();
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(c, USER, "lab", T0))
                .unwrap()
                .hosted_by,
            Vec::<String>::new()
        );
    }

    #[test]
    fn v10_to_v11_upgrade_preserves_existing_hosting_rows_and_accepts_multi_bot() {
        let dir = seeded();
        let db_path = crate::account::store::store_sqlite::sqlite_store_path(dir.path());
        // Simulate a v10 database by recreating `supervisor_hosting` with the v9/v10 PK and
        // setting user_version = 10.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "DROP TABLE supervisor_hosting;
                 CREATE TABLE supervisor_hosting (
                     user_id TEXT NOT NULL,
                     machine_id TEXT NOT NULL,
                     supervisor_id TEXT NOT NULL,
                     PRIMARY KEY (user_id, machine_id)
                 );
                 INSERT INTO supervisor_hosting (user_id, machine_id, supervisor_id)
                     VALUES ('u1', 'mach-a', 'default');
                 PRAGMA user_version = 10;",
            )
            .unwrap();
        }
        // Opening through the store migrates v10 -> v11 while preserving `(u1, mach-a, default)`.
        tx(dir.path(), |c| create(c, USER, "work", T0)).unwrap();
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(
                c,
                USER,
                DEFAULT_SUPERVISOR_ID,
                T0
            ))
            .unwrap()
            .hosted_by,
            vec![A.to_string()]
        );
        tx(dir.path(), |c| {
            record_hosting_bots(
                c,
                USER,
                A,
                &[DEFAULT_SUPERVISOR_ID.to_string(), "work".to_string()],
            )
        })
        .unwrap();
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(
                c,
                USER,
                DEFAULT_SUPERVISOR_ID,
                T0
            ))
            .unwrap()
            .hosted_by,
            vec![A.to_string()]
        );
        assert_eq!(
            tx(dir.path(), |c| holder_lookup(c, USER, "work", T0))
                .unwrap()
                .hosted_by,
            vec![A.to_string()]
        );
    }
}
