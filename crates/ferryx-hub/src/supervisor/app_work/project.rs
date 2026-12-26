use super::*;

/// The project a chat-delegated goal belongs to, and the host it runs on when that project has
/// exactly one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectResolution {
    pub project_id: String,
    pub host_id: Option<String>,
    /// The hub chose the project (a part of a name, the thread's goal, the only project) rather
    /// than the owner naming it: the reply says which, and a destructive or external request
    /// confirms it first ([`inferred_needs_confirmation`]).
    pub inferred: bool,
    /// The question the owner's message answered with this project, for its admission
    /// ([`super::super::AdmitTerms::answers`]).
    pub answers: Option<String>,
}

/// What the owner's turn carries besides its text, for [`resolve_project`].
#[derive(Clone, Copy, Default)]
pub struct TurnContext<'a> {
    /// The sessions the owner addressed with `@`, first one first.
    pub mentions: &'a [SessionRef],
    pub sessions: Option<&'a SessionTools>,
    /// The owner's previous submit ended in a project question, so this turn may answer it.
    pub answering: bool,
    /// The open question row of that project question, whose option numbers the answer may use.
    pub question_id: Option<&'a str>,
    /// The owner message that answers it.
    pub actor: Option<&'a ActorContext>,
    /// The Slack channel and thread the turn came from.
    pub thread: Option<(&'a str, &'a str)>,
}

/// Resolves the project of an app submit from the owner's own turn, before admission:
///
/// 1. the project whose checkout contains the cwd of the first session the owner addressed with
///    `@`;
/// 2. else, when the owner owes a project question ([`TurnContext::answering`]), the answer in
///    the owner's message alone ([`project_of_answer`]): an option number or a confirmation of
///    the recommended option, the single project it names as a word, or, inferred, the single
///    project it names with a typo ([`questions::names_closely`]) or whose name of
///    [`questions::CLOSE_MATCH_MIN_CHARS`] or more it contains (or that contains it); an
///    inferred answer yields to the thread's project (rule 5). The proposal title gets no say
///    in it, so a title the model derived from an earlier turn cannot turn a one-name answer
///    into a refusal;
/// 3. else the single project whose name or repository identity basename the owner message and
///    the proposal title name as a whole word, case-insensitively;
/// 4. else the single repository on this host's disk ([`discovery::local_candidates`]) they
///    name that way, registered as a project mapped on this host;
/// 5. else, inferred, the single project of the goals the turn's Slack thread belongs to (its
///    lane thread, channel binding, request or goal report);
/// 6. else, inferred, the owner's only registered project.
///
/// Several matches are refused (`None`), never guessed. `host_id` is the project's host when it
/// has exactly one. `None` leaves the project to admission, which then asks the owner and lists
/// the numbered project names.
pub async fn resolve_project(
    pool: &SqlitePool,
    supervisor_id: &str,
    owner_text: &str,
    title: &str,
    turn: &TurnContext<'_>,
) -> Result<Option<ProjectResolution>, AdmissionError> {
    // A mentioned session decides first, so the answer path (which may mark the open question
    // answered) runs only without one.
    let mentioned = project_of_mentions(pool, supervisor_id, turn.mentions, turn.sessions).await;
    let (answering, answers) = match (&mentioned, turn.answering) {
        (None, true) => project_of_answer(pool, supervisor_id, owner_text, turn).await?,
        _ => None,
    }
    .unzip();
    let found = match (mentioned, answering) {
        (Some(project_id), _) => Some((project_id, false)),
        // A guessed answer (a typo or part of a name) yields to the thread's own project.
        (None, Some((project_id, true))) => {
            let bound = project_of_thread(pool, supervisor_id, turn.thread).await?;
            Some((bound.unwrap_or(project_id), true))
        }
        (None, Some(answer)) => Some(answer),
        (None, None) => named_or_inferred(pool, supervisor_id, owner_text, title, turn).await?,
    };
    let Some((project_id, inferred)) = found else {
        return Ok(None);
    };
    Ok(Some(ProjectResolution {
        host_id: single_host(pool, &project_id).await?,
        project_id,
        inferred,
        answers: answers.flatten(),
    }))
}

