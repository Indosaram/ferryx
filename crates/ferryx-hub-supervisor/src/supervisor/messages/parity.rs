//! What origin/main's conversation turn did around a message that the pane route keeps doing
//! (the parity rows of the supervisor pane session plan): the owner's own words teach owner
//! memory, an owner's messenger message holds an answer obligation, a reply is checked against
//! what the turn's own tool calls stored, a failed reply repeats the question the message
//! answered, every turn is logged as a conversation model call, a failed agent hands the message
//! to the owner's fallback agent, and messenger turns are written to the chat transcript.

use serde::{Deserialize, Serialize};

use super::*;
use crate::chat::turn_outcome;
use crate::supervisor::admission::SubmitOutcome;
use crate::supervisor::obligations;
use crate::supervisor::turns::TurnRecord;
use crate::supervisor::wait_words;

/// What a fallback's request id adds to the failed message's.
const FALLBACK_SUFFIX: &str = ":fallback";
/// The `hub_meta` key prefix of a running fallback, by the fallback's request id.
const FALLBACK_KEY: &str = "pane-fallback:";

/// The request id of the message a resume or a fallback answers again.
pub(super) fn source_of(request_id: &str) -> &str {
    let first = resume::first_of(request_id);
    first.strip_suffix(FALLBACK_SUFFIX).unwrap_or(first)
}

/// Where an owner request stands for its holding line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Waiting {
    /// Typed: its turn runs.
    Typed,
    /// Not typed, for this reason ([`crate::supervisor::wait_words`]); an empty or unknown one
    /// reads as a plain wait.
    Held(String),
    /// Not typed, with nothing holding it but its turn to come.
    Queued,
}

/// How the newest message of the request `source` stands, or `None` when the route holds no
/// open one.
pub async fn waiting_of(pool: &SqlitePool, source: &str) -> Result<Option<Waiting>, sqlx::Error> {
    let row: Option<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT request_id, state, detail, session FROM supervisor_messages
          WHERE request_id = ?1 OR request_id = ?1 || ?2
             OR substr(request_id, 1, length(?1) + length(?3)) = ?1 || ?3
          ORDER BY seq DESC LIMIT 1",
    )
    .bind(source)
    .bind(FALLBACK_SUFFIX)
    .bind(resume::RESUME_SUFFIX)
    .fetch_optional(pool)
    .await?;
    let Some((request_id, state, detail, session)) = row else {
        return Ok(None);
    };
    let state = MessageState::parse(&state);
    if state == MessageState::Typed {
        return Ok(Some(Waiting::Typed));
    }
    if !matches!(state, MessageState::Accepted | MessageState::Handed) {
        return Ok(None);
    }
    if let Some(detail) = detail {
        let code = detail.split(':').next().unwrap_or_default().trim();
        let code = if wait_words::is_reason(code) {
            code
        } else {
            ""
        };
        return Ok(Some(Waiting::Held(code.to_owned())));
    }
    if state == MessageState::Handed {
        return Ok(Some(Waiting::Queued));
    }
    let busy: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM supervisor_messages
                         WHERE session = ? AND request_id != ? AND joined IS NULL
                           AND state IN ('handed', 'typed'))",
    )
    .bind(&session)
    .bind(&request_id)
    .fetch_one(pool)
    .await?;
    if busy {
        return Ok(Some(Waiting::Held(wait_words::AGENT_BUSY.to_owned())));
    }
    let pane: Option<String> =
        sqlx::query_scalar("SELECT state FROM supervisor_pane_sessions WHERE session = ?")
            .bind(&session)
            .fetch_optional(pool)
            .await?;
    Ok(Some(match pane.as_deref() {
        Some("starting") => Waiting::Held(wait_words::AGENT_BOOTING.to_owned()),
        Some("failing") => Waiting::Held(wait_words::NO_AGENT.to_owned()),
        _ => Waiting::Queued,
    }))
}

