use super::*;
use crate::supervisor::questions;

fn refused(error: &admission::AdmissionError) -> WorkToolRejection {
    WorkToolRejection::new(error.code(), &error.to_string())
}

/// The channel and the thread of a Slack `scope`; the thread is empty at the top level.
fn place(scope: &ConversationScope) -> (&str, &str) {
    let mut parts = scope.channel_key.split(':').skip(3);
    (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    )
}

impl SlackWorkTools {
    /// The conversation whose questions a message of `scope` answers.
    async fn conversation(
        &self,
        scope: &ConversationScope,
        actor: &ActorContext,
    ) -> Result<questions::Conversation, WorkToolRejection> {
        let (channel, thread) = place(scope);
        questions::Conversation::slack(&self.pool, &actor.principal, scope.key(), channel, thread)
            .await
            .map_err(|error| refused(&error))
    }

    /// The question `actor`'s message answers by [`questions::bind`].
    async fn bound_question(
        &self,
        scope: &ConversationScope,
        turn: Option<u64>,
        actor: &ActorContext,
    ) -> Result<Option<questions::Bound>, WorkToolRejection> {
        let conversation = self.conversation(scope, actor).await?;
        let reference = reply_reference_for(scope, turn).map(questions::Reference::Message);
        questions::bind(&self.pool, actor, &conversation, reference.as_ref(), true)
            .await
            .map_err(|error| refused(&error))
    }

    /// `draft` as the question `actor`'s message asks in `scope`, after it answered `follows`.
    async fn asked_here(
        &self,
        scope: &ConversationScope,
        actor: &ActorContext,
        follows: Option<String>,
        draft: questions::QuestionDraft,
    ) -> Result<questions::QuestionDraft, WorkToolRejection> {
        let (channel, _) = place(scope);
        let conversation = self.conversation(scope, actor).await?;
        Ok(questions::QuestionDraft {
            conversation_id: scope.key(),
            channel_id: channel.to_owned(),
            thread_id: conversation.thread_id().to_owned(),
            asked_by: Some(questions::source_of(actor)),
            follows,
            ..draft
        })
    }

    pub(super) async fn answer_question(
        &self,
        scope: &ConversationScope,
        turn: Option<u64>,
        actor: &ActorContext,
        question_id: &str,
        answer: &str,
        engine_corrects: bool,
    ) -> Result<SubmitOutcome, WorkToolRejection> {
        let Some(answered) = questions::answer_question(&self.pool, actor, question_id, answer)
            .await
            .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
        else {
            return Err(WorkToolRejection::new(
                "SUPERVISOR_QUESTION_INVALID",
                "That clarification is stale or the answer is invalid.",
            ));
        };
        let questions::Answered {
            mut draft,
            selected,
            by_typo,
        } = answered;
        // The turn may have been stopped before the answer was recorded.
        if actor_for(scope, turn).is_none() {
            let ended = questions::withdraw(&self.pool, actor, None).await;
            return Err(refused(&ended));
        }
        // A typo the hub read as a project name is named in the reply.
        let typo_project = if by_typo && draft.missing == "project" {
            Some(selected.clone())
        } else {
            None
        };
        match draft.missing.as_str() {
            "project" => {
                draft.work.project_id = Some(selected.clone());
                if draft.work.host_id.is_none() {
                    if let Ok(Some(host_id)) =
                        crate::supervisor::app_work::single_host(&self.pool, &selected).await
                    {
                        draft.work.host_id = Some(host_id);
                    }
                }
            }
            "host" => draft.work.host_id = Some(selected),
            _ => {
                return Err(WorkToolRejection::new(
                    "SUPERVISOR_QUESTION_INVALID",
                    "Unsupported clarification.",
                ))
            }
        }
        let mut outcome = admission::submit_scoped(
            &self.pool,
            &self.runtime,
            actor,
            &draft.work,
            None,
            engine_corrects,
            Some(question_id),
        )
        .await
        .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?;
        if let Some(project_id) = &typo_project {
            let named = crate::supervisor::app_work::announce_inferred(
                &self.pool,
                project_id,
                &mut outcome,
            );
            if let Err(error) = named.await {
                tracing::warn!(%error, "the typo-matched project was not named in the reply");
            }
        }
        // The work still needs a choice: the owner's next number answers that question.
        if let SubmitOutcome::NeedsChoice { missing, detail } = &outcome {
            let next = crate::supervisor::app_work::next_question(&self.pool, draft, missing)
                .await
                .map_err(|error| refused(&error))?;
            if let Some(next) = next {
                let next = self
                    .asked_here(scope, actor, Some(question_id.to_owned()), next)
                    .await?;
                let missing = next.missing.clone();
                // His message is an answer, not a request that narrows the list.
                let asked = self.ask_owner(scope, turn, actor, next, "", None).await?;
                let detail = format!("{detail}\n{asked}");
                outcome = SubmitOutcome::NeedsChoice { missing, detail };
            }
        }
        Ok(outcome)
    }

