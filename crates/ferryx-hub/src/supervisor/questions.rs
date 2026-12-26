//! Durable owner clarification questions for supervisor work submissions.
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use super::admission::{ActorContext, AdmissionError, SubmitWork};
use super::{ChannelProvider, SupervisorError};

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
    pub supervisor_id: String,
    pub owner_principal: String,
    pub adapter: ChannelProvider,
    pub conversation_id: String,
    pub channel_id: String,
    pub thread_id: String,
    pub missing: String,
}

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
    .execute(pool)
    .await?;
    // A new open question keeps the lead awake.
    crate::meta::mhc_supervisor::poke_installed_lead();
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
    let mut lines = vec![format!("Question {question_id}: choose the {missing}:")];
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

/// What `answered_by` stores for a question `actor`'s message answered.
fn answer_source(actor: &ActorContext) -> String {
    let adapter = actor.source_adapter.as_str();
    format!("{adapter}:{}", actor.source_message_id)
}

/// The question `actor`'s message answered last, when it answered one: a turn run again finds
/// here what its first run answered.
pub async fn answered_by(
    pool: &SqlitePool,
    actor: &ActorContext,
) -> Result<Option<String>, AdmissionError> {
    let question_id: Option<String> = sqlx::query_scalar(
        "SELECT question_id FROM supervisor_questions
          WHERE owner_principal = ? AND answered_by = ? AND status = 'answered'
          ORDER BY answered_at DESC LIMIT 1",
    )
    .bind(&actor.principal)
    .bind(answer_source(actor))
    .fetch_optional(pool)
    .await?;
    Ok(question_id)
}

/// Refuses, inside the admission's transaction, to turn an answer into work when the message
/// `source_message_id` no longer answers `question_id`: a stop between the answer and the
/// admission opened the question again ([`reopen_unfinished`]), so its owner answers it anew.
pub(super) async fn require_answered_by(
    conn: &mut SqliteConnection,
    question_id: &str,
    adapter: ChannelProvider,
    source_message_id: &str,
) -> Result<(), SupervisorError> {
    let answered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_questions
          WHERE question_id = ? AND answered_by = ? AND status = 'answered')",
    )
    .bind(question_id)
    .bind(format!("{}:{source_message_id}", adapter.as_str()))
    .fetch_one(conn)
    .await?;
    if answered {
        return Ok(());
    }
    Err(SupervisorError::AnswerReopened {
        question_id: question_id.to_owned(),
    })
}

/// Opens a question again whose answer never became work, once the message that answered it runs
/// no further turn: its owner may answer it again instead of being refused as stale. An answer
/// that led to a further question (asked for that message, or in the same thread) went into it and
/// stays given. `adapter` and `source_message_id` name the message's owner request.
pub async fn reopen_unfinished(
    conn: &mut SqliteConnection,
    adapter: &str,
    source_message_id: &str,
) -> sqlx::Result<()> {
    // An app request is stored under its bare request id, whatever client sent it; the turn it
    // runs acts on the app's channel ([`super::app_work::OwnerChannel::actor`]).
    let answered_by = match adapter {
        "desktop" | "phone" => format!(
            "desktop:{}:{source_message_id}",
            super::app_work::APP_CHANNEL
        ),
        _ => format!("{adapter}:{source_message_id}"),
    };
    reopen_answer(conn, answered_by).await
}

/// [`reopen_unfinished`] for the message `request_id` of the supervisor chat thread `thread_id`,
/// whose turn ended. Such a turn has no owner request and never runs again.
pub async fn reopen_unfinished_chat(
    conn: &mut SqliteConnection,
    thread_id: &str,
    request_id: &str,
) -> sqlx::Result<()> {
    reopen_answer(conn, format!("desktop:chat:{thread_id}:{request_id}")).await
}

async fn reopen_answer(conn: &mut SqliteConnection, answered_by: String) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE supervisor_questions
            SET status = 'open', answered_at = NULL, answered_by = NULL, answered_body = NULL,
                answered_option = NULL
          WHERE status = 'answered' AND answered_by = ?
            AND NOT EXISTS (
                SELECT 1 FROM supervisor_requests r
                 WHERE r.owner_principal = supervisor_questions.owner_principal
                   AND r.source_adapter || ':' || r.source_message_id
                       = supervisor_questions.answered_by)
            AND NOT EXISTS (
                SELECT 1 FROM supervisor_questions later
                 WHERE later.owner_principal = supervisor_questions.owner_principal
                   AND ((later.adapter = supervisor_questions.adapter
                         AND later.conversation_id = supervisor_questions.conversation_id)
                        OR later.adapter || ':' || later.conversation_id
                           = supervisor_questions.answered_by)
                   AND julianday(later.created_at) >= julianday(supervisor_questions.answered_at))",
    )
    .bind(answered_by)
    .execute(conn)
    .await?;
    Ok(())
}

