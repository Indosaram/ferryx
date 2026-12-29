//! A harness question of a live run. It is decided by the same gate as a session prompt: the
//! owner's rules, the goal's contract, his past answers and the engine may answer it, and an
//! irreversible or external step is his alone. What is left is asked where the work was asked and
//! answered with `answer <code> <number or text>`. A question whose run ends is reported closed.
//!
//! A command of a run that [`super::super::command_guard`] holds is asked the same way, but is
//! the owner's alone and may be open beside a question of the harness.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::super::answer_history::irreversible_or_external;
use super::super::panel_contract::{
    AnswerDecision, FleetSession, PendingPrompt, PromptOrigin, SessionRef,
};
use super::{RunQueue, RUN_NEEDS_ANSWER};
use crate::storage::now_rfc3339;
use crate::supervisor::{SupervisorError, SupervisorGoal};

/// `hub_meta` key prefix of a goal's question waiting for the owner.
const QUESTION_KEY: &str = "run_question:";
/// Request id prefix of a command's question; its key is `<goal key>#<request id>`.
pub(super) const COMMAND_REQUEST: &str = "command:";
/// The waiting commands of a queue and its clones.
pub(super) type Commands = Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>;

/// The question of a command being waited for. Dropped unanswered (the wait timed out, or the
/// command's process is gone) it is closed.
struct Waiting {
    queue: RunQueue,
    goal_id: String,
    request_id: String,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if self.queue.take_command(&self.request_id).is_none() {
            return;
        }
        let queue = self.queue.clone();
        let goal_id = std::mem::take(&mut self.goal_id);
        let request_id = std::mem::take(&mut self.request_id);
        crate::running_bot::spawn(async move {
            if let Err(error) = queue.answered(&goal_id, &request_id).await {
                tracing::warn!(%error, %goal_id, "an abandoned command question was not closed");
            }
        });
    }
}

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
        custom_option_index: None,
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
            code,
            request_id: request_id.to_owned(),
            options,
            question,
        };
        let key = format!("{QUESTION_KEY}{goal_id}");
        self.open_question(&key, goal_id, run_id, open).await
    }

    /// Asks the owner whether a run of `goal_id` may run `command` and waits for the answer;
    /// the caller bounds the wait.
    pub async fn ask_command(
        &self,
        goal_id: &str,
        run_id: &str,
        command: &str,
    ) -> Result<bool, SupervisorError> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let request_id = format!("{COMMAND_REQUEST}{id}");
        let (answer, answered) = oneshot::channel();
        // Registered first: the owner may answer as soon as the question is stored.
        self.commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(request_id.clone(), answer);
        let _waiting = Waiting {
            queue: self.clone(),
            goal_id: goal_id.to_owned(),
            request_id: request_id.clone(),
        };
        let asked = crate::locale::text("이 명령을 실행해도 될까요?", "May this command run?");
        let open = OpenQuestion {
            code: id[..6].to_owned(),
            request_id: request_id.clone(),
            options: vec![
                (
                    "allow".to_owned(),
                    crate::locale::text("허용", "Allow once"),
                ),
                ("deny".to_owned(), crate::locale::text("거절", "Refuse")),
            ],
            question: format!("{asked}\n{command}"),
        };
        let key = format!("{QUESTION_KEY}{goal_id}#{request_id}");
        self.open_question(&key, goal_id, run_id, open).await?;
        // A closed question (its run ended) drops the sender: not allowed.
        Ok(answered.await.unwrap_or(false))
    }

    fn take_command(&self, request_id: &str) -> Option<oneshot::Sender<bool>> {
        self.commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(request_id)
    }

    pub(super) async fn answer_command(
        &self,
        goal_id: &str,
        request_id: &str,
        answer: &Value,
    ) -> Result<(), SupervisorError> {
        let Some(waiting) = self.take_command(request_id) else {
            return Err(SupervisorError::NotFound {
                kind: "waiting command",
                id: request_id.to_owned(),
            });
        };
        self.answered(goal_id, request_id).await?;
        if waiting.send(answer["optionId"] == "allow").is_err() {
            tracing::warn!(goal_id, "the command stopped waiting before its answer");
        }
        Ok(())
    }

    /// Forgets the question `request_id` and the goal's wait for it.
    pub(super) async fn answered(
        &self,
        goal_id: &str,
        request_id: &str,
    ) -> Result<(), SupervisorError> {
        self.forget_question(goal_id, request_id).await?;
        sqlx::query(
            "UPDATE supervisor_goals SET state_detail = NULL, updated_at = ?
              WHERE goal_id = ? AND run_state = 'running' AND instr(state_detail, ?) = 1",
        )
        .bind(now_rfc3339())
        .bind(goal_id)
        .bind(format!("{RUN_NEEDS_ANSWER}: {request_id}:"))
        .execute(&self.pool)
        .await?;
        self.runtime.changes().announce(goal_id);
        Ok(())
    }

    /// Stores `open` under `key` and asks it where the goal's work was asked.
    async fn open_question(
        &self,
        key: &str,
        goal_id: &str,
        run_id: &str,
        open: OpenQuestion,
    ) -> Result<(), SupervisorError> {
        let (code, request_id) = (&open.code, &open.request_id);
        let stored = serde_json::to_string(&open)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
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
    pub async fn answer_by_code(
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
                let goal = key[QUESTION_KEY.len()..].split('#').next();
                Ok((goal.unwrap_or_default().to_owned(), open))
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
            "DELETE FROM hub_meta WHERE key IN (?, ?) AND json_extract(value, '$.request_id') = ?",
        )
        .bind(format!("{QUESTION_KEY}{goal_id}"))
        .bind(format!("{QUESTION_KEY}{goal_id}#{request_id}"))
        .bind(request_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Tells the owner that the open questions of `goal` can no longer be answered.
    pub(super) async fn close_question(
        &self,
        goal: &SupervisorGoal,
        why: &str,
    ) -> Result<(), SupervisorError> {
        let stored: Vec<String> = sqlx::query_scalar(
            "DELETE FROM hub_meta WHERE key = ?1 OR instr(key, ?1 || '#') = 1 RETURNING value",
        )
        .bind(format!("{QUESTION_KEY}{}", goal.goal_id))
        .fetch_all(&self.pool)
        .await?;
        for stored in stored {
            let open: OpenQuestion = serde_json::from_str(&stored)
                .map_err(|error| SupervisorError::Storage(error.to_string()))?;
            // A command still waiting is refused.
            drop(self.take_command(&open.request_id));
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
            super::super::goal_report::report_line(&self.pool, &goal.goal_id, &key, &body).await?;
        }
        Ok(())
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
