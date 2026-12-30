//! A harness the owner registered (`supervisor_harnesses`) chosen as a supervisor session's
//! agent. origin/main ran its chats on such a harness with its model and its own API key; a pane
//! session runs it as the pane agent of its kind, with the registered default model and the key
//! named by `byok_env_var` read on this computer at launch and handed only to that pane's
//! environment (never stored, logged or typed). Its registered arguments are appended to the
//! pane agent's command line, except those that make the agent answer once and exit, which a
//! pane cannot run. A profile that runs the owner's own command
//! reports no turns, so it cannot be a supervisor session: choosing it is refused by name.
//! The key and the arguments are the owner's own: only his sessions run a registered harness. A
//! channel, person or webhook session that names one is refused with the reason (R2A-7).

use std::collections::BTreeMap;

use sqlx::SqlitePool;

use super::pane_session::{SessionChoice, SessionError, SessionKind};

/// A registered harness that cannot run a supervisor session.
pub const HARNESS_REFUSED: &str = "SUPERVISOR_HARNESS_REFUSED";

/// Stored kinds that run the owner's own command line rather than an agent with turns.
const OWN_COMMAND_KINDS: [&str; 2] = ["custom", "acp"];

/// What a session's choice launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub agent: String,
    pub model: Option<String>,
    /// The registered key, by its variable name.
    pub env: BTreeMap<String, String>,
    /// The registered arguments the pane agent's command line takes.
    pub args: Vec<String>,
}

/// Arguments that make an agent answer one prompt and exit (origin/main's one-shot thread
/// runs), each with whether it takes the next argument as its value. A pane runs the agent
/// interactively, so these are left out.
const ONE_SHOT_ARGS: [(&str, bool); 6] = [
    ("-p", false),
    ("--print", false),
    ("--json", false),
    ("--output-format", true),
    ("--input-format", true),
    ("exec", false),
];

/// `args` without the one-shot arguments (and their values).
fn pane_args(args: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut skip_value = false;
    for arg in args {
        if std::mem::take(&mut skip_value) {
            continue;
        }
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        match ONE_SHOT_ARGS.iter().find(|(name, _)| *name == flag) {
            Some((_, takes_value)) => skip_value = *takes_value && !arg.contains('='),
            None => kept.push(arg.clone()),
        }
    }
    kept
}

struct Profile {
    name: String,
    kind: String,
    command: String,
    args: Vec<String>,
    default_model: Option<String>,
    byok_env_var: Option<String>,
    enabled: bool,
}

async fn profile(pool: &SqlitePool, id: &str) -> Result<Option<Profile>, SessionError> {
    let row: Option<(
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        bool,
    )> = sqlx::query_as(
        "SELECT name, kind, command, args_json, default_model, byok_env_var, enabled
               FROM supervisor_harnesses WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|error| SessionError::new(super::pane_session::SESSION_STORE, error.to_string()))?;
    Ok(row.map(
        |(name, kind, command, args_json, default_model, byok_env_var, enabled)| Profile {
            name,
            kind,
            command,
            args: serde_json::from_str(&args_json).unwrap_or_default(),
            default_model,
            byok_env_var,
            enabled,
        },
    ))
}

/// Refuses `choice` when it names a registered harness that cannot run a supervisor session of
/// `kind`.
pub async fn check(
    pool: &SqlitePool,
    choice: &SessionChoice,
    kind: SessionKind,
) -> Result<(), SessionError> {
    resolve_with(pool, choice, kind, |_| None).await.map(|_| ())
}

/// What `choice` launches for a session of `kind`: a registered harness's pane agent, model and
/// key, or the choice as it is when it names no registered harness.
pub async fn resolve(
    pool: &SqlitePool,
    choice: &SessionChoice,
    kind: SessionKind,
) -> Result<Resolved, SessionError> {
    resolve_with(pool, choice, kind, |name| crate::hub_env::var(name).ok()).await
}

