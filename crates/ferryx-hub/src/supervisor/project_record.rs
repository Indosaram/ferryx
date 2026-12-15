//! The hub-owned record of one supervised project (supervisor-project-assistant todo 1).
//!
//! An entry is a dated, sourced judgment or decision: a goal, decision, blocker, risk or note,
//! with the evidence refs it rests on. Live git/PR/CI/session facts are never stored here; a wake
//! re-reads them and [`render_block`] labels the record as notes those facts override. An entry is
//! never deleted and its text is never rewritten: it is closed ([`close`]) or replaced by a newer
//! entry ([`supersede`]). Every value is validated here, before anything is written, so a caller
//! holding unchecked text (a parsed model directive) cannot store an invalid entry.
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use sqlx::{SqliteConnection, SqlitePool};

use super::SupervisorError;
use crate::storage::WriteTx;

/// Most entries one listing returns: the newest ones.
pub const MAX_LISTED: usize = 40;
pub const MAX_TEXT_CHARS: usize = 2000;
pub const MAX_EVIDENCE_REFS: usize = 8;
pub const MAX_EVIDENCE_REF_CHARS: usize = 512;
/// How long a closed entry keeps a matching new finding from being raised again.
pub const CLOSED_LIKE_DAYS: i64 = 30;
/// The first line of every [`render_block`].
pub const BLOCK_HEADER: &str = "Notes, not facts: the live section of this message overrides them.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Goal,
    Decision,
    Blocker,
    Risk,
    Note,
}

impl Kind {
    const ALL: [Kind; 5] = [
        Kind::Goal,
        Kind::Decision,
        Kind::Blocker,
        Kind::Risk,
        Kind::Note,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Goal => "goal",
            Kind::Decision => "decision",
            Kind::Blocker => "blocker",
            Kind::Risk => "risk",
            Kind::Note => "note",
        }
    }

    pub fn parse(value: &str) -> Result<Self, SupervisorError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| SupervisorError::Unknown {
                kind: "record kind",
                value: value.to_string(),
            })
    }
}

/// Where an entry's content came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The owner said it; only an [`Origin::OwnerAuthored`] write may claim it.
    Owner,
    /// Read from live facts.
    Observed,
    /// The supervisor's own judgment.
    Inferred,
}

impl Source {
    const ALL: [Source; 3] = [Source::Owner, Source::Observed, Source::Inferred];

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Owner => "owner",
            Source::Observed => "observed",
            Source::Inferred => "inferred",
        }
    }

    pub fn parse(value: &str) -> Result<Self, SupervisorError> {
        Self::ALL
            .into_iter()
            .find(|source| source.as_str() == value)
            .ok_or_else(|| SupervisorError::Unknown {
                kind: "record source",
                value: value.to_string(),
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Done,
    Declined,
    /// Set only by [`supersede`].
    Superseded,
}

impl CloseReason {
    const ALL: [CloseReason; 3] = [
        CloseReason::Done,
        CloseReason::Declined,
        CloseReason::Superseded,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CloseReason::Done => "done",
            CloseReason::Declined => "declined",
            CloseReason::Superseded => "superseded",
        }
    }

    pub fn parse(value: &str) -> Result<Self, SupervisorError> {
        Self::ALL
            .into_iter()
            .find(|reason| reason.as_str() == value)
            .ok_or_else(|| SupervisorError::Unknown {
                kind: "record close reason",
                value: value.to_string(),
            })
    }
}

/// Who is writing. An `owner` entry is accepted only from a turn carrying the owner's own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    OwnerAuthored,
    Hub,
}

/// An entry as a caller proposes it, unvalidated: `kind` and `source` are the stored names.
#[derive(Debug, Clone, Copy)]
pub struct NewEntry<'a> {
    pub project_id: &'a str,
    pub kind: &'a str,
    pub text: &'a str,
    pub source: &'a str,
    pub evidence: &'a [String],
    pub follow_up_at: Option<DateTime<Utc>>,
}

/// A stored entry; its short id is `R<id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: i64,
    pub project_id: String,
    pub kind: Kind,
    pub text: String,
    pub source: Source,
    pub evidence: Vec<String>,
    pub evidence_key: Option<String>,
    pub observed_at: DateTime<Utc>,
    pub follow_up_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    pub close_reason: Option<CloseReason>,
    pub superseded_by: Option<i64>,
}

