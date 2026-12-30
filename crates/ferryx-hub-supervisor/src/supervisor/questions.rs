//! Durable owner clarification questions for supervisor work submissions.
//!
//! One rule says which question an owner message answers, for every channel ([`bind`]):
//!
//! - A message that names a question (its id, or a reply to a message that shows it) is about that
//!   question, whatever was said since. Words that pick no option are read as words for it: they
//!   hint at a project ([`pending_project`]) or the model decides. It never answers another
//!   question: while the one its answer led to ([`QuestionDraft::follows`]) is open, a message that
//!   names the answered one is an ordinary message ([`pointed_at`]). Any other question that is
//!   done refuses an answer. A reply to any other message answers no question.
//! - A messenger's post shows a question by the link recorded when it was posted
//!   ([`crate::chat::posts`]), never by what its text looks like: a list of the same projects is no
//!   question. A question shown again has a second post, and a reply to either answers it.
//! - Otherwise a message is an answer only when all of it is one: an option's number, id or name,
//!   also as `2번`, `the X one` or `X로` ([`exact_option`]); and only of the question shown
//!   by the newest thing the supervisor had posted in the message's [`Conversation`] when
//!   the hub received it ([`last_asked`]). A sentence that mentions a project is new work and
//!   closes nothing. A question of another conversation is never read or changed.
//! - A message in a messenger's thread names the whole thread, not one message of it: below a
//!   question it answers that question while nothing else was posted there, and else the question
//!   posted there last.
//! - An answer that needs a further choice moves its work to the next question ([`ask`]). Both
//!   are one unit until the reply showing the next question is delivered: a turn cut off before
//!   that takes the next question back and opens the answered one again ([`settle_turn`]).
pub use super::turns::Reference;
pub use super::{require_answered_by, source_id};
pub use crate::chat::posts::{asked_in, note_first_message, question_ids};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use super::admission::{ActorContext, AdmissionError, SubmitWork};
use super::orchestration::PlanPart;
use super::{ChannelProvider, SupervisorError};
use crate::chat::session::SessionKey;
use crate::storage::WriteTx as _;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuestionOption {
    pub id: String,
    pub name: String,
    /// Where the option lives, shown after its name: a checkout path for a project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuestionDraft {
    pub work: SubmitWork,
    /// The parts the work is split into; empty for a single goal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<PlanPart>,
    pub supervisor_id: String,
    pub owner_principal: String,
    pub adapter: ChannelProvider,
    pub conversation_id: String,
    pub channel_id: String,
    pub thread_id: String,
    pub missing: String,
    /// The source ([`source_of`]) of the message whose turn asked this question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<String>,
    /// The question whose answer led to this one, whose work moved here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows: Option<String>,
}

/// Records the open question `draft` waits for and returns its id and text. It replaces a
/// question the same message asked before (a run cut off, or an earlier submit of the turn). In
/// the same transaction the work of the question it follows moves to it: that question must
/// still be answered by this message, so a stop that opened it again leaves nothing to ask.
pub async fn ask(
    pool: &SqlitePool,
    draft: &QuestionDraft,
    options: &[QuestionOption],
) -> Result<(String, String), AdmissionError> {
    let question_id = uuid::Uuid::new_v4().to_string();
    let created_at = chrono::Utc::now().to_rfc3339();
    let options_json = serde_json::to_string(options)
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))?;
    let draft_json = serde_json::to_string(draft)
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))?;
    let mut tx = pool.begin_write().await?;
    if let Some(asked_by) = &draft.asked_by {
        if let Some(follows) = &draft.follows {
            require_answered_by(&mut tx, follows, asked_by).await?;
        }
        sqlx::query(
            "DELETE FROM supervisor_questions
              WHERE status = 'open' AND owner_principal = ?
                AND json_extract(draft_json, '$.asked_by') = ?",
        )
        .bind(&draft.owner_principal)
        .bind(asked_by)
        .execute(&mut *tx)
        .await?;
    }
    // No option is recommended when the question is asked: only the model recommends one,
    // with its reason ([`recommend`]). The hub never picks one for it.
    sqlx::query(
        "INSERT INTO supervisor_questions(question_id, supervisor_id, owner_principal, adapter,
         conversation_id, channel_id, thread_id, missing, options_json, draft_json, recommended_index, status, created_at)
         VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, 'open', ?)",
    )
    .bind(&question_id)
    .bind(&draft.supervisor_id)
    .bind(&draft.owner_principal)
    .bind(draft.adapter.as_str())
    .bind(&draft.conversation_id)
    .bind(&draft.channel_id)
    .bind(&draft.thread_id)
    .bind(&draft.missing)
    .bind(options_json)
    .bind(draft_json)
    .bind(created_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let message = render(&question_id, &draft.missing, options, None);
    Ok((question_id, message))
}

/// The model's recommendation for one question: the option (1-based, as the owner reads the
/// list) and why, in one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recommendation {
    pub option: usize,
    pub reason: String,
}

/// Longest reason a recommendation may carry; it is one line on a phone.
pub const RECOMMENDATION_REASON_CHARS: usize = 200;

/// The question as every surface shows it (Slack, Discord, Telegram and the app transcript):
/// the numbered options, and the model's recommendation with its reason when it gave one.
pub fn render(
    question_id: &str,
    missing: &str,
    options: &[QuestionOption],
    recommendation: Option<&Recommendation>,
) -> String {
    let asked = format!("choose the {missing}:");
    render_asked(question_id, &asked, options, recommendation)
}

fn render_asked(
    question_id: &str,
    asked: &str,
    options: &[QuestionOption],
    recommendation: Option<&Recommendation>,
) -> String {
    let mut lines = vec![format!("Question {question_id}: {asked}")];
    for (index, option) in options.iter().enumerate() {
        let mut line = format!("{}. {}", index + 1, option.name);
        if let Some(path) = &option.path {
            line.push_str(&format!(" ({path})"));
        }
        if recommendation.is_some_and(|recommended| recommended.option == index + 1) {
            line.push_str(" (recommended)");
        }
        lines.push(line);
    }
    if let Some(recommended) = recommendation {
        lines.push(format!(
            "Recommended: {}. {}",
            recommended.option, recommended.reason
        ));
    }
    lines.join("\n")
}

/// The stored question `question_id` as the owner reads it, to show it once more.
pub(super) async fn render_stored(
    conn: &mut SqliteConnection,
    question_id: &str,
) -> sqlx::Result<String> {
    type Row = (String, String, Option<i64>, Option<String>, Option<String>);
    let (missing, options, index, reason, title): Row = sqlx::query_as(
        "SELECT missing, options_json, recommended_index, recommendation_reason,
                json_extract(draft_json, '$.work.title')
           FROM supervisor_questions WHERE question_id = ?",
    )
    .bind(question_id)
    .fetch_one(conn)
    .await?;
    let options: Vec<QuestionOption> =
        serde_json::from_str(&options).map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
    let recommendation = index.zip(reason).and_then(|(index, reason)| {
        let option = usize::try_from(index).ok()?;
        Some(Recommendation { option, reason })
    });
    Ok(match title.filter(|_| missing == CORE_QUESTION) {
        // The core's own question is its title.
        Some(asked) => render_asked(question_id, &asked, &options, recommendation.as_ref()),
        None => render(question_id, &missing, &options, recommendation.as_ref()),
    })
}

/// The note a reply carries while a submit waits for the owner's choice: what is missing, how
/// to answer, then `detail`, which carries the numbered options ([`render`]) when the question
/// was asked.
pub fn not_registered_note(missing: &str, detail: &str) -> String {
    let korean_missing = match missing {
        "project" => "프로젝트",
        "host" => "호스트",
        other => other,
    };
    let lead = crate::locale::text(
        &format!("아직 등록되지 않았어요. 먼저 {korean_missing}를 골라 주세요. 번호나 이름으로 답하면 돼요."),
        &format!("Not registered yet: choose the {missing} first. Answer with a number or a name."),
    );
    format!("{lead}\n{}", detail.trim())
}

/// Shortest answer and name a typo-tolerant match ([`names_closely`]) compares: shorter names
/// are a few edits from almost anything.
pub const CLOSE_MATCH_MIN_CHARS: usize = 4;

/// Names shorter than this tolerate one typo only; longer ones two.
const TWO_TYPO_MIN_CHARS: usize = 6;

/// Everyday replies that are never a typo of a project name, however close they are to one
/// (`done` is one edit from `dome`, `fine` two from `pane`).
const COMMON_REPLIES: &[&str] = &[
    "again", "all", "any", "both", "cancel", "check", "close", "continue", "done", "fine", "fix",
    "good", "great", "help", "here", "later", "maybe", "more", "next", "nice", "none", "nope",
    "okay", "open", "please", "ready", "right", "same", "start", "stop", "sure", "thank", "thanks",
    "that", "there", "this", "wait", "what", "when", "where", "which", "with", "wrong", "yeah",
    "yep", "yes",
];

/// Replies that confirm the recommended option of a question.
const AFFIRMATIVE_REPLIES: &[&str] = &[
    "yes", "y", "ok", "okay", "sure", "confirm", "go", "네", "예", "응", "그래", "좋아", "확인",
    "진행",
];

/// Whether `answer` confirms (`yes`, `네`, ...), ignoring case and trailing punctuation.
pub fn is_affirmative(answer: &str) -> bool {
    let answer = answer
        .trim()
        .trim_end_matches(['.', '!', '~'])
        .to_lowercase();
    AFFIRMATIVE_REPLIES.contains(&answer.as_str())
}

