//! Turn-boundary workspace snapshots for turn diffs.
//!
//! A turn diff compares the worktree tree captured when an agent turn started with the tree
//! captured when it ended (`GitDiffScope::Tree { from, to }`). Structured chat records both edges
//! itself (`structured_chat::store`). A PTY agent only has edges when its lifecycle hooks report
//! them (`UserPromptSubmit` starts a turn, `Stop` ends it); those call
//! [`TurnSnapshotRecorder::on_turn_boundary`]. A session with no such signal, or a checkout that
//! cannot be snapshotted, reports [`TurnDiffAvailability::Unavailable`] with
//! [`NO_TURN_BOUNDARY_SIGNAL`] instead of an empty diff that would look like "nothing changed".
//!
//! Snapshots reuse [`revert_files::capture_snapshot`]: a temporary index, so the repository's
//! index, HEAD, refs and stash are never touched, and every git process runs on
//! `crate::ipc::run_blocking`.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};

use crate::structured_chat::revert_files;
use crate::structured_chat::types::StructuredChatError;

/// Turns kept per session; the oldest is dropped first.
pub const TURN_RING_CAP: usize = 20;

/// Why a session has no turn diffs: no lifecycle edge was ever observed, or the checkout cannot
/// be snapshotted.
pub const NO_TURN_BOUNDARY_SIGNAL: &str = "NO_TURN_BOUNDARY_SIGNAL";

/// One turn's trees. `after_tree_oid` is absent while the turn is still running (or when it
/// never reported its end).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnSnapshot {
    pub turn_id: String,
    pub before_tree_oid: String,
    #[serde(default)]
    pub after_tree_oid: Option<String>,
    pub captured_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnBoundaryKind {
    Start,
    End,
}

/// Whether a session can show turn diffs, and the turns it has, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum TurnDiffAvailability {
    Available { turns: Vec<TurnSnapshot> },
    Unavailable { reason: String },
}

impl TurnDiffAvailability {
    pub fn no_boundary_signal() -> Self {
        Self::Unavailable {
            reason: NO_TURN_BOUNDARY_SIGNAL.into(),
        }
    }

    /// `Available` only when at least one turn was captured.
    pub fn from_turns(turns: Vec<TurnSnapshot>) -> Self {
        if turns.is_empty() {
            Self::no_boundary_signal()
        } else {
            Self::Available { turns }
        }
    }
}

/// Label of the turn source a terminal (PTY) agent's lifecycle hooks feed.
pub const TERMINAL_TURN_SOURCE_LABEL: &str = "Terminal";

/// One session's turn snapshots under a display label. Mirrors `TurnDiffSource` in
/// `ui/src/components/ChangesPanel.tsx` field for field:
/// `{ label, availability: { state: "available", turns } | { state: "unavailable", reason } }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnDiffSourceDto {
    pub label: String,
    pub availability: TurnDiffAvailability,
}

impl TurnDiffSourceDto {
    pub fn new(label: impl Into<String>, availability: TurnDiffAvailability) -> Self {
        Self {
            label: label.into(),
            availability,
        }
    }
}

/// Milliseconds since the Unix epoch.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Default)]
struct SessionTurns {
    next_turn: u64,
    /// The newest turn started and has not reported its end.
    open: bool,
    turns: VecDeque<TurnSnapshot>,
}

/// Per-session ring of PTY turn snapshots, fed by lifecycle hook edges.
pub struct TurnSnapshotRecorder {
    sessions: parking_lot::Mutex<HashMap<String, SessionTurns>>,
    clock: Clock,
}

impl Default for TurnSnapshotRecorder {
    fn default() -> Self {
        Self::with_clock(Arc::new(system_now_ms))
    }
}

fn system_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// This process's PTY turn recorder. The daemon feeds it from admitted hook states
/// (`DaemonSessionService::record_turn_boundary`) and answers `DaemonRequest::TurnSources` from it.
pub fn global_turn_snapshot_recorder() -> &'static TurnSnapshotRecorder {
    static RECORDER: LazyLock<TurnSnapshotRecorder> = LazyLock::new(TurnSnapshotRecorder::default);
    &RECORDER
}