/// Records a new open entry observed at `now` and returns its id.
pub async fn add(
    pool: &SqlitePool,
    entry: &NewEntry<'_>,
    origin: Origin,
    now: DateTime<Utc>,
) -> Result<i64, SupervisorError> {
    let valid = validate(entry, origin)?;
    let mut tx = pool.begin_write().await?;
    let id = insert(&mut tx, entry.project_id, &valid, now).await?;
    tx.commit().await?;
    Ok(id)
}

/// Closes the open entry `id` of `project_id` as done or declined.
pub async fn close(
    pool: &SqlitePool,
    project_id: &str,
    id: i64,
    reason: CloseReason,
    now: DateTime<Utc>,
) -> Result<(), SupervisorError> {
    if reason == CloseReason::Superseded {
        return Err(SupervisorError::Invalid(format!(
            "R{id} is superseded only by a replacement entry"
        )));
    }
    let mut tx = pool.begin_write().await?;
    require_open(&mut tx, project_id, id).await?;
    mark_closed(&mut tx, id, reason, None, now).await?;
    tx.commit().await?;
    Ok(())
}

/// Replaces the open entry `old_id` with `replacement` (same project): the replacement is
/// recorded and the old entry is closed as superseded by it. Returns the replacement's id.
pub async fn supersede(
    pool: &SqlitePool,
    old_id: i64,
    replacement: &NewEntry<'_>,
    origin: Origin,
    now: DateTime<Utc>,
) -> Result<i64, SupervisorError> {
    let valid = validate(replacement, origin)?;
    let mut tx = pool.begin_write().await?;
    require_open(&mut tx, replacement.project_id, old_id).await?;
    let id = insert(&mut tx, replacement.project_id, &valid, now).await?;
    mark_closed(&mut tx, old_id, CloseReason::Superseded, Some(id), now).await?;
    tx.commit().await?;
    Ok(id)
}