/// Whether the owner's `answer` names `name` with a typo (case-insensitive): one edit for a
/// name shorter than six characters, two for a longer one, so `feryx` names `ferryx`. The
/// answer must be one word of [`CLOSE_MATCH_MIN_CHARS`] or more that is not an everyday reply
/// (`done`, `fine`, `yes`, ...).
pub fn names_closely(answer: &str, name: &str) -> bool {
    let answer = answer.trim().to_lowercase();
    if answer.split_whitespace().count() != 1 || COMMON_REPLIES.contains(&answer.as_str()) {
        return false;
    }
    let answer: Vec<char> = answer.chars().collect();
    let name: Vec<char> = name.trim().to_lowercase().chars().collect();
    if answer.len() < CLOSE_MATCH_MIN_CHARS || name.len() < CLOSE_MATCH_MIN_CHARS {
        return false;
    }
    let allowed = if name.len() < TWO_TYPO_MIN_CHARS {
        1
    } else {
        2
    };
    if answer == name || answer.len().abs_diff(name.len()) > allowed {
        return false;
    }
    // Levenshtein distance, one row at a time.
    let mut previous: Vec<usize> = (0..=name.len()).collect();
    for (i, a) in answer.iter().enumerate() {
        let mut current = vec![i + 1; name.len() + 1];
        for (j, b) in name.iter().enumerate() {
            let substitution = previous[j] + usize::from(a != b);
            current[j + 1] = substitution.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        previous = current;
    }
    previous[name.len()] <= allowed
}

/// Option `option` (1-based) of a question as [`render`] shows it, without the recommendation
/// mark: `9. project (/path)`.
pub fn rendered_option(question: &str, option: usize) -> Option<String> {
    let prefix = format!("{option}. ");
    question
        .lines()
        .find(|line| line.starts_with(&prefix))
        .map(|line| line.trim_end_matches(" (recommended)").to_owned())
}

/// Why a recommendation was refused. The model reads the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecommendError {
    /// No open question with that id for this owner.
    NotFound,
    /// The option is not one of the question's (1-based).
    OptionOutOfRange {
        options: usize,
    },
    /// The reason is empty, longer than one line or too long.
    Reason,
    Store(String),
}

impl RecommendError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "SUPERVISOR_QUESTION_NOT_FOUND",
            Self::OptionOutOfRange { .. } | Self::Reason => "SUPERVISOR_WORK_INVALID",
            Self::Store(_) => "SUPERVISOR_STORE",
        }
    }
}

impl std::fmt::Display for RecommendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no open question with that id for this owner"),
            Self::OptionOutOfRange { options } => {
                write!(f, "optionIndex must be one of the question's options, 1 to {options}")
            }
            Self::Reason => write!(
                f,
                "reason must be one non-empty line of at most {RECOMMENDATION_REASON_CHARS} characters"
            ),
            Self::Store(error) => write!(f, "{error}"),
        }
    }
}

impl From<sqlx::Error> for RecommendError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error.to_string())
    }
}

/// Records the model's recommendation for the owner's open question `question_id`: `option`
/// must name one of its options (1-based) and `reason` must be one short line. Returns the
/// question as it was shown before and as it reads now, so a reply that already carries it can
/// show the recommendation.
pub async fn recommend(
    pool: &SqlitePool,
    owner_principal: &str,
    question_id: &str,
    option: usize,
    reason: &str,
) -> Result<(String, String), RecommendError> {
    let reason = reason.trim();
    if reason.is_empty()
        || reason.contains(['\n', '\r'])
        || reason.chars().count() > RECOMMENDATION_REASON_CHARS
    {
        return Err(RecommendError::Reason);
    }
    let row: Option<(String, String, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT missing, options_json, recommended_index, recommendation_reason FROM supervisor_questions
         WHERE question_id = ? AND owner_principal = ? AND status = 'open'",
    )
    .bind(question_id)
    .bind(owner_principal)
    .fetch_optional(pool)
    .await?;
    let Some((missing, options_json, previous_index, previous_reason)) = row else {
        return Err(RecommendError::NotFound);
    };
    let options: Vec<QuestionOption> = serde_json::from_str(&options_json)
        .map_err(|error| RecommendError::Store(error.to_string()))?;
    if option == 0 || option > options.len() {
        return Err(RecommendError::OptionOutOfRange {
            options: options.len(),
        });
    }
    let index = i64::try_from(option).map_err(|_| RecommendError::OptionOutOfRange {
        options: options.len(),
    })?;
    let changed = sqlx::query(
        "UPDATE supervisor_questions SET recommended_index = ?, recommendation_reason = ?
         WHERE question_id = ? AND owner_principal = ? AND status = 'open'",
    )
    .bind(index)
    .bind(reason)
    .bind(question_id)
    .bind(owner_principal)
    .execute(pool)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(RecommendError::NotFound);
    }
    let before = previous_index
        .zip(previous_reason)
        .and_then(|(index, reason)| {
            Some(Recommendation {
                option: usize::try_from(index).ok()?,
                reason,
            })
        });
    let shown = render(question_id, &missing, &options, before.as_ref());
    let now = render(
        question_id,
        &missing,
        &options,
        Some(&Recommendation {
            option,
            reason: reason.to_owned(),
        }),
    );
    Ok((shown, now))
}

/// Replaces the question text `shown` with `now` in a turn's outcomes, so the reply that
/// carries the question shows the recommendation the model gave after asking it.
pub fn show_recommendation(
    outcomes: &mut [super::admission::SubmitOutcome],
    shown: &str,
    now: &str,
) -> bool {
    let mut replaced = false;
    for outcome in outcomes {
        if let super::admission::SubmitOutcome::NeedsChoice { detail, .. } = outcome {
            if detail.contains(shown) {
                *detail = detail.replacen(shown, now, 1);
                replaced = true;
            }
        }
    }
    replaced
}

/// An owner's answer to an open question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    /// The submit the question held.
    pub draft: QuestionDraft,
    /// The chosen option's id (a repository picked from disk is registered as a project).
    pub selected: String,
    /// The answer was a typo of the option's name, not the name or its number: the reply says
    /// which option was taken.
    pub by_typo: bool,
}

/// How a question names `actor`'s message, which asked it (`asked_by`) or answered it
/// (`answered_by`).
pub fn source_of(actor: &ActorContext) -> String {
    source_id(actor.source_adapter, &actor.source_message_id)
}

/// The question `actor`'s message answered last, when it answered one: a turn run again finds
/// here what its first run answered. A question of the core that the message only closed has no
/// answer.
pub async fn answered_by(
    pool: &SqlitePool,
    actor: &ActorContext,
) -> Result<Option<String>, AdmissionError> {
    let question_id: Option<String> = sqlx::query_scalar(
        "SELECT question_id FROM supervisor_questions
          WHERE owner_principal = ? AND answered_by = ? AND status = 'answered'
            AND NOT (missing = ? AND answered_body IS NULL)
          ORDER BY answered_at DESC LIMIT 1",
    )
    .bind(&actor.principal)
    .bind(source_of(actor))
    .bind(CORE_QUESTION)
    .fetch_optional(pool)
    .await?;
    Ok(question_id)
}

/// How a turn ended, for the questions its message answered and asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEnded {
    /// The owner got its reply, so the questions it asked are his to answer.
    Completed,
    /// It was cut off and the same message runs again: that run finishes the answer it recorded
    /// and asks what it needs anew.
    RunsAgain,
    /// It failed for good, or the hub answers in its place: nothing it asked was shown and nothing
    /// finishes it. What the hub says about that shows the question it was answering.
    Cut,
    /// As [`Self::Cut`] for a turn that ends without a word to the owner: a stopped one, or one
    /// that failed for good in the app.
    /// The question it opens again is shown once more if something newer hides it
    /// ([`take_hidden`]).
    Stopped,
}

/// Settles the questions of the message `source_message_id` once its turn ended. A question it
/// asked is taken back unless the owner read it. An answer that became neither work nor a further
/// question is opened again when no run follows, so its owner may answer again instead of being
/// refused as stale. `adapter` and `source_message_id` name the message's owner request.
pub async fn settle_turn(
    conn: &mut SqliteConnection,
    adapter: &str,
    source_message_id: &str,
    ended: TurnEnded,
) -> sqlx::Result<()> {
    settle_source(conn, &request_source(adapter, source_message_id), ended).await
}

/// The source ([`source_of`]) of the message of the owner request `source_message_id` of
/// `adapter`.
pub(super) fn request_source(adapter: &str, source_message_id: &str) -> String {
    if APP_CLIENTS.contains(&adapter) {
        let app = super::app_work::APP_CHANNEL;
        return format!("desktop:{app}:{source_message_id}");
    }
    format!("{adapter}:{source_message_id}")
}

/// [`settle_turn`] for the message `request_id` of the supervisor chat thread `thread_id`. Such a
/// turn has no owner request and never runs again.
pub async fn settle_chat_turn(
    conn: &mut SqliteConnection,
    thread_id: &str,
    request_id: &str,
    ended: TurnEnded,
) -> sqlx::Result<()> {
    let source = format!("desktop:chat:{thread_id}:{request_id}");
    settle_source(conn, &source, ended).await
}