/// The owner's messenger conversation a row came from: its surface and chat.
fn owner_messenger(row: &Row) -> Option<(String, ChannelProvider, SessionKey)> {
    let Sender::Owner(owner) = row.sender() else {
        return None;
    };
    match row.origin().ok()? {
        Origin {
            surface,
            reply: Reply::Messenger { session },
            ..
        } => Some((owner, surface, session)),
        _ => None,
    }
}

/// A fallback agent answering a message the session's agent failed: kept in `hub_meta` until
/// its turn settles, so a restart still puts the session back and says who answered.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Fallback {
    pub(super) session: String,
    /// The agent that failed.
    pub(super) from: String,
    /// The fallback agent.
    pub(super) to: String,
    /// What the fallback switched the session to.
    pub(super) choice: SessionChoice,
    /// The owner's own choice for the session, put back once no fallback of it runs any more.
    pub(super) original: SessionChoice,
    /// Why the first agent failed, told with the fallback's failure when that fails too.
    #[serde(default)]
    pub(super) why: String,
}

impl Fallback {
    /// Stored when the message is handed over: it says only what is known then. The app shows
    /// it above the other agent's answer once there is one ([`Messages::passed_on_view`]), and
    /// with both failures when the other agent failed too ([`Self::both_failed`]).
    fn note(&self) -> String {
        crate::locale::text(
            &format!(
                "{}이(가) 답하지 못해 메시지를 {}에게 넘겼습니다.",
                self.from, self.to
            ),
            &format!(
                "{} did not answer; the message went to {}.",
                self.from, self.to
            ),
        )
    }

    /// What the sender reads when the fallback failed too (`then`): both agents and both reasons.
    fn both_failed(&self, then: &str) -> String {
        crate::locale::text(
            &format!(
                "{}이(가) 답하지 못했고({}) {}도 실패해 아무도 답하지 못했습니다: {then}",
                self.from, self.why, self.to
            ),
            &format!(
                "{} did not answer ({}) and {} failed too, so neither answered: {then}",
                self.from, self.why, self.to
            ),
        )
    }
}

/// What a settle shows besides the turn's own words, read before its transaction.
#[derive(Debug, Default)]
pub(super) struct Checked {
    /// The finished reply rendered from what the turn stored (`owner_reply::finish_reply`).
    body: Option<String>,
    /// Added to a failed reply: what the message had already set going.
    kept: Option<String>,
    /// The fallback this turn ran as.
    fallback: Option<Fallback>,
}

impl Checked {
    /// `shown` as its origin is told it.
    pub(super) fn apply(&self, shown: TurnOutcome) -> TurnOutcome {
        match shown {
            TurnOutcome::Finished {
                text,
                truncated,
                usage,
            } => {
                let text = self.body.clone().unwrap_or(text);
                let text = match &self.fallback {
                    Some(fallback) if !turn_outcome::is_explicit_silence(&text) => {
                        format!("{}\n\n{text}", fallback.note())
                    }
                    _ => text,
                };
                TurnOutcome::Finished {
                    text,
                    truncated,
                    usage,
                }
            }
            TurnOutcome::Failed { code, message } => {
                let message = match &self.fallback {
                    Some(fallback) => fallback.both_failed(&message),
                    None => message,
                };
                TurnOutcome::Failed {
                    message: match &self.kept {
                        Some(kept) => format!("{message}\n{kept}"),
                        None => message,
                    },
                    code,
                }
            }
            other => other,
        }
    }
}

impl Messages {
    /// What a newly stored message starts besides its turn. Only the owner's own first copy of a
    /// message counts: a resume, a fallback, a repeated request id, another person, a webhook and
    /// a hub event never teach and never open an obligation, and words he forwarded or quoted
    /// never teach.
    pub(super) async fn after_store(&self, row: &Row) {
        let Sender::Owner(owner) = row.sender() else {
            return;
        };
        if source_of(&row.request_id) != row.request_id {
            return;
        }
        let Ok(origin) = row.origin() else {
            return;
        };
        if !row.quoted && crate::supervisor::memory::learns_from(origin.surface) {
            let receipt = crate::supervisor::memory::queue_owner_text(
                &self.pool,
                &owner,
                origin.surface,
                &row.request_id,
                None,
                &row.text,
            )
            .await;
            tracing::debug!(request = %row.request_id, %receipt, "owner words queued for learning");
        }
        self.open_obligation(row).await;
    }