/// The open entries of `project_id`, newest first, at most [`MAX_LISTED`].
pub async fn open_entries(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<Vec<Entry>, SupervisorError> {
    let rows: Vec<EntryRow> = sqlx::query_as(
        "SELECT id, project_id, kind, text, source, evidence_json, evidence_key,
                observed_at, follow_up_at, closed_at, close_reason, superseded_by
           FROM supervisor_project_record
          WHERE project_id = ? AND closed_at IS NULL
          ORDER BY observed_at DESC, id DESC
          LIMIT ?",
    )
    .bind(project_id)
    .bind(MAX_LISTED as i64)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(entry_from).collect()
}

/// The entries of `project_id` closed in the `days` before `now`, most recently closed first,
/// at most [`MAX_LISTED`].
pub async fn recently_closed(
    pool: &SqlitePool,
    project_id: &str,
    days: i64,
    now: DateTime<Utc>,
) -> Result<Vec<Entry>, SupervisorError> {
    let rows: Vec<EntryRow> = sqlx::query_as(
        "SELECT id, project_id, kind, text, source, evidence_json, evidence_key,
                observed_at, follow_up_at, closed_at, close_reason, superseded_by
           FROM supervisor_project_record
          WHERE project_id = ? AND closed_at >= ?
          ORDER BY closed_at DESC, id DESC
          LIMIT ?",
    )
    .bind(project_id)
    .bind(stamp(now - Duration::days(days)))
    .bind(MAX_LISTED as i64)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(entry_from).collect()
}

/// The record block of a wake message: [`BLOCK_HEADER`], then one line per open entry,
/// `R<id> [kind|source|YYYY-MM-DD] text (evidence)`, newest first.
pub async fn render_block(pool: &SqlitePool, project_id: &str) -> Result<String, SupervisorError> {
    let mut block = String::from(BLOCK_HEADER);
    for entry in open_entries(pool, project_id).await? {
        block.push('\n');
        block.push_str(&format!(
            "R{} [{}|{}|{}] {}",
            entry.id,
            entry.kind.as_str(),
            entry.source.as_str(),
            entry.observed_at.format("%Y-%m-%d"),
            one_line(&entry.text)
        ));
        if !entry.evidence.is_empty() {
            block.push_str(&format!(" ({})", entry.evidence.join(", ")));
        }
    }
    Ok(block)
}

/// Whether a finding was already closed in the [`CLOSED_LIKE_DAYS`] before `now`: a closed entry
/// of the same kind has the same evidence key (from [`evidence_key`]), however reworded, or the
/// same text after [`normalize_text`].
pub async fn is_closed_like(
    pool: &SqlitePool,
    project_id: &str,
    kind: Kind,
    text: &str,
    evidence_key: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool, SupervisorError> {
    let closed: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT text, evidence_key FROM supervisor_project_record
          WHERE project_id = ? AND kind = ? AND closed_at >= ?",
    )
    .bind(project_id)
    .bind(kind.as_str())
    .bind(stamp(now - Duration::days(CLOSED_LIKE_DAYS)))
    .fetch_all(pool)
    .await?;
    let text = normalize_text(text);
    Ok(closed.iter().any(|(closed_text, closed_key)| {
        (evidence_key.is_some() && closed_key.as_deref() == evidence_key)
            || normalize_text(closed_text) == text
    }))
}

/// The comparable form of an evidence ref, or `None` for a ref of no known shape:
/// `session:<host>/<id>`, `goal:<id>`, `pr:<repo>#<n>`, `branch:<project>/<name>`. Prefixes,
/// hosts, goal ids and PR repositories compare case-insensitively; a PR number compares as a
/// number; session ids, projects and branch names keep their case.
pub fn evidence_key(raw: &str) -> Option<String> {
    let (prefix, rest) = raw.trim().split_once(':')?;
    let rest = rest.trim();
    let key = match prefix.trim().to_ascii_lowercase().as_str() {
        "session" => {
            let (host, id) = parts(rest.split_once('/')?)?;
            format!("session:{}/{id}", host.to_ascii_lowercase())
        }
        "goal" if !rest.is_empty() => format!("goal:{}", rest.to_ascii_lowercase()),
        "pr" => {
            let (repo, number) = parts(rest.rsplit_once('#')?)?;
            let number: u64 = number.parse().ok()?;
            format!("pr:{}#{number}", repo.to_ascii_lowercase())
        }
        "branch" => {
            let (project, name) = parts(rest.split_once('/')?)?;
            format!("branch:{project}/{name}")
        }
        _ => return None,
    };
    Some(key)
}

/// Text compared for sameness: lowercase words, punctuation and spacing ignored.
pub fn normalize_text(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn parts<'a>((left, right): (&'a str, &'a str)) -> Option<(&'a str, &'a str)> {
    let (left, right) = (left.trim(), right.trim());
    (!left.is_empty() && !right.is_empty()).then_some((left, right))
}

struct Valid {
    kind: Kind,
    source: Source,
    text: String,
    evidence: Vec<String>,
    evidence_key: Option<String>,
    follow_up_at: Option<DateTime<Utc>>,
}

fn validate(entry: &NewEntry<'_>, origin: Origin) -> Result<Valid, SupervisorError> {
    let kind = Kind::parse(entry.kind)?;
    let source = Source::parse(entry.source)?;
    if source == Source::Owner && origin != Origin::OwnerAuthored {
        return Err(SupervisorError::Invalid(
            "an owner entry needs the owner's own message".to_string(),
        ));
    }
    let text = entry.text.trim();
    if text.is_empty() {
        return Err(SupervisorError::Invalid(
            "record text is required".to_string(),
        ));
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(SupervisorError::Invalid(format!(
            "record text exceeds {MAX_TEXT_CHARS} characters"
        )));
    }
    if text.chars().any(|c| c.is_control() && c != '\n') {
        return Err(SupervisorError::Invalid(
            "record text has control characters".to_string(),
        ));
    }
    if entry.evidence.len() > MAX_EVIDENCE_REFS {
        return Err(SupervisorError::Invalid(format!(
            "a record entry carries at most {MAX_EVIDENCE_REFS} evidence refs"
        )));
    }
    let mut evidence = Vec::with_capacity(entry.evidence.len());
    for raw in entry.evidence {
        let reference = raw.trim();
        if reference.is_empty()
            || reference.chars().count() > MAX_EVIDENCE_REF_CHARS
            || reference.chars().any(char::is_control)
        {
            return Err(SupervisorError::Invalid(format!(
                "evidence ref {raw:?} is empty, too long or has control characters"
            )));
        }
        evidence.push(reference.to_string());
    }
    let key = evidence.first().and_then(|first| evidence_key(first));
    Ok(Valid {
        kind,
        source,
        text: text.to_string(),
        evidence,
        evidence_key: key,
        follow_up_at: entry.follow_up_at,
    })
}

async fn insert(
    conn: &mut SqliteConnection,
    project_id: &str,
    valid: &Valid,
    now: DateTime<Utc>,
) -> Result<i64, SupervisorError> {
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_projects
                        WHERE project_id = ?)",
    )
    .bind(project_id)
    .fetch_one(&mut *conn)
    .await?;
    if !known {
        return Err(SupervisorError::NotFound {
            kind: "project",
            id: project_id.to_string(),
        });
    }
    let at = stamp(now);
    let id = sqlx::query(
        "INSERT INTO supervisor_project_record(project_id, kind, text, source, evidence_json,
             evidence_key, observed_at, follow_up_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(project_id)
    .bind(valid.kind.as_str())
    .bind(valid.text.as_str())
    .bind(valid.source.as_str())
    .bind(serde_json::Value::from(valid.evidence.clone()).to_string())
    .bind(valid.evidence_key.as_deref())
    .bind(at.as_str())
    .bind(valid.follow_up_at.map(stamp))
    .bind(at.as_str())
    .bind(at.as_str())
    .execute(&mut *conn)
    .await?
    .last_insert_rowid();
    Ok(id)
}

