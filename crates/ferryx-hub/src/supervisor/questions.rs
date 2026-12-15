//! Durable owner clarification questions for supervisor work submissions.
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::admission::{AdmissionError, SubmitWork};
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
        lines.push(format!("Recommended: {}. {}", recommended.option, recommended.reason));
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

/// Whether the owner's `answer` names `name` with at most two typos (edit distance 2,
/// case-insensitive): `feryx` names `ferryx`. Both must have [`CLOSE_MATCH_MIN_CHARS`].
pub fn names_closely(answer: &str, name: &str) -> bool {
    let answer: Vec<char> = answer.trim().to_lowercase().chars().collect();
    let name: Vec<char> = name.trim().to_lowercase().chars().collect();
    if answer.len() < CLOSE_MATCH_MIN_CHARS || name.len() < CLOSE_MATCH_MIN_CHARS {
        return false;
    }
    if answer.len().abs_diff(name.len()) > 2 {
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
    previous[name.len()] <= 2
}

/// Why a recommendation was refused. The model reads the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecommendError {
    /// No open question with that id for this owner.
    NotFound,
    /// The option is not one of the question's (1-based).
    OptionOutOfRange { options: usize },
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
        return Err(RecommendError::OptionOutOfRange { options: options.len() });
    }
    let index = i64::try_from(option).map_err(|_| RecommendError::OptionOutOfRange { options: options.len() })?;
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
        .and_then(|(index, reason)| Some(Recommendation { option: usize::try_from(index).ok()?, reason }));
    let shown = render(question_id, &missing, &options, before.as_ref());
    let now = render(
        question_id,
        &missing,
        &options,
        Some(&Recommendation { option, reason: reason.to_owned() }),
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

pub async fn answer_question(
    pool: &SqlitePool,
    owner_principal: &str,
    question_id: &str,
    answer_text: &str,
) -> Result<Option<(QuestionDraft, String)>, AdmissionError> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT status, draft_json, options_json FROM supervisor_questions
         WHERE question_id = ? AND owner_principal = ?",
    )
    .bind(question_id)
    .bind(owner_principal)
    .fetch_optional(pool)
    .await?;
    let Some((status, draft_json, options_json)) = row else {
        return Ok(None);
    };
    if status != "open" {
        return Ok(None);
    }
    let draft: QuestionDraft = serde_json::from_str(&draft_json)
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))?;
    let options: Vec<QuestionOption> = serde_json::from_str(&options_json)
        .map_err(|error| AdmissionError::Store(SupervisorError::Invalid(error.to_string())))?;
    let answer = answer_text.trim();
    let selected = answer
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| options.get(index))
        .or_else(|| options.iter().find(|option| option.name.eq_ignore_ascii_case(answer)))
        .or_else(|| {
            answer
                .split_whitespace()
                .next()
                .and_then(|token| token.trim_end_matches('.').parse::<usize>().ok())
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| options.get(index))
        })
        .or_else(|| {
            // A typo of exactly one option's name (`feryx` for `ferryx`); several are refused.
            let mut close = options
                .iter()
                .filter(|option| names_closely(answer, &option.name));
            match (close.next(), close.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            }
        });
    let Some(selected) = selected else {
        return Ok(None);
    };
    // A repository found on disk becomes a project when the owner picks it.
    let selected_id = if draft.missing == "project" {
        super::discovery::project_of_option(pool, &draft.supervisor_id, &selected.id).await?
    } else {
        selected.id.clone()
    };
    let mut tx = pool.begin().await?;
    let changed = sqlx::query(
        "UPDATE supervisor_questions SET status = 'answered', answered_at = ?
         WHERE question_id = ? AND owner_principal = ? AND status = 'open'",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(question_id)
    .bind(owner_principal)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() != 1 {
        return Ok(None);
    }
    tx.commit().await?;
    // An answered question no longer keeps the lead awake.
    crate::meta::mhc_supervisor::poke_installed_lead();
    Ok(Some((draft, selected_id)))
}
