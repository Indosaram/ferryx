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
/// owner's choices already named them, whether the hub inferred the project
/// ([`ProjectResolution::inferred`]), and the question of `conversation` the message answered by
/// naming it ([`ProjectResolution::answers`]). A turn whose owner has no supervisor identity
/// resolves nothing and leaves the scope to admission.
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
    conversation: &questions::Conversation,
) -> Result<(SubmitWork, bool, Option<String>), AdmissionError> {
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
            return Ok((work, false, None));
        } else if let Ok(Some(host_id)) = single_host(pool, project_id).await {
            work.host_id = Some(host_id);
            return Ok((work, false, None));
        }
    }
    if work.host_id.is_some() && chosen_project.is_some() {
        return Ok((work, false, None));
    }
    let Some(identity) = identity_of(pool, owner).await? else {
        return Ok((work, false, None));
    };
    let origin = turns.origin(turn);
    // A project the request or the owner already named keeps its own host: a name match could
    // otherwise attribute it to a different project.
    let mentions = turns.mentions(turn);
    let question_id = if channel.owner_authored {
        questions::pending_project(pool, actor, conversation).await?
    } else {
        None
    };
    let resolved = match chosen_project {
        Some(project_id) => ProjectResolution {
            host_id: single_host(pool, &project_id).await?,
            inferred: false,
            answers: match &question_id {
                Some(question_id) => {
                    answer_with_hint(
                        pool,
                        &identity.supervisor_id,
                        actor,
                        question_id,
                        &project_id,
                    )
                    .await?
                }
                None => None,
            },
            project_id,
        },
        None => {
            let context = TurnContext {
                mentions: &mentions,
                sessions,
                question_id: question_id.as_deref(),
                actor: Some(actor),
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
                return Ok((work, false, None));
            };
            resolved
        }
    };
    let inferred = resolved.inferred && work.project_id.is_none();
    work.project_id.get_or_insert(resolved.project_id);
    if let Some(host_id) = resolved.host_id {
        work.host_id.get_or_insert(host_id);
    }
    Ok((work, inferred, resolved.answers))
}

/// Puts the model's hints at the project and the working directory on `work`, when they name one
/// project of `actor`'s owner.
pub(super) async fn hint_project(
    pool: &SqlitePool,
    actor: &ActorContext,
    work: &mut SubmitWork,
    project: Option<&str>,
    cwd: Option<String>,
) -> Result<(), WorkToolRejection> {
    let Some(identity) = identity_of(pool, &actor.principal)
        .await
        .map_err(|error| WorkToolRejection::new(error.code(), &error.to_string()))?
    else {
        return Ok(());
    };
    let hinted = project_of_hints(pool, &identity.supervisor_id, project, cwd.as_deref())
        .await
        .map_err(|error| refused(&error))?;
    if let Some(hinted) = hinted {
        work.project_id = Some(hinted);
        work.cwd = cwd;
    }
    Ok(())
}

/// The answer of a submit: its outcome.
pub(super) fn outcome_json(outcome: &SubmitOutcome) -> Result<Value, WorkToolRejection> {
    serde_json::to_value(outcome)
        .map_err(|error| WorkToolRejection::new("SUPERVISOR_WORK_INVALID", &error.to_string()))
}