/// [`settle_chat_turn`] for a turn the owner stopped after it wrote `partial`, which the thread
/// keeps: a question the turn asked and `partial` shows is his to answer, and nothing else is.
/// Returns that question's text when `partial` does not carry its id, for the caller to add: the
/// stored post shows a question by its id only ([`newest_post`]).
pub async fn settle_stopped_chat_turn(
    conn: &mut SqliteConnection,
    thread_id: &str,
    request_id: &str,
    partial: &str,
) -> sqlx::Result<Option<String>> {
    let asked: Vec<(String, String)> = sqlx::query_as(
        "SELECT question_id, options_json FROM supervisor_questions
          WHERE status = 'open' AND json_extract(draft_json, '$.asked_by') = ?",
    )
    .bind(format!("desktop:chat:{thread_id}:{request_id}"))
    .fetch_all(&mut *conn)
    .await?;
    let read = asked
        .into_iter()
        .find(|(question_id, options)| shows(partial, question_id, options));
    let ended = match read {
        Some(_) => TurnEnded::Completed,
        None => TurnEnded::Stopped,
    };
    settle_chat_turn(conn, thread_id, request_id, ended).await?;
    match read {
        Some((question_id, _)) if !partial.contains(&question_id) => {
            render_stored(conn, &question_id).await.map(Some)
        }
        _ => Ok(None),
    }
}

async fn settle_source(
    conn: &mut SqliteConnection,
    source: &str,
    ended: TurnEnded,
) -> sqlx::Result<()> {
    if ended == TurnEnded::Completed {
        // From now on a late stop of this message takes nothing back.
        sqlx::query(
            "UPDATE supervisor_questions
                SET draft_json = json_set(draft_json, '$.delivered', json('true'))
              WHERE json_extract(draft_json, '$.asked_by') = ?",
        )
        .bind(source)
        .execute(&mut *conn)
        .await?;
    } else {
        // Also one the turn asked and answered itself (a taken recommendation) without work.
        match source.split_once(':') {
            Some((src_adapter, src_message_id)) => {
                sqlx::query(
                    "DELETE FROM supervisor_questions
                      WHERE json_extract(draft_json, '$.asked_by') = ?1
                        AND json_extract(draft_json, '$.delivered') IS NULL
                        AND (status = 'open'
                             OR (status = 'answered' AND answered_by = ?1
                                 AND NOT EXISTS (
                                     SELECT 1 FROM supervisor_requests r
                                      WHERE r.owner_principal = supervisor_questions.owner_principal
                                        AND r.source_adapter = ?2
                                        AND r.source_message_id = ?3)))",
                )
                .bind(source)
                .bind(src_adapter)
                .bind(src_message_id)
                .execute(&mut *conn)
                .await?;
            }
            None => {
                sqlx::query(
                    "DELETE FROM supervisor_questions
                      WHERE json_extract(draft_json, '$.asked_by') = ?1
                        AND json_extract(draft_json, '$.delivered') IS NULL
                        AND (status = 'open'
                             OR (status = 'answered' AND answered_by = ?1
                                 AND NOT EXISTS (
                                     SELECT 1 FROM supervisor_requests r
                                      WHERE r.owner_principal = supervisor_questions.owner_principal
                                        AND r.source_adapter || ':' || r.source_message_id = ?1)))",
                )
                .bind(source)
                .execute(&mut *conn)
                .await?;
            }
        }
    }
    if ended != TurnEnded::RunsAgain {
        reopen_answer(conn, source, ended).await?;
    }
    Ok(())
}

/// Opens the question the message `source` answered, unless its work was admitted or moved to a
/// question that message asked. A completed turn took the answer to a question of the core. When it
/// opened again is kept for the reply to a stop ([`shown_to`]), and the message of a turn that
/// ended without a word for [`take_hidden`].
async fn reopen_answer(
    conn: &mut SqliteConnection,
    source: &str,
    ended: TurnEnded,
) -> sqlx::Result<()> {
    let completed = ended == TurnEnded::Completed;
    let reopened_at = chrono::Utc::now().to_rfc3339();
    let unseen = (ended == TurnEnded::Stopped).then_some(source);
    match source.split_once(':') {
        Some((src_adapter, src_message_id)) => {
            sqlx::query(
                "UPDATE supervisor_questions
                    SET status = 'open', answered_at = NULL, answered_by = NULL, answered_body = NULL,
                        answered_option = NULL,
                        draft_json = json_set(draft_json, '$.reopened', ?4, '$.unseen', ?5)
                  WHERE status = 'answered' AND answered_by = ?1
                    AND NOT (?2 AND missing = ?3)
                    AND NOT EXISTS (
                        SELECT 1 FROM supervisor_requests r
                         WHERE r.owner_principal = supervisor_questions.owner_principal
                           AND r.source_adapter = ?6
                           AND r.source_message_id = ?7)
                    AND NOT EXISTS (
                        SELECT 1 FROM supervisor_questions next
                         WHERE next.question_id <> supervisor_questions.question_id
                           AND json_extract(next.draft_json, '$.asked_by') = ?1)",
            )
            .bind(source)
            .bind(completed)
            .bind(CORE_QUESTION)
            .bind(reopened_at)
            .bind(unseen)
            .bind(src_adapter)
            .bind(src_message_id)
            .execute(conn)
            .await?;
        }
        None => {
            sqlx::query(
                "UPDATE supervisor_questions
                    SET status = 'open', answered_at = NULL, answered_by = NULL, answered_body = NULL,
                        answered_option = NULL,
                        draft_json = json_set(draft_json, '$.reopened', ?4, '$.unseen', ?5)
                  WHERE status = 'answered' AND answered_by = ?1
                    AND NOT (?2 AND missing = ?3)
                    AND NOT EXISTS (
                        SELECT 1 FROM supervisor_requests r
                         WHERE r.owner_principal = supervisor_questions.owner_principal
                           AND r.source_adapter || ':' || r.source_message_id = ?1)
                    AND NOT EXISTS (
                        SELECT 1 FROM supervisor_questions next
                         WHERE next.question_id <> supervisor_questions.question_id
                           AND json_extract(next.draft_json, '$.asked_by') = ?1)",
            )
            .bind(source)
            .bind(completed)
            .bind(CORE_QUESTION)
            .bind(reopened_at)
            .bind(unseen)
            .execute(conn)
            .await?;
        }
    }
    Ok(())
}

/// Where an open question is shown once more ([`take_hidden`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Spot {
    Messenger(SessionKey),
    /// The dashboard session the message that answered it was typed in.
    Dashboard(SessionKey),
    /// The app transcript.
    App,
    /// A supervisor chat thread of the panel.
    Chat(String),
}

/// An open question that a turn gave back without a word to the owner ([`TurnEnded::Stopped`]).
#[derive(sqlx::FromRow)]
struct Unseen {
    question_id: String,
    adapter: String,
    conversation_id: String,
    channel_id: String,
    thread_id: String,
    created_at: String,
    /// The source ([`source_of`]) of the message whose turn it was.
    source: String,
}

/// Whether a question waits for [`take_hidden`].
pub(super) async fn any_unseen(pool: &SqlitePool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_questions
          WHERE status = 'open' AND json_extract(draft_json, '$.unseen') IS NOT NULL)",
    )
    .fetch_one(pool)
    .await
}

/// Takes the questions that turns gave back without a word to the owner and that something newer
/// hides in their conversation: the text to post there, one per place, for the caller to store in
/// the same transaction. The owner believes such a question answered, so it is never left behind a
/// newer post, however late its turn settled; each is taken once. The text also carries the
/// questions of the post it follows, which it would hide in turn. The newest is last.
pub(super) async fn take_hidden(
    conn: &mut SqliteConnection,
) -> Result<Vec<(Spot, String)>, AdmissionError> {
    let unseen: Vec<Unseen> = sqlx::query_as(
        "SELECT question_id, adapter, conversation_id, channel_id,
                COALESCE(thread_id, '') AS thread_id, created_at,
                json_extract(draft_json, '$.unseen') AS source
           FROM supervisor_questions
          WHERE status = 'open' AND json_extract(draft_json, '$.unseen') IS NOT NULL
          ORDER BY rowid",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut spots: Vec<(Spot, Vec<String>)> = Vec::new();
    for question in unseen {
        let Some((spot, mut post)) = newest_beside(conn, &question).await? else {
            continue;
        };
        if post.contains(&question.question_id) {
            continue;
        }
        match spots.iter_mut().find(|(at, _)| *at == spot) {
            Some((_, shown)) => shown.push(question.question_id),
            None => {
                post.push(question.question_id);
                spots.push((spot, post));
            }
        }
    }
    let mut hidden = Vec::with_capacity(spots.len());
    for (spot, shown) in spots {
        let open: Vec<String> = sqlx::query_scalar(
            "SELECT question_id FROM supervisor_questions
              WHERE status = 'open' AND question_id IN (SELECT value FROM json_each(?))
              ORDER BY rowid",
        )
        .bind(serde_json::json!(shown).to_string())
        .fetch_all(&mut *conn)
        .await?;
        let lead = crate::locale::text(
            "끝내지 못한 답변이 처리하던 질문이 다시 열렸습니다. 다시 답해 주세요.",
            "A reply that was not finished left this question open. Please answer it again.",
        );
        let questions = show(conn, &open).await?;
        hidden.push((spot, format!("{lead}\n\n{questions}")));
    }
    Ok(hidden)
}

/// Where the newest post beside `question` is, and the questions that post shows. `None` when
/// nothing was posted there.
async fn newest_beside(
    conn: &mut SqliteConnection,
    question: &Unseen,
) -> Result<Option<(Spot, Vec<String>)>, AdmissionError> {
    let now = chrono::Utc::now();
    let since = question.created_at.as_str();
    let adapter: ChannelProvider = question.adapter.parse()?;
    if adapter != ChannelProvider::DESKTOP {
        let Some(messenger) = crate::chat::adapter::adapter_for(adapter.as_str()) else {
            return Ok(None);
        };
        let direct = messenger.is_direct(&question.channel_id);
        let key = if direct || !question.thread_id.is_empty() {
            question.conversation_id.clone()
        } else {
            String::new()
        };
        let conversation = Conversation {
            adapter,
            channel_id: question.channel_id.clone(),
            thread_id: question.thread_id.clone(),
            key,
            direct,
            place: question.thread_id.clone(),
        };
        let newest = newest_sent(conn, &conversation, since, now).await?;
        return Ok(newest.map(|(thread, post)| {
            let thread = (!thread.is_empty()).then_some(thread);
            let session = messenger.notice_session(&question.channel_id, thread);
            (Spot::Messenger(session), post)
        }));
    }
    let conversation = Conversation::channel(adapter, &question.channel_id);
    let dashboard = match question.source.strip_prefix("desktop:app:") {
        Some(request) => dashboard_of(conn, request).await?,
        None => None,
    };
    let session = dashboard.as_ref().map(SessionKey::storage_key);
    let post = newest_post_by(conn, &conversation, session, since, now).await?;
    let spot = match dashboard {
        Some(key) => Spot::Dashboard(key),
        None if question.channel_id == super::app_work::APP_CHANNEL => Spot::App,
        None => Spot::Chat(question.channel_id.clone()),
    };
    Ok(post.map(|post| (spot, post)))
}

/// The dashboard session the app request `request` was typed in.
async fn dashboard_of(
    conn: &mut SqliteConnection,
    request: &str,
) -> Result<Option<SessionKey>, AdmissionError> {
    let key: Option<Option<String>> = sqlx::query_scalar(
        "SELECT json_extract(resume_json, '$.dashboard.key') FROM owner_answer_obligations
          WHERE source_message_id = ? AND adapter IN (SELECT value FROM json_each(?))
          ORDER BY id LIMIT 1",
    )
    .bind(request)
    .bind(serde_json::json!(APP_CLIENTS).to_string())
    .fetch_optional(conn)
    .await?;
    key.flatten()
        .map(|key| serde_json::from_str(&key))
        .transpose()
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))
}

