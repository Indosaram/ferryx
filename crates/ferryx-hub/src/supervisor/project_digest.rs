//! A model-free digest of each supervised project's live facts (supervisor-project-assistant
//! todo 2).
//!
//! [`build`] reads the fleet sessions, the project's goals, its lanes' pull requests (and, when
//! given, the PR lane's checks and reviews) and its record entries whose follow-up is due, and
//! renders them as sorted fact lines. The hash covers every line but the agent's last line, which
//! is display-only, and a session's time in its state is bucketed to 15 minutes, so the hash
//! changes when a fact changes and not when the clock moves. Nothing here calls a model or the
//! network, and no line holds a judgment: the assistant judges the facts.
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::panel_contract::FleetSession;
use super::pr_lane::{CheckState, PrLane};
use super::system_work::project_of;
use super::{project_record, SupervisorError};
use crate::report_gate::state_hash;

/// Longest digest text; the migration's `digest_text` column holds at most this many.
pub const MAX_TEXT_CHARS: usize = 8_000;
/// Longest shown agent line.
const LAST_LINE_CHARS: usize = 120;
/// Width of one bucket of a session's time in its state.
const STATE_BUCKET_MINUTES: i64 = 15;
/// Shown prefix of a goal id.
const SHORT_GOAL_ID: usize = 8;

/// One project's digest: `text` is what the assistant reads, `hash` the state it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDigest {
    pub project_id: String,
    pub name: String,
    pub text: String,
    pub hash: String,
}

/// One open pull request of a lane, joined to its project.
struct LanePr {
    project_id: String,
    repo: String,
    number: i64,
    title: String,
    head_branch: String,
    goal_state: Option<String>,
}

impl LanePr {
    fn label(&self) -> String {
        format!("{}#{}", self.repo, self.number)
    }
}

type PrRow = (
    String,
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
);

/// The digest of every supervised project, in name order.
pub async fn build(
    pool: &SqlitePool,
    sessions: &[FleetSession],
    prs: Option<&PrLane>,
    now: DateTime<Utc>,
) -> Result<Vec<ProjectDigest>, SupervisorError> {
    let projects: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id, name FROM supervisor_projects ORDER BY name, project_id",
    )
    .fetch_all(pool)
    .await?;
    let hosts: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, host_id, git_common_dir FROM supervisor_project_hosts
          ORDER BY project_id, host_id",
    )
    .fetch_all(pool)
    .await?;
    let goals: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT project_id, goal_id, run_state, updated_at FROM supervisor_goals
          WHERE run_state NOT IN ('completed', 'cancelled')",
    )
    .fetch_all(pool)
    .await?;
    // A lane with a goal belongs to the goal's project; a lane without one to the checkout
    // holding its cwd on its host (lanes have no project column).
    let rows: Vec<PrRow> = sqlx::query_as(
        "SELECT p.repo, p.pr_number, p.title, p.head_branch, g.project_id, g.run_state,
                COALESCE(l.host_id, ?), l.cwd
           FROM lane_pull_requests p
           JOIN lanes l ON l.key = p.lane_key
           LEFT JOIN supervisor_goals g ON g.lane_key = p.lane_key
          WHERE p.state = 'open'",
    )
    .bind(crate::agent_control::LOCAL_HOST_ID)
    .fetch_all(pool)
    .await?;
    let lane_prs: Vec<LanePr> = rows
        .into_iter()
        .filter_map(
            |(repo, number, title, head_branch, goal_project, goal_state, host, cwd)| {
                let project_id = goal_project.or_else(|| {
                    project_of(&hosts, &host, &cwd).map(|(project, _)| project.to_owned())
                })?;
                Some(LanePr {
                    project_id,
                    repo,
                    number,
                    title,
                    head_branch,
                    goal_state,
                })
            },
        )
        .collect();

    let mut digests = Vec::with_capacity(projects.len());
    for (project_id, name) in projects {
        let own: Vec<&FleetSession> = sessions
            .iter()
            .filter(|session| {
                project_of(&hosts, &session.host_id, &session.cwd)
                    .is_some_and(|(project, _)| project == project_id)
            })
            .collect();
        let goal_lines: Vec<String> = goals
            .iter()
            .filter(|(project, ..)| *project == project_id)
            .map(|(_, goal_id, run_state, updated_at)| {
                format!(
                    "{} {run_state} | updated {}",
                    prefix(goal_id, SHORT_GOAL_ID),
                    prefix(updated_at, 10)
                )
            })
            .collect();
        let project_prs: Vec<&LanePr> = lane_prs
            .iter()
            .filter(|pr| pr.project_id == project_id)
            .collect();
        let follow_ups: Vec<String> = project_record::open_entries(pool, &project_id)
            .await?
            .into_iter()
            .filter_map(|entry| {
                let due = entry.follow_up_at.filter(|due| *due <= now)?;
                Some(format!(
                    "R{} {} | due {} | {}",
                    entry.id,
                    entry.kind.as_str(),
                    due.format("%Y-%m-%d"),
                    one_line(&entry.text)
                ))
            })
            .collect();
        let lines = render(
            format!("Project {name} ({project_id})"),
            &own,
            goal_lines,
            &project_prs,
            prs,
            follow_ups,
            now,
        );
        let hashed: Vec<&str> = lines
            .iter()
            .filter(|(_, hashed)| *hashed)
            .map(|(line, _)| line.as_str())
            .collect();
        let hash = state_hash(&hashed.join("\n"));
        let shown: Vec<String> = lines.into_iter().map(|(line, _)| line).collect();
        digests.push(ProjectDigest {
            project_id,
            name,
            text: cap(&shown),
            hash,
        });
    }
    Ok(digests)
}