/// Rules 3 to 6 of [`resolve_project`]: the project the text names, else (inferred) the
/// thread's, else (inferred) the only one.
async fn named_or_inferred(
    pool: &SqlitePool,
    supervisor_id: &str,
    owner_text: &str,
    title: &str,
    turn: &TurnContext<'_>,
) -> Result<Option<(String, bool)>, AdmissionError> {
    if let Some(project_id) =
        project_of_names_or_disk(pool, supervisor_id, owner_text, title).await?
    {
        return Ok(Some((project_id, false)));
    }
    if let Some(project_id) = project_of_thread(pool, supervisor_id, turn.thread).await? {
        return Ok(Some((project_id, true)));
    }
    let only = only_project(pool, supervisor_id).await?;
    Ok(only.map(|project_id| (project_id, true)))
}

/// The project the owner's reply to a project question names, and whether the hub inferred it:
/// an option number or a confirmation (`yes`, `네`) of the open question
/// [`TurnContext::question_id`] (which answers that question), else the single project the reply
/// names as a word, else (inferred) the single one it names with a typo, else (inferred) the
/// single one whose name of four or more characters it contains or that contains it. Several are
/// refused. The second value is the question this call marked answered.
pub(super) async fn project_of_answer(
    pool: &SqlitePool,
    supervisor_id: &str,
    owner_text: &str,
    turn: &TurnContext<'_>,
) -> Result<Option<((String, bool), Option<String>)>, AdmissionError> {
    let reply = owner_text.trim();
    let number = reply.trim_end_matches('.').parse::<usize>().is_ok();
    if number || questions::is_affirmative(reply) {
        let (Some(question_id), Some(actor)) = (turn.question_id, turn.actor) else {
            return Ok(None);
        };
        let asked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_questions
              WHERE question_id = ? AND supervisor_id = ? AND missing = 'project')",
        )
        .bind(question_id)
        .bind(supervisor_id)
        .fetch_one(pool)
        .await?;
        if !asked {
            return Ok(None);
        }
        let answered = questions::answer_question(pool, actor, question_id, reply).await?;
        return Ok(answered.map(|answered| {
            let answers = Some(question_id.to_owned());
            ((answered.selected, answered.by_typo), answers)
        }));
    }
    if let Some(project_id) = project_of_names(pool, supervisor_id, reply, "").await? {
        return Ok(Some(((project_id, false), None)));
    }
    let projects = project_names(pool, supervisor_id).await?;
    let close = unique(projects.iter().filter_map(|(project_id, names)| {
        names
            .iter()
            .any(|name| questions::names_closely(reply, name))
            .then_some(project_id)
    }));
    if let Some(project_id) = close {
        return Ok(Some(((project_id, true), None)));
    }
    let reply = reply.to_lowercase();
    let long = |text: &str| text.chars().count() >= questions::CLOSE_MATCH_MIN_CHARS;
    let part = unique(projects.iter().filter_map(|(project_id, names)| {
        names
            .iter()
            .map(|name| name.to_lowercase())
            .any(|name| {
                (long(name.as_str()) && reply.contains(name.as_str()))
                    || (long(reply.as_str()) && name.contains(reply.as_str()))
            })
            .then_some(project_id)
    }));
    Ok(part.map(|project_id| ((project_id, true), None)))
}

/// The single distinct project id of `ids`; `None` for none or several.
fn unique<'a>(ids: impl Iterator<Item = &'a String>) -> Option<String> {
    let mut ids: Vec<&String> = ids.collect();
    ids.sort();
    ids.dedup();
    match ids.as_slice() {
        [only] => Some((*only).clone()),
        _ => None,
    }
}

/// Every registered project of the supervisor with the names it answers to: its name and its
/// repository identity basename.
async fn project_names(
    pool: &SqlitePool,
    supervisor_id: &str,
) -> Result<Vec<(String, Vec<String>)>, AdmissionError> {
    let projects: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, name, repo_identity FROM supervisor_projects
          WHERE supervisor_id = ? ORDER BY project_id",
    )
    .bind(supervisor_id)
    .fetch_all(pool)
    .await?;
    Ok(projects
        .into_iter()
        .map(|(project_id, name, repo_identity)| {
            let basename = repo_basename(&repo_identity).to_owned();
            (project_id, vec![name, basename])
        })
        .collect())
}