    /// Opens the answer obligation of the owner's own messenger message `row`: holding and
    /// progress lines until the route answers it ([`Self::answer_obligations`]). The app needs
    /// none, it shows the pane. A message whose turn already settled (another task took it
    /// between its store and here) had its answer posted before the obligation existed: it is
    /// answered at once, so no holding line follows an answer.
    pub(super) async fn open_obligation(&self, row: &Row) {
        let Some((_, surface, session)) = owner_messenger(row) else {
            return;
        };
        if source_of(&row.request_id) != row.request_id {
            return;
        }
        let conversation = session.storage_key();
        let request = obligations::OwnerRequest {
            adapter: surface.as_str(),
            conversation_id: &conversation,
            source_message_id: &row.request_id,
            channel_id: Some(&session.channel_id),
            thread_id: session.thread_id.as_deref(),
            text: &row.text,
            resume: None,
        };
        drop(obligations::open_and_arm(&self.pool, &request).await);
        match self.row(&row.request_id).await {
            Ok(Some(now)) if now.state().is_final() => {
                self.answer_obligations(std::slice::from_ref(&now)).await;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, request = %row.request_id, "a message was not read back after its obligation opened");
            }
        }
    }

    /// Opens the obligations a crash between a message's store and [`Self::after_store`] left
    /// unopened: the owner's messenger messages still waiting or running, stored over a minute
    /// ago, with none.
    pub(super) async fn open_missing_obligations(&self) -> Result<(), MessageError> {
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages
              WHERE sender_kind = 'owner' AND state IN ('accepted', 'handed', 'typed')
                AND accepted_at < strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-60 seconds')
                AND request_id NOT LIKE '%:resume:%' AND request_id NOT LIKE '%:fallback'
                AND request_id NOT IN (SELECT source_message_id FROM owner_answer_obligations)
              ORDER BY seq"
        ))
        .fetch_all(&self.pool)
        .await?;
        for row in rows {
            self.open_obligation(&row).await;
        }
        Ok(())
    }

    /// The owner's messenger message `row` was typed: its holding lines say it runs.
    pub(super) async fn obligation_running(&self, row: &Row) {
        self.obligation_status(row, "running").await;
    }

    /// The turn of the owner's messenger message `row` asks him a question, shown to him as its
    /// card (`open`), or he answered it: no "still thinking" line is posted while it is open, as
    /// the question is the answer he waits for (Q-1).
    pub(super) async fn obligation_question(&self, row: &Row, open: bool) {
        let status = if open {
            obligations::QUESTION_OPEN
        } else {
            "running"
        };
        self.obligation_status(row, status).await;
    }

    async fn obligation_status(&self, row: &Row, status: &str) {
        if let Some((_, surface, _)) = owner_messenger(row) {
            obligations::note_status(
                &self.pool,
                surface.as_str(),
                source_of(&row.request_id),
                status,
            )
            .await;
        }
    }

    /// The route posted the reply of each owner messenger message in `rows`: its obligation is
    /// answered, so no holding line follows and nothing answers it a second time.
    pub(super) async fn answer_obligations(&self, rows: &[Row]) {
        for row in rows {
            let Some((_, surface, _)) = owner_messenger(row) else {
                continue;
            };
            let answered = obligations::answered_by_route(
                &self.pool,
                surface.as_str(),
                source_of(&row.request_id),
            );
            if let Err(error) = answered.await {
                tracing::warn!(%error, request = %row.request_id, "an owner answer obligation was not closed");
            }
        }
    }

    /// The reply of `leader`'s turn checked against `record`, what its own tool calls stored, as
    /// origin/main's owner turns were: a claim of started work with nothing stored is corrected,
    /// and a failure says what was already registered so it is not sent again. Also the fallback
    /// this turn ran as.
    pub(super) async fn checked(
        &self,
        leader: &Row,
        outcome: &TurnOutcome,
        record: Option<&TurnRecord>,
    ) -> Checked {
        let fallback = match read_fallback(&self.pool, &leader.request_id).await {
            Ok(fallback) => fallback,
            Err(error) => {
                tracing::warn!(%error, request = %leader.request_id, "a fallback record was not read");
                None
            }
        };
        let mut checked = Checked {
            fallback,
            ..Checked::default()
        };
        let (Some((owner, surface, session)), Some(record)) = (owner_messenger(leader), record)
        else {
            return checked;
        };
        let thread = session
            .thread_id
            .as_deref()
            .map(|thread| (session.channel_id.as_str(), thread));
        let pool = &self.pool;
        match outcome {
            TurnOutcome::Finished { text, .. } => {
                let rendered = crate::chat::owner_reply::finish_reply(
                    pool,
                    &owner,
                    text,
                    record.clone(),
                    surface,
                    thread,
                )
                .await;
                if !rendered.trim().is_empty() && rendered != text.trim() {
                    checked.body = Some(rendered);
                }
            }
            TurnOutcome::Failed { .. } => {
                if let Some(kept) = kept_line(record) {
                    let text = crate::chat::owner_reply::finish_reply(
                        pool,
                        &owner,
                        &kept,
                        record.clone(),
                        surface,
                        thread,
                    );
                    checked.kept = Some(text.await);
                }
            }
            _ => {}
        }
        checked
    }

    /// Logs `leader`'s turn as one conversation model call, which also tells role health how the
    /// supervisor's role fares, as origin/main's core turns did.
    pub(super) async fn log_call(
        &self,
        leader: &Row,
        outcome: &TurnOutcome,
        harness: &str,
        session: Option<&SessionRow>,
    ) {
        let prompt = leader.handed_text.as_deref().unwrap_or(&leader.text);
        let cause = crate::usage::current_cause()
            .unwrap_or_else(|| crate::usage::CallCause::new("conversation"));
        let mut call = crate::usage::ModelCall::start("conversation", prompt, Some(cause));
        call.provider = (!harness.is_empty()).then(|| harness.to_owned());
        call.model = session.and_then(|row| row.current.model.clone());
        call.outcome = match outcome {
            TurnOutcome::Finished { .. } => "ok",
            TurnOutcome::Stopped => "cancelled",
            _ => "failed",
        }
        .to_owned();
        if let TurnOutcome::Finished {
            usage: Some(total), ..
        } = outcome
        {
            call.usage.total = Some(*total);
        }
        call.ms = chrono::DateTime::parse_from_rfc3339(&leader.accepted_at)
            .ok()
            .and_then(|accepted| {
                u64::try_from(
                    (chrono::Utc::now() - accepted.with_timezone(&chrono::Utc)).num_milliseconds(),
                )
                .ok()
            })
            .unwrap_or_default();
        let runtime = self.sessions.runtime();
        if let Err(error) = crate::usage::record_call(&self.pool, runtime.roles(), &call).await {
            tracing::warn!(%error, request = %leader.request_id, "a conversation turn was not logged");
        }
    }

    /// Hands `leader`'s failed message to the owner's fallback agent when he set one and the
    /// session's agent is not it already: the session is switched to it and the message (with
    /// what was steered into it) is stored again under `<id>:fallback`, answered by its turn.
    /// Nothing falls back for a turn that did something (it could repeat it), whose outcome is
    /// unknown, that a limit or fence refused, that was itself a fallback, or that is not a
    /// person's message. A fallback already handed over before a restart cut this settle short
    /// is the one the message keeps, whatever the outcome read now: it is never handed twice and
    /// its record (with the owner's own choice) is never rewritten. `None` leaves the failure
    /// to the resume ladder.
    pub(super) async fn fall_back(
        &self,
        leader: &Row,
        outcome: &TurnOutcome,
        record: Option<&TurnRecord>,
        session: Option<&SessionRow>,
    ) -> Option<Fallback> {
        let request_id = format!("{}{FALLBACK_SUFFIX}", leader.request_id);
        match read_fallback(&self.pool, &request_id).await {
            Ok(Some(existing)) => return self.hand_over(leader, &request_id, existing).await,
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, request = %leader.request_id, "a fallback record was not read");
                return None;
            }
        }
        let TurnOutcome::Failed { code, message } = outcome else {
            return None;
        };
        if code == MESSAGE_HELD
            || message.contains(turn_outcome::DENIAL_LIMIT)
            || is_fallback(&leader.request_id)
            || record.is_some_and(|record| {
                record.acted
                    || record.queued
                    || record.submit_attempted()
                    || !record.corrected.is_empty()
            })
        {
            return None;
        }
        if matches!(leader.sender(), Sender::Webhook(_) | Sender::Internal(_)) {
            return None;
        }
        let session = session?;
        let settings = match crate::supervisor::core_agent::load_settings(&self.pool).await {
            Ok(settings) => settings?,
            Err(error) => {
                tracing::warn!(%error, "the fallback setting was not read");
                return None;
            }
        };
        let chosen = settings.fallback?;
        let choice = SessionChoice {
            agent: ferryx_hub_proto::harness::pane_agent(&chosen.harness),
            model: chosen.model,
            effort: None,
        };
        if same_agent(&choice, &session.current) {
            return None;
        }
        // While another message's fallback runs in the session, the owner's own choice is the
        // one that fallback keeps, never the fallback agent it switched to.
        let original = match active_fallbacks(&self.pool).await {
            Ok(active) => active
                .into_iter()
                .find(|(_, running)| running.session == session.session)
                .map(|(_, running)| running.original)
                .unwrap_or_else(|| session.wanted.clone()),
            Err(error) => {
                tracing::warn!(%error, "the running fallbacks were not read");
                return None;
            }
        };
        let label = |choice: &SessionChoice| match &choice.model {
            Some(model) => format!("{} ({model})", choice.agent),
            None => choice.agent.clone(),
        };
        let fallback = Fallback {
            session: session.session.clone(),
            from: label(&session.current),
            to: label(&choice),
            choice,
            original,
            why: format!("{code}: {message}"),
        };
        if let Err(error) = insert_fallback(&self.pool, &request_id, &fallback).await {
            tracing::warn!(%error, request = %leader.request_id, "a fallback was not recorded");
            return None;
        }
        // A record another settle wrote first is the one kept.
        let kept = match read_fallback(&self.pool, &request_id).await {
            Ok(Some(kept)) => kept,
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(%error, "a fallback record was not read back");
                return None;
            }
        };
        self.hand_over(leader, &request_id, kept).await
    }

    /// Switches the session to `fallback`'s agent (unless it runs it already) and stores
    /// `leader`'s message again as `request_id`; storing it again is the same message. When
    /// that fails the fallback is ended, which puts the owner's choice back.
    async fn hand_over(
        &self,
        leader: &Row,
        request_id: &str,
        fallback: Fallback,
    ) -> Option<Fallback> {
        let principal = match leader.sender() {
            Sender::Owner(principal) | Sender::Person(principal) => principal,
            Sender::Webhook(_) | Sender::Internal(_) => return None,
        };
        let handed = async {
            let row = self.sessions.load(&fallback.session).await?;
            if row.wanted != fallback.choice {
                self.sessions
                    .choose(&fallback.session, &fallback.choice)
                    .await?;
            }
            let steered: Vec<String> = sqlx::query_scalar(
                "SELECT text FROM supervisor_messages
                  WHERE joined = ? AND sender_kind != 'internal' ORDER BY seq",
            )
            .bind(&leader.request_id)
            .fetch_all(&self.pool)
            .await?;
            let mut text = leader.text.clone();
            for added in steered {
                text.push_str("\n\n");
                text.push_str(&added);
            }
            let submission = Submission {
                request_id: request_id.to_owned(),
                sender: SenderIn::Person(principal),
                origin: leader.origin()?,
                text,
                session: (leader.sender_kind == "owner").then(|| leader.session.clone()),
                cwd: None,
                // The session exists already: the fallback runs in it, so nothing is created.
                title: None,
            };
            self.submit_in_step(submission, leader.quoted).await
        };
        match handed.await {
            Ok(_) => {
                // The app shows the failed message answered by the other agent; the fallback's
                // row keeps why until its own turn says otherwise.
                let noted = sqlx::query(
                    "UPDATE supervisor_messages SET detail = ? WHERE request_id = ? AND detail IS NULL",
                )
                .bind(fallback.note())
                .bind(request_id)
                .execute(&self.pool)
                .await;
                if let Err(error) = noted {
                    tracing::warn!(%error, "a fallback's note was not stored");
                }
                Some(fallback)
            }
            Err(error) => {
                tracing::warn!(%error, request = %leader.request_id, "the fallback agent was not given the message");
                if let Err(error) = self.end_fallback(request_id, &fallback).await {
                    tracing::warn!(%error, "a failed fallback was not ended");
                }
                None
            }
        }
    }

    /// Ends every fallback whose message no longer runs, however it ended: answered, failed,
    /// cancelled while it waited, held, refused at launch, expired or stopped with everything
    /// else, or never stored because the failed message settled without passing it on.
    pub(super) async fn settle_fallbacks(&self) {
        let active = match active_fallbacks(&self.pool).await {
            Ok(active) => active,
            Err(error) => {
                tracing::warn!(%error, "the running fallbacks were not read");
                return;
            }
        };
        for (request_id, fallback) in active {
            match fallback_ended(&self.pool, &request_id).await {
                Ok(false) => {}
                Ok(true) => {
                    if let Err(error) = self.end_fallback(&request_id, &fallback).await {
                        tracing::warn!(%error, session = %fallback.session, "a fallback was not ended");
                    }
                }
                Err(error) => tracing::warn!(%error, "a fallback's message was not read"),
            }
        }
    }

    /// Ends the fallback `request_id`: the session gets the owner's own choice back unless he
    /// chose another agent meanwhile (his choice wins) or another fallback of it still runs.
    async fn end_fallback(
        &self,
        request_id: &str,
        fallback: &Fallback,
    ) -> Result<(), MessageError> {
        let others = active_fallbacks(&self.pool)
            .await?
            .into_iter()
            .any(|(id, running)| id != request_id && running.session == fallback.session);
        if !others {
            let row = self.sessions.load(&fallback.session).await?;
            if row.wanted == fallback.choice {
                self.sessions
                    .choose(&fallback.session, &fallback.original)
                    .await?;
            }
        }
        clear_fallback(&self.pool, request_id).await
    }

    /// How the app shows `row`: a message whose failed agent passed it to the owner's fallback
    /// is one message, running and then answered by the other agent with a line saying so, not
    /// a failure followed by a second copy. `None` for any other message.
    pub(super) async fn passed_on_view(&self, row: &Row) -> Result<Option<Message>, MessageError> {
        if is_fallback(&row.request_id) {
            return Ok(None);
        }
        let Some(answer) = self
            .row(&format!("{}{FALLBACK_SUFFIX}", row.request_id))
            .await?
        else {
            return Ok(None);
        };
        let state = answer.state();
        let result = answer.outcome();
        let note = row.detail.as_deref();
        let reply = state.is_final().then(|| {
            let reply = reply_text(state, result.as_ref(), answer.detail.as_deref());
            match (state, note) {
                (MessageState::Finished, Some(note))
                    if !turn_outcome::is_explicit_silence(&reply) =>
                {
                    format!("{note}\n\n{reply}")
                }
                (MessageState::Failed | MessageState::Uncertain, Some(_)) => {
                    both_failed_text(row, &reply)
                }
                _ => reply,
            }
        });
        Ok(Some(Message {
            request_id: row.request_id.clone(),
            session: row.session.clone(),
            sender: row.sender(),
            origin: row.origin()?,
            text: row.text.clone(),
            state,
            joined: row.joined.clone(),
            detail: note.map(str::to_owned).or_else(|| answer.detail.clone()),
            stopping: row.stopping_at.is_some() && !state.is_final(),
            result,
            reply,
            accepted_at: row.accepted_at.clone(),
        }))
    }
}

