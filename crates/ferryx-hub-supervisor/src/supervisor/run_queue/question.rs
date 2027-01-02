//! A command of a live run that [`super::super::command_guard`] holds is the owner's alone: it is
//! asked where the work was asked and answered with `answer <code> <number or text>`. While it
//! waits the goal holds a `worker_question` block. A question whose run ends, or whose command
//! stopped waiting, is closed and its answer goes to the next run as a correction. A harness's own
//! question is a prompt in the worker's pane, answered there or through the fleet's session prompt
//! gate.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use ferryx_hub_work::store::{self, Applied};
use ferryx_hub_work::{Attempt, BlockKind, BlockRef, Command, Phase};
use serde_json::{json, Value};
use sqlx::SqliteConnection;
use tokio::sync::oneshot;

use super::{RunQueue, RUN_NEEDS_ANSWER};
use crate::storage::WriteTx;
use crate::supervisor::notice_text::{question_words, without_secrets, OpenQuestion, QUESTION_KEY};
use crate::supervisor::{work_apply, SupervisorError, SupervisorGoal};

/// Request id prefix of a command's question; its key is `<goal key>#<request id>`.
const COMMAND_REQUEST: &str = "command:";
/// The waiting commands of a queue and its clones.
pub(super) type Commands = Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>;

/// Where an owner's answer went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answered {
    /// To the command still waiting in the run that asked.
    ThatRun,
    /// The run no longer waits: the next one gets it.
    NextRun,
    /// The goal is over; nothing will run again.
    TooLate,
}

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
            if let Err(error) = queue.stopped_waiting(&goal_id, &request_id).await {
                tracing::warn!(%error, %goal_id, "an abandoned command question was not closed");
            }
        });
    }
}