impl TurnSnapshotRecorder {
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            sessions: parking_lot::Mutex::new(HashMap::new()),
            clock,
        }
    }

    /// Captures the worktree at a turn edge. `Start` opens a turn with its `before` tree (a turn
    /// left open by a missing `End` keeps no `after`); `End` closes the open turn with its
    /// `after` tree, and an `End` with no open turn records nothing. Returns the session's
    /// availability after the edge; a checkout that cannot be snapshotted is `Unavailable`.
    pub async fn on_turn_boundary(
        &self,
        session_id: &str,
        worktree_path: &Path,
        kind: TurnBoundaryKind,
    ) -> Result<TurnDiffAvailability, StructuredChatError> {
        if !revert_files::supports_revert(worktree_path) {
            return Ok(TurnDiffAvailability::no_boundary_signal());
        }
        let Some(snapshot) = revert_files::capture_snapshot(worktree_path).await? else {
            return Ok(TurnDiffAvailability::no_boundary_signal());
        };
        let now_ms = (self.clock)();
        let mut sessions = self.sessions.lock();
        let session = sessions.entry(session_id.to_string()).or_default();
        match kind {
            TurnBoundaryKind::Start => {
                session.next_turn += 1;
                session.turns.push_back(TurnSnapshot {
                    turn_id: format!("pty-turn-{}", session.next_turn),
                    before_tree_oid: snapshot.tree_oid,
                    after_tree_oid: None,
                    captured_at_ms: now_ms,
                });
                while session.turns.len() > TURN_RING_CAP {
                    session.turns.pop_front();
                }
                session.open = true;
            }
            TurnBoundaryKind::End => {
                if session.open {
                    if let Some(turn) = session.turns.back_mut() {
                        turn.after_tree_oid = Some(snapshot.tree_oid);
                        turn.captured_at_ms = now_ms;
                    }
                    session.open = false;
                }
            }
        }
        Ok(TurnDiffAvailability::from_turns(
            session.turns.iter().cloned().collect(),
        ))
    }

    /// The session's turns, or `Unavailable` when it never reported a turn edge.
    pub fn availability(&self, session_id: &str) -> TurnDiffAvailability {
        let sessions = self.sessions.lock();
        let turns = sessions
            .get(session_id)
            .map(|session| session.turns.iter().cloned().collect())
            .unwrap_or_default();
        TurnDiffAvailability::from_turns(turns)
    }

    /// Drops a session's ring when the session is retired.
    pub fn forget(&self, session_id: &str) {
        self.sessions.lock().remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::git::run_git;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]).unwrap();
        run_git(dir.path(), &["config", "user.name", "Turn Test"]).unwrap();
        run_git(dir.path(), &["config", "user.email", "turns@ferryx.test"]).unwrap();
        run_git(dir.path(), &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        run_git(dir.path(), &["add", "a.txt"]).unwrap();
        run_git(dir.path(), &["commit", "-q", "-m", "base"]).unwrap();
        dir
    }

    fn ticking_recorder() -> TurnSnapshotRecorder {
        let ticks = Arc::new(AtomicU64::new(0));
        TurnSnapshotRecorder::with_clock(Arc::new(move || ticks.fetch_add(1, Ordering::SeqCst) + 1))
    }

    fn turns(availability: TurnDiffAvailability) -> Vec<TurnSnapshot> {
        match availability {
            TurnDiffAvailability::Available { turns } => turns,
            other => panic!("expected turns, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_pty_turn_records_its_before_and_after_trees_without_touching_the_index() {
        let dir = repo();
        let recorder = ticking_recorder();
        let started = recorder
            .on_turn_boundary("pty-1", dir.path(), TurnBoundaryKind::Start)
            .await
            .unwrap();
        let open = turns(started);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].turn_id, "pty-turn-1");
        assert_eq!(open[0].after_tree_oid, None);

        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.path().join("new.txt"), "new\n").unwrap();
        let ended = turns(
            recorder
                .on_turn_boundary("pty-1", dir.path(), TurnBoundaryKind::End)
                .await
                .unwrap(),
        );
        let turn = &ended[0];
        let after = turn
            .after_tree_oid
            .clone()
            .expect("the end edge records the after tree");
        assert_ne!(turn.before_tree_oid, after);
        assert_eq!(turn.captured_at_ms, 2);
        // The snapshot went through a temporary index: nothing is staged in the real one.
        assert_eq!(
            run_git(dir.path(), &["diff", "--cached", "--name-only"]).unwrap(),
            ""
        );

        // The recorded trees feed the Tree diff scope directly.
        let patch = crate::worktree::changes::git_diff(
            dir.path(),
            &crate::worktree::changes::GitDiffScope::Tree {
                from: turn.before_tree_oid.clone(),
                to: Some(after),
            },
            None,
        )
        .unwrap();
        assert!(
            patch.contains("+two") && patch.contains("+++ b/new.txt"),
            "{patch}"
        );
        assert_eq!(
            recorder.availability("pty-1"),
            TurnDiffAvailability::Available { turns: ended }
        );
    }

    #[tokio::test]
    async fn the_ring_keeps_the_last_twenty_turns_per_session() {
        let dir = repo();
        let recorder = ticking_recorder();
        for round in 0..(TURN_RING_CAP + 2) {
            std::fs::write(dir.path().join("a.txt"), format!("round {round}\n")).unwrap();
            recorder
                .on_turn_boundary("pty-ring", dir.path(), TurnBoundaryKind::Start)
                .await
                .unwrap();
            recorder
                .on_turn_boundary("pty-ring", dir.path(), TurnBoundaryKind::End)
                .await
                .unwrap();
        }
        let kept = turns(recorder.availability("pty-ring"));
        assert_eq!(kept.len(), TURN_RING_CAP);
        assert_eq!(kept[0].turn_id, "pty-turn-3");
        assert_eq!(
            kept.last().unwrap().turn_id,
            format!("pty-turn-{}", TURN_RING_CAP + 2)
        );
        assert!(kept.iter().all(|turn| turn.after_tree_oid.is_some()));
        // Other sessions are unaffected, and a forgotten session has no turns.
        assert_eq!(
            recorder.availability("pty-other"),
            TurnDiffAvailability::no_boundary_signal()
        );
        recorder.forget("pty-ring");
        assert_eq!(
            recorder.availability("pty-ring"),
            TurnDiffAvailability::no_boundary_signal()
        );
    }

    #[tokio::test]
    async fn no_turn_signal_or_no_git_is_typed_unavailable_never_an_empty_diff() {
        let recorder = ticking_recorder();
        let unavailable = TurnDiffAvailability::no_boundary_signal();
        assert_eq!(
            serde_json::to_value(&unavailable).unwrap(),
            serde_json::json!({ "state": "unavailable", "reason": "NO_TURN_BOUNDARY_SIGNAL" })
        );
        // A PTY agent with no lifecycle hooks never reports an edge.
        assert_eq!(recorder.availability("pty-hookless"), unavailable);

        // A checkout that is not a git worktree cannot be snapshotted.
        let plain = tempfile::TempDir::new().unwrap();
        if !revert_files::supports_revert(plain.path()) {
            let edge = recorder
                .on_turn_boundary("pty-plain", plain.path(), TurnBoundaryKind::Start)
                .await
                .unwrap();
            assert_eq!(edge, unavailable);
            assert_eq!(recorder.availability("pty-plain"), unavailable);
        }

        // An end edge with no start records nothing.
        let dir = repo();
        let edge = recorder
            .on_turn_boundary("pty-late", dir.path(), TurnBoundaryKind::End)
            .await
            .unwrap();
        assert_eq!(edge, unavailable);
        assert_eq!(recorder.availability("pty-late"), unavailable);
    }

    /// `TurnDiffSource` in `ui/src/components/ChangesPanel.tsx`, field for field.
    #[test]
    fn turn_diff_source_matches_the_changes_panel_type_exactly() {
        let available = TurnDiffSourceDto::new(
            TERMINAL_TURN_SOURCE_LABEL,
            TurnDiffAvailability::Available {
                turns: vec![
                    TurnSnapshot {
                        turn_id: "pty-turn-1".into(),
                        before_tree_oid: "a".repeat(40),
                        after_tree_oid: Some("b".repeat(40)),
                        captured_at_ms: 7,
                    },
                    TurnSnapshot {
                        turn_id: "pty-turn-2".into(),
                        before_tree_oid: "c".repeat(40),
                        after_tree_oid: None,
                        captured_at_ms: 9,
                    },
                ],
            },
        );
        assert_eq!(
            serde_json::to_value(&available).unwrap(),
            serde_json::json!({
                "label": "Terminal",
                "availability": {
                    "state": "available",
                    "turns": [
                        { "turnId": "pty-turn-1", "beforeTreeOid": "a".repeat(40), "afterTreeOid": "b".repeat(40), "capturedAtMs": 7 },
                        { "turnId": "pty-turn-2", "beforeTreeOid": "c".repeat(40), "afterTreeOid": null, "capturedAtMs": 9 }
                    ]
                }
            })
        );
        let unavailable = TurnDiffSourceDto::new(
            TERMINAL_TURN_SOURCE_LABEL,
            TurnDiffAvailability::no_boundary_signal(),
        );
        assert_eq!(
            serde_json::to_value(&unavailable).unwrap(),
            serde_json::json!({
                "label": "Terminal",
                "availability": { "state": "unavailable", "reason": "NO_TURN_BOUNDARY_SIGNAL" }
            })
        );
        // The UI's own fixtures (`ChangesPanel.test.tsx`) decode into the same value.
        let fixture = r#"{ "label": "Chat", "availability": { "state": "unavailable", "reason": "NO_TURN_BOUNDARY_SIGNAL" } }"#;
        assert_eq!(
            serde_json::from_str::<TurnDiffSourceDto>(fixture).unwrap(),
            TurnDiffSourceDto::new("Chat", TurnDiffAvailability::no_boundary_signal())
        );
    }

    #[test]
    fn turn_snapshot_wire_shape_is_camel_case() {
        let available = TurnDiffAvailability::Available {
            turns: vec![TurnSnapshot {
                turn_id: "t1".into(),
                before_tree_oid: "a".repeat(40),
                after_tree_oid: None,
                captured_at_ms: 7,
            }],
        };
        let value = serde_json::to_value(&available).unwrap();
        assert_eq!(value["state"], "available");
        assert_eq!(value["turns"][0]["turnId"], "t1");
        assert_eq!(value["turns"][0]["beforeTreeOid"], "a".repeat(40));
        assert!(value["turns"][0]["afterTreeOid"].is_null());
        assert_eq!(value["turns"][0]["capturedAtMs"], 7);
    }
}