/// Says that the first agent of `first` and its fallback both failed, with why: `then` is the
/// fallback's failure.
fn both_failed_text(first: &Row, then: &str) -> String {
    let note = first.detail.as_deref().unwrap_or_default();
    let why = match first.outcome() {
        Some(TurnOutcome::Failed { code, message }) => format!("{code}: {message}"),
        _ => crate::locale::text("알 수 없음", "not known"),
    };
    crate::locale::text(
        &format!(
            "{note} 그 에이전트도 실패해 아무도 답하지 못했습니다.\n처음: {why}\n다음: {then}"
        ),
        &format!("{note} It failed too, so neither answered.\nFirst: {why}\nThen: {then}"),
    )
}

/// Whether `request_id` is a fallback's: its row is shown inside its failed message's.
pub(super) fn is_fallback(request_id: &str) -> bool {
    request_id.ends_with(FALLBACK_SUFFIX)
}

/// Whether `choice` runs what `current` runs: the same agent and model.
fn same_agent(choice: &SessionChoice, current: &SessionChoice) -> bool {
    choice.agent == current.agent && choice.model == current.model
}

/// What the owner is told after a failed turn that had set something going, as origin/main's
/// `started_anyway`: `None` when it set nothing going.
pub(super) fn kept_line(record: &TurnRecord) -> Option<String> {
    let started = record.outcomes.iter().any(|outcome| {
        matches!(
            outcome,
            SubmitOutcome::Admitted(_) | SubmitOutcome::AwaitingOwner(_)
        )
    });
    let shown = started || !record.corrected.is_empty();
    if !shown && !record.queued {
        return None;
    }
    Some(if shown {
        crate::locale::text(
            "그래도 이 메시지로 아래 작업은 이미 등록됐으니 다시 보내지 마세요.",
            "What this message had already set going is below, so do not send it again.",
        )
    } else {
        crate::locale::text(
            "그래도 이 메시지의 작업은 이미 백로그에 있으니 다시 보내지 마세요.",
            "What this message asked for is already in the backlog, so do not send it again.",
        )
    })
}