/// The text of the questions `shown`, for a post that is on its way to the owner: none of them
/// waits for [`take_hidden`] any more.
async fn show(conn: &mut SqliteConnection, shown: &[String]) -> sqlx::Result<String> {
    let mut texts = Vec::with_capacity(shown.len());
    for question_id in shown {
        texts.push(render_stored(conn, question_id).await?);
    }
    sqlx::query(
        "UPDATE supervisor_questions SET draft_json = json_remove(draft_json, '$.unseen')
          WHERE question_id IN (SELECT value FROM json_each(?))
            AND json_extract(draft_json, '$.unseen') IS NOT NULL",
    )
    .bind(serde_json::json!(shown).to_string())
    .execute(conn)
    .await?;
    Ok(texts.join("\n\n"))
}

/// Refuses to go on with `actor`'s message, whose turn ended while its tool call ran: the question
/// `asked` that the call recorded after the turn ended goes, because no reply shows it, and the
/// question the message answered opens again. A turn still in flight after either write needs no
/// call of this: it leaves the registry before it is settled, so its settle sees the write
/// ([`settle_turn`]).
pub async fn withdraw(
    pool: &SqlitePool,
    actor: &ActorContext,
    asked: Option<&str>,
) -> AdmissionError {
    let undone: sqlx::Result<()> = async {
        let mut tx = pool.begin_write().await?;
        if let Some(question_id) = asked {
            sqlx::query("DELETE FROM supervisor_questions WHERE question_id = ?")
                .bind(question_id)
                .execute(&mut *tx)
                .await?;
        }
        reopen_answer(&mut tx, &source_of(actor), TurnEnded::Stopped).await?;
        tx.commit().await
    }
    .await;
    match undone {
        Ok(()) => {
            // The turn is over, so nothing else tells the owner that his question is open.
            Box::pin(super::obligations::show_reopened(pool)).await;
            AdmissionError::Refused {
                code: "SUPERVISOR_WORK_STALE",
                message: "the turn of this message ended; nothing was started".into(),
            }
        }
        Err(error) => error.into(),
    }
}

/// Opens the question `actor`'s message answered again while its turn goes on ([`reopen_answer`]).
pub async fn reopen(pool: &SqlitePool, actor: &ActorContext) -> Result<(), AdmissionError> {
    let mut conn = pool.acquire().await?;
    reopen_answer(&mut conn, &source_of(actor), TurnEnded::Completed).await?;
    Ok(())
}

/// `actor`'s message went to work that already runs, so neither a question it answered without
/// admitting that question's work nor one an earlier run of it asked asks anything any more.
pub async fn supersede_unfinished(
    pool: &SqlitePool,
    actor: &ActorContext,
) -> Result<(), AdmissionError> {
    sqlx::query(
        "UPDATE supervisor_questions SET status = 'superseded'
          WHERE owner_principal = ?1
            AND ((status = 'answered' AND answered_by = ?2)
                 OR (status = 'open' AND json_extract(draft_json, '$.asked_by') = ?2))
            AND NOT EXISTS (
                SELECT 1 FROM supervisor_requests r
                 WHERE r.owner_principal = ?1
                   AND r.source_adapter || ':' || r.source_message_id = ?2)",
    )
    .bind(&actor.principal)
    .bind(source_of(actor))
    .execute(pool)
    .await?;
    Ok(())
}

/// One conversation of the owner. Its questions are answered in it and nowhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    adapter: ChannelProvider,
    channel_id: String,
    /// The thread, empty in a direct message ([`Conversation::threaded`]) and in a channel without
    /// threads.
    thread_id: String,
    /// The key a threaded chat's question asked in exactly this place is stored under, else empty.
    key: String,
    /// The owner's direct chat of a messenger with threads.
    direct: bool,
    /// The thread the message itself is in, empty at the top level.
    place: String,
}

impl Conversation {
    /// The conversation of a channel without threads: the app, a chat thread of the panel, a
    /// Telegram chat or a Discord channel.
    pub fn channel(adapter: ChannelProvider, channel_id: &str) -> Self {
        Self {
            adapter,
            channel_id: channel_id.to_owned(),
            thread_id: String::new(),
            key: String::new(),
            direct: false,
            place: String::new(),
        }
    }

    /// The conversation of the scope `key` in `thread_id` of `channel_id` of a messenger with
    /// threads. The thread under a question of a direct message
    /// ([`crate::chat::adapter::ChannelAdapter::is_direct`]) is that direct message: the owner is
    /// told to answer there, and may as well answer below it. Every other thread is a
    /// conversation of its own.
    pub async fn threaded(
        pool: &SqlitePool,
        owner: &str,
        adapter: ChannelProvider,
        key: String,
        channel_id: &str,
        thread_id: &str,
    ) -> Result<Self, AdmissionError> {
        let direct = crate::chat::adapter::adapter_for(adapter.as_str())
            .is_some_and(|messenger| messenger.is_direct(channel_id));
        let asked_in: Option<String> = if direct && !thread_id.is_empty() {
            sqlx::query_scalar(
                "SELECT thread_id FROM supervisor_questions
                  WHERE owner_principal = ?4 AND adapter = ?1 AND channel_id = ?2
                    AND question_id IN (
                        SELECT asked.value FROM chat_posts post, json_each(post.asks_json) asked
                         WHERE post.platform = ?1 AND post.channel_id = ?2
                           AND post.message_id = ?3)
                  ORDER BY rowid DESC LIMIT 1",
            )
            .bind(adapter.as_str())
            .bind(channel_id)
            .bind(thread_id)
            .bind(owner)
            .fetch_optional(pool)
            .await?
        } else {
            None
        };
        Ok(Self {
            adapter,
            channel_id: channel_id.to_owned(),
            thread_id: asked_in.unwrap_or_else(|| thread_id.to_owned()),
            key,
            direct,
            place: thread_id.to_owned(),
        })
    }

    pub fn adapter(&self) -> ChannelProvider {
        self.adapter
    }

    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    /// The thread a question asked in this conversation is recorded under.
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    /// Whether `message` is the thread the owner's message is in, not one he replied to.
    fn in_thread(&self, message: &str) -> bool {
        !self.place.is_empty() && self.place == message
    }
}

/// The question an owner message answers ([`bind`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    pub question_id: String,
    /// The owner named the question and picked an option of it, or the question is done: an answer
    /// it does not take is refused. Any other message it does not take is an ordinary one.
    pub named: bool,
    /// The question is open and the message is just an option of it: an answer whatever the model
    /// makes of it.
    pub exact: bool,
}

/// An open or closed question as [`bind`] reads it.
#[derive(sqlx::FromRow)]
struct Asked {
    question_id: String,
    missing: String,
    status: String,
    options_json: String,
    recommended_index: Option<i64>,
    created_at: String,
    /// When it opened again because the turn that answered it was cut off ([`reopen_answer`]).
    reopened: Option<String>,
}

impl Asked {
    fn options(&self) -> Result<Vec<QuestionOption>, AdmissionError> {
        serde_json::from_str(&self.options_json)
            .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))
    }

    fn open(&self) -> bool {
        self.status == "open"
    }

    /// The question as one the owner named.
    fn named(self, text: &str) -> Result<Bound, AdmissionError> {
        let options = self.options()?;
        let answer = answer_text(&self.question_id, &options, text);
        let picks = pick_option(&options, self.recommended_index, &answer).is_some();
        let open = self.open();
        Ok(Bound {
            question_id: self.question_id,
            named: picks || !open,
            exact: picks && open,
        })
    }

    /// The question as the one the owner's bare words answer; `None` when they pick nothing.
    fn unnamed(self, text: &str) -> Result<Option<Bound>, AdmissionError> {
        let options = self.options()?;
        // An id that names no question here is about something else, not an answer.
        if question_ids(text).any(|id| !options.iter().any(|option| option.id == id)) {
            return Ok(None);
        }
        let answer = answer_text(&self.question_id, &options, text);
        let exact = exact_option(&options, &answer).is_some();
        let picks = pick_option(&options, self.recommended_index, &answer).is_some();
        Ok(picks.then_some(Bound {
            question_id: self.question_id,
            named: false,
            exact,
        }))
    }
}