/// The single project of the goals a Slack thread belongs to: a goal whose lane posts in it, a
/// goal or project the thread's channel binding names, a goal a request from that thread
/// admitted, or a goal whose report went to it. `None` for no thread, no goal or several
/// projects.
pub(super) async fn project_of_thread(
    pool: &SqlitePool,
    supervisor_id: &str,
    thread: Option<(&str, &str)>,
) -> Result<Option<String>, AdmissionError> {
    let Some((channel, thread)) =
        thread.filter(|(channel, thread)| !channel.is_empty() && !thread.is_empty())
    else {
        return Ok(None);
    };
    let projects: Vec<String> = sqlx::query_scalar(
        "SELECT g.project_id FROM supervisor_goals g
          WHERE g.supervisor_id = ?1 AND (
                g.lane_key IN (SELECT key FROM lanes WHERE thread_channel_id = ?2)
             OR g.goal_id IN (SELECT b.goal_id FROM supervisor_channel_bindings b
                 WHERE b.provider = 'slack' AND b.channel_id = ?3 AND b.thread_id = ?4)
             OR g.goal_id IN (SELECT r.goal_id FROM supervisor_requests r
                 JOIN supervisor_channel_bindings b ON b.binding_id = r.channel_binding_id
                 WHERE b.provider = 'slack' AND b.channel_id = ?3 AND b.thread_id = ?4)
             OR g.goal_id IN (SELECT gr.goal_id FROM supervisor_goal_reports gr
                 WHERE gr.provider = 'slack' AND gr.channel_id = ?3
                   AND (gr.thread_id = ?4 OR gr.posted_ts = ?4)))
         UNION
         SELECT b.project_id FROM supervisor_channel_bindings b
          WHERE b.supervisor_id = ?1 AND b.provider = 'slack' AND b.channel_id = ?3
            AND b.thread_id = ?4 AND b.project_id IS NOT NULL",
    )
    .bind(supervisor_id)
    .bind(crate::lanes::threads::thread_ref(channel, thread))
    .bind(channel)
    .bind(thread)
    .fetch_all(pool)
    .await?;
    Ok(unique(projects.iter()))
}

/// The supervisor's project when it has exactly one.
pub(super) async fn only_project(
    pool: &SqlitePool,
    supervisor_id: &str,
) -> Result<Option<String>, AdmissionError> {
    let projects: Vec<String> = sqlx::query_scalar(
        "SELECT project_id FROM supervisor_projects WHERE supervisor_id = ? LIMIT 2",
    )
    .bind(supervisor_id)
    .fetch_all(pool)
    .await?;
    Ok(match projects.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    })
}

/// How long an open project question arms the owner's next message as its answer.
pub(crate) const PENDING_QUESTION_MINUTES: i64 = 30;

/// The owner's open project question asked through `adapter` in `channel_id` (and, when given,
/// in the conversation `conversation_id`, which names the thread) within the last
/// [`PENDING_QUESTION_MINUTES`], newest first: the question his next message may answer. An
/// older question, or one asked in another conversation, arms nothing.
pub(crate) async fn open_project_question(
    pool: &SqlitePool,
    owner: &str,
    adapter: &str,
    channel_id: &str,
    conversation_id: Option<&str>,
) -> Result<Option<String>, AdmissionError> {
    let question_id: Option<String> = sqlx::query_scalar(
        "SELECT question_id FROM supervisor_questions
          WHERE owner_principal = ? AND adapter = ? AND channel_id = ? AND missing = 'project'
            AND status = 'open' AND (? IS NULL OR conversation_id = ?) AND created_at >= ?
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(owner)
    .bind(adapter)
    .bind(channel_id)
    .bind(conversation_id)
    .bind(conversation_id)
    .bind(pending_since())
    .fetch_optional(pool)
    .await?;
    Ok(question_id)
}

/// Why a request on a project the hub inferred must be confirmed first: it is destructive or
/// reaches third parties (todo 24's class, [`crate::security::destructive_or_external`]), or it
/// declares a publish, spend or destructive operation. `None` lets it go ahead.
pub(crate) fn inferred_needs_confirmation(
    owner_text: &str,
    work: &SubmitWork,
) -> Option<&'static str> {
    let declared = work
        .operations
        .iter()
        .find_map(|operation| match operation {
            OperationClass::Publish => Some("publish"),
            OperationClass::Spend => Some("payment"),
            OperationClass::Destructive => Some("destructive"),
            _ => None,
        });
    declared.or_else(|| {
        let text = format!("{owner_text}\n{}", proposal_text(work));
        crate::security::destructive_or_external(None, &text)
    })
}

