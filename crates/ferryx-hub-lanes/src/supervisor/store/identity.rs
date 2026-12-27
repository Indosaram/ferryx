use super::*;

pub async fn owner_of_supervisor(
    conn: &mut SqliteConnection,
    supervisor_id: &str,
) -> Result<String, SupervisorError> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT owner_principal FROM supervisor_identity WHERE supervisor_id = ?",
    )
    .bind(supervisor_id)
    .fetch_optional(&mut *conn)
    .await?;
    owner.ok_or_else(|| SupervisorError::NotFound {
        kind: "supervisor",
        id: supervisor_id.to_owned(),
    })
}

/// Fails unless `project_id` exists and belongs to `supervisor_id`.
pub async fn require_project_of(
    conn: &mut SqliteConnection,
    supervisor_id: &str,
    project_id: &str,
) -> Result<(), SupervisorError> {
    let owner: Option<String> =
        sqlx::query_scalar("SELECT supervisor_id FROM supervisor_projects WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(&mut *conn)
            .await?;
    match owner {
        None => Err(SupervisorError::NotFound {
            kind: "project",
            id: project_id.to_owned(),
        }),
        Some(owner) if owner != supervisor_id => {
            Err(SupervisorError::CrossOwner(format!("project {project_id}")))
        }
        Some(_) => Ok(()),
    }
}

/// The owner's supervisor identity, created on first use. One per owner installation:
/// repeated calls return the same UUID.
///
/// Test-only: it does not refuse a second owner, so [`provision_owner`] is the one production
/// writer of identities and keeps one identity per installation.
#[cfg(any(test, feature = "test-support"))]
pub async fn ensure_identity(
    pool: &SqlitePool,
    owner_principal: &str,
) -> Result<SupervisorIdentity, SupervisorError> {
    require_id("owner principal", owner_principal, 256)?;
    sqlx::query(
        "INSERT INTO supervisor_identity(supervisor_id, owner_principal, memory_name, created_at)
         VALUES(?,?,?,?) ON CONFLICT(owner_principal) DO NOTHING",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(owner_principal)
    .bind(MEMORY_NAME)
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    identity_of(pool, owner_principal)
        .await?
        .ok_or_else(|| SupervisorError::NotFound {
            kind: "supervisor identity",
            id: owner_principal.to_owned(),
        })
}

pub async fn identity_of(
    pool: &SqlitePool,
    owner_principal: &str,
) -> Result<Option<SupervisorIdentity>, SupervisorError> {
    let row: Option<(String, String, String, String)> = sqlx::query_as(
        "SELECT supervisor_id, owner_principal, memory_name, created_at
         FROM supervisor_identity WHERE owner_principal = ?",
    )
    .bind(owner_principal)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(supervisor_id, owner_principal, memory_name, created_at)| SupervisorIdentity {
            supervisor_id,
            owner_principal,
            memory_name,
            created_at,
        },
    ))
}

/// Every supervisor identity of this installation, oldest first. Read-only: the engine status
/// view reports it so an operator can see the identity is unchanged across engine restarts.
pub async fn identities(pool: &SqlitePool) -> Result<Vec<SupervisorIdentity>, SupervisorError> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT supervisor_id, owner_principal, memory_name, created_at
         FROM supervisor_identity ORDER BY created_at, supervisor_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(supervisor_id, owner_principal, memory_name, created_at)| SupervisorIdentity {
                supervisor_id,
                owner_principal,
                memory_name,
                created_at,
            },
        )
        .collect())
}

pub type ProjectRow = (String, String, String, String, String);

pub fn project_from_row(row: ProjectRow) -> Project {
    let (project_id, supervisor_id, name, repo_identity, created_at) = row;
    Project {
        project_id,
        supervisor_id,
        name,
        repo_identity,
        created_at,
    }
}

