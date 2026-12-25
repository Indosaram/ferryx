//! A harness question of a live run. It is decided by the same gate as a session prompt: the
//! owner's rules, the goal's contract, his past answers and the engine may answer it, and an
//! irreversible or external step is his alone. What is left is asked where the work was asked and
//! answered with `answer <code> <number or text>`. A question whose run ends is reported closed.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::super::answer_history::irreversible_or_external;
use super::super::panel_contract::{
    AnswerDecision, FleetSession, PendingPrompt, PromptOrigin, SessionRef,
};
use super::{RunQueue, RUN_NEEDS_ANSWER};
use crate::storage::now_rfc3339;
use crate::supervisor::{SupervisorError, SupervisorGoal};

/// `hub_meta` key prefix of a goal's question waiting for the owner.
const QUESTION_KEY: &str = "run_question:";

#[derive(Debug, Serialize, Deserialize)]
struct OpenQuestion {
    code: String,
    request_id: String,
    /// `(option id, label)`, in the order shown.
    options: Vec<(String, String)>,
    question: String,
}

fn options_of(prompt: &Value) -> Vec<(String, String)> {
    let text = |option: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|key| option[*key].as_str().map(str::to_owned))
    };
    prompt["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| {
            let id = option
                .as_str()
                .map(str::to_owned)
                .or_else(|| text(option, &["optionId", "option_id", "id"]))?;
            let label = text(option, &["name", "label"]).unwrap_or_else(|| id.clone());
            Some((id, label))
        })
        .collect()
}

fn pending_prompt(request_id: &str, prompt: &Value, options: &[(String, String)]) -> PendingPrompt {
    let question = [&prompt["title"], &prompt["description"]]
        .into_iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    // What the request is about decides whether it is the owner's alone, so all of it is read.
    let command = match &prompt["subject"] {
        Value::Null => None,
        subject => Some(
            subject["command"]
                .as_str()
                .map_or_else(|| subject.to_string(), str::to_owned),
        ),
    };
    let kind = match prompt["request_kind"].as_str() {
        Some("permission" | "approval") => "permission",
        _ => "question",
    };
    PendingPrompt {
        prompt_id: request_id.to_owned(),
        kind: kind.to_owned(),
        question,
        command,
        options: options.iter().map(|(_, label)| label.clone()).collect(),
        screen_revision: None,
        origin: PromptOrigin::Hook,
        replace_key: None,
        blocking: true,
        secret_meta: None,
    }
}