    /// Asks the owner the question `draft` misses an answer to
    /// ([`crate::supervisor::app_work::ask_choice`]) and returns its text. A turn that ended
    /// meanwhile asks nothing.
    async fn ask_owner(
        &self,
        scope: &ConversationScope,
        turn: Option<u64>,
        actor: &ActorContext,
        draft: questions::QuestionDraft,
        owner_text: &str,
        confirming: Option<&str>,
    ) -> Result<String, WorkToolRejection> {
        use crate::supervisor::app_work::ask_choice;
        let asked = ask_choice(&self.pool, &draft, owner_text, confirming).await;
        let (question_id, question) = asked.map_err(|error| refused(&error))?;
        if actor_for(scope, turn).is_none() {
            let ended = questions::withdraw(&self.pool, actor, Some(&question_id)).await;
            return Err(refused(&ended));
        }
        Ok(format!(
            "{question}\nReply in this thread with the question id and an option number or name: {question_id}"
        ))
    }

    /// Finishes the answer `actor`'s message gave a question, when none of the turn's tool calls
    /// did: one an earlier run recorded, or, unless the model `acted`, a message that is just an
    /// option. `None` when there is nothing to finish.
    async fn finish_answer(
        &self,
        scope: &ConversationScope,
        turn: Option<u64>,
        actor: &ActorContext,
        acted: bool,
    ) -> Result<Option<SubmitOutcome>, WorkToolRejection> {
        let store = |error: admission::AdmissionError| refused(&error);
        let answered = questions::answered_by(&self.pool, actor).await;
        let question_id = match answered.map_err(store)? {
            Some(question_id) => question_id,
            None if acted => return Ok(None),
            None => match self.bound_question(scope, turn, actor).await? {
                Some(bound) if bound.exact => bound.question_id,
                _ => return Ok(None),
            },
        };
        let admitted = admission::admitted_before(&self.pool, actor).await;
        if let Some(outcome) = admitted.map_err(store)? {
            return Ok(Some(outcome));
        }
        let answer = &actor.source_body;
        self.answer_question(scope, turn, actor, &question_id, answer, false)
            .await
            .map(Some)
    }

    pub fn new(pool: SqlitePool, runtime: Arc<crate::supervisor::SupervisorRuntime>) -> Self {
        Self {
            pool,
            runtime,
            sessions: None,
        }
    }

    /// Serves the session tools (list, read, answer, send, stop) too.
    pub fn with_sessions(mut self, sessions: Arc<SessionTools>) -> Self {
        self.sessions = Some(sessions);
        self
    }
}