const ASKED: &str = "SELECT question_id, missing, status, options_json, recommended_index, \
     created_at, json_extract(draft_json, '$.reopened') AS reopened FROM supervisor_questions";

/// The question shown by the newest thing the supervisor had posted in
/// `conversation` when the hub received `actor`'s message; `None` when that was anything else.
async fn last_asked(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &Conversation,
) -> Result<Option<Asked>, AdmissionError> {
    let open = open_questions(pool, actor, conversation).await?;
    let Some(oldest) = open.last() else {
        return Ok(None);
    };
    match newest_post(pool, actor, conversation, &oldest.created_at).await? {
        Some(post) => Ok(shown(open, &post)),
        None => Ok(None),
    }
}

/// The open questions of `conversation` that `actor`'s own message did not ask, newest first.
async fn open_questions(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &Conversation,
) -> Result<Vec<Asked>, AdmissionError> {
    Ok(sqlx::query_as(&format!(
        "{ASKED}
          WHERE owner_principal = ? AND adapter = ? AND status = 'open'
            AND (conversation_id = ? OR (channel_id = ? AND thread_id = ?))
            AND json_extract(draft_json, '$.asked_by') IS NOT ?
          ORDER BY rowid DESC"
    ))
    .bind(&actor.principal)
    .bind(conversation.adapter.as_str())
    .bind(&conversation.key)
    .bind(&conversation.channel_id)
    .bind(&conversation.thread_id)
    .bind(source_of(actor))
    .fetch_all(pool)
    .await?)
}

/// The question of `open` (newest first) that a post showing the questions `post` shows.
fn shown(open: Vec<Asked>, post: &[String]) -> Option<Asked> {
    open.into_iter()
        .find(|asked| post.contains(&asked.question_id))
}

/// Clients whose requests are messages of the app's own conversation. Their requests are stored
/// under the bare request id; the turn acts on the app's channel
/// ([`super::app_work::OwnerChannel::actor`]).
const APP_CLIENTS: &[&str] = &["desktop", "phone", "cli", "mcp"];

/// The request id of `actor`'s message when it is one of [`APP_CLIENTS`].
fn app_request<'a>(actor: &'a ActorContext, conversation: &Conversation) -> Option<&'a str> {
    let app = actor.source_adapter == ChannelProvider::DESKTOP
        && conversation.channel_id == super::app_work::APP_CHANNEL;
    let source = actor.source_message_id.as_str();
    app.then(|| {
        source
            .split_once(':')
            .map_or(source, |(_, request)| request)
    })
}

/// When the hub received `actor`'s message, and the session of the hub's dashboard it was typed in.
/// A message without a request (a chat turn run directly) was received now.
async fn received(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &Conversation,
) -> Result<(chrono::DateTime<chrono::Utc>, Option<String>), AdmissionError> {
    let source = actor.source_message_id.as_str();
    let row: Option<(String, Option<String>)> = if actor.source_adapter != ChannelProvider::DESKTOP
    {
        sqlx::query_as(
            "SELECT admitted_at, NULL FROM owner_answer_obligations
              WHERE adapter = ? AND source_message_id = ?",
        )
        .bind(actor.source_adapter.as_str())
        .bind(source)
        .fetch_optional(pool)
        .await?
    } else if let Some(request) = app_request(actor, conversation) {
        sqlx::query_as(
            "SELECT admitted_at, json_extract(resume_json, '$.dashboard.key')
               FROM owner_answer_obligations
              WHERE source_message_id = ? AND adapter IN (SELECT value FROM json_each(?))
              ORDER BY id LIMIT 1",
        )
        .bind(request)
        .bind(serde_json::json!(APP_CLIENTS).to_string())
        .fetch_optional(pool)
        .await?
    } else {
        sqlx::query_as(
            "SELECT created_at, NULL FROM supervisor_chat_turns
              WHERE role = 'user' AND thread_id = ?1
                AND 'chat:' || thread_id || ':' || request_id = ?2
              ORDER BY rowid LIMIT 1",
        )
        .bind(&conversation.channel_id)
        .bind(source)
        .fetch_optional(pool)
        .await?
    };
    let Some((at, session)) = row else {
        return Ok((chrono::Utc::now(), None));
    };
    let session = session
        .map(|key| serde_json::from_str::<SessionKey>(&key).map(|key| key.storage_key()))
        .transpose()
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))?;
    Ok((utc(&at)?, session))
}

fn utc(at: &str) -> Result<chrono::DateTime<chrono::Utc>, AdmissionError> {
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|at| at.to_utc())
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))
}

/// The questions shown by the newest thing the supervisor had posted in `conversation` when the
/// hub received `actor`'s message; `None` when it had posted nothing. It is read where every post
/// of that conversation is stored, whoever wrote it: the app transcript, a panel chat's turns or
/// the session a dashboard message was typed in, whose posts show the questions their ids name, or
/// the posts of a messenger ([`crate::chat::posts`]), of which only those since `since` are read.
async fn newest_post(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &Conversation,
    since: &str,
) -> Result<Option<Vec<String>>, AdmissionError> {
    let (received, session) = received(pool, actor, conversation).await?;
    let mut conn = pool.acquire().await?;
    newest_post_by(&mut conn, conversation, session, since, received).await
}

/// [`newest_post`] by the time `received`; `session` is the dashboard session the message was typed
/// in.
async fn newest_post_by(
    conn: &mut SqliteConnection,
    conversation: &Conversation,
    session: Option<String>,
    since: &str,
    received: chrono::DateTime<chrono::Utc>,
) -> Result<Option<Vec<String>>, AdmissionError> {
    if conversation.adapter != ChannelProvider::DESKTOP {
        let newest = newest_sent(conn, conversation, since, received).await?;
        return Ok(newest.map(|(_, post)| post));
    }
    let post: Option<String> = if let Some(session) = session {
        sqlx::query_scalar(
            "SELECT content FROM messages
              WHERE session_key = ? AND role = 'assistant'
                AND julianday(created_at) <= julianday(?)
              ORDER BY sequence DESC LIMIT 1",
        )
        .bind(session)
        .bind(received.to_rfc3339())
        .fetch_optional(conn)
        .await?
    } else if conversation.channel_id == super::app_work::APP_CHANNEL {
        super::transcript::newest_said(conn, received.timestamp_millis()).await?
    } else {
        // What a stopped turn had written so far asks nothing, unless it shows a question.
        sqlx::query_scalar(
            "SELECT content FROM supervisor_chat_turns turn
              WHERE thread_id = ? AND role = 'assistant' AND content <> ''
                AND julianday(created_at) <= julianday(?)
                AND (status <> 'cancelled' OR EXISTS (
                    SELECT 1 FROM supervisor_questions q
                     WHERE instr(turn.content, q.question_id) > 0))
              ORDER BY julianday(created_at) DESC, rowid DESC LIMIT 1",
        )
        .bind(&conversation.channel_id)
        .bind(received.to_rfc3339())
        .fetch_optional(conn)
        .await?
    };
    Ok(post.map(|text| question_ids(&text).map(str::to_owned).collect()))
}

/// [`newest_post`] of a messenger: the last post that reached `conversation`, or the last message
/// of the outbox that may have. At the top level of a direct chat the threads below its questions
/// belong to it; in any thread only that thread counts. Returns the thread it is in, empty at the
/// top level, and the questions it shows.
async fn newest_sent(
    conn: &mut SqliteConnection,
    conversation: &Conversation,
    since: &str,
    received: chrono::DateTime<chrono::Utc>,
) -> Result<Option<(String, Vec<String>)>, AdmissionError> {
    let below: Vec<String> = if conversation.direct && conversation.place.is_empty() {
        sqlx::query_scalar(
            "SELECT post.message_id FROM chat_posts post
              WHERE post.platform = ?1 AND post.channel_id = ?2 AND post.message_id IS NOT NULL
                AND EXISTS (SELECT 1 FROM json_each(post.asks_json) asked
                              JOIN supervisor_questions q ON q.question_id = asked.value
                             WHERE q.thread_id = '')",
        )
        .bind(conversation.adapter.as_str())
        .bind(&conversation.channel_id)
        .fetch_all(&mut *conn)
        .await?
    } else {
        Vec::new()
    };
    let posts: Vec<(Option<String>, String, String)> = sqlx::query_as(
        "SELECT thread_id, posted_at, asks_json FROM chat_posts
          WHERE platform = ? AND channel_id = ? AND julianday(posted_at) >= julianday(?)
          ORDER BY id",
    )
    .bind(conversation.adapter.as_str())
    .bind(&conversation.channel_id)
    .bind(since)
    .fetch_all(&mut *conn)
    .await?;
    // A message whose post has no recorded outcome, or that an older hub posted. One that was found
    // in the chat later counts from when it was sent, not from when it was found.
    let unrecorded: Vec<(String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT session_key, posted_channel, COALESCE(send_uncertain_at, delivered_at),
                COALESCE(asks_json, '[]')
           FROM chat_outbox o
          WHERE platform = ?1 COLLATE NOCASE
            AND (posted_channel = ?2 OR instr(session_key, ':' || ?2 || '|') > 0)
            AND julianday(COALESCE(send_uncertain_at, delivered_at)) >= julianday(?3)
            AND COALESCE(asks_json, '[]') <> ?4
            AND (delivered_at IS NULL OR NOT EXISTS (
                SELECT 1 FROM chat_posts post
                 WHERE post.platform = ?1 AND post.channel_id = ?2
                   AND post.message_id = o.posted_ts))
          ORDER BY id",
    )
    .bind(conversation.adapter.as_str())
    .bind(&conversation.channel_id)
    .bind(since)
    .bind(crate::chat::posts::STATUS_LINE)
    .fetch_all(conn)
    .await?;
    let unrecorded = unrecorded
        .into_iter()
        .filter_map(|(key, channel, at, asks)| {
            // A row under another kind of key names no chat.
            let session = SessionKey::from_storage_key(&key).ok()?;
            let here = session.channel_id == conversation.channel_id
                || channel.as_deref() == Some(conversation.channel_id.as_str());
            here.then_some((session.thread_id, at, asks))
        });
    let mut newest: Option<(chrono::DateTime<chrono::Utc>, String, String)> = None;
    for (thread, at, asks) in posts.into_iter().chain(unrecorded) {
        let thread = thread.as_deref().unwrap_or_default();
        let here = conversation.key.is_empty()
            || thread == conversation.place
            || below.iter().any(|question| question == thread);
        let Ok(at) = utc(&at) else {
            continue;
        };
        if here && at <= received && newest.as_ref().is_none_or(|(before, ..)| at >= *before) {
            newest = Some((at, thread.to_owned(), asks));
        }
    }
    newest
        .map(|(_, thread, asks)| serde_json::from_str(&asks).map(|asks| (thread, asks)))
        .transpose()
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))
}