/// The digest's lines under `header`, each with whether it is hashed. Every section is sorted.
fn render(
    header: String,
    sessions: &[&FleetSession],
    mut goals: Vec<String>,
    lane_prs: &[&LanePr],
    prs: Option<&PrLane>,
    mut follow_ups: Vec<String>,
    now: DateTime<Utc>,
) -> Vec<(String, bool)> {
    let live: Vec<&&FleetSession> = sessions.iter().filter(|session| !session.stale).collect();
    let mut facts = Vec::new();
    let mut branches: BTreeMap<&str, usize> = BTreeMap::new();
    let mut checkouts: BTreeMap<&str, usize> = BTreeMap::new();
    for session in &live {
        if let Some(branch) = session.branch.as_deref() {
            *branches.entry(branch).or_default() += 1;
        }
        *checkouts.entry(session.cwd.as_str()).or_default() += 1;
    }
    facts.extend(
        branches
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(branch, count)| format!("same branch in {count} sessions: {branch}")),
    );
    facts.extend(
        checkouts
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(cwd, count)| format!("same checkout in {count} sessions: {cwd}")),
    );
    let mut pr_lines = Vec::new();
    for pr in lane_prs {
        if pr.goal_state.as_deref() == Some("completed") {
            facts.push(format!("goal completed, PR open: {}", pr.label()));
        }
        if !live
            .iter()
            .any(|session| session.branch.as_deref() == Some(pr.head_branch.as_str()))
        {
            facts.push(format!("no session on open PR branch: {}", pr.label()));
        }
        let mut line = format!(
            "{} {} | head {}",
            pr.label(),
            one_line(&pr.title),
            pr.head_branch
        );
        let checked = prs.and_then(|lane| {
            lane.prs.iter().find(|lane_pr| {
                lane_pr.repo.eq_ignore_ascii_case(&pr.repo)
                    && lane_pr.head_ref_name == pr.head_branch
            })
        });
        if let Some(checked) = checked {
            line.push_str(&format!(
                " | checks {} | review {} | draft {}",
                check_state(checked.checks),
                checked.review_decision.as_deref().unwrap_or("-"),
                yes_no(checked.is_draft)
            ));
        }
        pr_lines.push(line);
    }
    let mut session_lines: Vec<(String, Option<String>)> = sessions
        .iter()
        .map(|session| (session_line(session, now), last_line(session)))
        .collect();
    facts.sort();
    facts.dedup();
    session_lines.sort();
    goals.sort();
    pr_lines.sort();
    follow_ups.sort();

    let mut lines = vec![(header, true)];
    section(&mut lines, "Facts:", facts);
    lines.push(("Sessions:".to_owned(), true));
    if session_lines.is_empty() {
        lines.push(("- none".to_owned(), true));
    }
    for (line, last) in session_lines {
        lines.push((format!("- {line}"), true));
        if let Some(last) = last {
            lines.push((format!("  last: {last}"), false));
        }
    }
    section(&mut lines, "Open goals:", goals);
    section(&mut lines, "Open pull requests:", pr_lines);
    section(&mut lines, "Follow-ups due:", follow_ups);
    lines
}

fn section(lines: &mut Vec<(String, bool)>, title: &str, items: Vec<String>) {
    lines.push((title.to_owned(), true));
    if items.is_empty() {
        lines.push(("- none".to_owned(), true));
    }
    lines.extend(items.into_iter().map(|item| (format!("- {item}"), true)));
}