#[async_trait]
impl WorkToolHandler for SlackWorkTools {
    async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        let turn = request.turn;
        let Some(actor) = actor_for(&request.scope, turn) else {
            return Err(WorkToolRejection::new(
                "SUPERVISOR_WORK_SCOPE",
                "no authenticated owner message is in flight for this conversation turn",
            ));
        };
        let submits = matches!(request.call, WorkToolCall::Submit { .. });
        if submits {
            // A turn run again gets the goal its first run admitted, whatever else that run had
            // already settled (an answered question, a confirmation).
            match admission::admitted_before(&self.pool, &actor).await {
                Ok(Some(outcome)) => {
                    update_record(&request.scope, turn, |record| {
                        record.outcomes.push(outcome.clone());
                    });
                    return serde_json::to_value(&outcome).map_err(|error| {
                        WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    update_record(&request.scope, turn, |record| {
                        record.rejected.push(error.code().into());
                    });
                    return Err(WorkToolRejection::new(error.code(), &error.to_string()));
                }
            }
        }
        if !submits && !crate::supervisor::app_work::only_reads(&request.call) {
            update_record(&request.scope, turn, |record| record.acted = true);
        }
        // A question this message answered before it admitted anything is finished by the first
        // call of its next run, as the first run answered it. A correction instead sends the
        // owner's words to work that already runs, unless he replied to the question. Once a turn
        // tried and was refused, only a submit tries again; every later call stands on its own.
        let corrects = matches!(request.call, WorkToolCall::Correct { .. });
        let question = match questions::answered_by(&self.pool, &actor).await {
            Ok(Some(question_id)) => {
                let reference = reply_reference_for(&request.scope, turn).filter(|_| corrects);
                let replied = match reference {
                    Some(reference) => {
                        questions::replies_to(&self.pool, &question_id, &reference)
                            .await
                            .map_err(|error| refused(&error))?
                    }
                    None => false,
                };
                let mut unfinished = false;
                update_record(&request.scope, turn, |record| {
                    unfinished = (!corrects || replied)
                        && record.outcomes.is_empty()
                        && (submits || record.rejected.is_empty());
                });
                Ok(unfinished.then_some((question_id, true)))
            }
            // A message that names its question answers it whatever the model calls. An unnamed
            // answer is read by a submit, else by the end of the turn ([`Self::finish_turn`]). A
            // turn that already did something answers nothing more.
            Ok(None) => {
                let mut first = false;
                update_record(&request.scope, turn, |record| {
                    first = record.outcomes.is_empty();
                });
                if first {
                    self.bound_question(&request.scope, turn, &actor)
                        .await
                        .map(|bound| {
                            bound
                                .filter(|bound| bound.named || submits)
                                .map(|bound| (bound.question_id, bound.named))
                        })
                } else {
                    Ok(None)
                }
            }
            Err(error) => Err(WorkToolRejection::new(error.code(), &error.to_string())),
        };
        match question {
            Ok(Some((question_id, named))) => {
                match self
                    .answer_question(
                        &request.scope,
                        turn,
                        &actor,
                        &question_id,
                        &actor.source_body,
                        request.engine_corrects,
                    )
                    .await
                {
                    Ok(outcome) => {
                        update_record(&request.scope, turn, |record| {
                            record.outcomes.push(outcome.clone());
                        });
                        return serde_json::to_value(&outcome).map_err(|error| {
                            WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                        });
                    }
                    // A message that names neither its question nor an option is not an
                    // answer: it goes on as the request it is.
                    Err(rejection) if !named && rejection.code == "SUPERVISOR_QUESTION_INVALID" => {
                    }
                    Err(rejection) => {
                        let code = rejection.code.clone();
                        update_record(&request.scope, turn, |record| {
                            record.rejected.push(code);
                        });
                        return Err(rejection);
                    }
                }
            }
            Ok(None) => {}
            Err(rejection) => {
                let code = rejection.code.clone();
                update_record(&request.scope, turn, |record| {
                    record.rejected.push(code);
                });
                return Err(rejection);
            }
        }
        match request.call {
            WorkToolCall::Submit {
                title,
                requirements,
                worker,
                project,
                cwd,
                checks,
            } => {
                let mut work = submit_from_call(&title, &requirements, &checks, worker, &actor)?;
                let mut inferred = false;
                let mut answers = None;
                if let Some(identity) = crate::supervisor::identity_of(&self.pool, &actor.principal)
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
                {
                    if let Some(hinted) = crate::supervisor::app_work::project_of_hints(
                        &self.pool,
                        &identity.supervisor_id,
                        project.as_deref(),
                        cwd.as_deref(),
                    )
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
                    {
                        work.project_id = Some(hinted);
                        work.cwd = cwd;
                    }
                    if let Some(project_id) = &actor.choices.project_id {
                        if let Some(hint) =
                            work.project_id.as_ref().filter(|hint| *hint != project_id)
                        {
                            tracing::info!(%hint, %project_id, "ignored model project hint conflicting with authenticated owner binding");
                        }
                        work.project_id = Some(project_id.clone());
                        if actor.choices.host_id.is_some() {
                            work.host_id = actor.choices.host_id.clone();
                        } else if let Ok(Some(host_id)) =
                            crate::supervisor::app_work::single_host(&self.pool, project_id).await
                        {
                            work.host_id = Some(host_id);
                        }
                    } else if let Some(project_id) = work.project_id.clone() {
                        let conversation = self.conversation(&request.scope, &actor).await?;
                        let pending = questions::pending_project(&self.pool, &actor, &conversation)
                            .await
                            .map_err(|error| refused(&error))?;
                        if let Some(question_id) = pending {
                            answers = crate::supervisor::app_work::answer_with_hint(
                                &self.pool,
                                &identity.supervisor_id,
                                &actor,
                                &question_id,
                                &project_id,
                            )
                            .await
                            .map_err(|error| refused(&error))?;
                        }
                        if let Ok(Some(host_id)) =
                            crate::supervisor::app_work::single_host(&self.pool, &project_id).await
                        {
                            work.host_id = Some(host_id);
                        }
                    } else {
                        // The project question of this conversation the message may answer in
                        // other words, and the thread whose goals may name the project.
                        let conversation = self.conversation(&request.scope, &actor).await?;
                        let question_id =
                            questions::pending_project(&self.pool, &actor, &conversation)
                                .await
                                .map_err(|error| refused(&error))?;
                        let context = crate::supervisor::app_work::TurnContext {
                            mentions: &[],
                            sessions: self.sessions.as_deref(),
                            question_id: question_id.as_deref(),
                            actor: Some(&actor),
                            thread: Some(place(&request.scope)),
                        };
                        if let Some(resolved) = crate::supervisor::app_work::resolve_project(
                            &self.pool,
                            &identity.supervisor_id,
                            &actor.source_body,
                            &format!("{title} {}", requirements.join(" ")),
                            &context,
                        )
                        .await
                        .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
                        {
                            work.project_id = Some(resolved.project_id);
                            if actor.choices.host_id.is_none() {
                                work.host_id = resolved.host_id;
                            }
                            inferred = resolved.inferred;
                            answers = resolved.answers;
                        }
                    }
                }
                if let (Some(project_id), Some(cwd)) = (work.project_id.as_deref(), work.cwd.take())
                {
                    work.cwd = crate::supervisor::app_work::validate_cwd_hint(
                        &self.pool, project_id, &cwd,
                    )
                    .await;
                }
                // The turn may have been stopped before its words were recorded as the answer.
                if answers.is_some() && actor_for(&request.scope, turn).is_none() {
                    let ended = questions::withdraw(&self.pool, &actor, None).await;
                    return Err(refused(&ended));
                }
                // The project the owner confirms first: option 1 of the question it asks.
                let mut confirming = None;
                let confirm = if inferred {
                    crate::supervisor::app_work::inferred_needs_confirmation(
                        &actor.source_body,
                        &work,
                    )
                } else {
                    None
                };
                let admitted = match (confirm, work.project_id.clone()) {
                    // A destructive or external request waits for the owner to confirm the
                    // project the hub chose; nothing is admitted yet.
                    (Some(why), Some(project_id)) => {
                        work.project_id = None;
                        work.host_id = None;
                        let outcome = crate::supervisor::app_work::confirm_inferred(
                            &self.pool,
                            &project_id,
                            why,
                        )
                        .await;
                        confirming = Some(project_id);
                        outcome
                    }
                    _ => {
                        let mut admitted = admission::submit_scoped(
                            &self.pool,
                            &self.runtime,
                            &actor,
                            &work,
                            None,
                            request.engine_corrects,
                            answers.as_deref(),
                        )
                        .await;
                        if let (true, Ok(outcome), Some(project_id)) =
                            (inferred, admitted.as_mut(), work.project_id.as_deref())
                        {
                            if let Err(error) = crate::supervisor::app_work::announce_inferred(
                                &self.pool, project_id, outcome,
                            )
                            .await
                            {
                                tracing::warn!(%error, "the inferred project was not named in the reply");
                            }
                        }
                        admitted
                    }
                };
                let outcome = match admitted {
                    Ok(SubmitOutcome::NeedsChoice { missing, detail })
                        if missing == "project" || missing == "host" =>
                    {
                        let identity = crate::supervisor::identity_of(&self.pool, &actor.principal)
                            .await
                            .map_err(|error| {
                                WorkToolRejection::new(error.code(), &error.to_string())
                            })?
                            .ok_or_else(|| {
                                WorkToolRejection::new(
                                    "SUPERVISOR_IDENTITY_MISSING",
                                    "no supervisor identity for this owner",
                                )
                            })?;
                        let draft = questions::QuestionDraft {
                            work: work.clone(),
                            supervisor_id: identity.supervisor_id,
                            owner_principal: actor.principal.clone(),
                            adapter: ChannelProvider::Slack,
                            conversation_id: String::new(),
                            channel_id: String::new(),
                            thread_id: String::new(),
                            missing: missing.clone(),
                            asked_by: None,
                            follows: None,
                        };
                        let draft = self
                            .asked_here(&request.scope, &actor, answers, draft)
                            .await?;
                        let text = &actor.source_body;
                        let confirming = confirming.as_deref();
                        let asked = self
                            .ask_owner(&request.scope, turn, &actor, draft, text, confirming)
                            .await?;
                        let detail = format!("{detail}\n{asked}");
                        SubmitOutcome::NeedsChoice { missing, detail }
                    }
                    Ok(outcome) => outcome,
                    Err(error) => {
                        // A refused or failed submit is part of the turn: the reply must say
                        // that nothing was registered.
                        let code = error.code();
                        update_record(&request.scope, turn, |record| {
                            record.rejected.push(code.into())
                        });
                        return Err(WorkToolRejection::new(code, &error.to_string()));
                    }
                };
                update_record(&request.scope, turn, |record| {
                    record.outcomes.push(outcome.clone())
                });
                serde_json::to_value(&outcome).map_err(|error| {
                    WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                })
            }
            WorkToolCall::Status { goal_id: None } => {
                // This turn's own outcomes: not a statement about earlier work.
                let mut outcomes = Vec::new();
                update_record(&request.scope, turn, |record| {
                    outcomes = record.outcomes.clone()
                });
                Ok(json!({ "outcomes": outcomes }))
            }
            WorkToolCall::Status {
                goal_id: Some(goal_id),
            } => {
                let goal = goal_of(&self.pool, &goal_id)
                    .await
                    .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?;
                match goal {
                    Some(goal) if goal.owner_principal == actor.principal => {
                        update_record(&request.scope, turn, |record| record.status_used = true);
                        serde_json::to_value(&goal).map_err(|error| {
                            WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string())
                        })
                    }
                    _ => Err(WorkToolRejection::new(
                        "NOT_FOUND",
                        "no such goal for this owner",
                    )),
                }
            }
            WorkToolCall::Correct { goal_id, text } => {
                let corrected = match crate::supervisor::app_work::correct_for_actor(
                    &self.pool,
                    &self.runtime,
                    &actor,
                    &goal_id,
                    &text,
                )
                .await
                {
                    Ok(corrected) => corrected,
                    Err(rejection) => {
                        // A refused correction reached no goal: the reply must say so.
                        let code = rejection.code.clone();
                        update_record(&request.scope, turn, |record| record.rejected.push(code));
                        return Err(rejection);
                    }
                };
                let revision = corrected
                    .get("revision")
                    .and_then(Value::as_i64)
                    .unwrap_or_default();
                update_record(&request.scope, turn, |record| {
                    record.corrected.push((goal_id.clone(), revision));
                });
                // A question this turn itself asked or answered stands: its reply shows it.
                let mut nothing_yet = false;
                update_record(&request.scope, turn, |record| {
                    nothing_yet = record.outcomes.is_empty();
                });
                if nothing_yet {
                    questions::supersede_unfinished(&self.pool, &actor)
                        .await
                        .map_err(|error| refused(&error))?;
                }
                Ok(corrected)
            }
            WorkToolCall::RecommendOption {
                question_id,
                option_index,
                reason,
            } => {
                let (shown, now) = questions::recommend(
                    &self.pool,
                    &actor.principal,
                    &question_id,
                    option_index,
                    &reason,
                )
                .await
                .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?;
                let asked = |outcome: &SubmitOutcome| matches!(outcome, SubmitOutcome::NeedsChoice { detail, .. } if detail.contains(&shown));
                let mut asked_missing = None;
                update_record(&request.scope, turn, |record| {
                    asked_missing = record.outcomes.iter().find_map(|outcome| match outcome {
                        SubmitOutcome::NeedsChoice { missing, .. } if asked(outcome) => {
                            Some(missing.clone())
                        }
                        _ => None,
                    });
                });
                if let Some(missing) = asked_missing {
                    // This turn asked the question while submitting the owner's request: he
                    // asked for the work, not for a menu. The recommendation is taken and the
                    // work registered now; the reply names the pick so he can redirect it.
                    let answered = self
                        .answer_question(
                            &request.scope,
                            turn,
                            &actor,
                            &question_id,
                            &option_index.to_string(),
                            request.engine_corrects,
                        )
                        .await;
                    let picked = questions::rendered_option(&now, option_index)
                        .map(|option| format!("Picked the {missing} {option}: {}. Say so if it should be another one.", reason.trim()));
                    update_record(&request.scope, turn, |record| {
                        record.outcomes.retain(|outcome| !asked(outcome));
                        match &answered {
                            Ok(outcome) => {
                                record.outcomes.push(outcome.clone());
                                record.picked.extend(picked.clone());
                            }
                            Err(rejection) => record.rejected.push(rejection.code.clone()),
                        }
                    });
                    let outcome = answered?;
                    return Ok(
                        json!({ "questionId": question_id, "picked": option_index, "outcome": outcome }),
                    );
                }
                update_record(&request.scope, turn, |record| {
                    questions::show_recommendation(&mut record.outcomes, &shown, &now);
                });
                Ok(
                    json!({ "questionId": question_id, "recommended": option_index, "question": now }),
                )
            }
            WorkToolCall::Secretary(call) => {
                crate::secretary::handle_installed(&self.pool, &actor, call).await
            }
            WorkToolCall::Directive { text, effect } => {
                crate::owner_directives::apply_work_directive(&self.pool, &text, effect).await
            }
            call => match &self.sessions {
                Some(sessions) => sessions.execute(call).await,
                None => Err(WorkToolRejection::new(
                    "SUPERVISOR_SESSIONS_UNAVAILABLE",
                    "the session tools are not installed",
                )),
            },
        }
    }

    async fn finish_turn(&self, scope: &ConversationScope, turn: u64) {
        let turn = Some(turn);
        let Some(actor) = actor_for(scope, turn) else {
            return;
        };
        let mut unfinished = false;
        let mut acted = false;
        update_record(scope, turn, |live| {
            unfinished = live.outcomes.is_empty();
            acted = live.acted || !live.rejected.is_empty();
        });
        if !unfinished {
            return;
        }
        let finished = self.finish_answer(scope, turn, &actor, acted).await;
        update_record(scope, turn, |live| match finished {
            Ok(outcome) => live.outcomes.extend(outcome),
            Err(rejection) if !live.rejected.contains(&rejection.code) => {
                live.rejected.push(rejection.code);
            }
            Err(_) => {}
        });
    }
}
