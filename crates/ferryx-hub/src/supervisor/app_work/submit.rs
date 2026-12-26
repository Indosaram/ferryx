use super::*;

pub(super) fn no_turn() -> WorkToolRejection {
    WorkToolRejection::new(
        "SUPERVISOR_WORK_SCOPE",
        "no authenticated owner message is in flight for this conversation turn",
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
/// owner's choices already named them, whether the hub inferred the project
/// ([`ProjectResolution::inferred`]), and the question that answered it
/// ([`ProjectResolution::answers`]). A turn whose owner has no supervisor identity resolves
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
    // A project the request or the owner already named keeps its own host: a name match could
    // otherwise attribute it to a different project.
    let resolved = match chosen_project {
        Some(project_id) => ProjectResolution {
            host_id: single_host(pool, &project_id).await?,
            project_id,
            inferred: false,
            answers: None,
        },
        None => {
            let mentions = turns.mentions(turn);
            let asked = if channel.owner_authored {
                project_question(pool, owner).await?
            } else {
                None
            };
            // The open question that turn asked, whose option numbers this answer may use.
            let question_id = match &asked {
                Some(conversation) => {
                    open_project_question(
                        pool,
                        owner,
                        channel.adapter.as_str(),
                        channel.question_channel_id(),
                        Some(conversation.as_str()),
                    )
                    .await?
                }
                None => None,
            };
            let context = TurnContext {
                mentions: &mentions,
                sessions,
                answering: asked.is_some(),
                question_id: question_id.as_deref(),
                actor: Some(actor),
                thread: None,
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
    if let (Some(project_id), Some(cwd)) = (work.project_id.as_deref(), work.cwd.take()) {
        work.cwd = validate_cwd_hint(pool, project_id, &cwd).await;
    }
    Ok((work, inferred, resolved.answers))
}
