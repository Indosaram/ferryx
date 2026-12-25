use super::*;

pub(super) fn no_turn() -> WorkToolRejection {
    WorkToolRejection::new(
        "SUPERVISOR_WORK_SCOPE",
        "no authenticated owner message is in flight for this conversation turn",
    )
}

pub(super) fn invalid_answer() -> WorkToolRejection {
    WorkToolRejection::new(
        "SUPERVISOR_QUESTION_INVALID",
        "That clarification is stale or the answer is invalid.",
    )
}

pub(super) fn refused(error: &admission::AdmissionError) -> WorkToolRejection {
    WorkToolRejection::new(error.code(), &error.to_string())
}

/// The hub-meta key prefix of the marker that says the owner's last app submit ended in a project
/// `needs_choice`: the state rule 3 reads so that one project name answers the supervisor's own
/// question. The value is the admission source id of the turn that asked, so the answer stays
/// traceable to the question.
pub(super) const PROJECT_CHOICE_PREFIX: &str = "supervisor_app_project_choice:";

/// Records that the turn `request_id` ended in a project `needs_choice`, or (`None`) that it did
/// not, which clears an earlier question. Every submit writes it, so the next submit of the
/// conversation reads only its own predecessor's question. The key is per owner, so one owner's
/// question never decides another's answer.
pub(super) async fn record_project_choice(
    pool: &SqlitePool,
    owner: &str,
    request_id: Option<&str>,
) -> Result<(), AdmissionError> {
    let key = format!("{PROJECT_CHOICE_PREFIX}{owner}");
    match request_id {
        Some(request_id) => {
            sqlx::query(
                "INSERT INTO hub_meta(key, value) VALUES(?, ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(&key)
            .bind(request_id)
            .execute(pool)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM hub_meta WHERE key = ?")
                .bind(&key)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

/// Whether the owner's last app submit ended in a project `needs_choice`; the admission source id
/// of that turn when it did. A missing row (no such submit, or one that named a project) answers
/// `None`. The marker only lets rule 3 apply, which matches the owner's own message more strictly
/// than rule 2, so it never widens a guess.
pub(super) async fn project_question(
    pool: &SqlitePool,
    owner: &str,
) -> Result<Option<String>, AdmissionError> {
    let asked: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(format!("{PROJECT_CHOICE_PREFIX}{owner}"))
        .fetch_optional(pool)
        .await?;
    Ok(asked)
}

pub(crate) async fn validate_cwd_hint(
    pool: &SqlitePool,
    project_id: &str,
    cwd_hint: &str,
) -> Option<String> {
    let canonical_cwd = canonical_path(cwd_hint)?;
    let hosts: Vec<String> = sqlx::query_scalar(
        "SELECT git_common_dir FROM supervisor_project_hosts WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .ok()?;
    for git_common_dir in hosts {
        if let Some(root) = canonical_path(&admission::checkout_root(&git_common_dir)) {
            if admission::within(&root, &canonical_cwd) {
                return Some(canonical_cwd);
            }
        }
    }
    tracing::info!(cwd = %cwd_hint, %project_id, "ignored cwd hint escaping project checkout");
    None
}

/// The proposal's own words that may name a project: its title and requirement texts.
pub(crate) fn proposal_text(work: &SubmitWork) -> String {
    let requirements = work
        .requirements
        .iter()
        .map(|requirement| requirement.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    format!("{}\n{requirements}", work.title)
}

/// The submit with the project and host the owner's turn resolves to, unless the proposal or the
/// owner's choices already named them, and whether the hub inferred the project
/// ([`ProjectResolution::inferred`]). A turn whose owner has no supervisor identity resolves
/// nothing and leaves the scope to admission.
#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_for_turn(
    pool: &SqlitePool,
    turns: &TurnRegistry,
    channel: &OwnerChannel,
    owner: &str,
    actor: &ActorContext,
    work: &SubmitWork,
    turn: Option<u64>,
    sessions: Option<&SessionTools>,
) -> Result<(SubmitWork, bool), AdmissionError> {
    let mut work = work.clone();
    let chosen_project = actor
        .choices
        .project_id
        .clone()
        .or_else(|| work.project_id.clone());
    if let Some(project_id) = &actor.choices.project_id {
        if let Some(hint) = work.project_id.as_ref().filter(|hint| *hint != project_id) {
            tracing::info!(%hint, %project_id, "ignored model project hint conflicting with authenticated owner binding");
        }
        work.project_id = Some(project_id.clone());
        if actor.choices.host_id.is_some() {
            work.host_id = actor.choices.host_id.clone();
            return Ok((work, false));
        } else if let Ok(Some(host_id)) = single_host(pool, project_id).await {
            work.host_id = Some(host_id);
            return Ok((work, false));
        }
    }
    if work.host_id.is_some() && chosen_project.is_some() {
        return Ok((work, false));
    }
    let Some(identity) = identity_of(pool, owner).await? else {
        return Ok((work, false));
    };
    let origin = turns.origin(turn);
    // A project the request or the owner already named keeps its own host: a name match could
    // otherwise attribute it to a different project.
    let resolved = match chosen_project {
        Some(project_id) => ProjectResolution {
            host_id: single_host(pool, &project_id).await?,
            project_id,
            inferred: false,
        },
        None => {
            let mentions = turns.mentions(turn);
            // A threaded conversation keeps its own open question; others mark the turn that
            // asked.
            let asked = match &origin.conversation_id {
                Some(conversation) => Some(conversation.clone()),
                None if channel.owner_authored => project_question(pool, owner).await?,
                None => None,
            };
            let chat = origin
                .thread
                .as_ref()
                .map_or(channel.question_channel_id(), |(chat, _)| chat.as_str());
            // The open question that turn asked, whose option numbers this answer may use.
            let question_id = match &asked {
                Some(conversation) => {
                    open_project_question(
                        pool,
                        owner,
                        channel.adapter.as_str(),
                        chat,
                        Some(conversation.as_str()),
                    )
                    .await?
                }
                None => None,
            };
            let context = TurnContext {
                mentions: &mentions,
                sessions,
                answering: match origin.conversation_id {
                    Some(_) => question_id.is_some(),
                    None => asked.is_some(),
                },
                question_id: question_id.as_deref(),
                thread: origin
                    .thread
                    .as_ref()
                    .map(|(chat, thread)| (chat.as_str(), thread.as_str())),
            };
            let Some(resolved) = resolve_project(
                pool,
                &identity.supervisor_id,
                &actor.source_body,
                &proposal_text(&work),
                &context,
            )
            .await?
            else {
                return Ok((work, false));
            };
            resolved
        }
    };
    let inferred = resolved.inferred && work.project_id.is_none();
    work.project_id.get_or_insert(resolved.project_id);
    if let Some(host_id) = resolved.host_id {
        work.host_id.get_or_insert(host_id);
    }
    if let (Some(project_id), Some(cwd)) = (work.project_id.as_deref(), work.cwd.take()) {
        work.cwd = validate_cwd_hint(pool, project_id, &cwd).await;
    }
    Ok((work, inferred))
}

/// The fields of a `submit_plan` work call.
pub(crate) struct PlanCall {
    pub(crate) title: String,
    pub(crate) requirements: Vec<String>,
    pub(crate) worker: WorkerPreference,
    pub(crate) project: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) checks: Vec<Value>,
    pub(crate) parts: Vec<Value>,
}

/// The parent proposal and the parts of a plan call, with the model's project hint and the
/// owner's authenticated project and host applied as for a single submit.
pub(crate) async fn plan_from_call(
    pool: &SqlitePool,
    actor: &ActorContext,
    call: PlanCall,
) -> Result<(SubmitWork, Vec<PlanPart>), WorkToolRejection> {
    let mut work = submit_from_call(
        &call.title,
        &call.requirements,
        &call.checks,
        call.worker,
        actor,
    )?;
    let parts = plan_parts::parse_parts(&call.parts)
        .map_err(|refusal| refused(&PlanError::from(refusal).into()))?;
    if let Some(identity) = identity_of(pool, &actor.principal)
        .await
        .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
    {
        if let Some(hinted) = project_of_hints(
            pool,
            &identity.supervisor_id,
            call.project.as_deref(),
            call.cwd.as_deref(),
        )
        .await
        .map_err(|error| refused(&error))?
        {
            work.project_id = Some(hinted);
            work.cwd = call.cwd;
        }
    }
    if let Some(project_id) = &actor.choices.project_id {
        work.project_id = Some(project_id.clone());
    }
    if let Some(project_id) = work.project_id.clone() {
        work.host_id = match &actor.choices.host_id {
            Some(host_id) => Some(host_id.clone()),
            None => single_host(pool, &project_id)
                .await
                .map_err(|error| refused(&error))?,
        };
        if let Some(cwd) = work.cwd.take() {
            work.cwd = validate_cwd_hint(pool, &project_id, &cwd).await;
        }
    }
    Ok((work, parts))
}