async fn question(
    pool: &SqlitePool,
    owner: &str,
    question_id: &str,
) -> Result<Option<Asked>, AdmissionError> {
    Ok(sqlx::query_as(&format!(
        "{ASKED} WHERE owner_principal = ? AND question_id = ?"
    ))
    .bind(owner)
    .bind(question_id)
    .fetch_optional(pool)
    .await?)
}

/// The question a message is about when it names `asked`: `asked` itself, or none when its answer
/// led to a question that is still open. What the owner names does not show that one, so his words
/// are an ordinary message.
async fn pointed_at(
    pool: &SqlitePool,
    owner: &str,
    asked: Asked,
) -> Result<Option<Asked>, AdmissionError> {
    if asked.open() {
        return Ok(Some(asked));
    }
    let followed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_questions
          WHERE owner_principal = ? AND status = 'open'
            AND json_extract(draft_json, '$.follows') = ?)",
    )
    .bind(owner)
    .bind(&asked.question_id)
    .fetch_one(pool)
    .await?;
    Ok((!followed).then_some(asked))
}

/// The question `actor`'s message answers in `conversation`, by the rule of this module: the one
/// `reference` or an id in its text names, else, with `unnamed`, the one [`last_asked`] when its
/// words pick an option of it.
pub async fn bind(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &Conversation,
    reference: Option<&Reference>,
    unnamed: bool,
) -> Result<Option<Bound>, AdmissionError> {
    let text = actor.source_body.as_str();
    if let Some(Reference::Question(question_id)) = reference {
        return match question(pool, &actor.principal, question_id).await? {
            Some(asked) => pointed_at(pool, &actor.principal, asked)
                .await?
                .map(|asked| asked.named(text))
                .transpose(),
            // No question of this owner: the answer is refused like a stale one.
            None => Ok(Some(Bound {
                question_id: question_id.clone(),
                named: true,
                exact: false,
            })),
        };
    }
    for question_id in question_ids(text) {
        let here: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_questions
              WHERE question_id = ? AND adapter = ? AND channel_id = ?)",
        )
        .bind(question_id)
        .bind(conversation.adapter.as_str())
        .bind(&conversation.channel_id)
        .fetch_one(pool)
        .await?;
        if !here {
            continue;
        }
        if let Some(asked) = question(pool, &actor.principal, question_id).await? {
            return pointed_at(pool, &actor.principal, asked)
                .await?
                .map(|asked| asked.named(text))
                .transpose();
        }
    }
    if let Some(Reference::Message(message)) = reference {
        let replied: Option<Asked> = sqlx::query_as(&format!(
            "{ASKED}
              WHERE owner_principal = ?1 AND adapter = ?2 AND channel_id = ?3
                AND question_id IN (
                    SELECT asked.value FROM chat_posts post, json_each(post.asks_json) asked
                     WHERE post.platform = ?2 AND post.channel_id = ?3 AND post.message_id = ?4)
              ORDER BY status = 'open' DESC, rowid DESC LIMIT 1"
        ))
        .bind(&actor.principal)
        .bind(conversation.adapter.as_str())
        .bind(&conversation.channel_id)
        .bind(message)
        .fetch_optional(pool)
        .await?;
        let in_thread = conversation.in_thread(message);
        if let Some(asked) = replied {
            let below = match in_thread {
                true => newest_post(pool, actor, conversation, &asked.created_at).await?,
                false => None,
            };
            let asked = match below {
                Some(post) => shown(open_questions(pool, actor, conversation).await?, &post),
                None => pointed_at(pool, &actor.principal, asked).await?,
            };
            let Some(asked) = asked else {
                return Ok(None);
            };
            // Below a question that is done, only an answer to it is one; the rest is new.
            let options = asked.options()?;
            let answer = answer_text(&asked.question_id, &options, text);
            if !asked.open() && exact_option(&options, &answer).is_none() {
                return Ok(None);
            }
            return asked.named(text).map(Some);
        }
        if !in_thread {
            return Ok(None);
        }
    }
    if !unnamed {
        return Ok(None);
    }
    match last_asked(pool, actor, conversation).await? {
        Some(asked) => asked.unnamed(text),
        None => Ok(None),
    }
}

/// The text of every open question that a post answering `actor`'s message without a turn would
/// hide, so that post shows them again: the one the message was sent under (the one it answers by
/// [`bind`], else the one [`last_asked`]), those the newest post shows by now, and those whose
/// answer the stop in force cut off, or the one just lifted when the message is that "resume". The
/// newest is last: a bare number answers it.
pub async fn shown_to(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &Conversation,
    reference: Option<&Reference>,
) -> Result<Option<String>, AdmissionError> {
    let named = match bind(pool, actor, conversation, reference, true).await? {
        Some(bound) => question(pool, &actor.principal, &bound.question_id).await?,
        None => None,
    };
    let asked = match named.filter(Asked::open) {
        Some(asked) => Some(asked),
        None => last_asked(pool, actor, conversation).await?,
    };
    let open = open_questions(pool, actor, conversation).await?;
    let newest = match open.last() {
        Some(oldest) => {
            let (_, session) = received(pool, actor, conversation).await?;
            let (since, now) = (oldest.created_at.as_str(), chrono::Utc::now());
            let mut conn = pool.acquire().await?;
            newest_post_by(&mut conn, conversation, session, since, now).await?
        }
        None => None,
    }
    .unwrap_or_default();
    let stopped: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE((SELECT stopped_at FROM supervisor_stop),
                         (SELECT value FROM hub_meta WHERE key = ?))",
    )
    .bind(super::owner_commands::STOP_LIFTED_KEY)
    .fetch_one(pool)
    .await?;
    let stopped = stopped.as_deref().map(utc).transpose()?;
    let mut shown = Vec::new();
    for question in open.into_iter().rev() {
        let reopened = question.reopened.as_deref().map(utc).transpose()?;
        let cut = stopped.is_some_and(|stopped| reopened.is_some_and(|at| at >= stopped));
        let under = asked.as_ref().map(|asked| &asked.question_id) == Some(&question.question_id);
        if cut || under || newest.contains(&question.question_id) {
            shown.push(question.question_id);
        }
    }
    // One of another conversation that the message names.
    if let Some(asked) = asked.filter(|asked| !shown.contains(&asked.question_id)) {
        shown.push(asked.question_id);
    }
    if shown.is_empty() {
        return Ok(None);
    }
    let mut tx = pool.begin_write().await?;
    let text = show(&mut tx, &shown).await?;
    tx.commit().await?;
    Ok(Some(text))
}

/// The project question an owner message may be about ([`pending_project`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingProject {
    pub question_id: String,
    /// The owner named the question, so the work his message starts is its answer.
    pub named: bool,
}

/// The project question whose words `actor`'s message may be: the open one it names, by
/// `reference` or by its id, else the one [`last_asked`] in `conversation`.
pub async fn pending_project(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &Conversation,
    reference: Option<&Reference>,
) -> Result<Option<PendingProject>, AdmissionError> {
    if let Some(bound) = bind(pool, actor, conversation, reference, false).await? {
        let asked = question(pool, &actor.principal, &bound.question_id).await?;
        return Ok(asked
            .filter(|asked| asked.missing == "project" && asked.open())
            .map(|asked| PendingProject {
                question_id: asked.question_id,
                named: true,
            }));
    }
    // Words sent as a reply to some other message are about that one.
    if matches!(reference, Some(Reference::Message(message)) if !conversation.in_thread(message)) {
        return Ok(None);
    }
    let asked = last_asked(pool, actor, conversation).await?;
    Ok(asked
        .filter(|asked| asked.missing == "project")
        .map(|asked| PendingProject {
            question_id: asked.question_id,
            named: false,
        }))
}

