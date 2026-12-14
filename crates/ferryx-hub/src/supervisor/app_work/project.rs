use super::*;

/// The project a chat-delegated goal belongs to, and the host it runs on when that project has
/// exactly one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectResolution {
    pub project_id: String,
    pub host_id: Option<String>,
}

/// Resolves the project of an app submit from the owner's own turn, before admission:
///
/// 1. the project whose checkout contains the cwd of the first session the owner addressed with
///    `@`;
/// 2. else, when the owner's previous app submit ended in a project `needs_choice`
///    (`asked_for_project`), the single project the owner's message alone names: the answer to
///    the supervisor's own question. The proposal title gets no say in it, so a title the model
///    derived from an earlier turn cannot turn a one-name answer into a refusal;
/// 3. else the single project whose name or repository identity basename the owner message and
///    the proposal title name as a whole word, case-insensitively;
/// 4. else the single repository on this host's disk ([`discovery::local_candidates`]) they
///    name that way, registered as a project mapped on this host.
///
/// Several matches are refused (`None`), never guessed. `host_id` is the project's host when it
/// has exactly one. `None` leaves the project to admission, which then asks the owner and lists
/// the project names.
pub async fn resolve_project(
    pool: &SqlitePool,
    supervisor_id: &str,
    owner_text: &str,
    title: &str,
    mentions: &[SessionRef],
    sessions: Option<&SessionTools>,
    asked_for_project: bool,
) -> Result<Option<ProjectResolution>, AdmissionError> {
    let answering = if asked_for_project {
        project_of_names(pool, supervisor_id, owner_text, "").await?
    } else {
        None
    };
    let mentioned = project_of_mentions(pool, supervisor_id, mentions, sessions).await;
    let project_id = match (mentioned, answering) {
        (Some(project_id), _) => project_id,
        (None, Some(project_id)) => project_id,
        (None, None) => {
            match project_of_names_or_disk(pool, supervisor_id, owner_text, title).await? {
                Some(project_id) => project_id,
                None => return Ok(None),
            }
        }
    };
    Ok(Some(ProjectResolution {
        host_id: single_host(pool, &project_id).await?,
        project_id,
    }))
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