/// The oldest `created_at` of a question that still arms an answer (questions store RFC 3339).
fn pending_since() -> String {
    let age = chrono::Duration::minutes(PENDING_QUESTION_MINUTES);
    (chrono::Utc::now() - age).to_rfc3339()
}

/// The project choice a destructive or external request on an inferred project waits for: the
/// owner confirms `project_id` (option 1, [`confirmation_options`]) with `1` or `yes`, or
/// picks another, before anything runs.
pub(crate) async fn confirm_inferred(
    pool: &SqlitePool,
    project_id: &str,
    why: &str,
) -> Result<SubmitOutcome, AdmissionError> {
    let name = project_name(pool, project_id).await?;
    Ok(SubmitOutcome::NeedsChoice {
        missing: "project".into(),
        detail: crate::locale::text(
            &format!("위험하거나 외부로 나가는 작업({why})이라 추정한 프로젝트 {name}로 진행해도 되는지 확인이 필요해요. {name}(1번)로 진행하려면 1 또는 '네'로 답해 주세요."),
            &format!("This request is destructive or external ({why}): confirm the inferred project {name} before it runs. Reply 1 or yes to go ahead with {name}."),
        ),
    })
}

/// The options of the question that confirms `project_id`: that project first, then the
/// other options in their order.
pub(crate) async fn confirmation_options(
    pool: &SqlitePool,
    project_id: &str,
    options: Vec<questions::QuestionOption>,
) -> Result<Vec<questions::QuestionOption>, AdmissionError> {
    let (mut first, rest): (Vec<_>, Vec<_>) = options
        .into_iter()
        .partition(|option| option.id == project_id);
    if first.is_empty() {
        let path: Option<String> = sqlx::query_scalar(
            "SELECT git_common_dir FROM supervisor_project_hosts WHERE project_id = ?
              ORDER BY host_id <> ?, host_id LIMIT 1",
        )
        .bind(project_id)
        .bind(crate::agent_control::LOCAL_HOST_ID)
        .fetch_optional(pool)
        .await?;
        first.push(questions::QuestionOption {
            id: project_id.to_owned(),
            name: project_name(pool, project_id).await?,
            path: path.as_deref().map(admission::checkout_root),
        });
    }
    first.truncate(1);
    first.extend(rest);
    first.truncate(MAX_PROJECT_OPTIONS);
    Ok(first)
}

/// Asks the owner for the project or host `draft` misses, listing what he may pick, and returns the
/// question's id and text. `owner_text` is his request, whose project names narrow the list, and
/// `confirming` the inferred project he confirms: option 1, recommended.
pub(crate) async fn ask_choice(
    pool: &SqlitePool,
    draft: &questions::QuestionDraft,
    owner_text: &str,
    confirming: Option<&str>,
) -> Result<(String, String), AdmissionError> {
    let options = if draft.missing == "project" {
        let proposal = proposal_text(&draft.work);
        project_options(pool, &draft.supervisor_id, owner_text, &proposal).await?
    } else {
        host_options(pool, draft.work.project_id.as_deref().unwrap_or_default()).await?
    };
    let Some(project_id) = confirming else {
        return questions::ask(pool, draft, &options).await;
    };
    let options = confirmation_options(pool, project_id, options).await?;
    let (question_id, question) = questions::ask(pool, draft, &options).await?;
    let owner = &draft.owner_principal;
    let question = recommend_inferred(pool, owner, &question_id, question).await;
    Ok((question_id, question))
}

/// The question to ask when admission needs `missing` for the work `draft` holds, whose own
/// question the owner just answered. A project without a host leaves no host to pick, so he picks
/// another project. `None` for a choice no question asks for.
pub(crate) async fn next_question(
    pool: &SqlitePool,
    mut draft: questions::QuestionDraft,
    missing: &str,
) -> Result<Option<questions::QuestionDraft>, AdmissionError> {
    let project_id = draft.work.project_id.as_deref().unwrap_or_default();
    let has_host = !host_options(pool, project_id).await?.is_empty();
    draft.missing = match missing {
        "host" if has_host => "host".to_owned(),
        "host" | "project" => {
            draft.work.project_id = None;
            "project".to_owned()
        }
        _ => return Ok(None),
    };
    draft.work.host_id = None;
    Ok(Some(draft))
}