/// Whether the partial reply `message` of the turn that asked `question_id` got as far as showing
/// it: its id, or every one of its options (stored as `options_json`) after its number, however the
/// model wrote the list.
fn shows(message: &str, question_id: &str, options_json: &str) -> bool {
    if message.contains(question_id) {
        return true;
    }
    let options: Vec<QuestionOption> = serde_json::from_str(options_json).unwrap_or_default();
    !options.is_empty()
        && options.iter().enumerate().all(|(index, option)| {
            message.match_indices(&option.name).any(|(at, _)| {
                message[..at]
                    .trim_end_matches([' ', '.', ')', ':', '*', '`', '-'])
                    .rsplit(|c: char| !c.is_ascii_digit())
                    .next()
                    .is_some_and(|number| number == (index + 1).to_string())
            })
        })
}

/// Links the questions an older hub posted to their messages. Idempotent.
pub async fn link_older_posts(pool: &SqlitePool) -> sqlx::Result<u64> {
    let linked = sqlx::query(
        "INSERT OR IGNORE INTO chat_posts(platform, channel_id, thread_id, message_id, posted_at,
                                          asks_json)
         SELECT q.adapter, q.channel_id, NULLIF(q.thread_id, ''), q.question_message_ts,
                COALESCE((SELECT MAX(o.delivered_at) FROM chat_outbox o
                           WHERE o.platform = q.adapter AND o.posted_ts = q.question_message_ts),
                         MAX(q.created_at)),
                json_group_array(q.question_id)
           FROM supervisor_questions q
          WHERE q.question_message_ts IS NOT NULL
          GROUP BY q.adapter, q.channel_id, q.question_message_ts",
    )
    .execute(pool)
    .await?;
    Ok(linked.rows_affected())
}

/// Notes the question `actor`'s message is for on its owner request, before its turn runs.
pub async fn note_answer(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &Conversation,
    reference: Option<&Reference>,
) -> Result<(), AdmissionError> {
    let Some(bound) = bind(pool, actor, conversation, reference, true).await? else {
        return Ok(());
    };
    let (adapters, source) = match app_request(actor, conversation) {
        Some(request) => (APP_CLIENTS.to_vec(), request),
        None => (
            vec![actor.source_adapter.as_str()],
            actor.source_message_id.as_str(),
        ),
    };
    sqlx::query(
        "UPDATE owner_answer_obligations SET answers_question = ?
          WHERE adapter IN (SELECT value FROM json_each(?)) AND source_message_id = ?
            AND answers_question IS NULL",
    )
    .bind(bound.question_id)
    .bind(serde_json::json!(adapters).to_string())
    .bind(source)
    .execute(pool)
    .await?;
    Ok(())
}

/// The question the owner request was for ([`note_answer`]) when it is open, so the owner may
/// answer it again.
pub(super) async fn answered_again(
    conn: &mut SqliteConnection,
    adapter: &str,
    source_message_id: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT q.question_id FROM owner_answer_obligations o
           JOIN supervisor_questions q ON q.question_id = o.answers_question AND q.status = 'open'
          WHERE o.adapter = ? AND o.source_message_id = ?",
    )
    .bind(adapter)
    .bind(source_message_id)
    .fetch_optional(conn)
    .await
}

/// Whether a reply to `reference`, or a message in that thread, replies to `question_id` or to a
/// question whose answer led to it.
pub async fn replies_to(
    pool: &SqlitePool,
    question_id: &str,
    reference: &str,
) -> Result<bool, AdmissionError> {
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE chain(id) AS (
             SELECT ?1
              UNION
             SELECT json_extract(q.draft_json, '$.follows') FROM supervisor_questions q
               JOIN chain ON q.question_id = chain.id)
         SELECT EXISTS(SELECT 1 FROM supervisor_questions
          WHERE question_id IN (SELECT id FROM chain)
            AND (thread_id = ?2 OR EXISTS (
                SELECT 1 FROM chat_posts post, json_each(post.asks_json) asked
                 WHERE post.platform = adapter AND post.channel_id = supervisor_questions.channel_id
                   AND post.message_id = ?2 AND asked.value = question_id)))",
    )
    .bind(question_id)
    .bind(reference)
    .fetch_one(pool)
    .await?)
}

/// Marks `question_id` answered by `actor`'s message with `option_id`; `false` when it is not open
/// or has no such option.
async fn mark_answered(
    pool: &SqlitePool,
    actor: &ActorContext,
    question_id: &str,
    option_id: &str,
) -> Result<bool, AdmissionError> {
    let changed = sqlx::query(
        "UPDATE supervisor_questions
            SET status = 'answered', answered_at = ?, answered_by = ?, answered_body = ?,
                answered_option = ?
          WHERE question_id = ? AND owner_principal = ? AND status = 'open'
            AND EXISTS (SELECT 1 FROM json_each(options_json) option
                         WHERE json_extract(option.value, '$.id') = ?)",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(source_of(actor))
    .bind(&actor.source_body)
    .bind(option_id)
    .bind(question_id)
    .bind(&actor.principal)
    .bind(option_id)
    .execute(pool)
    .await?;
    Ok(changed.rows_affected() == 1)
}

/// Marks the project question `question_id` answered with `project_id` by `actor`'s message, which
/// names the question, or whose whole text is a project the question did not offer: the submit of
/// that message is its work now, so no later number starts it again. Returns the question unless it
/// is no longer open.
pub async fn answer_in_words(
    pool: &SqlitePool,
    actor: &ActorContext,
    question_id: &str,
    project_id: &str,
) -> Result<Option<String>, AdmissionError> {
    sqlx::query(
        "UPDATE supervisor_questions
            SET options_json = json_insert(options_json, '$[#]', json_object(
                    'id', ?1, 'name', COALESCE(
                        (SELECT name FROM supervisor_projects WHERE project_id = ?1), ?1)))
          WHERE question_id = ?2 AND owner_principal = ?3 AND status = 'open'
            AND NOT EXISTS (SELECT 1 FROM json_each(options_json) option
                             WHERE json_extract(option.value, '$.id') = ?1)",
    )
    .bind(project_id)
    .bind(question_id)
    .bind(&actor.principal)
    .execute(pool)
    .await?;
    let marked = mark_answered(pool, actor, question_id, project_id).await?;
    Ok(marked.then(|| question_id.to_owned()))
}

/// Opens every question again that an older build marked answered in a turn cut off before its
/// goal. That build recorded no source, so the turn, run again, would be refused as stale. Such a
/// question is one a message of its chat, admitted before the answer, may have answered: the
/// message still has a turn to run and no goal, and no message of that platform admitted a goal
/// since the answer. An answer this build recorded is never touched, and neither is a question of
/// the core, which any message of its chat closes. Idempotent; only the hub
/// that runs owner requests may call it, so no turn of an older hub is between the two steps.
pub async fn reopen_unsourced(pool: &SqlitePool) -> sqlx::Result<u64> {
    let opened = sqlx::query(
        "UPDATE supervisor_questions
            SET status = 'open', answered_at = NULL
          WHERE status = 'answered' AND answered_by IS NULL AND missing <> ?
            AND EXISTS (
                SELECT 1 FROM owner_answer_obligations o
                 WHERE (o.adapter = supervisor_questions.adapter
                        OR (o.adapter IN ('desktop', 'phone')
                            AND supervisor_questions.adapter IN ('desktop', 'phone')))
                   AND (o.channel_id IS NULL OR o.channel_id = supervisor_questions.channel_id)
                   AND o.answered_at IS NULL AND o.resume_json IS NOT NULL
                   AND o.retry_at IS NOT NULL
                   AND o.turn_status IN ('failed', 'queued', 'running')
                   AND julianday(o.admitted_at) <= julianday(supervisor_questions.answered_at)
                   AND NOT EXISTS (
                       SELECT 1 FROM supervisor_requests r
                        WHERE r.source_adapter = o.adapter
                          AND r.source_message_id IN (
                              o.source_message_id,
                              o.conversation_id || ':' || o.source_message_id)))
            AND NOT EXISTS (
                SELECT 1 FROM supervisor_requests r
                 WHERE r.owner_principal = supervisor_questions.owner_principal
                   AND r.source_adapter = supervisor_questions.adapter
                   AND julianday(r.created_at) >= julianday(supervisor_questions.answered_at))",
    )
    .bind(CORE_QUESTION)
    .execute(pool)
    .await?;
    Ok(opened.rows_affected())
}

/// The `missing` of a question the core itself asked. Its answer goes back to the core's thread
/// as a message; no work waits for it.
pub const CORE_QUESTION: &str = "core";

/// Whether the core itself asked `question_id`.
pub(super) async fn is_core(pool: &SqlitePool, question_id: &str) -> Result<bool, AdmissionError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_questions WHERE question_id = ? AND missing = ?)",
    )
    .bind(question_id)
    .bind(CORE_QUESTION)
    .fetch_one(pool)
    .await?)
}