/// The supervisor's project for a workspace/repository identity, created on first use with a
/// new persisted UUID. A raw local path is never the identity; see [`bind_project_host`].
pub async fn create_project(
    pool: &SqlitePool,
    supervisor_id: &str,
    name: &str,
    repo_identity: &str,
) -> Result<Project, SupervisorError> {
    require_uuid("supervisor id", supervisor_id)?;
    require_text("project name", name, 256)?;
    require_id("repository identity", repo_identity, 1024)?;
    let mut tx = pool.begin_write().await?;
    owner_of_supervisor(&mut tx, supervisor_id).await?;
    sqlx::query(
        "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
         VALUES(?,?,?,?,?) ON CONFLICT(supervisor_id, repo_identity) DO NOTHING",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(supervisor_id)
    .bind(name)
    .bind(repo_identity)
    .bind(now_rfc3339())
    .execute(&mut *tx)
    .await?;
    let row: ProjectRow = sqlx::query_as(
        "SELECT project_id, supervisor_id, name, repo_identity, created_at
         FROM supervisor_projects WHERE supervisor_id = ? AND repo_identity = ?",
    )
    .bind(supervisor_id)
    .bind(repo_identity)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(project_from_row(row))
}

/// Records where a project lives on one host: that host's canonical git common dir. The
/// caller canonicalizes on the host; one directory maps to at most one project.
pub async fn bind_project_host(
    pool: &SqlitePool,
    project_id: &str,
    host_id: &str,
    git_common_dir: &str,
) -> Result<ProjectHost, SupervisorError> {
    require_uuid("project id", project_id)?;
    require_id("host id", host_id, 256)?;
    require_id("git common dir", git_common_dir, 4096)?;
    let mut tx = pool.begin_write().await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_projects WHERE project_id = ?)")
            .bind(project_id)
            .fetch_one(&mut *tx)
            .await?;
    if !exists {
        return Err(SupervisorError::NotFound {
            kind: "project",
            id: project_id.to_owned(),
        });
    }
    let now = now_rfc3339();
    let written = sqlx::query(
        "INSERT INTO supervisor_project_hosts(project_id, host_id, git_common_dir, updated_at)
         VALUES(?,?,?,?)
         ON CONFLICT(project_id, host_id) DO UPDATE SET
            git_common_dir = excluded.git_common_dir,
            updated_at = excluded.updated_at",
    )
    .bind(project_id)
    .bind(host_id)
    .bind(git_common_dir)
    .bind(&now)
    .execute(&mut *tx)
    .await;
    match written {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error) => {
            return Err(SupervisorError::Invalid(format!(
                "{git_common_dir} on {host_id} is already bound to another project"
            )));
        }
        Err(error) => return Err(error.into()),
    }
    tx.commit().await?;
    Ok(ProjectHost {
        project_id: project_id.to_owned(),
        host_id: host_id.to_owned(),
        git_common_dir: git_common_dir.to_owned(),
        updated_at: now,
    })
}

