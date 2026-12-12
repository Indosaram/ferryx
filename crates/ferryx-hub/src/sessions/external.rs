//! Adopt an existing pane as a working lane, and read pane snapshots.
//! Screen text is never evidence: nothing read off an adopted pane claims its lane. Its worker
//! claims done through a typed hub tool like any other lane worker.
use sqlx::SqlitePool;

use super::watch::compact;
use crate::error::{HubError, Result};
use crate::lanes::state::{self, set_pane, transition, LaneStatus};

#[derive(Debug, Clone, Default)]
pub struct PaneSnapshot {
    pub revision: String,
    pub screen: String,
    /// Assistant lines from a ferryx `history_*` parser, when the bridge had a transcript.
    pub history: Vec<String>,
}

/// Lines that were not in the previous snapshot.
pub fn screen_diff(previous: &str, current: &str) -> String {
    if previous.is_empty() {
        return String::new();
    }
    if let Some(suffix) = current.strip_prefix(previous) {
        return suffix.to_owned();
    }
    current.to_owned()
}

pub struct AdoptRequest<'a> {
    pub key: &'a str,
    pub goal: &'a str,
    pub lead: &'a str,
    pub cwd: &'a str,
    pub session_id: &'a str,
    pub done_signals: &'a str,
    pub baseline: &'a PaneSnapshot,
}

pub async fn adopt(pool: &SqlitePool, request: AdoptRequest<'_>) -> Result<()> {
    let AdoptRequest {
        key,
        goal,
        lead,
        cwd,
        session_id,
        done_signals,
        baseline,
    } = request;
    if goal.trim().is_empty() || lead.trim().is_empty() {
        return Err(HubError::config("goal and lead must not be empty"));
    }
    if crate::chat::session::SessionKey::from_storage_key(lead.trim()).is_err() {
        return Err(HubError::config("lead must be a session storage key"));
    }
    state::insert_lane(pool, key, goal, lead, cwd, done_signals).await?;
    transition(pool, key, LaneStatus::Working, Some("adopted")).await?;
    set_pane(pool, key, session_id).await?;
    sqlx::query(
        "INSERT INTO external_sessions(lane_key, goal, send_key, cursor_revision, cursor_text) VALUES(?,?,?,?,?)",
    )
    .bind(key)
    .bind(goal)
    .bind(format!("ext-{key}"))
    .bind(&baseline.revision)
    .bind(&baseline.screen)
    .execute(pool)
    .await?;
    for (index, line) in baseline.history.iter().enumerate() {
        sqlx::query("INSERT OR IGNORE INTO external_session_items(lane_key, item_id) VALUES(?,?)")
            .bind(key)
            .bind(format!("h{index}:{}", compact(line, 80)))
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub fn snapshot_from_read(value: &serde_json::Value) -> PaneSnapshot {
    PaneSnapshot {
        revision: value
            .pointer("/session/screen/revision")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_owned(),
        screen: value
            .pointer("/session/screen/text")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_owned(),
        history: value
            .pointer("/session/history")
            .and_then(|item| item.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::session::SessionKey;

    #[test]
    fn an_unchanged_revision_adds_no_screen_text_and_a_suffix_is_the_diff() {
        assert_eq!(screen_diff("hello", "hello\nnext"), "\nnext");
        assert_eq!(screen_diff("", "hello"), "");
    }

    #[tokio::test]
    async fn adopting_a_pane_with_a_claim_line_on_screen_claims_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        let lead =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1").storage_key();
        let baseline = PaneSnapshot {
            revision: "1".into(),
            screen: "old [CLAIM_DONE] ext-1 | historical".into(),
            history: vec!["[CLAIM_DONE] ext-1 | historical".into()],
        };
        adopt(
            &pool,
            AdoptRequest {
                key: "ext-1",
                goal: "goal",
                lead: &lead,
                cwd: "/tmp",
                session_id: "pane",
                done_signals: "file marker",
                baseline: &baseline,
            },
        )
        .await
        .unwrap();
        let stored: (String, Option<String>) =
            sqlx::query_as("SELECT status, claim_evidence FROM lanes WHERE key = 'ext-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, ("working".to_owned(), None));
    }
}