/// Fails unless `id` is an open entry of `project_id`; another project's entry is not found.
async fn require_open(
    conn: &mut SqliteConnection,
    project_id: &str,
    id: i64,
) -> Result<(), SupervisorError> {
    let closed_at: Option<Option<String>> = sqlx::query_scalar(
        "SELECT closed_at FROM supervisor_project_record
          WHERE id = ? AND project_id = ?",
    )
    .bind(id)
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await?;
    match closed_at {
        None => Err(SupervisorError::NotFound {
            kind: "record entry",
            id: format!("R{id}"),
        }),
        Some(Some(_)) => Err(SupervisorError::Invalid(format!("R{id} is already closed"))),
        Some(None) => Ok(()),
    }
}

async fn mark_closed(
    conn: &mut SqliteConnection,
    id: i64,
    reason: CloseReason,
    superseded_by: Option<i64>,
    now: DateTime<Utc>,
) -> Result<(), SupervisorError> {
    let at = stamp(now);
    sqlx::query(
        "UPDATE supervisor_project_record
            SET closed_at = ?, close_reason = ?, superseded_by = ?, updated_at = ?
          WHERE id = ? AND closed_at IS NULL",
    )
    .bind(at.as_str())
    .bind(reason.as_str())
    .bind(superseded_by)
    .bind(at.as_str())
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

type EntryRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

fn entry_from(row: EntryRow) -> Result<Entry, SupervisorError> {
    let (
        id,
        project_id,
        kind,
        text,
        source,
        evidence_json,
        evidence_key,
        observed_at,
        follow_up_at,
        closed_at,
        close_reason,
        superseded_by,
    ) = row;
    let evidence: Vec<String> = serde_json::from_str(&evidence_json)
        .map_err(|error| SupervisorError::Invalid(format!("R{id} evidence: {error}")))?;
    Ok(Entry {
        id,
        project_id,
        kind: Kind::parse(&kind)?,
        text,
        source: Source::parse(&source)?,
        evidence,
        evidence_key,
        observed_at: parse_stamp(id, &observed_at)?,
        follow_up_at: follow_up_at.map(|at| parse_stamp(id, &at)).transpose()?,
        closed_at: closed_at.map(|at| parse_stamp(id, &at)).transpose()?,
        close_reason: close_reason
            .as_deref()
            .map(CloseReason::parse)
            .transpose()?,
        superseded_by,
    })
}

/// One fixed timestamp form, so stored times order and compare as text.
fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_stamp(id: i64, value: &str) -> Result<DateTime<Utc>, SupervisorError> {
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|error| SupervisorError::Invalid(format!("R{id} time {value:?}: {error}")))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::supervisor::{create_project, ensure_identity};

    struct Fixture {
        pool: SqlitePool,
        x: String,
        y: String,
    }

    impl Fixture {
        async fn add(&self, new: NewEntry<'_>, at: DateTime<Utc>) -> i64 {
            add(&self.pool, &new, Origin::Hub, at).await.unwrap()
        }
    }

    async fn fixture() -> Fixture {
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, "desktop:owner").await.unwrap();
        let sid = identity.supervisor_id;
        let x = create_project(&pool, &sid, "x", "github.com/example/x")
            .await
            .unwrap();
        let y = create_project(&pool, &sid, "y", "github.com/example/y")
            .await
            .unwrap();
        Fixture {
            pool,
            x: x.project_id,
            y: y.project_id,
        }
    }

    fn day(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, 9, 0, 0).unwrap()
    }

    fn entry<'a>(
        project_id: &'a str,
        kind: &'a str,
        text: &'a str,
        evidence: &'a [String],
    ) -> NewEntry<'a> {
        NewEntry {
            project_id,
            kind,
            text,
            source: "observed",
            evidence,
            follow_up_at: None,
        }
    }

    async fn rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_project_record")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn closed_like(f: &Fixture, kind: Kind, text: &str, key: Option<&str>) -> bool {
        is_closed_like(&f.pool, &f.x, kind, text, key, day(3))
            .await
            .unwrap()
    }

    fn unknown_kind(error: SupervisorError) -> &'static str {
        match error {
            SupervisorError::Unknown { kind, .. } => kind,
            other => panic!("expected an unknown value, got {other:?}"),
        }
    }

    fn not_found(error: SupervisorError) -> &'static str {
        match error {
            SupervisorError::NotFound { kind, .. } => kind,
            other => panic!("expected not found, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_closed_entry_leaves_the_open_block() {
        let f = fixture().await;
        let pr = vec!["pr:ex/x#12".to_string()];
        let done = f
            .add(entry(&f.x, "goal", "Ship the record", &[]), day(1))
            .await;
        let open = f
            .add(entry(&f.x, "risk", "CI on\nPR 12  red", &pr), day(2))
            .await;
        close(&f.pool, &f.x, done, CloseReason::Done, day(3))
            .await
            .unwrap();

        let block = render_block(&f.pool, &f.x).await.unwrap();
        let line = format!("R{open} [risk|observed|2026-12-02] CI on PR 12 red (pr:ex/x#12)");
        assert_eq!(block, format!("{BLOCK_HEADER}\n{line}"));
        assert!(!block.contains(&format!("R{done} ")));
        let closed = recently_closed(&f.pool, &f.x, 7, day(3)).await.unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, done);
        assert_eq!(closed[0].close_reason, Some(CloseReason::Done));
        assert_eq!(render_block(&f.pool, &f.y).await.unwrap(), BLOCK_HEADER);
    }

    #[tokio::test]
    async fn an_unknown_kind_writes_nothing() {
        let f = fixture().await;
        let chore = entry(&f.x, "chore", "Tidy up", &[]);
        let error = add(&f.pool, &chore, Origin::Hub, day(1)).await.unwrap_err();
        assert_eq!(unknown_kind(error), "record kind");
        assert_eq!(rows(&f.pool).await, 0);
    }

    #[tokio::test]
    async fn an_unknown_source_or_an_unproven_owner_writes_nothing() {
        let f = fixture().await;
        let guessed = NewEntry {
            source: "guessed",
            ..entry(&f.x, "note", "A note", &[])
        };
        let error = add(&f.pool, &guessed, Origin::Hub, day(1))
            .await
            .unwrap_err();
        assert_eq!(unknown_kind(error), "record source");

        let owner = NewEntry {
            source: "owner",
            ..entry(&f.x, "decision", "Keep the old API", &[])
        };
        let error = add(&f.pool, &owner, Origin::Hub, day(1)).await.unwrap_err();
        assert!(matches!(error, SupervisorError::Invalid(_)), "{error:?}");
        assert_eq!(rows(&f.pool).await, 0);

        let id = add(&f.pool, &owner, Origin::OwnerAuthored, day(1))
            .await
            .unwrap();
        let open = open_entries(&f.pool, &f.x).await.unwrap();
        assert_eq!((open[0].id, open[0].source), (id, Source::Owner));
    }

    #[tokio::test]
    async fn invalid_text_evidence_or_project_writes_nothing() {
        let f = fixture().await;
        let long = "a".repeat(MAX_TEXT_CHARS + 1);
        let many: Vec<String> = (0..=MAX_EVIDENCE_REFS)
            .map(|n| format!("goal:{n}"))
            .collect();
        let blank = vec!["  ".to_string()];
        for bad in [
            entry(&f.x, "note", "   ", &[]),
            entry(&f.x, "note", &long, &[]),
            entry(&f.x, "note", "bell\u{7}", &[]),
            entry(&f.x, "note", "fine", &many),
            entry(&f.x, "note", "fine", &blank),
        ] {
            let error = add(&f.pool, &bad, Origin::Hub, day(1)).await.unwrap_err();
            assert!(matches!(error, SupervisorError::Invalid(_)), "{error:?}");
        }
        let stray = entry("no-such-project", "note", "fine", &[]);
        let error = add(&f.pool, &stray, Origin::Hub, day(1)).await.unwrap_err();
        assert_eq!(not_found(error), "project");
        assert_eq!(rows(&f.pool).await, 0);
    }

    #[tokio::test]
    async fn supersede_closes_the_old_entry_and_links_the_replacement() {
        let f = fixture().await;
        let old = f
            .add(entry(&f.x, "decision", "Use plan A", &[]), day(1))
            .await;
        let plan_b = entry(&f.x, "decision", "Use plan B", &[]);
        let new = supersede(&f.pool, old, &plan_b, Origin::Hub, day(2))
            .await
            .unwrap();

        let open = open_entries(&f.pool, &f.x).await.unwrap();
        assert_eq!(open.iter().map(|e| e.id).collect::<Vec<_>>(), [new]);
        let closed = recently_closed(&f.pool, &f.x, 7, day(2)).await.unwrap();
        assert_eq!(closed[0].id, old);
        assert_eq!(closed[0].text, "Use plan A");
        assert_eq!(closed[0].close_reason, Some(CloseReason::Superseded));
        assert_eq!(closed[0].superseded_by, Some(new));
        assert_eq!(closed[0].closed_at, Some(day(2)));

        let before = rows(&f.pool).await;
        let plan_c = entry(&f.x, "decision", "Use plan C", &[]);
        let again = supersede(&f.pool, old, &plan_c, Origin::Hub, day(3))
            .await
            .unwrap_err();
        assert!(matches!(again, SupervisorError::Invalid(_)), "{again:?}");
        let elsewhere = entry(&f.y, "decision", "Use plan C", &[]);
        let error = supersede(&f.pool, new, &elsewhere, Origin::Hub, day(3))
            .await
            .unwrap_err();
        assert_eq!(not_found(error), "record entry");
        assert_eq!(rows(&f.pool).await, before);
    }

    #[tokio::test]
    async fn closing_twice_another_projects_entry_or_as_superseded_is_refused() {
        let f = fixture().await;
        let id = f
            .add(entry(&f.x, "blocker", "Waiting on keys", &[]), day(1))
            .await;
        let error = close(&f.pool, &f.y, id, CloseReason::Done, day(2))
            .await
            .unwrap_err();
        assert_eq!(not_found(error), "record entry");
        let error = close(&f.pool, &f.x, id, CloseReason::Superseded, day(2))
            .await
            .unwrap_err();
        assert!(matches!(error, SupervisorError::Invalid(_)), "{error:?}");
        assert_eq!(open_entries(&f.pool, &f.x).await.unwrap().len(), 1);

        close(&f.pool, &f.x, id, CloseReason::Declined, day(2))
            .await
            .unwrap();
        let error = close(&f.pool, &f.x, id, CloseReason::Done, day(3))
            .await
            .unwrap_err();
        assert!(matches!(error, SupervisorError::Invalid(_)), "{error:?}");
        let closed = recently_closed(&f.pool, &f.x, 7, day(3)).await.unwrap();
        assert_eq!(closed[0].close_reason, Some(CloseReason::Declined));
        assert_eq!(closed[0].closed_at, Some(day(2)));
    }

    #[tokio::test]
    async fn open_entries_are_newest_first_and_capped() {
        let f = fixture().await;
        let total = MAX_LISTED + 5;
        let mut ids = Vec::new();
        for n in 0..total {
            let text = format!("note {n}");
            let at = day(1) + Duration::minutes(n as i64);
            ids.push(f.add(entry(&f.x, "note", &text, &[]), at).await);
        }
        f.add(entry(&f.y, "note", "elsewhere", &[]), day(9)).await;

        let open = open_entries(&f.pool, &f.x).await.unwrap();
        let newest: Vec<i64> = ids.iter().rev().take(MAX_LISTED).copied().collect();
        assert_eq!(open.iter().map(|e| e.id).collect::<Vec<_>>(), newest);
        assert_eq!(open[0].text, format!("note {}", total - 1));
    }

    #[tokio::test]
    async fn a_reworded_finding_on_the_same_evidence_counts_as_closed() {
        let f = fixture().await;
        let refs = vec!["PR:Example/X#0012".to_string(), "goal:abc".to_string()];
        let id = f
            .add(entry(&f.x, "blocker", "PR 12 fails CI.", &refs), day(1))
            .await;
        let open = open_entries(&f.pool, &f.x).await.unwrap();
        assert_eq!(open[0].evidence_key.as_deref(), Some("pr:example/x#12"));
        close(&f.pool, &f.x, id, CloseReason::Done, day(2))
            .await
            .unwrap();

        let pr12 = evidence_key("pr:example/x#12");
        let key = pr12.as_deref();
        let same_ref = closed_like(&f, Kind::Blocker, "Checks on #12 still fail", key).await;
        let same_text = closed_like(&f, Kind::Blocker, "pr 12 FAILS ci", None).await;
        let other_kind = closed_like(&f, Kind::Risk, "Checks on #12 still fail", key).await;
        let other = closed_like(&f, Kind::Blocker, "Another problem", Some("pr:ex/x#13")).await;
        let unrelated = closed_like(&f, Kind::Blocker, "Another problem", None).await;
        assert!(same_ref && same_text);
        assert!(!other_kind && !other && !unrelated);
        let elsewhere = is_closed_like(&f.pool, &f.y, Kind::Blocker, "x", key, day(3)).await;
        assert!(!elsewhere.unwrap());
    }

    #[tokio::test]
    async fn a_closed_entry_stops_counting_after_thirty_days() {
        let f = fixture().await;
        let goal = vec!["goal:G1".to_string()];
        let id = f
            .add(entry(&f.x, "risk", "Disk is filling", &goal), day(1))
            .await;
        close(&f.pool, &f.x, id, CloseReason::Done, day(2))
            .await
            .unwrap();
        let g1 = evidence_key("goal:g1");
        let key = g1.as_deref();

        let last = day(2) + Duration::days(CLOSED_LIKE_DAYS);
        let in_window = is_closed_like(&f.pool, &f.x, Kind::Risk, "x", key, last).await;
        let after = last + Duration::minutes(1);
        let expired = is_closed_like(&f.pool, &f.x, Kind::Risk, "x", key, after).await;
        assert!(in_window.unwrap());
        assert!(!expired.unwrap());

        let week = day(2) + Duration::days(7);
        let kept = recently_closed(&f.pool, &f.x, 7, week).await.unwrap();
        assert_eq!(kept.len(), 1);
        let later = week + Duration::days(1);
        let dropped = recently_closed(&f.pool, &f.x, 7, later).await.unwrap();
        assert!(dropped.is_empty());
    }

    fn key(raw: &str) -> String {
        evidence_key(raw).unwrap_or_default()
    }

    #[test]
    fn evidence_keys_normalize_the_known_shapes_only() {
        assert_eq!(key(" Session: Host-A / s1 "), "session:host-a/s1");
        assert_eq!(key("goal:ABC-1"), "goal:abc-1");
        assert_eq!(key("pr:Org/Repo#007"), "pr:org/repo#7");
        assert_eq!(key("branch:x/Feature/One"), "branch:x/Feature/One");
        for raw in ["", "goal:", "pr:a/b", "pr:a/b#x", "session:h", "url:x"] {
            assert!(evidence_key(raw).is_none(), "{raw}");
        }
        assert_eq!(normalize_text(" PR #12: fails! "), "pr 12 fails");
    }
}
