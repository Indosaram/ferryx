//! Every state an earlier build left work in, as rows of a database at migration 0979, with what
//! the work-core conversion has to make of each. The cases are those of the design's
//! `migration-check.ts`; the store's test converts the same rows and drives them to an end.

#![allow(dead_code)]

use std::path::Path;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Row, SqliteConnection, SqlitePool};
use uuid::Uuid;

/// The newest migration of the build before the conversion.
pub const BEFORE: i64 = 979;

const AT: &str = "2026-12-31T00:00:00.000Z";
const LATER: &str = "2026-12-31T00:01:00.000Z";
pub const SUPERVISOR: &str = "00000000-0000-4000-8000-0000000000aa";

#[derive(Default, Clone)]
pub struct Case {
    pub name: String,
    pub state: &'static str,
    pub detail: Option<&'static str>,
    pub from: Option<&'static str>,
    pub held: Option<&'static str>,
    /// `(state, goal revision)`, oldest first.
    pub dispatches: Vec<(&'static str, i64)>,
    /// `request_revision` and `attempt_revision` after the conversion.
    pub rev: Option<(i64, i64)>,
    pub observed: bool,
    pub window: bool,
    pub part: bool,
    pub generation: Option<i64>,
    pub resolved: bool,
    pub wait: Option<&'static str>,
    pub waits: usize,
    pub wake: Option<&'static str>,
    pub child: Option<&'static str>,
    pub lane_paused: Option<&'static str>,
    /// A session named on the binding of a goal that was not handed over, and whether admission
    /// wrote it (the owner chose the pane) or something later did.
    pub binding: Option<bool>,
    /// A pane launched for the claimed attempt: bound after the claim, named by no receipt.
    pub launched: bool,
    /// A run row `row-<goal>` in this state; a started attempt names it.
    pub run_row: Option<&'static str>,
    pub phase: &'static str,
    pub blocks: Vec<&'static str>,
    pub run: Option<&'static str>,
}

fn case(name: &str, state: &'static str, phase: &'static str, blocks: &[&'static str]) -> Case {
    Case {
        name: name.to_owned(),
        state,
        phase,
        blocks: blocks.to_vec(),
        ..Case::default()
    }
}

macro_rules! case {
    ($name:expr, $state:expr, $phase:expr, $blocks:expr $(, $field:ident: $value:expr)*) => {{
        #[allow(unused_mut)]
        let mut built = case($name, $state, $phase, &$blocks);
        $(built.$field = $value;)*
        built
    }};
}

/// The situations named one by one.
pub fn named() -> Vec<Case> {
    let one = |state| vec![(state, 3)];
    let lost = Some("PTY_RUN_LOST: x");
    let paused = Some("OWNER_PAUSED");
    vec![
        case!("ready", "ready", "queued", [], dispatches: one("ready")),
        case!("ready no intent", "ready", "queued", ["owner_decision"], run: Some("awaiting_owner")),
        case!("dispatching", "dispatching", "sending", [], dispatches: one("claimed")),
        case!("running", "running", "running", [], dispatches: one("started")),
        case!("running asks", "running", "running", ["worker_question"], detail: Some("RUN_NEEDS_ANSWER: q1: which?"), dispatches: one("started"), run: Some("awaiting_owner")),
        case!("run ended, receipt lost", "running", "running", [], dispatches: one("started")),
        case!("verifying", "verifying", "checking", [], dispatches: one("settled")),
        case!("verifying, lane paused", "verifying", "checking", ["owner_pause"], dispatches: one("settled"), lane_paused: Some("owner"), run: Some("paused")),
        case!("waiting children", "waiting_children", "checking", ["child_goal"], dispatches: one("settled"), wait: Some("child_goal")),
        case!("waiting children, next step ready", "waiting_children", "queued", ["child_goal"], dispatches: one("ready"), wait: Some("child_goal")),
        case!("waiting event", "waiting_event", "checking", ["external_event"], dispatches: one("settled"), wait: Some("external_event")),
        case!("waiting, wait row gone", "waiting_children", "checking", [], dispatches: one("settled"), run: Some("verifying")),
        case!("asked before send", "awaiting_owner", "queued", ["owner_decision"], detail: Some("OWNER_APPROVAL: x"), dispatches: one("superseded")),
        case!("asked after run", "awaiting_owner", "checking", ["owner_decision"], detail: Some("OWNER_CONFIRMS: x"), dispatches: one("settled")),
        case!("turn limit", "awaiting_owner", "checking", ["limit_reached"], detail: Some("TURN_LIMIT: 20"), dispatches: one("settled")),
        case!("grant", "awaiting_owner", "queued", ["grant_missing"], detail: Some("GRANT_REVOKED: push"), dispatches: one("superseded")),
        case!("owner pause of ready", "paused", "queued", ["owner_pause"], from: Some("ready"), detail: paused, dispatches: one("superseded")),
        case!("owner pause of running", "paused", "running", ["owner_pause"], from: Some("running"), dispatches: one("started")),
        case!("pause over a question", "paused", "checking", ["owner_decision", "owner_pause"], from: Some("awaiting_owner"), dispatches: one("settled")),
        case!("ceiling", "paused", "running", ["ceiling_pause"], from: Some("running"), dispatches: one("started"), lane_paused: Some("oversight:ceiling")),
        case!("ceiling while running", "running", "running", ["ceiling_pause"], dispatches: one("started"), lane_paused: Some("oversight:ceiling"), run: Some("paused")),
        case!("pause over turn limit", "paused", "checking", ["limit_reached", "owner_pause"], from: Some("awaiting_owner"), held: Some("TURN_LIMIT: 20 of 20"), detail: paused, dispatches: one("settled")),
        case!("pause over revoked grant", "paused", "queued", ["grant_missing", "owner_pause"], from: Some("awaiting_owner"), held: Some("GRANT_REVOKED: push"), detail: paused, dispatches: one("superseded")),
        case!("pause over lost host", "paused", "running", ["host_unreachable", "owner_pause"], from: Some("degraded"), held: Some("PAIRED_HOST_UNREACHABLE: h"), detail: paused, dispatches: one("started")),
        case!("host not mapped", "paused", "queued", ["owner_decision"], from: Some("ready"), held: Some("REMOTE_HOST_UNMAPPED"), detail: Some("REMOTE_HOST_UNMAPPED"), dispatches: one("released"), run: Some("awaiting_owner")),
        case!("stale fence", "paused", "queued", [], from: Some("ready"), held: Some("STALE_SUPERVISOR_FENCE"), detail: Some("STALE_SUPERVISOR_FENCE: x"), dispatches: one("released"), run: Some("ready")),
        case!("run failed", "awaiting_owner", "queued", ["run_failed"], detail: Some("RUN_FAILED: x"), dispatches: one("released")),
        case!("launch failed", "degraded", "queued", ["run_failed"], detail: Some("LAUNCH_FAILED: x"), dispatches: one("released"), run: Some("awaiting_owner")),
        case!("paired run unobserved", "degraded", "running", ["unknown_send"], detail: Some("PAIRED_SETTLE_UNOBSERVED: h"), dispatches: one("started"), run: Some("delivery_uncertain")),
        case!("run lost", "degraded", "running", ["unknown_send"], detail: lost, dispatches: one("started"), run: Some("delivery_uncertain")),
        case!("paused lost run", "paused", "running", ["owner_pause", "unknown_send"], from: Some("degraded"), held: lost, detail: paused, dispatches: one("started")),
        case!("same child twice", "waiting_children", "checking", ["child_goal"], dispatches: one("settled"), wait: Some("child_goal"), waits: 2),
        case!("same event twice", "waiting_event", "checking", ["external_event"], dispatches: one("settled"), wait: Some("external_event"), waits: 2),
        case!("running, waits for a child later", "running", "running", [], dispatches: one("started"), wait: Some("child_goal")),
        case!("paused wait, child cancelled", "paused", "checking", ["owner_decision", "owner_pause"], from: Some("waiting_children"), detail: paused, dispatches: one("settled"), wait: Some("child_goal"), child: Some("cancelled")),
        case!("failure recorded, not acted on", "waiting_children", "checking", ["owner_decision"], dispatches: one("settled"), wake: Some("dependency_failed"), run: Some("awaiting_owner")),
        case!("child already finished", "waiting_children", "checking", [], dispatches: one("settled"), wait: Some("child_goal"), child: Some("completed"), run: Some("verifying")),
        case!("child already cancelled", "waiting_children", "checking", ["owner_decision"], dispatches: one("settled"), wait: Some("child_goal"), child: Some("cancelled"), run: Some("awaiting_owner")),
        case!("setup missing", "degraded", "queued", ["setup_missing"], detail: Some("LAUNCH_FAILED_CONFIG: x"), dispatches: one("released")),
        case!("host gone while running", "degraded", "running", ["host_unreachable"], detail: Some("PAIRED_HOST_UNREACHABLE: h"), dispatches: one("started")),
        case!("uncertain", "delivery_uncertain", "sending", ["unknown_send"], dispatches: one("uncertain")),
        case!("pause over uncertain", "paused", "sending", ["owner_pause", "unknown_send"], from: Some("delivery_uncertain"), dispatches: one("uncertain")),
        case!("correction waits beside a live run", "running", "running", [], dispatches: vec![("started", 2), ("ready", 3)], rev: Some((3, 2))),
        case!("paused live run, no correction", "paused", "running", ["owner_pause"], from: Some("running"), detail: paused, dispatches: vec![("started", 2)], rev: Some((2, 2))),
        case!("paused live run with a correction", "paused", "running", ["owner_pause"], from: Some("running"), detail: paused, dispatches: vec![("started", 1), ("superseded", 2)], rev: Some((2, 1))),
        case!("corrected while verifying", "verifying", "queued", [], dispatches: vec![("settled", 2), ("ready", 3)], run: Some("ready"), rev: Some((3, 2))),
        case!("paused correction after a check", "paused", "queued", ["owner_pause"], from: Some("verifying"), detail: paused, dispatches: vec![("settled", 1), ("superseded", 2)], rev: Some((2, 1))),
        case!("old workspace failure", "degraded", "queued", ["setup_missing"], detail: Some("LAUNCH_FAILED: FERRYX_HUB_WORKSPACE is required before the hub can launch a pane"), dispatches: one("released")),
        case!("handed-over session", "running", "running", [], dispatches: one("superseded"), observed: true),
        case!("handed-over session, paused", "paused", "running", ["owner_pause"], from: Some("running"), detail: paused, dispatches: one("superseded"), observed: true),
        case!("handed-over session, claimed done", "running", "checking", ["objection_window"], dispatches: one("superseded"), observed: true, window: true, run: Some("verifying")),
        case!("handed-over session lost", "degraded", "checking", ["owner_decision"], detail: lost, dispatches: one("superseded"), observed: true, run: Some("awaiting_owner")),
        case!("handed-over session, correction waits", "running", "running", [], dispatches: vec![("superseded", 1), ("ready", 2)], observed: true, rev: Some((2, 1))),
        case!("handed-over session, paused with a correction", "paused", "running", ["owner_pause"], from: Some("running"), detail: paused, dispatches: vec![("superseded", 1), ("superseded", 2)], observed: true, rev: Some((2, 1))),
        case!("handed-over session, claimed done with a correction", "running", "queued", [], dispatches: vec![("superseded", 1), ("ready", 2)], observed: true, window: true, run: Some("ready")),
        case!("handed-over session lost with a correction", "degraded", "queued", ["run_failed"], detail: lost, dispatches: vec![("superseded", 1), ("ready", 2)], observed: true, run: Some("awaiting_owner")),
        case!("check passed, window open", "verifying", "checking", ["objection_window"], dispatches: one("settled"), window: true, wake: Some("deadline")),
        case!("turn settled, not checked yet", "verifying", "checking", [], dispatches: one("settled"), wake: Some("turn_settled")),
        case!("held plan parent or part", "awaiting_owner", "queued", ["child_goal", "owner_decision"], detail: Some("SCOPE_NEEDS_OWNER"), dispatches: one("superseded"), wait: Some("child_goal"), part: true),
        case!("completed", "completed", "done", [], dispatches: one("settled")),
        case!("cancelled", "cancelled", "cancelled", []),
    ]
}

/// Every held goal against what the earlier build's owner release does with it: lifting the
/// owner's holds after the conversion leads to the same next step as before it.
pub fn held() -> Vec<Case> {
    const LATEST: [&str; 11] = [
        "none",
        "ready",
        "superseded",
        "released",
        "claimed",
        "accepted",
        "started",
        "settled",
        "uncertain",
        "resolved",
        "old started",
    ];
    let mut cases = Vec::new();
    for under in [
        "awaiting_owner",
        "ready",
        "dispatching",
        "running",
        "waiting_children",
        "waiting_event",
        "verifying",
    ] {
        for latest in LATEST {
            for before in [false, true] {
                for wait in [None, Some("child_goal"), Some("external_event")] {
                    for part in [false, true] {
                        // The same as "settled".
                        if latest == "none" && before {
                            continue;
                        }
                        cases.push(held_case(under, latest, before, wait, part));
                    }
                }
            }
        }
    }
    cases
}

fn held_case(
    under: &'static str,
    latest: &'static str,
    before: bool,
    wait: Option<&'static str>,
    part: bool,
) -> Case {
    let mut blocks = Vec::new();
    let phase = match latest {
        "started" => "running",
        "uncertain" => {
            blocks.push("unknown_send");
            "sending"
        }
        "claimed" | "accepted" => "sending",
        "ready" | "superseded" | "released" => {
            // Stricter than the earlier build only for a paused wait.
            blocks.extend(wait.filter(|_| part || under.starts_with("waiting")));
            "queued"
        }
        _ if wait.is_some() => {
            blocks.extend(wait);
            "checking"
        }
        "settled" => "checking",
        _ => {
            blocks.push("owner_decision");
            "queued"
        }
    };
    let direct = under == "awaiting_owner";
    // One decision is asked for, also of a goal that has nothing to send.
    if direct && !blocks.contains(&"owner_decision") {
        blocks.push("owner_decision");
    }
    blocks.push("owner_pause");
    blocks.sort_unstable();
    let state = match latest {
        "resolved" => "uncertain",
        "old started" => "started",
        other => other,
    };
    let mut dispatches = Vec::new();
    if before {
        dispatches.push(("settled", 2));
    }
    if latest != "none" {
        dispatches.push((state, 3));
    }
    let after = if before { "after a run" } else { "first" };
    let scope = if part { "part" } else { "single" };
    Case {
        name: format!(
            "held {under}/{latest}/{after}/{}/{scope}",
            wait.unwrap_or("no wait")
        ),
        state: "paused",
        from: Some(under),
        held: direct.then_some("OWNER_APPROVAL_REQUIRED: x"),
        detail: Some("OWNER_PAUSED"),
        dispatches,
        resolved: latest == "resolved",
        generation: Some(if latest == "old started" { 2 } else { 1 }),
        wait,
        part,
        phase,
        blocks,
        ..Case::default()
    }
}

/// Situations the design's check does not have: the sessions a binding names and the wake causes
/// no case above carries.
pub fn further() -> Vec<Case> {
    let settled = || vec![("settled", 3)];
    let mut cases = vec![
        case!("a session nothing was sent to", "ready", "queued", [], dispatches: vec![("ready", 3)], binding: Some(false)),
        case!("a pane the owner chose", "ready", "queued", [], dispatches: vec![("ready", 3)], binding: Some(true)),
    ];
    for cause in [
        "dependency_ready",
        "owner_correction",
        "owner_control",
        "report",
    ] {
        cases.push(case!(&format!("wake {cause}"), "verifying", "checking", [], dispatches: settled(), wake: Some(cause)));
    }
    // Where the old hub committed one half of a step and stopped before the other.
    let started = || vec![("started", 3)];
    cases.extend([
        case!("run succeeded, receipt lost", "running", "checking", [], dispatches: started(), run_row: Some("succeeded"), run: Some("verifying")),
        case!("paused, run succeeded, receipt lost", "paused", "checking", ["owner_pause"], from: Some("running"), dispatches: started(), run_row: Some("succeeded")),
        case!("run failed, receipt lost", "running", "queued", [], dispatches: started(), run_row: Some("failed"), run: Some("ready")),
        case!("run stopped, receipt lost", "running", "queued", [], dispatches: started(), run_row: Some("stopped"), run: Some("ready")),
        case!("claimed, pane bound after the claim", "dispatching", "sending", [], dispatches: vec![("claimed", 3)], launched: true),
        case!("unknown send, pane bound after the claim", "delivery_uncertain", "sending", ["unknown_send"], dispatches: vec![("uncertain", 3)], launched: true),
        case!("claimed, run row not yet named", "dispatching", "sending", [], dispatches: vec![("claimed", 3)], run_row: Some("running")),
        case!("paused over a live question", "paused", "running", ["owner_pause", "worker_question"], from: Some("running"), held: Some("RUN_NEEDS_ANSWER: q1: which?"), dispatches: started(), run_row: Some("running")),
    ]);
    cases
}

/// All of them, in the order their goals are numbered.
pub fn all() -> Vec<Case> {
    let mut cases = named();
    cases.extend(held());
    cases.extend(further());
    cases
}

pub fn goal_id(index: usize) -> String {
    Uuid::from_u128((index as u128 + 1) << 96 | 0x4000_8000_0000_0000_0000).to_string()
}

pub fn lane_key(index: usize) -> String {
    format!("case-{index}")
}

/// A database at [`BEFORE`], as the build before the conversion left it.
pub async fn old_database(path: &Path) -> SqlitePool {
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
    )
    .await
    .expect("old database");
    let mut migrator = sqlx::migrate!("../ferryx-hub-core/migrations");
    migrator.migrations.to_mut().retain(|m| m.version <= BEFORE);
    migrator.run(&pool).await.expect("old migrations");
    pool
}

enum V<'a> {
    Null,
    Int(i64),
    Text(&'a str),
}

impl<'a> From<Option<&'a str>> for V<'a> {
    fn from(text: Option<&'a str>) -> Self {
        text.map_or(V::Null, V::Text)
    }
}