/// Marks option 1 of the confirmation question `question_id` (the inferred project) as the
/// recommended one, so `yes` or `네` picks it ([`questions::answer_question`]), and returns
/// the question as it now reads; `question` unchanged when it could not be marked.
pub(crate) async fn recommend_inferred(
    pool: &SqlitePool,
    owner: &str,
    question_id: &str,
    question: String,
) -> String {
    let reason = crate::locale::text("추정한 프로젝트", "the project inferred for this request");
    match questions::recommend(pool, owner, question_id, 1, &reason).await {
        Ok((_, now)) => now,
        Err(error) => {
            tracing::warn!(%error, question_id, "the inferred project was not recommended");
            question
        }
    }
}

/// Tells the owner, in the first reply, which project the hub chose for him: the
/// acknowledgment of an admitted or held goal starts with `프로젝트: <name>로 진행`.
pub(crate) async fn announce_inferred(
    pool: &SqlitePool,
    project_id: &str,
    outcome: &mut SubmitOutcome,
) -> Result<(), AdmissionError> {
    if let SubmitOutcome::Admitted(work) | SubmitOutcome::AwaitingOwner(work) = outcome {
        let name = project_name(pool, project_id).await?;
        let line = crate::locale::text(
            &format!("프로젝트: {name}로 진행"),
            &format!("Project: {name} (chosen for you)"),
        );
        work.acknowledgment = format!("{line}\n{}", work.acknowledgment);
    }
    Ok(())
}

async fn project_name(pool: &SqlitePool, project_id: &str) -> Result<String, AdmissionError> {
    let name: Option<String> =
        sqlx::query_scalar("SELECT name FROM supervisor_projects WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    Ok(name.unwrap_or_else(|| project_id.to_owned()))
}

/// The single project the model's `submit` hints name: the `project` hint as a project name or
/// repository basename (or the single repository on this host's disk it names), else the
/// project whose checkout contains the `cwd` hint. A `project` hint that names no single
/// project decides nothing, and the `cwd` is not consulted then: the owner is asked instead of
/// a project being guessed.
pub(crate) async fn project_of_hints(
    pool: &SqlitePool,
    supervisor_id: &str,
    project: Option<&str>,
    cwd: Option<&str>,
) -> Result<Option<String>, AdmissionError> {
    if let Some(project) = project {
        return project_of_names_or_disk(pool, supervisor_id, project, "").await;
    }
    let Some(cwd) = cwd.and_then(canonical_path) else {
        return Ok(None);
    };
    let hosts: Vec<(String, String)> = sqlx::query_as(
        "SELECT h.project_id, h.git_common_dir
           FROM supervisor_project_hosts h
           JOIN supervisor_projects p ON p.project_id = h.project_id
          WHERE p.supervisor_id = ?",
    )
    .bind(supervisor_id)
    .fetch_all(pool)
    .await?;
    let mut matched: Vec<String> = hosts
        .into_iter()
        .filter(|(_, git_common_dir)| {
            canonical_path(&admission::checkout_root(git_common_dir))
                .is_some_and(|root| admission::within(&root, &cwd))
        })
        .map(|(project_id, _)| project_id)
        .collect();
    matched.sort();
    matched.dedup();
    Ok(match matched.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    })
}

/// Canonical absolute path (including symlink resolution), or `None` for missing/non-canonical paths.
/// A rooted path counts as absolute on every OS: a session's cwd is a path on its own host, so a
/// hub on Windows still reads a Unix host's `/home/...` as absolute.
pub(super) fn canonical_path(path: &str) -> Option<String> {
    let path = std::path::Path::new(path);
    if !path.is_absolute() && !path.has_root() {
        return None;
    }
    Some(
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .into_owned(),
    )
}