/// The core's question `actor`'s message answers by the rule of [`bind`], and what it picked: an
/// option's name or the owner's own words. The question is marked answered by that message, so a
/// run of it again finds the same one and its number answers no older question.
pub async fn answer_core(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &Conversation,
    reference: Option<&Reference>,
    unnamed: bool,
) -> Result<Option<(String, String)>, AdmissionError> {
    let question_id = match answered_by(pool, actor).await? {
        Some(question_id) => question_id,
        None => match bind(pool, actor, conversation, reference, unnamed).await? {
            Some(bound) => bound.question_id,
            None => return Ok(None),
        },
    };
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT draft_json, options_json FROM supervisor_questions
          WHERE question_id = ? AND owner_principal = ? AND missing = ?",
    )
    .bind(&question_id)
    .bind(&actor.principal)
    .bind(CORE_QUESTION)
    .fetch_optional(pool)
    .await?;
    let Some((draft, options)) = row else {
        return Ok(None);
    };
    let unreadable = |error: serde_json::Error| {
        AdmissionError::Store(SupervisorError::Invalid(error.to_string()))
    };
    let draft: QuestionDraft = serde_json::from_str(&draft).map_err(unreadable)?;
    let options: Vec<QuestionOption> = serde_json::from_str(&options).map_err(unreadable)?;
    let answer = answer_text(&question_id, &options, &actor.source_body);
    let picked = exact_option(&options, &answer).map_or(answer.clone(), |it| it.name.clone());
    sqlx::query(
        "UPDATE supervisor_questions
            SET status = 'answered', answered_at = ?, answered_by = ?, answered_body = ?
          WHERE question_id = ? AND status = 'open'",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(source_of(actor))
    .bind(&actor.source_body)
    .bind(&question_id)
    .execute(pool)
    .await?;
    Ok(Some((draft.work.title, picked)))
}

/// Answers the owner's open question `question_id` with `answer_text`: an option's number, id or
/// name ([`exact_option`]), a confirmation (`yes`, `네`) of the recommended option, or a typo of
/// exactly one option's name ([`names_closely`]). `None` when the question is not open or the answer
/// picks nothing; the question is marked answered otherwise.
///
/// The question is marked before its goal is admitted, so a turn may be cut off in between. The
/// same message (`actor`'s source id and body) then answers it again with the option it took the
/// first time, and admission, which is keyed by the same source id, admits the goal once. Any
/// other message is a second answer and gets `None`. The caller names the question to admission
/// ([`super::AdmitTerms::answers`]), which refuses when a stop opened it again meanwhile.
pub async fn answer_question(
    pool: &SqlitePool,
    actor: &ActorContext,
    question_id: &str,
    answer_text: &str,
) -> Result<Option<Answered>, AdmissionError> {
    type Row = (
        String,
        String,
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT status, draft_json, options_json, recommended_index, answered_by, answered_body,
                answered_option
           FROM supervisor_questions
          WHERE question_id = ? AND owner_principal = ?",
    )
    .bind(question_id)
    .bind(&actor.principal)
    .fetch_optional(pool)
    .await?;
    let Some((status, draft_json, options_json, recommended, by, body, option)) = row else {
        return Ok(None);
    };
    let source = source_of(actor);
    let taken = match status.as_str() {
        "open" => None,
        "answered"
            if by.as_deref() == Some(source.as_str())
                && body.as_deref() == Some(actor.source_body.as_str()) =>
        {
            option
        }
        _ => return Ok(None),
    };
    let draft: QuestionDraft = serde_json::from_str(&draft_json)
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))?;
    let options: Vec<QuestionOption> = serde_json::from_str(&options_json)
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))?;
    let answer = self::answer_text(question_id, &options, answer_text);
    let answer = answer.as_str();
    let selected = match &taken {
        Some(taken) => options
            .iter()
            .find(|option| option.id == *taken)
            .map(|option| (option, names_closely(answer, &option.name))),
        None => pick_option(&options, recommended, answer),
    };
    let Some((selected, by_typo)) = selected else {
        return Ok(None);
    };
    // A repository found on disk becomes a project when the owner picks it.
    let selected_id = if draft.missing == "project" {
        super::discovery::project_of_option(pool, &draft.supervisor_id, &selected.id).await?
    } else {
        selected.id.clone()
    };
    if taken.is_none() && !mark_answered(pool, actor, question_id, &selected.id).await? {
        return Ok(None);
    }
    Ok(Some(Answered {
        draft,
        selected: selected_id,
        by_typo,
    }))
}

/// The answer in `text`. The owner is told to answer with the question id and an option, so an id
/// (or a prefix of `question_id` of at least 8 characters) is not part of it, unless it is the id
/// of one of the `options`.
fn answer_text(question_id: &str, options: &[QuestionOption], text: &str) -> String {
    let mut answer = text.to_owned();
    for id in question_ids(text).filter(|id| !options.iter().any(|option| option.id == *id)) {
        answer = answer.replace(id, " ");
    }
    let answer = answer
        .split_whitespace()
        .filter(|token| {
            !(token.len() >= 8 && question_id.starts_with(token.trim_end_matches([':', ','])))
        })
        .collect::<Vec<_>>()
        .join(" ");
    answer
        .trim_start_matches([':', '-', ',', ' '])
        .trim()
        .to_owned()
}

/// What a Korean answer may end in after the option it chose (`ferryx로 해줘`).
const CHOSEN_ENDINGS: &[&str] = &[
    "해줘",
    "해 줘",
    "해주세요",
    "해 주세요",
    "할게",
    "할게요",
    "하자",
    "진행",
    "진행해줘",
    "진행해 주세요",
    "부탁해",
    "부탁해요",
];

/// `answer` without the words that say it is a choice: `the X one`, `X please`, `X로`, `X로 해줘`.
fn choice(answer: &str) -> String {
    let answer = answer.trim().trim_end_matches(['.', '!', '~']);
    let lower = answer.to_ascii_lowercase();
    let mut choice = lower.as_str();
    choice = choice.strip_suffix(" please").unwrap_or(choice).trim_end();
    choice = choice.strip_suffix(" one").unwrap_or(choice).trim_end();
    choice = choice.strip_prefix("the ").unwrap_or(choice).trim_start();
    let chosen = |text: &str| {
        let text = text.trim_end();
        let name = text
            .strip_suffix("으로")
            .or_else(|| text.strip_suffix('로'))?;
        (!name.trim().is_empty()).then(|| name.trim_end().to_owned())
    };
    let named = CHOSEN_ENDINGS
        .iter()
        .filter_map(|ending| choice.strip_suffix(*ending))
        .chain([choice])
        .find_map(chosen);
    named.unwrap_or_else(|| choice.to_owned())
}

/// Whether all of `answer` names `name`, in any of the forms of [`choice`].
pub(super) fn names_wholly(answer: &str, name: &str) -> bool {
    answer.trim().eq_ignore_ascii_case(name) || choice(answer).eq_ignore_ascii_case(name)
}

/// The number `answer` is: `2`, `2.`, `2번` or `#2`, also as a [`choice`] (`2번으로 해줘`).
fn number(answer: &str) -> Option<usize> {
    let choice = choice(answer);
    let digits = choice.strip_prefix('#').unwrap_or(&choice);
    let digits = digits.strip_suffix('번').unwrap_or(digits);
    let digits = digits.trim_end_matches('.');
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Whether `answer` is a bare number, so nothing in it says what it answers.
pub(super) fn is_number(answer: &str) -> bool {
    number(answer).is_some()
}

/// The option all of `answer` is: its number, its id, its name or its line of the list
/// ([`render`]). A sentence that only mentions one picks none.
fn exact_option<'a>(options: &'a [QuestionOption], answer: &str) -> Option<&'a QuestionOption> {
    if let Some(number) = number(answer) {
        let index = number.checked_sub(1);
        if let Some(option) = index.and_then(|index| options.get(index)) {
            return Some(option);
        }
    }
    let lines = options.iter().enumerate();
    options
        .iter()
        .find(|option| option.id == answer.trim())
        .or_else(|| {
            options
                .iter()
                .find(|option| names_wholly(answer, &option.name))
        })
        .or_else(|| {
            lines
                .map(|(index, option)| (format!("{}. {}", index + 1, option.name), option))
                .find(|(line, _)| line.eq_ignore_ascii_case(answer.trim()))
                .map(|(_, option)| option)
        })
}

/// The only option whose name `answer` is a typo of (`feryx` for `ferryx`); several pick none.
fn typo_option<'a>(options: &'a [QuestionOption], answer: &str) -> Option<&'a QuestionOption> {
    let mut close = options
        .iter()
        .filter(|option| names_closely(answer, &option.name));
    match (close.next(), close.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// The option `answer` picks, and whether it named it with a typo.
fn pick_option<'a>(
    options: &'a [QuestionOption],
    recommended: Option<i64>,
    answer: &str,
) -> Option<(&'a QuestionOption, bool)> {
    let selected = exact_option(options, answer).or_else(|| {
        // A confirmation takes the recommended option (1-based), when there is one.
        let index = usize::try_from(recommended?).ok()?.checked_sub(1)?;
        if is_affirmative(answer) {
            options.get(index)
        } else {
            None
        }
    });
    if let Some(selected) = selected {
        return Some((selected, false));
    }
    typo_option(options, answer).map(|option| (option, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Vec<QuestionOption> {
        ["spend $5 on the larger model", "use the free one"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| QuestionOption {
                id: format!("o{index}"),
                name: name.to_owned(),
                path: None,
            })
            .collect()
    }

    /// A card without a recommendation: a bare "yes" picks nothing, while the owner's own
    /// number or option name still does.
    #[test]
    fn a_confirmation_picks_nothing_on_a_card_without_a_recommendation() {
        let options = options();
        for answer in ["yes", "ok", "네"] {
            assert!(pick_option(&options, None, answer).is_none(), "{answer}");
        }
        assert_eq!(
            pick_option(&options, Some(2), "yes").map(|(option, _)| option.id.as_str()),
            Some("o1")
        );
        assert_eq!(
            pick_option(&options, None, "1").map(|(option, _)| option.id.as_str()),
            Some("o0")
        );
        assert_eq!(
            pick_option(&options, None, "use the free one").map(|(option, _)| option.id.as_str()),
            Some("o1")
        );
    }
}
