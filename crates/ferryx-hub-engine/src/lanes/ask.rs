//! `lane_ask`: a worker's typed question for the owner.
//!
//! The worker calls the hub tool from its own pane's connection, so the question is a typed
//! event the hub attributes to the lane's bound session; it is never read off the screen. It is
//! recorded as a `waiting` lane report (the lane waits on the owner: no reminder, stall or stuck
//! alert) and holds a settled supervisor run for the owner instead of grading it
//! ([`crate::supervisor::completion`]). A later report of any other kind answers it.
use sqlx::SqlitePool;

use super::evidence::{self, RemoteVerifier, ReportError, ReportInput, ReportKind, Reporter};

/// The longest question a worker may ask, in characters.
pub const MAX_QUESTION_CHARS: usize = 2_000;

/// Records `question` from `reporter` (the lane's own pane or its bound session) for `lane_key`.
pub async fn ask(
    pool: &SqlitePool,
    reporter: &Reporter,
    verifier: &dyn RemoteVerifier,
    lane_key: &str,
    question: &str,
    now_ms: i64,
) -> Result<evidence::ReportOutcome, ReportError> {
    let question = question.trim();
    if question.is_empty() || question.chars().count() > MAX_QUESTION_CHARS {
        return Err(ReportError::Invalid(format!(
            "question must be 1-{MAX_QUESTION_CHARS} characters"
        )));
    }
    let input = ReportInput {
        lane_key,
        kind: ReportKind::Waiting,
        text: question,
        files: &[],
        receipts: &[],
    };
    evidence::report(pool, reporter, verifier, &input, now_ms).await
}

/// The question the lane's worker asked at or after `since_ms` and nothing it reported since
/// answered: its newest report is a typed `waiting` report. `None` when there is none.
pub async fn open_question(
    pool: &SqlitePool,
    lane_key: &str,
    since_ms: i64,
) -> sqlx::Result<Option<String>> {
    let newest: Option<(String, String)> = sqlx::query_as(
        "SELECT kind, text FROM lane_reports
          WHERE lane_key = ? AND created_at_ms >= ?
          ORDER BY created_at_ms DESC, id DESC LIMIT 1",
    )
    .bind(lane_key)
    .bind(since_ms)
    .fetch_optional(pool)
    .await?;
    Ok(newest
        .filter(|(kind, _)| kind == ReportKind::Waiting.as_str())
        .map(|(_, text)| text))
}