/// The installation's one identity for `owner_principal` inside the caller's write
/// transaction: the existing one, or a new one when the installation has none. Another owner's
/// identity is [`SupervisorError::SetupConflict`] and nothing is written.
pub async fn owner_identity_in(
    conn: &mut SqliteConnection,
    owner_principal: &str,
) -> Result<SupervisorIdentity, SupervisorError> {
    let owners: Vec<(String, String)> = sqlx::query_as(
        "SELECT supervisor_id, owner_principal FROM supervisor_identity ORDER BY created_at",
    )
    .fetch_all(&mut *conn)
    .await?;
    if !owners.is_empty() && !owners.iter().any(|(_, owner)| owner == owner_principal) {
        let held: Vec<&str> = owners.iter().map(|(_, owner)| owner.as_str()).collect();
        return Err(SupervisorError::SetupConflict(format!(
            "this installation's supervisor already belongs to {}; it is not given a second owner",
            held.join(", ")
        )));
    }
    sqlx::query(
        "INSERT INTO supervisor_identity(supervisor_id, owner_principal, memory_name, created_at)
         VALUES(?,?,?,?) ON CONFLICT(owner_principal) DO NOTHING",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(owner_principal)
    .bind(MEMORY_NAME)
    .bind(now_rfc3339())
    .execute(&mut *conn)
    .await?;
    let (supervisor_id, owner, memory_name, created_at): (String, String, String, String) =
        sqlx::query_as(
            "SELECT supervisor_id, owner_principal, memory_name, created_at
             FROM supervisor_identity WHERE owner_principal = ?",
        )
        .bind(owner_principal)
        .fetch_one(&mut *conn)
        .await?;
    Ok(SupervisorIdentity {
        supervisor_id,
        owner_principal: owner,
        memory_name,
        created_at,
    })
}

/// Sets up only this installation's one owner identity, without a project. Re-running it with
/// the same principal returns the same identity; another principal while an identity exists
/// is [`SupervisorError::SetupConflict`] and writes nothing (see [`provision_owner`]).
pub async fn provision_identity(
    pool: &SqlitePool,
    owner_principal: &str,
) -> Result<SupervisorIdentity, SupervisorError> {
    require_id("owner principal", owner_principal, 256)?;
    let mut tx = pool.begin_write().await?;
    let identity = owner_identity_in(&mut tx, owner_principal).await?;
    tx.commit().await?;
    Ok(identity)
}

/// `name` as an SQL identifier.
fn quoted_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Moves this installation's one owner identity from `local:<account>` to the Slack owner
/// `slack:<team>:<user>` once the hub knows both halves, and returns the moved identity.
///
/// Setup creates `local:<account>` while it does not know the Slack owner, and the identity is
/// never created twice, so without this the owner's Slack messages never match a supervisor
/// owner and are refused (`SUPERVISOR_NOT_SET_UP`) for good. The identity keeps its
/// `supervisor_id`, so goals, projects and memory stay with it; only the principal text moves,
/// in every table that carries an `owner_principal` column, in one write transaction.
///
/// Writes nothing and returns `None` unless the installation has exactly one identity, that
/// identity is a `local:` one, and both `slack_team` and `slack_user` are known. A second run,
/// an existing Slack identity, or any other owner is left as it is.
pub async fn rekey_local_owner(
    pool: &SqlitePool,
    slack_team: Option<&str>,
    slack_user: Option<&str>,
) -> Result<Option<SupervisorIdentity>, SupervisorError> {
    let Some(principal) = slack_owner_principal(slack_team, slack_user) else {
        return Ok(None);
    };
    let mut tx = pool.begin_write().await?;
    let owners: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT supervisor_id, owner_principal, memory_name, created_at
         FROM supervisor_identity LIMIT 2",
    )
    .fetch_all(&mut *tx)
    .await?;
    let Ok([(supervisor_id, previous, memory_name, created_at)]) = <[_; 1]>::try_from(owners)
    else {
        return Ok(None);
    };
    if !previous.starts_with(LOCAL_OWNER_PREFIX) {
        return Ok(None);
    }
    // (supervisor_id, owner_principal) is the parent key of composite foreign keys (goals,
    // requests, channel bindings, questions): parent and children move in this transaction,
    // so the check runs at commit. The pragma ends with the transaction.
    sqlx::query("PRAGMA defer_foreign_keys = ON")
        .execute(&mut *tx)
        .await?;
    // Every table naming the owner, read from the schema so a table added later moves too.
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT m.name FROM sqlite_master m, pragma_table_info(m.name) c
          WHERE m.type = 'table' AND c.name = 'owner_principal' ORDER BY m.name",
    )
    .fetch_all(&mut *tx)
    .await?;
    // A trigger on those tables guards state transitions (a terminal goal needs a terminal
    // lane, migration 0067) and fires on any UPDATE of the row. A principal move is no
    // transition, and an old terminal goal whose lane the owner later reopened would make it
    // abort the move on every start. The triggers are dropped and recreated verbatim inside
    // this transaction, so no other writer ever sees the schema without them.
    let triggers: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_master
          WHERE type = 'trigger' AND sql IS NOT NULL
            AND tbl_name IN (SELECT value FROM json_each(?))
          ORDER BY name",
    )
    .bind(serde_json::json!(tables).to_string())
    .fetch_all(&mut *tx)
    .await?;
    // Every statement below is a plain `sqlx::query` on owned SQL text: a `raw_sql` future or a
    // bind borrowed from a slice pattern is not `Send` for every lifetime, and this runs inside
    // the daemon's spawned client handler. Trigger DDL is not kept in the statement cache.
    for (name, _) in &triggers {
        let drop = format!("DROP TRIGGER {}", quoted_identifier(name));
        sqlx::query(&drop)
            .persistent(false)
            .execute(&mut *tx)
            .await?;
    }
    for table in &tables {
        let update = format!(
            "UPDATE {} SET owner_principal = ? WHERE owner_principal = ?",
            quoted_identifier(table)
        );
        sqlx::query(&update)
            .bind(principal.clone())
            .bind(previous.clone())
            .execute(&mut *tx)
            .await?;
    }
    for (_, sql) in &triggers {
        sqlx::query(sql).persistent(false).execute(&mut *tx).await?;
    }
    let identity = SupervisorIdentity {
        supervisor_id,
        owner_principal: principal,
        memory_name,
        created_at,
    };
    tx.commit().await?;
    Ok(Some(identity))
}