/// The open question the owner's failed message `row` answered ([`questions::note_answer`]),
/// as he reads it again, so his next message may answer it: origin/main's failure notice did.
pub(super) async fn asked_again(
    conn: &mut SqliteConnection,
    row: &Row,
    state: MessageState,
) -> Result<Option<String>, MessageError> {
    if !matches!(state, MessageState::Failed | MessageState::Uncertain) {
        return Ok(None);
    }
    let Some((_, surface, _)) = owner_messenger(row) else {
        return Ok(None);
    };
    let source = source_of(&row.request_id);
    let Some(question) = questions::answered_again(&mut *conn, surface.as_str(), source).await?
    else {
        return Ok(None);
    };
    Ok(Some(questions::render_stored(&mut *conn, &question).await?))
}

/// A row whose message went to the fallback agent: its reply is the fallback's, and its detail
/// says which agent answered for which (the fallback's own row loses its note once typed).
pub(super) async fn passed_on(
    conn: &mut SqliteConnection,
    row: &Row,
    fallback: &Fallback,
) -> Result<(), MessageError> {
    sqlx::query(
        "UPDATE supervisor_messages SET post_state = 'merged', detail = ? WHERE request_id = ?",
    )
    .bind(fallback.note())
    .bind(&row.request_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Writes the messenger exchange of `row` to the chat transcript (`messages`), keyed by its
/// conversation, as origin/main's turns did: history, `/omo-undo`, `/omo-retry` and the
/// dashboard's session view read it.
pub(super) async fn transcribe(
    conn: &mut SqliteConnection,
    row: &Row,
    key: &SessionKey,
    reply: &str,
) -> Result<(), MessageError> {
    let store = |error: crate::error::HubError| MessageError::new(MESSAGE_STORE, error.to_string());
    let key = key.storage_key();
    if row.sender_kind != "internal" {
        crate::chat::transcript::record_in(&mut *conn, &key, "user", &row.text)
            .await
            .map_err(store)?;
    }
    if turn_outcome::is_explicit_silence(reply) {
        return Ok(());
    }
    crate::chat::transcript::record_in(&mut *conn, &key, "assistant", reply)
        .await
        .map_err(store)?;
    Ok(())
}

pub(super) async fn read_fallback(
    pool: &SqlitePool,
    request_id: &str,
) -> Result<Option<Fallback>, MessageError> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(format!("{FALLBACK_KEY}{request_id}"))
        .fetch_optional(pool)
        .await?;
    stored
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))
}