impl RunQueue {
    /// Answers the question of a live run, or asks the owner.
    pub(super) async fn needs_answer(
        &self,
        goal_id: &str,
        run_id: &str,
        thread: &str,
        cwd: &str,
        request_id: &str,
        prompt: &Value,
    ) -> Result<(), SupervisorError> {
        let options = options_of(prompt);
        let asked = pending_prompt(request_id, prompt, &options);
        if let Some(option) = self.decided(thread, cwd, &asked).await {
            if let Some((option_id, _)) = options.get(option) {
                return self
                    .answer(goal_id, request_id, json!({ "optionId": option_id }))
                    .await;
            }
        }
        let code: String = uuid::Uuid::new_v4().simple().to_string()[..6].to_owned();
        let mut question = asked.question.clone();
        if let Some(command) = &asked.command {
            question.push_str(&format!("\n{command}"));
        }
        let open = OpenQuestion {
            code: code.clone(),
            request_id: request_id.to_owned(),
            options,
            question,
        };
        let stored = serde_json::to_string(&open)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(format!("{QUESTION_KEY}{goal_id}"))
        .bind(stored)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "UPDATE supervisor_goals SET state_detail = ?, updated_at = ?
              WHERE goal_id = ? AND run_state = 'running'",
        )
        .bind(format!(
            "{RUN_NEEDS_ANSWER}: {request_id}: {}",
            open.question
        ))
        .bind(now_rfc3339())
        .bind(goal_id)
        .execute(&self.pool)
        .await?;
        self.runtime.changes().announce(goal_id);
        let choices: String = open
            .options
            .iter()
            .enumerate()
            .map(|(index, (_, label))| format!("\n{}. {label}", index + 1))
            .collect();
        let body = crate::locale::text(
            &format!(
                "작업이 답을 기다립니다:\n{}{choices}\n'answer {code} <번호 또는 답>'으로 답해 주세요.",
                open.question
            ),
            &format!(
                "A task waits for your answer:\n{}{choices}\nReply 'answer {code} <number or text>'.",
                open.question
            ),
        );
        let key = format!("run-question:{run_id}:{request_id}");
        super::super::goal_report::report_line(&self.pool, goal_id, &key, &body)
            .await
            .map(drop)
    }

    /// The option the gate picks, or `None` when the question is the owner's.
    async fn decided(&self, thread: &str, cwd: &str, asked: &PendingPrompt) -> Option<usize> {
        let gate = self.gate.as_ref()?;
        if asked.options.is_empty() || irreversible_or_external(asked, Some(cwd)).is_some() {
            return None;
        }
        // The harness reported this itself: a typed event of the session bound to the goal.
        let session = session_of_run(
            SessionRef::new(crate::agent_control::LOCAL_HOST_ID, thread),
            cwd,
            asked,
        )?;
        if gate.session_paused(&session.session_ref).await {
            return None;
        }
        match gate.decide(&session, asked).await {
            Ok(AnswerDecision::Answer { option_index, .. }) => Some(option_index),
            Ok(AnswerDecision::Escalate { .. }) => None,
            Err(error) => {
                tracing::warn!(%error, "a run's question was not judged; the owner decides");
                None
            }
        }
    }

    /// The owner's `answer <code> <reply>`. `None` when no open question has that code.
    pub(crate) async fn answer_by_code(
        &self,
        code: &str,
        reply: &str,
    ) -> Result<Option<String>, SupervisorError> {
        let found = self
            .questions()
            .await?
            .into_iter()
            .find(|(_, open)| open.code.eq_ignore_ascii_case(code));
        let Some((goal_id, open)) = found else {
            return Ok(None);
        };
        let answer = if open.options.is_empty() {
            Value::String(reply.to_owned())
        } else {
            let picked = reply
                .parse::<usize>()
                .ok()
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| open.options.get(index))
                .or_else(|| {
                    open.options
                        .iter()
                        .find(|(_, label)| label.eq_ignore_ascii_case(reply))
                });
            let Some((option_id, _)) = picked else {
                return Ok(Some(crate::locale::text(
                    &format!("1부터 {}까지의 번호로 답해 주세요.", open.options.len()),
                    &format!("Answer with a number from 1 to {}.", open.options.len()),
                )));
            };
            json!({ "optionId": option_id })
        };
        self.answer(&goal_id, &open.request_id, answer).await?;
        Ok(Some(crate::locale::text(
            "답을 전달했습니다. 작업이 이어집니다.",
            "The answer was passed on. The task continues.",
        )))
    }

    async fn questions(&self) -> Result<Vec<(String, OpenQuestion)>, SupervisorError> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT key, value FROM hub_meta WHERE instr(key, ?) = 1")
                .bind(QUESTION_KEY)
                .fetch_all(&self.pool)
                .await?;
        rows.into_iter()
            .map(|(key, value)| {
                let open = serde_json::from_str(&value).map_err(|error| {
                    SupervisorError::Storage(format!("{key} is unreadable: {error}"))
                })?;
                Ok((key[QUESTION_KEY.len()..].to_owned(), open))
            })
            .collect()
    }

    /// Forgets the question `request_id` of `goal_id`, which is answered.
    pub(super) async fn forget_question(
        &self,
        goal_id: &str,
        request_id: &str,
    ) -> Result<(), SupervisorError> {
        sqlx::query(
            "DELETE FROM hub_meta WHERE key = ? AND json_extract(value, '$.request_id') = ?",
        )
        .bind(format!("{QUESTION_KEY}{goal_id}"))
        .bind(request_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Tells the owner that the open question of `goal` can no longer be answered.
    pub(super) async fn close_question(
        &self,
        goal: &SupervisorGoal,
        why: &str,
    ) -> Result<(), SupervisorError> {
        let stored: Option<String> =
            sqlx::query_scalar("DELETE FROM hub_meta WHERE key = ? RETURNING value")
                .bind(format!("{QUESTION_KEY}{}", goal.goal_id))
                .fetch_optional(&self.pool)
                .await?;
        let Some(stored) = stored else {
            return Ok(());
        };
        let open: OpenQuestion = serde_json::from_str(&stored)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        let body = crate::locale::text(
            &format!(
                "질문({})은 더 답할 수 없습니다: {why}\n{}",
                open.code, open.question
            ),
            &format!(
                "Question {} can no longer be answered: {why}\n{}",
                open.code, open.question
            ),
        );
        let key = format!("run-question-lost:{}:{}", goal.goal_id, open.request_id);
        super::super::goal_report::report_line(&self.pool, &goal.goal_id, &key, &body)
            .await
            .map(drop)
    }

    /// The goals with a question waiting for the owner.
    pub(super) async fn asking_goals(&self) -> Result<Vec<String>, SupervisorError> {
        Ok(self
            .questions()
            .await?
            .into_iter()
            .map(|(goal, _)| goal)
            .collect())
    }
}

/// A hub run that asked `prompt`, as the decision gate reads a session. `None` only if the
/// wire shape stops being readable.
fn session_of_run(
    session_ref: SessionRef,
    cwd: &str,
    prompt: &PendingPrompt,
) -> Option<FleetSession> {
    serde_json::from_value(serde_json::json!({
        "sessionRef": session_ref,
        "hostId": session_ref.host_id(),
        "hostLabel": "",
        "title": "",
        "cwd": cwd,
        "agent": "",
        "state": "blocked",
        "stateSource": "provider",
        "stateSinceMs": null,
        "screenChangedAtMs": null,
        "pendingPrompt": prompt,
        "lastAssistantLine": null,
        "updatedAtMs": 0,
        "stale": false,
    }))
    .map_err(|error| tracing::warn!(%error, "a run was not read as a session"))
    .ok()
}