/// Sets up this installation's supervisor in one write transaction: its one owner identity,
/// the project for `repo_identity` and the project's mapping on `host_id`. Re-running it with
/// the same arguments changes nothing and returns the same ids.
///
/// It never changes what the installation already holds; each of these is
/// [`SupervisorError::SetupConflict`] and writes nothing:
/// - another owner already has this installation's identity (one identity per installation);
/// - the owner's project for `repo_identity` already has another name;
/// - the project is already mapped on `host_id` to another git common dir;
/// - `git_common_dir` on `host_id` already belongs to another project.
pub async fn provision_owner(
    pool: &SqlitePool,
    owner_principal: &str,
    project_name: &str,
    repo_identity: &str,
    host_id: &str,
    git_common_dir: &str,
) -> Result<(SupervisorIdentity, Project, ProjectHost), SupervisorError> {
    require_id("owner principal", owner_principal, 256)?;
    require_text("project name", project_name, 256)?;
    require_id("repository identity", repo_identity, 1024)?;
    require_id("host id", host_id, 256)?;
    require_id("git common dir", git_common_dir, 4096)?;
    let mut tx = pool.begin_write().await?;
    let identity = owner_identity_in(&mut tx, owner_principal).await?;
    let now = now_rfc3339();

    let existing: Option<ProjectRow> = sqlx::query_as(
        "SELECT project_id, supervisor_id, name, repo_identity, created_at
         FROM supervisor_projects WHERE supervisor_id = ? AND repo_identity = ?",
    )
    .bind(&identity.supervisor_id)
    .bind(repo_identity)
    .fetch_optional(&mut *tx)
    .await?;
    let project = match existing {
        Some(row) => {
            let project = project_from_row(row);
            if project.name != project_name {
                return Err(SupervisorError::SetupConflict(format!(
                    "project {} for {repo_identity} is named {:?}, not {project_name:?}",
                    project.project_id, project.name
                )));
            }
            project
        }
        None => {
            let project = Project {
                project_id: Uuid::new_v4().to_string(),
                supervisor_id: identity.supervisor_id.clone(),
                name: project_name.to_owned(),
                repo_identity: repo_identity.to_owned(),
                created_at: now.clone(),
            };
            sqlx::query(
                "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
                 VALUES(?,?,?,?,?)",
            )
            .bind(&project.project_id)
            .bind(&project.supervisor_id)
            .bind(&project.name)
            .bind(&project.repo_identity)
            .bind(&project.created_at)
            .execute(&mut *tx)
            .await?;
            project
        }
    };

    let mapped: Option<(String, String)> = sqlx::query_as(
        "SELECT git_common_dir, updated_at FROM supervisor_project_hosts
         WHERE project_id = ? AND host_id = ?",
    )
    .bind(&project.project_id)
    .bind(host_id)
    .fetch_optional(&mut *tx)
    .await?;
    let claimed_by: Option<String> = sqlx::query_scalar(
        "SELECT project_id FROM supervisor_project_hosts WHERE host_id = ? AND git_common_dir = ?",
    )
    .bind(host_id)
    .bind(git_common_dir)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(other) = claimed_by.filter(|other| *other != project.project_id) {
        return Err(SupervisorError::SetupConflict(format!(
            "{git_common_dir} on {host_id} is already mapped to project {other}"
        )));
    }
    let host = match mapped {
        Some((dir, _)) if dir != git_common_dir => {
            return Err(SupervisorError::SetupConflict(format!(
                "project {} is already mapped on {host_id} to {dir}; it is not moved",
                project.project_id
            )))
        }
        Some((dir, updated_at)) => ProjectHost {
            project_id: project.project_id.clone(),
            host_id: host_id.to_owned(),
            git_common_dir: dir,
            updated_at,
        },
        None => {
            sqlx::query(
                "INSERT INTO supervisor_project_hosts(project_id, host_id, git_common_dir, updated_at)
                 VALUES(?,?,?,?)",
            )
            .bind(&project.project_id)
            .bind(host_id)
            .bind(git_common_dir)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
            ProjectHost {
                project_id: project.project_id.clone(),
                host_id: host_id.to_owned(),
                git_common_dir: git_common_dir.to_owned(),
                updated_at: now,
            }
        }
    };
    tx.commit().await?;
    Ok((identity, project, host))
}

/// The project whose canonical git common dir on `host_id` is `git_common_dir`.
pub async fn project_for_host(
    pool: &SqlitePool,
    host_id: &str,
    git_common_dir: &str,
) -> Result<Option<Project>, SupervisorError> {
    let row: Option<ProjectRow> = sqlx::query_as(
        "SELECT p.project_id, p.supervisor_id, p.name, p.repo_identity, p.created_at
         FROM supervisor_projects p
         JOIN supervisor_project_hosts h ON h.project_id = p.project_id
         WHERE h.host_id = ? AND h.git_common_dir = ?",
    )
    .bind(host_id)
    .bind(git_common_dir)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(project_from_row))
}