/// The project of the first session the owner addressed with @: the one whose checkout on that
/// session's host contains the session's cwd. `None` when that session is unknown to the fleet,
/// the fleet cannot be listed, or the cwd belongs to no project or to several.
pub(super) async fn project_of_mentions(
    pool: &SqlitePool,
    supervisor_id: &str,
    mentions: &[SessionRef],
    sessions: Option<&SessionTools>,
) -> Option<String> {
    let sessions = sessions?;
    let first = mentions.first()?;
    let fleet = match sessions.fleet().await {
        Ok(fleet) => fleet,
        Err(error) => {
            tracing::warn!(
                %error,
                session = %first,
                "the fleet was not listed; a mentioned session names no project"
            );
            return None;
        }
    };
    let session = fleet.iter().find(|session| session.session_ref == *first)?;
    let hosts: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT h.project_id, h.host_id, h.git_common_dir
           FROM supervisor_project_hosts h
           JOIN supervisor_projects p ON p.project_id = h.project_id
          WHERE p.supervisor_id = ?",
    )
    .bind(supervisor_id)
    .fetch_all(pool)
    .await
    .ok()?;
    let cwd = canonical_path(&session.cwd);
    let mut matched: Vec<String> = hosts
        .into_iter()
        .filter(|(_, host_id, git_common_dir)| {
            let root = canonical_path(&admission::checkout_root(git_common_dir));
            host_id == &session.host_id
                && root
                    .as_deref()
                    .zip(cwd.as_deref())
                    .is_some_and(|(root, cwd)| admission::within(root, cwd))
        })
        .map(|(project_id, _, _)| project_id)
        .collect();
    matched.sort();
    matched.dedup();
    match matched.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// The single project the owner's message and the proposal title name: its name or its
/// repository identity basename, matched case-insensitively as a whole word. Several matches
/// are refused.
pub(super) async fn project_of_names(
    pool: &SqlitePool,
    supervisor_id: &str,
    owner_text: &str,
    title: &str,
) -> Result<Option<String>, AdmissionError> {
    let matched = projects_named(pool, supervisor_id, owner_text, title).await?;
    Ok(match matched.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    })
}

/// Every registered project whose name or repository identity basename the owner message and
/// the proposal title name as a whole word, case-insensitively.
pub(super) async fn projects_named(
    pool: &SqlitePool,
    supervisor_id: &str,
    owner_text: &str,
    title: &str,
) -> Result<Vec<String>, AdmissionError> {
    let projects: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, name, repo_identity FROM supervisor_projects
          WHERE supervisor_id = ? ORDER BY project_id",
    )
    .bind(supervisor_id)
    .fetch_all(pool)
    .await?;
    let named = format!("{owner_text}\n{title}");
    let mut matched: Vec<String> = projects
        .into_iter()
        .filter(|(_, name, repo_identity)| {
            names_word(name, &named) || names_word(repo_basename(repo_identity), &named)
        })
        .map(|(project_id, _, _)| project_id)
        .collect();
    matched.sort();
    matched.dedup();
    Ok(matched)
}

/// [`project_of_names`], else the single repository on this host's disk whose directory name
/// the text names as a whole word, registered on first use. Several such repositories are
/// refused.
pub(super) async fn project_of_names_or_disk(
    pool: &SqlitePool,
    supervisor_id: &str,
    owner_text: &str,
    title: &str,
) -> Result<Option<String>, AdmissionError> {
    // A name several registered projects carry is ambiguous: ask, never fall back to disk.
    match projects_named(pool, supervisor_id, owner_text, title)
        .await?
        .as_slice()
    {
        [only] => return Ok(Some(only.clone())),
        [] => {}
        _ => return Ok(None),
    }
    let named = format!("{owner_text}\n{title}");
    let candidates = discovery::local_candidates(pool, supervisor_id).await?;
    let matched: Vec<&discovery::Candidate> = candidates
        .iter()
        .filter(|candidate| names_word(&candidate.name, &named))
        .collect();
    Ok(match matched.as_slice() {
        [only] => Some(discovery::register(pool, supervisor_id, only).await?),
        _ => None,
    })
}

/// Most options one project question lists.
pub(super) const MAX_PROJECT_OPTIONS: usize = 10;

