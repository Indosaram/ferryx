use super::*;

impl SlackWorkTools {
    pub(super) async fn answer_question(
        &self,
        actor: &ActorContext,
        question_id: &str,
        answer: &str,
        engine_corrects: bool,
    ) -> Result<SubmitOutcome, WorkToolRejection> {
        let Some(answered) = crate::supervisor::questions::answer_question(
            &self.pool,
            &actor.principal,
            question_id,
            answer,
        )
        .await
        .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
        else {
            return Err(WorkToolRejection::new(
                "SUPERVISOR_QUESTION_INVALID",
                "That clarification is stale or the answer is invalid.",
            ));
        };
        let crate::supervisor::questions::Answered {
            mut draft,
            selected,
            by_typo,
        } = answered;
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
        let mut outcome = admission::handle_message(
            &self.pool,
            &self.runtime,
            actor,
            Some(&draft.work),
            engine_corrects,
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
        Ok(outcome)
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
        if let Some(reference) = reply_reference_for(&request.scope, turn) {
            match referenced_question(&self.pool, &actor, &request.scope, &reference).await {
                Ok(Some((question_id, answer, explicitly))) => {
                    match self
                        .answer_question(&actor, &question_id, &answer, request.engine_corrects)
                        .await
                    {
                        Ok(outcome) => {
                            update_record(&request.scope, turn, |record| {
                                record.outcomes.push(outcome.clone());
                            });
                            return serde_json::to_value(&outcome).map_err(|error| {
                                WorkToolRejection::new(
                                    "SUPERVISOR_WORK_INVALID",
                                    &error.to_string(),
                                )
                            });
                        }
                        // A thread message that names no option is not an answer: it goes on
                        // as the request it is.
                        Err(rejection)
                            if !explicitly && rejection.code == "SUPERVISOR_QUESTION_INVALID" => {}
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
                        if let Ok(Some(host_id)) =
                            crate::supervisor::app_work::single_host(&self.pool, &project_id).await
                        {
                            work.host_id = Some(host_id);
                        }
                    } else {
                        // The recent open project question of this conversation (its thread)
                        // this message may answer, and the thread whose goals may name the
                        // project.
                        let channel_id = request
                            .scope
                            .channel_key
                            .split(':')
                            .nth(3)
                            .unwrap_or_default();
                        let thread_id = request
                            .scope
                            .channel_key
                            .split(':')
                            .nth(4)
                            .unwrap_or_default();
                        let question_id = crate::supervisor::app_work::open_project_question(
                            &self.pool,
                            &actor.principal,
                            ChannelProvider::Slack.as_str(),
                            channel_id,
                            Some(request.scope.key().as_str()),
                        )
                        .await
                        .map_err(|error| {
                            WorkToolRejection::new(error.code(), &error.to_string())
                        })?;
                        let context = crate::supervisor::app_work::TurnContext {
                            mentions: &[],
                            sessions: self.sessions.as_deref(),
                            answering: question_id.is_some(),
                            question_id: question_id.as_deref(),
                            thread: Some((channel_id, thread_id)),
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
                        let mut turn_goals = Vec::new();
                        update_record(&request.scope, turn, |record| {
                            turn_goals = admission::admitted_goals(&record.outcomes)
                        });
                        let mut admitted = admission::submit_turn_work(
                            &self.pool,
                            &self.runtime,
                            &actor,
                            &work,
                            admission::TurnSubmit {
                                admitted: &turn_goals,
                                owner_hold: None,
                                engine_corrects: request.engine_corrects,
                            },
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
                        let options = if missing == "project" {
                            crate::supervisor::app_work::project_options(
                                &self.pool,
                                &identity.supervisor_id,
                                &actor.source_body,
                                &crate::supervisor::app_work::proposal_text(&work),
                            )
                            .await
                        } else {
                            crate::supervisor::app_work::host_options(
                                &self.pool,
                                work.project_id.as_deref().unwrap_or_default(),
                            )
                            .await
                        }
                        .map_err(|error| {
                            WorkToolRejection::new(error.code(), &error.to_string())
                        })?;
                        let options = match &confirming {
                            Some(project_id) => crate::supervisor::app_work::confirmation_options(
                                &self.pool, project_id, options,
                            )
                            .await
                            .map_err(|error| {
                                WorkToolRejection::new(error.code(), &error.to_string())
                            })?,
                            None => options,
                        };
                        let channel_id = request
                            .scope
                            .channel_key
                            .split(':')
                            .nth(3)
                            .unwrap_or_default();
                        let thread_id = request
                            .scope
                            .channel_key
                            .split(':')
                            .nth(4)
                            .unwrap_or_default();
                        let (question_id, question) = crate::supervisor::questions::ask(
                            &self.pool,
                            &crate::supervisor::questions::QuestionDraft {
                                work: work.clone(),
                                supervisor_id: identity.supervisor_id,
                                owner_principal: actor.principal.clone(),
                                adapter: ChannelProvider::Slack,
                                conversation_id: request.scope.key(),
                                channel_id: channel_id.to_owned(),
                                thread_id: thread_id.to_owned(),
                                missing: missing.clone(),
                            },
                            &options,
                        )
                        .await
                        .map_err(|error| {
                            WorkToolRejection::new(error.code(), &error.to_string())
                        })?;
                        let question = match &confirming {
                            Some(_) => {
                                crate::supervisor::app_work::recommend_inferred(
                                    &self.pool,
                                    &actor.principal,
                                    &question_id,
                                    question,
                                )
                                .await
                            }
                            None => question,
                        };
                        SubmitOutcome::NeedsChoice { missing, detail: format!("{detail}\n{question}\nReply in this thread with the question id and an option number or name: {question_id}") }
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
            WorkToolCall::SubmitPlan {
                title,
                requirements,
                worker,
                project,
                cwd,
                checks,
                parts,
            } => {
                let call = crate::supervisor::app_work::PlanCall {
                    title,
                    requirements,
                    worker,
                    project,
                    cwd,
                    checks,
                    parts,
                };
                let mut admitted = Vec::new();
                update_record(&request.scope, turn, |record| {
                    admitted = admission::admitted_goals(&record.outcomes)
                });
                let submitted = match crate::supervisor::app_work::plan_from_call(
                    &self.pool, &actor, call,
                )
                .await
                {
                    Ok((work, parts)) => admission::submit_turn_plan(
                        &self.pool,
                        &self.runtime,
                        &actor,
                        &work,
                        &parts,
                        admission::TurnSubmit {
                            admitted: &admitted,
                            owner_hold: None,
                            engine_corrects: request.engine_corrects,
                        },
                    )
                    .await
                    .map_err(|error| {
                        WorkToolRejection::new(error.code(), &error.to_string())
                    }),
                    Err(rejection) => Err(rejection),
                };
                let outcome = match submitted {
                    Ok(outcome) => outcome,
                    Err(rejection) => {
                        let code = rejection.code.clone();
                        update_record(&request.scope, turn, |record| {
                            record.rejected.push(code)
                        });
                        return Err(rejection);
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
                        crate::supervisor::plan_parts::goal_status(&self.pool, &goal)
                            .await
                            .map_err(|error| {
                                WorkToolRejection::new(error.code(), &error.to_string())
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
                Ok(corrected)
            }
            WorkToolCall::RecommendOption {
                question_id,
                option_index,
                reason,
            } => {
                let (shown, now) = crate::supervisor::questions::recommend(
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
                            &actor,
                            &question_id,
                            &option_index.to_string(),
                            request.engine_corrects,
                        )
                        .await;
                    let picked = crate::supervisor::questions::rendered_option(&now, option_index)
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
                    crate::supervisor::questions::show_recommendation(
                        &mut record.outcomes,
                        &shown,
                        &now,
                    );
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
}
