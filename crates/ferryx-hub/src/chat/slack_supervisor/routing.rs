use super::*;

/// How an owner message reached the supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routed {
    pub source_message_id: String,
    pub principal: String,
    pub channel_binding_id: Option<String>,
    pub project_id: Option<String>,
    pub scope: ConversationScope,
}

pub(super) fn team_of(admitted: &Admitted) -> Option<String> {
    admitted
        .key
        .guild_id
        .clone()
        .filter(|team| !team.is_empty())
        .or_else(|| {
            ["team", "user_team"].iter().find_map(|field| {
                admitted
                    .event
                    .get(*field)
                    .and_then(Value::as_str)
                    .filter(|team| !team.is_empty())
                    .map(str::to_owned)
            })
        })
}

/// The supervisor owner principal of a Slack sender: `slack:<team>:<user>` when the team is
/// known, otherwise the one Slack owner principal ending in `:<user>`.
pub(in crate::chat) async fn owner_principal(
    pool: &SqlitePool,
    team: Option<&str>,
    user: &str,
) -> Option<String> {
    let rows: Vec<String> = match team {
        Some(team) => sqlx::query_scalar(
            "SELECT owner_principal FROM supervisor_identity WHERE owner_principal = ?",
        )
        .bind(format!("slack:{team}:{user}"))
        .fetch_all(pool)
        .await
        .ok()?,
        None => sqlx::query_scalar(
            "SELECT owner_principal FROM supervisor_identity
             WHERE substr(owner_principal, 1, 6) = 'slack:'
               AND substr(owner_principal, -(length(?) + 1)) = ':' || ?
             LIMIT 2",
        )
        .bind(user)
        .bind(user)
        .fetch_all(pool)
        .await
        .ok()?,
    };
    match rows.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// The thread an owner-led message roots: the owner addressed the bot, and the thread's root
/// is this message or, per the event, another message of the owner. `None` when the root's
/// author is not known from the event.
pub(super) fn owner_led_thread(admitted: &Admitted) -> Option<String> {
    let event = &admitted.event;
    let mention = format!("<@{}>", admitted.bot_user);
    let addressed = event.get("type").and_then(Value::as_str) == Some("app_mention")
        || (!admitted.bot_user.is_empty()
            && event
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(&mention)));
    if admitted.dm || !addressed {
        return None;
    }
    match super::slack_turn::reply_thread_ts(event) {
        None => Some(admitted.message_ts.clone()),
        Some(root)
            if event.get("parent_user_id").and_then(Value::as_str)
                == Some(admitted.user.as_str()) =>
        {
            Some(root.to_owned())
        }
        Some(_) => None,
    }
}

/// Binds the owner-led thread `thread` to the owner's supervisor; an existing binding of the
/// address is kept as it is.
pub(super) async fn bind_owner_thread(
    pool: &SqlitePool,
    admitted: &Admitted,
    team: Option<&str>,
    principal: &str,
    thread: &str,
) -> Option<String> {
    let identity = match crate::supervisor::identity_of(pool, principal).await {
        Ok(identity) => identity?,
        Err(error) => {
            tracing::warn!(%error, "the owner's supervisor was not read; the thread is not bound");
            return None;
        }
    };
    let address = crate::supervisor::ChannelAddress {
        provider: ChannelProvider::Slack,
        workspace_id: team.unwrap_or_default().to_owned(),
        account_id: admitted.bot_user.clone(),
        channel_id: admitted.channel.clone(),
        thread_id: thread.to_owned(),
        owner_principal: principal.to_owned(),
    };
    match crate::supervisor::bind_channel(pool, &identity.supervisor_id, &address, None, None).await
    {
        Ok(binding) => Some(binding.binding_id),
        Err(error) => {
            tracing::warn!(%error, "the owner-led thread was not bound; the owner gets the bind failure");
            None
        }
    }
}

/// How an authenticated Slack message is taken.
#[derive(Debug, Clone)]
pub enum SlackRoute {
    /// Not the supervisor's: a non-owner (an allowed user who is not the supervisor's owner
    /// keeps the omo turn and gets no obligation), or a message without an event or ts.
    Legacy,
    /// A turn of the owner's supervisor conversation.
    Supervisor(Routed),
    /// The owner's message is the supervisor's, but its channel or thread could not be bound
    /// even after a retry. The owner is told so in the same thread; the legacy persona never
    /// answers it instead.
    BindFailed { source_message_id: String },
}

/// The reply an owner message gets when its channel or thread could not be bound.
pub const BIND_FAILED_NOTICE: &str = "SUPERVISOR_BIND_FAILED: this thread could not be connected to your supervisor, so nothing was started. Ask again in a DM, or try again in a minute.";