fn session_line(session: &FleetSession, now: DateTime<Utc>) -> String {
    let in_state = session.state_since_ms.map_or_else(
        || "-".to_owned(),
        |since| {
            let minutes = ((now.timestamp_millis() - since) / 60_000).max(0);
            let low = minutes / STATE_BUCKET_MINUTES * STATE_BUCKET_MINUTES;
            format!("{low}-{}m", low + STATE_BUCKET_MINUTES)
        },
    );
    format!(
        "{} | {} | {} | {} | branch {} | prompt {} | in state {in_state} | stale {}",
        one_line(&session.host_label),
        one_line(&session.title),
        session.agent,
        session.state,
        session.branch.as_deref().unwrap_or("-"),
        yes_no(session.pending_prompt.is_some()),
        yes_no(session.stale)
    )
}

fn last_line(session: &FleetSession) -> Option<String> {
    let line = one_line(session.last_assistant_line.as_deref()?.trim());
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= LAST_LINE_CHARS {
        return Some(line);
    }
    let mut cut: String = line.chars().take(LAST_LINE_CHARS).collect();
    cut.push_str("...");
    Some(cut)
}

fn check_state(state: CheckState) -> &'static str {
    match state {
        CheckState::Success => "success",
        CheckState::Failure => "failure",
        CheckState::Pending => "pending",
        CheckState::None => "none",
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn prefix(text: &str, chars: usize) -> &str {
    text.char_indices()
        .nth(chars)
        .map_or(text, |(end, _)| &text[..end])
}

/// `lines` joined, cut to [`MAX_TEXT_CHARS`] at a line boundary with "(+N more lines)".
fn cap(lines: &[String]) -> String {
    let full = lines.join("\n");
    if full.chars().count() <= MAX_TEXT_CHARS {
        return full;
    }
    let reserve = format!("\n(+{} more lines)", lines.len()).chars().count();
    let mut text = String::new();
    let mut used = 0;
    for (index, line) in lines.iter().enumerate() {
        let add = line.chars().count() + usize::from(index > 0);
        if used + add + reserve > MAX_TEXT_CHARS {
            if index > 0 {
                text.push('\n');
            }
            text.push_str(&format!("(+{} more lines)", lines.len() - index));
            return text;
        }
        if index > 0 {
            text.push('\n');
        }
        text.push_str(line);
        used += add;
    }
    text
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};
    use serde_json::json;

    use super::*;
    use crate::supervisor::pr_lane::{PrLaneKind, PullRequest};
    use crate::supervisor::project_record::{NewEntry, Origin};
    use crate::supervisor::{bind_project_host, create_project, ensure_identity};

    const OWNER: &str = "desktop:owner";
    const REPO: &str = "example/ferryx";

    struct Fixture {
        pool: SqlitePool,
        supervisor_id: String,
        project_id: String,
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 15, 9, 7, 0).unwrap()
    }

    /// One project checked out at `/work/ferryx` on `mac` and `C:\Users\Owner\ferryx` on `win`.
    async fn fixture() -> Fixture {
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let project = create_project(
            &pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/example/ferryx",
        )
        .await
        .unwrap();
        bind_project_host(&pool, &project.project_id, "mac", "/work/ferryx/.git")
            .await
            .unwrap();
        bind_project_host(
            &pool,
            &project.project_id,
            "win",
            "C:\\Users\\Owner\\ferryx\\.git",
        )
        .await
        .unwrap();
        Fixture {
            pool,
            supervisor_id: identity.supervisor_id,
            project_id: project.project_id,
        }
    }

    /// A working session in its state for 20 minutes at [`now`].
    fn session(id: &str, host: &str, cwd: &str, branch: Option<&str>) -> FleetSession {
        serde_json::from_value(json!({
            "sessionRef": format!("{host}:{id}"),
            "hostId": host,
            "hostLabel": host,
            "title": format!("task {id}"),
            "cwd": cwd,
            "agent": "claude",
            "state": "working",
            "stateSource": "provider",
            "stateSinceMs": (now() - Duration::minutes(20)).timestamp_millis(),
            "screenChangedAtMs": null,
            "pendingPrompt": null,
            "lastAssistantLine": format!("editing the {id} module"),
            "updatedAtMs": 0,
            "stale": false,
            "branch": branch,
        }))
        .unwrap()
    }

    /// A lane on `mac` at `cwd` with its open PR `number` on `head`, and, with `goal`, a goal
    /// of the fixture's project in that run state.
    async fn lane_pr(
        fixture: &Fixture,
        key: &str,
        cwd: &str,
        number: i64,
        head: &str,
        goal: Option<&str>,
    ) {
        let pool = &fixture.pool;
        sqlx::query(
            "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status,
                    done_signals, last_activity_at, host_id)
             VALUES(?,?,?,?,?,?,'file marker','2026-12-14T00:00:00Z','mac')",
        )
        .bind(key)
        .bind(key)
        .bind("lead")
        .bind(cwd)
        .bind("lead")
        // A completed goal needs a verified lane (migration 0067's lifecycle trigger).
        .bind(if goal == Some("completed") {
            "verified_done"
        } else {
            "working"
        })
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO lane_pull_requests(lane_key, repo, pr_number, state, url, title,
                    head_branch, observed_at)
             VALUES(?,?,?,'open',?,?,?,'2026-12-14T00:00:00Z')",
        )
        .bind(key)
        .bind(REPO)
        .bind(number)
        .bind(format!("https://github.com/{REPO}/pull/{number}"))
        .bind(format!("PR {number}"))
        .bind(head)
        .execute(pool)
        .await
        .unwrap();
        let Some(run_state) = goal else {
            return;
        };
        sqlx::query("INSERT INTO lane_goal(lane_key, updated_at) VALUES(?,'2026-12-14T00:00:00Z')")
            .bind(key)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key,
                    owner_principal, run_state, revision, operation_grant, created_at, updated_at)
             VALUES(?,?,?,?,?,?,1,'[]','2026-12-14T00:00:00Z','2026-12-14T08:00:00Z')",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&fixture.supervisor_id)
        .bind(&fixture.project_id)
        .bind(key)
        .bind(OWNER)
        .bind(run_state)
        .execute(pool)
        .await
        .unwrap();
    }

    fn pr_lane(number: u64, head: &str, checks: CheckState) -> PrLane {
        PrLane {
            prs: vec![PullRequest {
                url: format!("https://github.com/{REPO}/pull/{number}"),
                title: format!("PR {number}"),
                number,
                repo: REPO.into(),
                head_ref_name: head.into(),
                is_draft: false,
                review_decision: Some("REVIEW_REQUIRED".into()),
                checks,
                pr_checks: Vec::new(),
                review_requested: false,
                updated_at: "2026-12-14T00:00:00Z".into(),
                lane: PrLaneKind::Failing,
            }],
            outage: None,
            refreshed_at_ms: 1,
        }
    }

    async fn only(
        fixture: &Fixture,
        sessions: &[FleetSession],
        prs: Option<&PrLane>,
        at: DateTime<Utc>,
    ) -> ProjectDigest {
        let mut digests = build(&fixture.pool, sessions, prs, at).await.unwrap();
        assert_eq!(digests.len(), 1);
        digests.remove(0)
    }

    #[tokio::test]
    async fn two_sessions_on_one_branch_are_a_fact_line() {
        let fixture = fixture().await;
        let mut stale = session(
            "s3",
            "mac",
            "/work/ferryx/.ferryx-worktrees/c",
            Some("feat/a"),
        );
        stale.stale = true;
        let sessions = [
            session("s1", "mac", "/work/ferryx", Some("feat/a")),
            session(
                "s2",
                "mac",
                "/work/ferryx/.ferryx-worktrees/b",
                Some("feat/a"),
            ),
            stale,
        ];
        let digest = only(&fixture, &sessions[..2], None, now()).await;
        println!(
            "--- rendered digest (2 sessions) ---\n{}\n--- hash {}",
            digest.text, digest.hash
        );
        assert!(digest.text.contains("- same branch in 2 sessions: feat/a"));
        assert!(digest.text.contains("  last: editing the s1 module"));
        // A stale session is listed but does not count toward the fact.
        let with_stale = only(&fixture, &sessions, None, now()).await;
        assert!(with_stale
            .text
            .contains("- same branch in 2 sessions: feat/a"));
        assert!(with_stale.text.contains("task s3"));
    }

    #[tokio::test]
    async fn a_failing_pr_check_is_in_the_digest() {
        let fixture = fixture().await;
        lane_pr(
            &fixture,
            "lane-b",
            "/work/ferryx/.ferryx-worktrees/b",
            7,
            "fix/b",
            None,
        )
        .await;
        let lane = pr_lane(7, "fix/b", CheckState::Failure);
        let digest = only(&fixture, &[], Some(&lane), now()).await;
        assert!(digest.text.contains(
            "- example/ferryx#7 PR 7 | head fix/b | checks failure | review REVIEW_REQUIRED | draft no"
        ));
        assert!(digest
            .text
            .contains("- no session on open PR branch: example/ferryx#7"));
        let green = pr_lane(7, "fix/b", CheckState::Success);
        assert_ne!(
            only(&fixture, &[], Some(&green), now()).await.hash,
            digest.hash
        );
    }

    #[tokio::test]
    async fn a_completed_goal_with_an_open_pr_is_a_fact_line() {
        let fixture = fixture().await;
        lane_pr(
            &fixture,
            "lane-a",
            "/work/ferryx",
            12,
            "feat/a",
            Some("completed"),
        )
        .await;
        let sessions = [session("s1", "mac", "/work/ferryx", Some("feat/a"))];
        let digest = only(&fixture, &sessions, None, now()).await;
        assert!(digest
            .text
            .contains("- goal completed, PR open: example/ferryx#12"));
        assert!(!digest.text.contains("no session on open PR branch"));
        // A completed goal is not an open goal.
        assert!(digest.text.contains("Open goals:\n- none"));
    }

    #[tokio::test]
    async fn the_digest_is_order_independent() {
        let fixture = fixture().await;
        lane_pr(
            &fixture,
            "lane-a",
            "/work/ferryx",
            12,
            "feat/a",
            Some("running"),
        )
        .await;
        lane_pr(&fixture, "lane-b", "/work/ferryx", 7, "fix/b", None).await;
        let mut sessions = vec![
            session("s1", "mac", "/work/ferryx", Some("feat/a")),
            session("s2", "win", "C:\\Users\\Owner\\ferryx", None),
            session("s3", "mac", "/work/ferryx", Some("fix/b")),
        ];
        let forward = build(&fixture.pool, &sessions, None, now()).await.unwrap();
        sessions.reverse();
        let backward = build(&fixture.pool, &sessions, None, now()).await.unwrap();
        assert_eq!(forward, backward);
        assert!(forward[0].text.contains(" running | updated 2026-12-14"));
    }

    #[tokio::test]
    async fn small_clock_movement_does_not_change_the_hash() {
        let fixture = fixture().await;
        let due = now() - Duration::hours(1);
        project_record::add(
            &fixture.pool,
            &NewEntry {
                project_id: &fixture.project_id,
                kind: "risk",
                text: "the relay certificate expires on 2026-12-20",
                source: "observed",
                evidence: &[],
                follow_up_at: Some(due),
            },
            Origin::Hub,
            due - Duration::days(1),
        )
        .await
        .unwrap();
        let sessions = [session("s1", "mac", "/work/ferryx", Some("feat/a"))];
        let first = only(&fixture, &sessions, None, now()).await;
        assert!(first
            .text
            .contains(" risk | due 2026-12-15 | the relay certificate"));
        assert!(first.text.contains("in state 15-30m"));
        let later = only(&fixture, &sessions, None, now() + Duration::minutes(2)).await;
        assert_eq!(later.hash, first.hash);
        // The agent's last line is shown but not hashed.
        let mut chatty = sessions.clone();
        chatty[0].last_assistant_line = Some("a different line".into());
        assert_eq!(only(&fixture, &chatty, None, now()).await.hash, first.hash);
        // Crossing a bucket is a change.
        let much_later = only(&fixture, &sessions, None, now() + Duration::minutes(20)).await;
        assert_ne!(much_later.hash, first.hash);
    }

    #[tokio::test]
    async fn a_windows_path_matches_case_insensitively() {
        let fixture = fixture().await;
        let sessions = [session("w1", "win", "c:/users/owner/FERRYX/src", None)];
        let digest = only(&fixture, &sessions, None, now()).await;
        assert!(digest.text.contains("- win | task w1 |"));
        let hosts = vec![(
            "p".to_owned(),
            "mac".to_owned(),
            "/work/ferryx/.git".to_owned(),
        )];
        assert_eq!(project_of(&hosts, "mac", "/Work/ferryx"), None);
    }

    #[tokio::test]
    async fn a_session_without_a_branch_still_maps_by_cwd() {
        let fixture = fixture().await;
        let sessions = [
            session("s1", "mac", "/work/ferryx/crates", None),
            session("s9", "mac", "/elsewhere", None),
        ];
        let digest = only(&fixture, &sessions, None, now()).await;
        assert!(digest
            .text
            .contains("- mac | task s1 | claude | working | branch - |"));
        assert!(!digest.text.contains("task s9"));
    }

    #[test]
    fn a_long_digest_is_capped_with_a_count() {
        let lines: Vec<String> = (0..1_000)
            .map(|n| format!("- line {n:04} ......"))
            .collect();
        let text = cap(&lines);
        assert!(text.chars().count() <= MAX_TEXT_CHARS);
        let kept = text.lines().count() - 1;
        assert!(text.ends_with(&format!("(+{} more lines)", lines.len() - kept)));
    }
}