/// Inserts a row, filling every other required column with an empty value of its kind.
async fn insert(conn: &mut SqliteConnection, table: &str, given: &[(&str, V<'_>)]) {
    let columns = sqlx::query(&format!("PRAGMA table_info({table})"))
        .fetch_all(&mut *conn)
        .await
        .expect("columns");
    let mut names: Vec<String> = given.iter().map(|(name, _)| (*name).to_owned()).collect();
    let mut filled = Vec::new();
    for column in columns {
        let name: String = column.get("name");
        let required = column.get::<i64, _>("notnull") != 0
            && column.get::<Option<String>, _>("dflt_value").is_none()
            && column.get::<i64, _>("pk") == 0;
        if required && !names.contains(&name) {
            let kind: String = column.get("type");
            filled.push(if kind == "INTEGER" {
                V::Int(0)
            } else if name.ends_with("_at") {
                V::Text(AT)
            } else if name.ends_with("_json") {
                V::Text("{}")
            } else {
                V::Text("")
            });
            names.push(name);
        }
    }
    let sql = format!(
        "INSERT INTO {table}({}) VALUES({})",
        names.join(","),
        vec!["?"; names.len()].join(",")
    );
    let mut query = sqlx::query(&sql);
    for value in given.iter().map(|(_, value)| value).chain(&filled) {
        query = match value {
            V::Null => query.bind(None::<String>),
            V::Int(number) => query.bind(*number),
            V::Text(text) => query.bind((*text).to_owned()),
        };
    }
    query
        .execute(conn)
        .await
        .unwrap_or_else(|error| panic!("{table}: {error}"));
}

/// Writes the rows of every case, goal `i` for case `i`.
pub async fn fill(pool: &SqlitePool, cases: &[Case]) {
    let mut tx = pool.begin().await.expect("transaction");
    insert(
        &mut tx,
        "supervisor_identity",
        &[
            ("supervisor_id", V::Text(SUPERVISOR)),
            ("owner_principal", V::Text("o")),
        ],
    )
    .await;
    insert(
        &mut tx,
        "supervisor_projects",
        &[
            ("project_id", V::Text(SUPERVISOR)),
            ("supervisor_id", V::Text(SUPERVISOR)),
            ("name", V::Text("p")),
            ("repo_identity", V::Text("r")),
        ],
    )
    .await;
    for (index, case) in cases.iter().enumerate() {
        goal(&mut tx, index, case).await;
    }
    // Links between goals, once every goal is there.
    for (index, case) in cases.iter().enumerate() {
        links(&mut tx, cases, index, case).await;
    }
    tx.commit().await.expect("cases");
}

async fn goal(conn: &mut SqliteConnection, index: usize, case: &Case) {
    let (id, lane) = (goal_id(index), lane_key(index));
    let lane_status = match case.state {
        _ if case.window => "done_claimed",
        "completed" => "verified_done",
        "cancelled" => "failed",
        _ => "working",
    };
    insert(
        conn,
        "lanes",
        &[
            ("key", V::Text(&lane)),
            ("title", V::Text(&case.name)),
            ("lead_session_key", V::Text("s")),
            ("cwd", V::Text("/")),
            ("done_signals", V::Text("[]")),
            ("session_key", V::Text(&lane)),
            (
                "claim_objection_until",
                case.window
                    .then_some("2027-01-01T00:05:00.123456+00:00")
                    .into(),
            ),
            ("status", V::Text(lane_status)),
        ],
    )
    .await;
    insert(conn, "lane_goal", &[("lane_key", V::Text(&lane))]).await;
    insert(
        conn,
        "supervisor_goals",
        &[
            ("goal_id", V::Text(&id)),
            ("supervisor_id", V::Text(SUPERVISOR)),
            ("project_id", V::Text(SUPERVISOR)),
            ("lane_key", V::Text(&lane)),
            ("owner_principal", V::Text("o")),
            ("run_state", V::Text(case.state)),
            ("state_detail", case.detail.into()),
            ("held_from", case.from.into()),
            ("held_detail", case.held.into()),
            ("revision", V::Int(3)),
            ("created_at", V::Text(AT)),
            ("updated_at", V::Text(AT)),
        ],
    )
    .await;
    for (ordinal, (state, revision)) in case.dispatches.iter().enumerate() {
        dispatch(conn, index, ordinal, (state, *revision)).await;
    }
    let sent = case
        .dispatches
        .iter()
        .any(|(state, _)| matches!(*state, "started" | "settled"));
    let session = if case.observed {
        Some("pane")
    } else if case.launched {
        Some("pane-9")
    } else if case.binding.is_some() {
        Some("other-pane")
    } else {
        sent.then_some("ses")
    };
    let updated = if case.binding == Some(false) || case.launched {
        LATER
    } else {
        AT
    };
    insert(
        conn,
        "supervisor_execution_bindings",
        &[
            ("goal_id", V::Text(&id)),
            ("kind", V::Text("pty")),
            ("host_id", V::Text("h")),
            ("generation", V::Int(case.generation.unwrap_or(1))),
            ("provider_session_id", session.into()),
            ("updated_at", V::Text(updated)),
        ],
    )
    .await;
    if let Some(state) = case.run_row {
        let row = format!("row-{index}");
        sqlx::query(
            "UPDATE supervisor_dispatches SET run_id = ? WHERE goal_id = ? AND state = 'started'",
        )
        .bind(&row)
        .bind(&id)
        .execute(&mut *conn)
        .await
        .expect("named run");
        insert(
            conn,
            "supervisor_goal_runs",
            &[
                ("run_id", V::Text(&row)),
                ("goal_id", V::Text(&id)),
                ("attempt", V::Int(1)),
                ("harness_id", V::Text("omo")),
                ("state", V::Text(state)),
            ],
        )
        .await;
    }
    if case.observed {
        let source = format!("handover:h:{index}");
        let body = "0".repeat(64);
        insert(
            conn,
            "supervisor_requests",
            &[
                ("source_adapter", V::Text("desktop")),
                ("source_message_id", V::Text(&source)),
                ("body", V::Text("x")),
                ("body_sha256", V::Text(&body)),
                ("supervisor_id", V::Text(SUPERVISOR)),
                ("goal_id", V::Text(&id)),
                ("owner_principal", V::Text("o")),
                ("admitted_revision", V::Int(1)),
            ],
        )
        .await;
    }
    if let Some(paused_by) = case.lane_paused {
        insert(
            conn,
            "lane_pauses",
            &[
                ("lane_key", V::Text(&lane)),
                ("paused_at", V::Text(AT)),
                ("paused_by", V::Text(paused_by)),
            ],
        )
        .await;
    }
}

async fn dispatch(
    conn: &mut SqliteConnection,
    index: usize,
    ordinal: usize,
    (state, revision): (&str, i64),
) {
    let id = goal_id(index);
    let sent = matches!(state, "started" | "settled");
    let claimed = sent || matches!(state, "claimed" | "accepted" | "released");
    let request = format!("sv-{id}-r{revision}-d{}", ordinal + 1);
    let run = format!("run-{index}-{ordinal}");
    let uncertain = state == "uncertain";
    insert(
        conn,
        "supervisor_dispatches",
        &[
            ("goal_id", V::Text(&id)),
            ("goal_revision", V::Int(revision)),
            ("ordinal", V::Int(ordinal as i64 + 1)),
            ("request_id", V::Text(&request)),
            ("generation", V::Int(1)),
            ("instruction", V::Text("x")),
            ("state", V::Text(state)),
            ("run_id", sent.then_some(run.as_str()).into()),
            ("provider_session_id", sent.then_some("ses").into()),
            ("claimed_at", claimed.then_some(AT).into()),
            ("uncertain_code", uncertain.then_some("TIMEOUT").into()),
            ("uncertain_at", uncertain.then_some(AT).into()),
            ("created_at", V::Text(AT)),
            ("updated_at", V::Text(AT)),
        ],
    )
    .await;
}

async fn links(conn: &mut SqliteConnection, cases: &[Case], index: usize, case: &Case) {
    let id = goal_id(index);
    if case.resolved {
        sqlx::query(
            "UPDATE supervisor_dispatches SET owner_resolved_at = ?
              WHERE goal_id = ? AND state = 'uncertain'",
        )
        .bind(AT)
        .bind(&id)
        .execute(&mut *conn)
        .await
        .expect("resolved");
    }
    if case.part {
        let (parent, key) = (goal_id(0), index.to_string());
        insert(
            conn,
            "supervisor_goal_parts",
            &[
                ("child_goal_id", V::Text(&id)),
                ("parent_goal_id", V::Text(&parent)),
                ("part_key", V::Text(&key)),
                ("position", V::Int(index as i64)),
            ],
        )
        .await;
    }
    if let Some(cause) = case.wake {
        insert(
            conn,
            "supervisor_pending_wakes",
            &[
                ("goal_id", V::Text(&id)),
                ("cause", V::Text(cause)),
                ("event_id", V::Text("e")),
                ("goal_revision", V::Int(3)),
                ("generation", V::Int(1)),
            ],
        )
        .await;
    }
    let Some(kind) = case.wait else { return };
    let child = goal_id(case.child.map_or(1, |name| {
        cases
            .iter()
            .position(|other| other.name == name)
            .expect("child case")
    }));
    for wait in 0..case.waits.max(1) {
        let wait_id = goal_id(100_000 * (wait + 1) + index);
        let on_child = kind == "child_goal";
        insert(
            conn,
            "supervisor_waits",
            &[
                ("wait_id", V::Text(&wait_id)),
                ("supervisor_id", V::Text(SUPERVISOR)),
                ("goal_id", V::Text(&id)),
                ("kind", V::Text(kind)),
                ("child_goal_id", on_child.then_some(child.as_str()).into()),
                ("event_key", (!on_child).then_some("deploy").into()),
                ("state", V::Text("pending")),
            ],
        )
        .await;
    }
}