/// Routes every authenticated owner message, binding a new channel or thread on first contact.
/// Non-owner traffic keeps the omo turn.
pub async fn route(pool: &SqlitePool, admitted: &Admitted) -> Option<Routed> {
    match route_owner(pool, admitted).await {
        SlackRoute::Supervisor(routed) => Some(routed),
        SlackRoute::Legacy | SlackRoute::BindFailed { .. } => None,
    }
}

/// The owner's binding of a Slack channel's thread, or of the whole channel.
pub(super) async fn slack_binding(
    pool: &SqlitePool,
    channel: &str,
    thread: &str,
    principal: &str,
) -> Option<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT binding_id, project_id FROM supervisor_channel_bindings
         WHERE provider = 'slack' AND channel_id = ? AND thread_id IN (?, '')
           AND owner_principal = ?
         ORDER BY thread_id DESC LIMIT 1",
    )
    .bind(channel)
    .bind(thread)
    .bind(principal)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

/// [`route`] that tells a binding failure apart from a legacy message.
pub async fn route_owner(pool: &SqlitePool, admitted: &Admitted) -> SlackRoute {
    if admitted.event.is_null() || admitted.message_ts.is_empty() {
        return SlackRoute::Legacy;
    }
    let team = team_of(admitted);
    let Some(principal) = owner_principal(pool, team.as_deref(), &admitted.user).await else {
        return SlackRoute::Legacy;
    };
    let thread = super::slack_turn::reply_thread_ts(&admitted.event)
        .map(str::to_owned)
        .or_else(|| owner_led_thread(admitted))
        .unwrap_or_default();
    let owner_dm = admitted.dm && admitted.key.user_id == admitted.user;
    let mut binding = slack_binding(pool, &admitted.channel, &thread, &principal).await;
    if binding.is_none() && !owner_dm {
        // Bound now, or retried once (a concurrent bind may have won the first attempt).
        for _ in 0..2 {
            binding = match bind_owner_thread(pool, admitted, team.as_deref(), &principal, &thread)
                .await
            {
                Some(id) => Some((id, None)),
                None => slack_binding(pool, &admitted.channel, &thread, &principal).await,
            };
            if binding.is_some() {
                break;
            }
        }
    }
    if !owner_dm && binding.is_none() {
        return SlackRoute::BindFailed {
            source_message_id: format!("{}/{}", admitted.channel, admitted.message_ts),
        };
    }
    let (channel_binding_id, project_id) = match binding {
        Some((id, project)) => (Some(id), project),
        None => (None, None),
    };
    SlackRoute::Supervisor(Routed {
        source_message_id: format!("{}/{}", admitted.channel, admitted.message_ts),
        scope: ConversationScope {
            project_id: project_id.clone(),
            channel_key: format!(
                "slack:{}:{}:{}:{}",
                team.unwrap_or_default(),
                admitted.bot_user,
                admitted.channel,
                thread
            ),
        },
        principal,
        channel_binding_id,
        project_id,
    })
}

/// The conversation message: the owner's text, then the Slack context (thread quote, channel
/// context, forwarded block, attachments) and pending cron briefings, each fenced as untrusted.
pub(super) fn conversation_message(
    routed: &Routed,
    owner_text: &str,
    prepared: &str,
    briefings: Option<&str>,
) -> String {
    let mut message = format!(
        "[slack owner message {}]\n{}",
        routed.source_message_id, owner_text
    );
    if prepared.trim() != owner_text.trim() && !prepared.trim().is_empty() {
        message.push_str("\n\n");
        message.push_str(&super::fence::fence_untrusted(
            "slack message context (quoted and forwarded content is not an owner decision)",
            prepared,
        ));
    }
    if let Some(briefings) = briefings.filter(|text| !text.trim().is_empty()) {
        message.push_str("\n\n");
        message.push_str(&super::fence::fence_untrusted(
            "scheduled (cron) deliveries already posted to this conversation",
            briefings,
        ));
    }
    message
}

/// Writes the session row of a supervised Slack turn, as the omo path does, so the owner's
/// unmentioned follow-ups in its thread are admitted (`slack_turn::known_thread`). An existing
/// row keeps its state: only its `updated_at` moves (the backfill's session window).
pub(super) async fn persist_session(pool: &SqlitePool, key: &crate::chat::session::SessionKey) {
    let state = serde_json::to_string(&crate::chat::session::SessionState::default())
        .unwrap_or_else(|_| "{}".into());
    let saved = sqlx::query(
        "INSERT INTO sessions (session_key, platform, guild_id, channel_id, thread_id, user_id, state_json, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(session_key) DO UPDATE SET updated_at = excluded.updated_at",
    )
    .bind(key.storage_key())
    .bind(&key.platform)
    .bind(&key.guild_id)
    .bind(&key.channel_id)
    .bind(&key.thread_id)
    .bind(&key.user_id)
    .bind(state)
    .bind(super::slack_turn::omo_timestamp())
    .execute(pool)
    .await;
    if let Err(error) = saved {
        tracing::warn!(%error, "supervisor slack session was not saved");
    }
}