/// The options of a project question: the registered projects and the repositories on this
/// host's disk ([`discovery::local_candidates`]) whose name the owner's message or the proposal
/// title names as a whole word, else every registered project and repository on disk. A
/// repository already mapped on this host is listed as its project. Each option carries its
/// checkout path (this host's first), and at most [`MAX_PROJECT_OPTIONS`] are listed.
pub(crate) async fn project_options(
    pool: &SqlitePool,
    supervisor_id: &str,
    owner_text: &str,
    title: &str,
) -> Result<Vec<super::questions::QuestionOption>, AdmissionError> {
    let registered: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT p.project_id, p.name, p.repo_identity,
                (SELECT h.git_common_dir FROM supervisor_project_hosts h
                  WHERE h.project_id = p.project_id
                  ORDER BY h.host_id <> ?, h.host_id LIMIT 1)
           FROM supervisor_projects p WHERE p.supervisor_id = ? ORDER BY p.name, p.project_id",
    )
    .bind(crate::agent_control::LOCAL_HOST_ID)
    .bind(supervisor_id)
    .fetch_all(pool)
    .await?;
    let mapped: Vec<String> = sqlx::query_scalar(
        "SELECT h.git_common_dir FROM supervisor_project_hosts h
           JOIN supervisor_projects p ON p.project_id = h.project_id
          WHERE p.supervisor_id = ? AND h.host_id = ?",
    )
    .bind(supervisor_id)
    .bind(crate::agent_control::LOCAL_HOST_ID)
    .fetch_all(pool)
    .await?;
    let discovered: Vec<discovery::Candidate> = discovery::local_candidates(pool, supervisor_id)
        .await?
        .into_iter()
        .filter(|candidate| !mapped.contains(&candidate.git_common_dir))
        .collect();
    let named = format!("{owner_text}\n{title}");
    let registered_named = |name: &str, repo_identity: &str| {
        names_word(name, &named) || names_word(repo_basename(repo_identity), &named)
    };
    let any_named = registered
        .iter()
        .any(|(_, name, repo_identity, _)| registered_named(name, repo_identity))
        || discovered
            .iter()
            .any(|candidate| names_word(&candidate.name, &named));
    let registered = registered
        .iter()
        .filter(|(_, name, repo_identity, _)| !any_named || registered_named(name, repo_identity))
        .map(
            |(project_id, name, _, git_common_dir)| super::questions::QuestionOption {
                id: project_id.clone(),
                name: name.clone(),
                path: git_common_dir.as_deref().map(admission::checkout_root),
            },
        );
    let discovered = discovered
        .iter()
        .filter(|candidate| !any_named || names_word(&candidate.name, &named))
        .map(discovery::question_option);
    Ok(registered
        .chain(discovered)
        .take(MAX_PROJECT_OPTIONS)
        .collect())
}

/// The options of a host question: every host the project is mapped on.
pub(crate) async fn host_options(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<Vec<super::questions::QuestionOption>, AdmissionError> {
    let hosts: Vec<String> = sqlx::query_scalar(
        "SELECT host_id FROM supervisor_project_hosts WHERE project_id = ? ORDER BY host_id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(hosts
        .into_iter()
        .map(|host_id| super::questions::QuestionOption {
            id: host_id.clone(),
            name: host_id,
            path: None,
        })
        .collect())
}

/// The host of a project when it has exactly one; `None` for none or several.
pub(crate) async fn single_host(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<Option<String>, AdmissionError> {
    let hosts: Vec<String> = sqlx::query_scalar(
        "SELECT host_id FROM supervisor_project_hosts WHERE project_id = ? ORDER BY host_id LIMIT 2",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(match hosts.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    })
}

/// The last path segment of a repository identity, without a `.git` suffix:
/// `github.com/example/ferryx` is `ferryx`.
pub(super) fn repo_basename(repo_identity: &str) -> &str {
    let trimmed = repo_identity.trim_end_matches(['/', '\\']);
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}

/// A character of a name's own word: ASCII letters, digits and `_`. Anything else (a space, a
/// Korean particle, a hyphen) ends a word, so `ferryx에서` names `ferryx`.
pub(super) fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether `needle` occurs in `haystack` as a whole word, case-insensitively.
pub(super) fn names_word(needle: &str, haystack: &str) -> bool {
    let needle: Vec<char> = needle.to_lowercase().chars().collect();
    if needle.is_empty() {
        return false;
    }
    let haystack: Vec<char> = haystack.to_lowercase().chars().collect();
    if needle.len() > haystack.len() {
        return false;
    }
    for start in 0..=haystack.len() - needle.len() {
        if haystack[start..start + needle.len()] != needle[..] {
            continue;
        }
        let before = start.checked_sub(1).map(|at| haystack[at]);
        let after = haystack.get(start + needle.len()).copied();
        if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
            return true;
        }
    }
    false
}