impl RunQueue {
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
            closed: false,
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
    ) -> Result<Answered, SupervisorError> {
        let found = self
            .questions()
            .await?
            .into_iter()
            .find(|(goal, open)| goal == goal_id && open.request_id == request_id);
        let Some((_, open)) = found else {
            return Err(SupervisorError::NotFound {
                kind: "waiting command",
                id: request_id.to_owned(),
            });
        };
        let waiting = self.take_command(request_id);
        let allowed = answer["optionId"] == "allow";
        if let Some(waiting) = waiting.filter(|waiting| !waiting.is_closed()) {
            // Handed over first: the question stays stored until the run has the answer.
            if waiting.send(allowed).is_ok() {
                self.forget_question(goal_id, request_id).await?;
                self.close_block(goal_id).await?;
                return Ok(Answered::ThatRun);
            }
        }
        // The answer is kept until the next run has it.
        let sent = self.carry(goal_id, &open.question, allowed).await?;
        self.forget_question(goal_id, request_id).await?;
        self.close_block(goal_id).await?;
        Ok(sent)
    }

    /// Queues the answer to a question nobody waits on for the goal's next run.
    async fn carry(
        &self,
        goal_id: &str,
        question: &str,
        allowed: bool,
    ) -> Result<Answered, SupervisorError> {
        let work = work_apply::load(&self.pool, goal_id).await?;
        if matches!(work.phase, Phase::Done | Phase::Cancelled) {
            return Ok(Answered::TooLate);
        }
        // A correction carries an unsent instruction along by itself; a sent one is repeated here,
        // so the next run is not handed the answer alone.
        // A live run already has its instruction; repeating it would type it twice.
        let sent: Option<String> = sqlx::query_scalar(
            "SELECT instruction FROM supervisor_dispatches
              WHERE goal_id = ?1 AND NOT EXISTS(SELECT 1 FROM supervisor_dispatches
                     WHERE goal_id = ?1 AND state = 'ready')
              ORDER BY id DESC LIMIT 1",
        )
        .bind(goal_id)
        .fetch_optional(&self.pool)
        .await?
        .filter(|_| !matches!(work.phase, Phase::Sending | Phase::Running));
        let said = if allowed {
            crate::locale::text("허용", "allowed")
        } else {
            crate::locale::text("거절", "refused")
        };
        let correction = Command::Correct {
            revision: work.revision,
            text: format!(
                "{}The owner answered your earlier question: {said}.\n{question}",
                sent.map(|text| format!("{text}\n\n")).unwrap_or_default()
            ),
        };
        work_apply::apply(&self.pool, &self.runtime, goal_id, vec![correction])
            .await
            .map_err(work_apply::store_error)?;
        Ok(Answered::NextRun)
    }

    /// The command of `request_id` gave up: its question is closed, and still takes an answer.
    async fn stopped_waiting(
        &self,
        goal_id: &str,
        request_id: &str,
    ) -> Result<(), SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        let applied = self.stop_waiting_in(&mut tx, goal_id, request_id).await?;
        tx.commit().await?;
        self.closed(applied);
        Ok(())
    }

    async fn stop_waiting_in(
        &self,
        conn: &mut SqliteConnection,
        goal_id: &str,
        request_id: &str,
    ) -> Result<Option<Applied>, SupervisorError> {
        sqlx::query(
            "UPDATE hub_meta SET value = json_set(value, '$.closed', json('true'))
              WHERE key = ?",
        )
        .bind(format!("{QUESTION_KEY}{goal_id}#{request_id}"))
        .execute(&mut *conn)
        .await?;
        self.close_block_in(conn, goal_id).await
    }

    /// Closes the goal's live question once no command of it waits.
    async fn close_block(&self, goal_id: &str) -> Result<(), SupervisorError> {
        let mut tx = self.pool.begin_write().await?;
        let applied = self.close_block_in(&mut tx, goal_id).await?;
        tx.commit().await?;
        self.closed(applied);
        Ok(())
    }

    /// Announces a committed [`Self::close_block_in`].
    fn closed(&self, applied: Option<Applied>) {
        if let Some(applied) = applied {
            work_apply::crash_points(&["answer"]);
            work_apply::announce(&self.runtime, &applied);
        }
    }

    async fn close_block_in(
        &self,
        conn: &mut SqliteConnection,
        goal_id: &str,
    ) -> Result<Option<Applied>, SupervisorError> {
        let waiting = questions_in(conn).await?;
        if waiting
            .iter()
            .any(|(goal, open)| goal == goal_id && !open.closed)
        {
            return Ok(None);
        }
        let work = store::load(conn, goal_id)
            .await
            .map_err(work_apply::store_error)?;
        let live = work
            .blocks
            .iter()
            .find_map(|block| match (block.kind, &block.reference) {
                (BlockKind::WorkerQuestion, Some(BlockRef::Request(request))) => Some(*request),
                _ => None,
            });
        let Some(request) = live else {
            return Ok(None);
        };
        let answer = Command::Answer {
            revision: work.revision,
            request,
            text: String::new(),
        };
        match work_apply::apply_in(conn, &self.runtime, goal_id, answer).await {
            Ok(applied) => Ok(Some(applied)),
            // The run's end closed it first.
            Err(store::StoreError::Refused(_)) => Ok(None),
            Err(error) => Err(work_apply::store_error(error)),
        }
    }

    /// Stores `open` under `key` and holds the goal with the live question, which its notice asks.
    /// A question no block notice will carry gets its own in the same transaction: one of a
    /// review run, which holds nothing, and one added to a block whose notice already went out.
    async fn open_question(
        &self,
        key: &str,
        goal_id: &str,
        run_id: &str,
        open: OpenQuestion,
    ) -> Result<(), SupervisorError> {
        let request_id = &open.request_id;
        let stored = serde_json::to_string(&open)
            .map_err(|error| SupervisorError::Storage(error.to_string()))?;
        let insert = sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(stored);
        let mut tx = self.pool.begin_write().await?;
        insert.execute(&mut *tx).await?;
        let work = store::load(&mut tx, goal_id)
            .await
            .map_err(work_apply::store_error)?;
        let running = work
            .run
            .as_ref()
            .filter(|run| work.phase == Phase::Running && run.run_id == run_id)
            .and_then(|run| run.requests.last());
        let mut in_notice = false;
        let mut applied = None;
        if let Some(request) = running {
            let reference = Some(BlockRef::Request(*request));
            let held = work.blocks.iter().find(|block| {
                block.kind == BlockKind::WorkerQuestion && block.reference == reference
            });
            // A notice is worded when it is sent, with every question open by then.
            in_notice = match held {
                None => true,
                Some(block) => {
                    sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM work_outbox
                          WHERE goal_id = ? AND accepted_at_ms IS NULL
                            AND notice_key LIKE '%:' || ?)",
                    )
                    .bind(goal_id)
                    .bind(i64::try_from(block.id).unwrap_or(i64::MAX))
                    .fetch_one(&mut *tx)
                    .await?
                }
            };
            let asked = Command::Asked {
                attempt: Attempt {
                    request: *request,
                    generation: work.generation,
                    run_id: run_id.to_owned(),
                },
                detail: Some(format!(
                    "{RUN_NEEDS_ANSWER}: {request_id}: {}",
                    open.question
                )),
            };
            let asked = work_apply::apply_in(&mut tx, &self.runtime, goal_id, asked)
                .await
                .map_err(work_apply::store_error)?;
            applied = Some(asked);
        }
        if !in_notice {
            let key = format!("run-question:{run_id}:{request_id}");
            let body = without_secrets(&question_words(&open));
            let now = chrono::Utc::now().timestamp_millis();
            store::tell_in(&mut tx, goal_id, &key, &body, now)
                .await
                .map_err(work_apply::store_error)?;
        }
        tx.commit().await?;
        if let Some(applied) = applied {
            work_apply::crash_points(&["asked"]);
            work_apply::announce(&self.runtime, &applied);
        }
        self.runtime.changes().announce(goal_id);
        Ok(())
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
        let said = match self.answer(&goal_id, &open.request_id, answer).await? {
            Answered::ThatRun => crate::locale::text(
                "답을 전달했습니다. 작업이 이어집니다.",
                "The answer was passed on. The task continues.",
            ),
            Answered::NextRun => crate::locale::text(
                "물었던 실행은 끝났습니다. 답은 다음 실행에 전달합니다.",
                "The run that asked has ended. The answer goes to the next one.",
            ),
            Answered::TooLate => crate::locale::text(
                "작업이 이미 끝나 답을 쓸 수 없습니다.",
                "The task has already ended, so the answer was not used.",
            ),
        };
        Ok(Some(said))
    }

    async fn questions(&self) -> Result<Vec<(String, OpenQuestion)>, SupervisorError> {
        questions_in(&mut *self.pool.acquire().await?).await
    }

    /// Forgets the question `request_id` of `goal_id`, which is answered.
    pub(super) async fn forget_question(
        &self,
        goal_id: &str,
        request_id: &str,
    ) -> Result<(), SupervisorError> {
        forget_question_in(&mut *self.pool.acquire().await?, goal_id, request_id).await
    }

    /// Closes the open questions of `goal`, whose run no longer waits, and tells the owner. One
    /// of a goal that goes on still takes an answer, for its next run.
    pub(super) async fn close_question(
        &self,
        goal: &SupervisorGoal,
        why: &str,
    ) -> Result<(), SupervisorError> {
        let goal_id = &goal.goal_id;
        let open: Vec<OpenQuestion> = self
            .questions()
            .await?
            .into_iter()
            .filter(|(id, open)| id == goal_id && !open.closed)
            .map(|(_, open)| open)
            .collect();
        if open.is_empty() {
            return Ok(());
        }
        let work = work_apply::load(&self.pool, goal_id).await?;
        let over = matches!(work.phase, Phase::Done | Phase::Cancelled);
        for open in open {
            // A command still waiting is refused.
            drop(self.take_command(&open.request_id));
            let (code, question) = (&open.code, &open.question);
            let body = if over {
                crate::locale::text(
                    &format!("질문({code})은 더 답할 수 없습니다: {why}\n{question}"),
                    &format!("Question {code} can no longer be answered: {why}\n{question}"),
                )
            } else {
                crate::locale::text(
                    &format!(
                        "질문({code})을 물은 실행이 끝났습니다: {why}\n{question}\n'answer {code} <번호 또는 답>'으로 답하면 다음 실행에 전달합니다."
                    ),
                    &format!(
                        "The run that asked question {code} no longer waits: {why}\n{question}\nReply 'answer {code} <number or text>' and the next run gets it."
                    ),
                )
            };
            let key = format!("run-question-lost:{goal_id}:{}", open.request_id);
            // One commit: the question is not closed without the owner's notice of it.
            let mut tx = self.pool.begin_write().await?;
            let applied = if over {
                forget_question_in(&mut tx, goal_id, &open.request_id).await?;
                None
            } else {
                self.stop_waiting_in(&mut tx, goal_id, &open.request_id)
                    .await?
            };
            let now = chrono::Utc::now().timestamp_millis();
            store::tell_in(&mut tx, goal_id, &key, &body, now)
                .await
                .map_err(work_apply::store_error)?;
            tx.commit().await?;
            self.closed(applied);
            self.runtime.changes().announce(goal_id);
        }
        Ok(())
    }

    /// The goals with a question a command waits on.
    pub(super) async fn asking_goals(&self) -> Result<Vec<String>, SupervisorError> {
        Ok(self
            .questions()
            .await?
            .into_iter()
            .filter(|(_, open)| !open.closed)
            .map(|(goal, _)| goal)
            .collect())
    }
}

/// Every stored question, with its goal.
async fn questions_in(
    conn: &mut SqliteConnection,
) -> Result<Vec<(String, OpenQuestion)>, SupervisorError> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM hub_meta WHERE instr(key, ?) = 1")
            .bind(QUESTION_KEY)
            .fetch_all(conn)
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

async fn forget_question_in(
    conn: &mut SqliteConnection,
    goal_id: &str,
    request_id: &str,
) -> Result<(), SupervisorError> {
    sqlx::query(
        "DELETE FROM hub_meta WHERE key IN (?, ?) AND json_extract(value, '$.request_id') = ?",
    )
    .bind(format!("{QUESTION_KEY}{goal_id}"))
    .bind(format!("{QUESTION_KEY}{goal_id}#{request_id}"))
    .bind(request_id)
    .execute(conn)
    .await?;
    Ok(())
}