/// Binds a channel address to the supervisor, optionally scoped to a project and goal. The
/// authenticated principal must be the supervisor's owner: sharing a supervisor never shares
/// it with another principal. Rebinding the same address updates its scope.
pub async fn bind_channel(
    pool: &SqlitePool,
    supervisor_id: &str,
    address: &ChannelAddress,
    project_id: Option<&str>,
    goal_id: Option<&str>,
) -> Result<ChannelBinding, SupervisorError> {
    require_uuid("supervisor id", supervisor_id)?;
    require_id("channel id", &address.channel_id, 256)?;
    require_id("owner principal", &address.owner_principal, 256)?;
    for (label, value) in [
        ("workspace id", &address.workspace_id),
        ("account id", &address.account_id),
        ("thread id", &address.thread_id),
    ] {
        if !value.is_empty() {
            require_id(label, value, 256)?;
        }
    }
    let mut tx = pool.begin_write().await?;
    let owner = owner_of_supervisor(&mut tx, supervisor_id).await?;
    if owner != address.owner_principal {
        return Err(SupervisorError::CrossOwner(format!(
            "{} channel {}",
            address.provider, address.channel_id
        )));
    }
    if let Some(project_id) = project_id {
        require_project_of(&mut tx, supervisor_id, project_id).await?;
    }
    if let Some(goal_id) = goal_id {
        let goal = require_goal(&mut tx, goal_id).await?;
        if goal.supervisor_id != supervisor_id {
            return Err(SupervisorError::CrossOwner(format!("goal {goal_id}")));
        }
        if project_id.is_some_and(|project_id| project_id != goal.project_id) {
            return Err(SupervisorError::Invalid(format!(
                "goal {goal_id} is not in the bound project"
            )));
        }
    }
    let now = now_rfc3339();
    sqlx::query(
        "INSERT INTO supervisor_channel_bindings(binding_id, supervisor_id, provider, workspace_id,
                account_id, channel_id, thread_id, owner_principal, project_id, goal_id,
                created_at, updated_at)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?)
         ON CONFLICT(provider, workspace_id, account_id, channel_id, thread_id, owner_principal)
         DO UPDATE SET project_id = excluded.project_id, goal_id = excluded.goal_id,
            updated_at = excluded.updated_at",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(supervisor_id)
    .bind(address.provider.as_str())
    .bind(&address.workspace_id)
    .bind(&address.account_id)
    .bind(&address.channel_id)
    .bind(&address.thread_id)
    .bind(&address.owner_principal)
    .bind(project_id)
    .bind(goal_id)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    let (binding_id, created_at, updated_at): (String, String, String) = sqlx::query_as(
        "SELECT binding_id, created_at, updated_at FROM supervisor_channel_bindings
         WHERE provider = ? AND workspace_id = ? AND account_id = ? AND channel_id = ?
           AND thread_id = ? AND owner_principal = ?",
    )
    .bind(address.provider.as_str())
    .bind(&address.workspace_id)
    .bind(&address.account_id)
    .bind(&address.channel_id)
    .bind(&address.thread_id)
    .bind(&address.owner_principal)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ChannelBinding {
        binding_id,
        supervisor_id: supervisor_id.to_owned(),
        address: address.clone(),
        project_id: project_id.map(str::to_owned),
        goal_id: goal_id.map(str::to_owned),
        created_at,
        updated_at,
    })
}

/// Prefix of the owner principal setup creates when it does not know the Slack owner
/// (`local:<OS account>`); [`super::rekey_local_owner`] moves such an identity to the Slack
/// owner once the hub knows him.
pub const LOCAL_OWNER_PREFIX: &str = "local:";

/// The Slack owner principal `slack:<team>:<user>` (the principal the Slack adapter
/// authenticates) when both halves are known, else `None`. Bounded like
/// [`default_owner_principal`].
pub fn slack_owner_principal(slack_team: Option<&str>, slack_user: Option<&str>) -> Option<String> {
    let (team, user) = (principal_part(slack_team)?, principal_part(slack_user)?);
    Some(bounded_principal(format!("slack:{team}:{user}")))
}

/// `text` without surrounding whitespace or control characters; `None` when nothing is left.
pub fn principal_part(text: Option<&str>) -> Option<String> {
    let cleaned: String = text?.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

/// `principal` cut to the identity length limit, without trailing whitespace.
pub fn bounded_principal(principal: String) -> String {
    principal
        .chars()
        .take(MAX_PRINCIPAL_CHARS)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// Longest owner principal ([`super::provision_identity`] refuses longer ones).
pub const MAX_PRINCIPAL_CHARS: usize = 256;