async fn resolve_with(
    pool: &SqlitePool,
    choice: &SessionChoice,
    kind: SessionKind,
    key: impl Fn(&str) -> Option<String>,
) -> Result<Resolved, SessionError> {
    let Some(profile) = profile(pool, &choice.agent).await? else {
        return Ok(Resolved {
            agent: choice.agent.clone(),
            model: choice.model.clone(),
            env: BTreeMap::new(),
            args: Vec::new(),
        });
    };
    if !profile.enabled {
        return Err(SessionError::new(
            HARNESS_REFUSED,
            crate::locale::text(
                &format!(
                    "등록된 하네스 '{}'은(는) 꺼져 있습니다. 켜거나 다른 에이전트를 고르세요.",
                    profile.name
                ),
                &format!(
                    "The registered harness '{}' is turned off. Turn it on or pick another agent.",
                    profile.name
                ),
            ),
        ));
    }
    if OWN_COMMAND_KINDS.contains(&profile.kind.as_str()) {
        return Err(SessionError::new(
            HARNESS_REFUSED,
            crate::locale::text(
                &format!(
                    "등록된 하네스 '{}'은(는) 직접 지정한 명령({})을 실행해 턴을 보고하지 않으므로 수퍼바이저 세션을 맡을 수 없습니다. 턴을 보고하는 에이전트(maho, claude, codex, opencode)를 고르세요.",
                    profile.name, profile.command
                ),
                &format!(
                    "The registered harness '{}' runs its own command ({}) and reports no turns, so it cannot run a supervisor session. Pick an agent that reports turns (maho, claude, codex, opencode).",
                    profile.name, profile.command
                ),
            ),
        ));
    }
    if kind != SessionKind::Owner {
        return Err(SessionError::new(
            HARNESS_REFUSED,
            crate::locale::text(
                &format!(
                    "등록된 하네스 '{}'은(는) 소유자 자신의 키와 인수로 실행되므로 소유자의 세션만 맡을 수 있습니다. 이 {} 세션에는 등록하지 않은 에이전트(예: maho)를 고르세요.",
                    profile.name,
                    kind.as_str()
                ),
                &format!(
                    "The registered harness '{}' runs with the owner's own key and arguments, so only the owner's sessions run it. Pick an agent that is not registered (such as maho) for this {} session.",
                    profile.name,
                    kind.as_str()
                ),
            ),
        ));
    }
    let mut env = BTreeMap::new();
    if let Some(name) = profile
        .byok_env_var
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        if let Some(value) = key(name).filter(|value| !value.trim().is_empty()) {
            env.insert(name.to_owned(), value);
        }
    }
    Ok(Resolved {
        agent: ferryx_hub_proto::harness::pane_agent(&profile.kind),
        model: choice.model.clone().or(profile.default_model),
        env,
        args: pane_args(&profile.args),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn register(
        pool: &SqlitePool,
        id: &str,
        kind: &str,
        command: &str,
        model: Option<&str>,
        key: Option<&str>,
    ) {
        register_with(pool, id, kind, command, "[]", model, key).await;
    }

    async fn register_with(
        pool: &SqlitePool,
        id: &str,
        kind: &str,
        command: &str,
        args: &str,
        model: Option<&str>,
        key: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO supervisor_harnesses
                (id, name, kind, command, args_json, default_model, byok_env_var, enabled, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, 1, '2026-12-29T00:00:00Z', '2026-12-29T00:00:00Z')",
        )
        .bind(id)
        .bind(format!("{id} profile"))
        .bind(kind)
        .bind(command)
        .bind(args)
        .bind(model)
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The owner's registered harness launches as its pane agent with its model and its key, read
    /// from this computer; a custom command is refused by name with the reason.
    #[tokio::test]
    async fn a_registered_harness_runs_with_its_model_and_key_and_a_custom_command_is_refused() {
        let pool = crate::storage::memory().await.unwrap();
        register(
            &pool,
            "work-claude",
            "claude_code",
            "claude",
            Some("opus-test"),
            Some("FX_TEST_KEY"),
        )
        .await;
        register(
            &pool,
            "mine",
            "custom",
            "/usr/local/bin/my-agent",
            None,
            None,
        )
        .await;
        let resolved = resolve_with(
            &pool,
            &SessionChoice::agent("work-claude"),
            SessionKind::Owner,
            |name| (name == "FX_TEST_KEY").then(|| "secret-value".to_owned()),
        )
        .await
        .unwrap();
        assert_eq!(resolved.agent, "claude");
        assert_eq!(resolved.model.as_deref(), Some("opus-test"));
        assert_eq!(
            resolved.env.get("FX_TEST_KEY").map(String::as_str),
            Some("secret-value")
        );

        let chosen = SessionChoice {
            model: Some("sonnet-test".into()),
            ..SessionChoice::agent("work-claude")
        };
        let resolved = resolve_with(&pool, &chosen, SessionKind::Owner, |_| None)
            .await
            .unwrap();
        assert_eq!(
            resolved.model.as_deref(),
            Some("sonnet-test"),
            "the session's own model wins"
        );
        assert!(
            resolved.env.is_empty(),
            "no key on this computer, none handed over"
        );

        let refused = check(&pool, &SessionChoice::agent("mine"), SessionKind::Owner)
            .await
            .unwrap_err();
        assert_eq!(refused.code, HARNESS_REFUSED);
        assert!(
            refused.message.contains("mine profile"),
            "{}",
            refused.message
        );
        assert!(
            refused.message.contains("/usr/local/bin/my-agent"),
            "{}",
            refused.message
        );

        let plain = resolve(&pool, &SessionChoice::agent("codex"), SessionKind::Owner)
            .await
            .unwrap();
        assert_eq!(plain.agent, "codex");
        assert!(plain.env.is_empty());
        assert!(plain.args.is_empty());
    }

    /// The registered arguments reach the pane agent's command line, except those that would make
    /// it answer once and exit.
    #[tokio::test]
    async fn a_registered_harness_keeps_its_arguments_but_not_the_one_shot_ones() {
        let pool = crate::storage::memory().await.unwrap();
        let args = r#"["--add-dir","/srv/shared","-p","--output-format","stream-json","--verbose","--input-format=text"]"#;
        register_with(
            &pool,
            "work-claude",
            "claude_code",
            "claude",
            args,
            None,
            None,
        )
        .await;
        let resolved = resolve_with(
            &pool,
            &SessionChoice::agent("work-claude"),
            SessionKind::Owner,
            |_| None,
        )
        .await
        .unwrap();
        assert_eq!(resolved.args, ["--add-dir", "/srv/shared", "--verbose"]);
    }
}