/// Records `fallback` unless one is recorded for `request_id` already: that one is kept.
pub(super) async fn insert_fallback(
    pool: &SqlitePool,
    request_id: &str,
    fallback: &Fallback,
) -> Result<(), MessageError> {
    let json = serde_json::to_string(fallback)
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
    sqlx::query("INSERT OR IGNORE INTO hub_meta(key, value) VALUES(?, ?)")
        .bind(format!("{FALLBACK_KEY}{request_id}"))
        .bind(json)
        .execute(pool)
        .await?;
    Ok(())
}

/// Every recorded fallback, by the fallback's request id, oldest first.
async fn active_fallbacks(pool: &SqlitePool) -> Result<Vec<(String, Fallback)>, MessageError> {
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM hub_meta WHERE key LIKE ? ORDER BY rowid")
            .bind(format!("{FALLBACK_KEY}%"))
            .fetch_all(pool)
            .await?;
    let mut active = Vec::with_capacity(stored.len());
    for (key, json) in stored {
        let Some(request_id) = key.strip_prefix(FALLBACK_KEY) else {
            continue;
        };
        match serde_json::from_str(&json) {
            Ok(fallback) => active.push((request_id.to_owned(), fallback)),
            Err(error) => tracing::warn!(%error, key, "a fallback record was not read"),
        }
    }
    Ok(active)
}

/// Whether the fallback `request_id` no longer runs: its message settled, or it was never
/// stored and the failed message it was for settled without it.
async fn fallback_ended(pool: &SqlitePool, request_id: &str) -> Result<bool, MessageError> {
    let state = |id: String| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM supervisor_messages WHERE request_id = ?",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
    };
    let running = |state: &str| matches!(state, "accepted" | "handed" | "typed");
    if let Some(own) = state(request_id.to_owned()).await? {
        return Ok(!running(own.as_str()));
    }
    let failed = request_id
        .strip_suffix(FALLBACK_SUFFIX)
        .unwrap_or(request_id);
    Ok(state(failed.to_owned())
        .await?
        .is_none_or(|leader| !running(leader.as_str())))
}

async fn clear_fallback(pool: &SqlitePool, request_id: &str) -> Result<(), MessageError> {
    sqlx::query("DELETE FROM hub_meta WHERE key = ?")
        .bind(format!("{FALLBACK_KEY}{request_id}"))
        .execute(pool)
        .await?;
    Ok(())
}