/// Refuses to go on with `actor`'s message, whose turn ended while its tool call ran: the question
/// it answered opens again, and the question `asked` that the call recorded after the turn ended
/// goes, because no reply shows it. A turn still in flight after either write needs no call of
/// this: it leaves the registry before it is settled, so its settle sees the write
/// ([`reopen_unfinished`]).
pub async fn withdraw(
    pool: &SqlitePool,
    actor: &ActorContext,
    asked: Option<&str>,
) -> AdmissionError {
    let undone: sqlx::Result<()> = async {
        let mut tx = pool.begin().await?;
        if let Some(question_id) = asked {
            sqlx::query("DELETE FROM supervisor_questions WHERE question_id = ?")
                .bind(question_id)
                .execute(&mut *tx)
                .await?;
        }
        reopen_answer(&mut tx, answer_source(actor)).await?;
        tx.commit().await
    }
    .await;
    match undone {
        Ok(()) => AdmissionError::Refused {
            code: "SUPERVISOR_WORK_STALE",
            message: "the turn of this message ended; nothing was started".into(),
        },
        Err(error) => error.into(),
    }
}

/// Closes the questions asked in the conversation of `question_id` since it was answered: a run
/// cut off after it asked one asks it again when it runs again.
pub async fn supersede_asked_since(
    pool: &SqlitePool,
    question_id: &str,
) -> Result<(), AdmissionError> {
    sqlx::query(
        "UPDATE supervisor_questions SET status = 'superseded'
          WHERE status = 'open' AND EXISTS (
                SELECT 1 FROM supervisor_questions given
                 WHERE given.question_id = ? AND given.status = 'answered'
                   AND given.owner_principal = supervisor_questions.owner_principal
                   AND given.adapter = supervisor_questions.adapter
                   AND given.conversation_id = supervisor_questions.conversation_id
                   AND julianday(supervisor_questions.created_at) >= julianday(given.answered_at))",
    )
    .bind(question_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// `actor`'s message went to work that already runs, so a question it answered without admitting
/// that question's work asks nothing any more.
pub async fn supersede_unfinished(
    pool: &SqlitePool,
    actor: &ActorContext,
) -> Result<(), AdmissionError> {
    sqlx::query(
        "UPDATE supervisor_questions SET status = 'superseded'
          WHERE owner_principal = ? AND answered_by = ? AND status = 'answered'
            AND NOT EXISTS (
                SELECT 1 FROM supervisor_requests r
                 WHERE r.owner_principal = supervisor_questions.owner_principal
                   AND r.source_adapter || ':' || r.source_message_id
                       = supervisor_questions.answered_by)",
    )
    .bind(&actor.principal)
    .bind(answer_source(actor))
    .execute(pool)
    .await?;
    Ok(())
}

/// Opens every question again that an older build marked answered in a turn cut off before its
/// goal. That build recorded no source, so the turn, run again, would be refused as stale. Such a
/// question is one a message of its chat, admitted before the answer, may have answered: the
/// message still has a turn to run and no goal, and no message of that platform admitted a goal
/// since the answer. An answer this build recorded is never touched. Idempotent; only the hub
/// that runs owner requests may call it, so no turn of an older hub is between the two steps.
pub async fn reopen_unsourced(pool: &SqlitePool) -> sqlx::Result<u64> {
    let opened = sqlx::query(
        "UPDATE supervisor_questions
            SET status = 'open', answered_at = NULL
          WHERE status = 'answered' AND answered_by IS NULL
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
    .execute(pool)
    .await?;
    Ok(opened.rows_affected())
}

/// Answers the owner's open question `question_id` with `answer_text`: an option number, an
/// option name, a confirmation (`yes`, `네`) of the recommended option, or a typo of exactly
/// one option's name ([`names_closely`]). `None` when the question is not open or the answer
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
    let source = answer_source(actor);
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
    // The owner is told to answer with the question id and an option, so the id (or a prefix of
    // it of at least 8 characters) is not part of the answer.
    let answer = answer_text
        .split_whitespace()
        .filter(|token| {
            !(token.len() >= 8 && question_id.starts_with(token.trim_end_matches([':', ','])))
        })
        .collect::<Vec<_>>()
        .join(" ");
    let answer = answer.trim();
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
    if taken.is_none() {
        let changed = sqlx::query(
            "UPDATE supervisor_questions
                SET status = 'answered', answered_at = ?, answered_by = ?, answered_body = ?,
                    answered_option = ?
              WHERE question_id = ? AND owner_principal = ? AND status = 'open'",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(source)
        .bind(&actor.source_body)
        .bind(&selected.id)
        .bind(question_id)
        .bind(&actor.principal)
        .execute(pool)
        .await?;
        if changed.rows_affected() != 1 {
            return Ok(None);
        }
        // An answered question no longer keeps the lead awake.
        crate::meta::mhc_supervisor::poke_installed_lead();
    }
    Ok(Some(Answered {
        draft,
        selected: selected_id,
        by_typo,
    }))
}

/// The option `answer` picks, and whether it named it with a typo.
fn pick_option<'a>(
    options: &'a [QuestionOption],
    recommended: Option<i64>,
    answer: &str,
) -> Option<(&'a QuestionOption, bool)> {
    let selected = answer
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| options.get(index))
        .or_else(|| {
            options
                .iter()
                .find(|option| option.name.eq_ignore_ascii_case(answer))
        })
        .or_else(|| {
            answer
                .split_whitespace()
                .next()
                .and_then(|token| token.trim_end_matches('.').parse::<usize>().ok())
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| options.get(index))
        })
        .or_else(|| {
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
    // A typo of exactly one option's name (`feryx` for `ferryx`); several are refused.
    let mut close = options
        .iter()
        .filter(|option| names_closely(answer, &option.name));
    match (close.next(), close.next()) {
        (Some(only), None) => Some((only, true)),
        _ => None,
    }
}
