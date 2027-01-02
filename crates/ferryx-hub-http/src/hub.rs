//! One always-on hub. The daemon opens it after it is ready. Unit tests that build a
//! daemon server do not open it.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use sqlx::SqlitePool;

use crate::agent_control::AgentControl;
use crate::chat::session::SessionKey;
use crate::config::HubConfig;
use crate::error::Result;
use crate::import::import_once;
use crate::sessions::summary::{Summarizer, SummaryConfig};
use crate::sessions::watch::ObserveOutcome;
use crate::sessions::watch::{owner_actionable, owner_post, NotifyPolicy, Observation, Watcher};

pub struct Hub {
    pub pool: SqlitePool,
    pub control: Arc<dyn AgentControl>,
    pub watcher: Arc<Watcher>,
    pub config: HubConfig,
    /// Latest observation per target, re-read when a held notice comes due.
    latest: std::sync::Mutex<HashMap<String, Observation>>,
    /// Earliest armed wake per target. One timer per target, never a poll.
    wakes: std::sync::Mutex<HashMap<String, DateTime<Utc>>>,
    /// Opt-in rolling summaries, run on a session's streaming-to-idle edge (default OFF).
    summaries: Arc<Summarizer>,
    #[cfg(test)]
    timer_applied: tokio::sync::Notify,
    #[cfg(test)]
    timer_retired: tokio::sync::Notify,
}

impl Hub {
    pub async fn open(mut config: HubConfig, control: Arc<dyn AgentControl>) -> Result<Arc<Self>> {
        let path = config
            .database_path
            .clone()
            .unwrap_or_else(|| database_path_for(&crate::hub_env::active_bot()));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A checkpoint import staged `hub.sqlite.incoming`: swap it in, with this machine's own
        // rows, before the pool exists.
        let pool =
            crate::checkpoint_import::open_with_staged_swap(&path, Utc::now().timestamp()).await?;
        // Engines a crashed or killed previous hub left running are terminated in the background.
        crate::engine_children::start(&pool).await;
        // Admission stays closed until this generation has looked at every open lane.
        let startup = crate::lanes::reconcile::install_startup_latch();
        // T7: recompute the last two UTC days of supervisor measurements before anything is
        // served, so the health surfaces have a row on a fresh install and a restart after
        // midnight closes yesterday. Best-effort by design; see `supervisor::measurements`.
        for day in crate::supervisor::measurements::rollup_days(Utc::now()) {
            crate::supervisor::measurements::rollup_on_start(&pool, &day).await;
        }
        crate::lanes::actions::migrate_legacy_file_only_lanes(&pool).await?;
        let stopper = crate::lanes::settle_stop::AgentControlStopper(Arc::clone(&control));
        if config.import_invoked {
            if let Some(source) = &config.import_from {
                import_once(&pool, source).await?;
            }
        }
        for adapter in crate::chat::adapter::adapters() {
            adapter.settle_home(&mut config, &pool).await?;
        }
        // Finish recorded closes, report lost lanes once, and leave every worktree in place.
        // A failure keeps admission closed; the dispatcher retries before its first drain.
        let probe = crate::lanes::reconcile::AgentControlProbe(Arc::clone(&control));
        let reconciled = match crate::lanes::reconcile::reconcile_open_lanes(
            &pool,
            &crate::supervisor::SupervisorRuntime::current(),
            &probe,
            Some(&stopper),
        )
        .await
        {
            Ok(report) => {
                tracing::info!(
                    resumed = report.resumed,
                    reattached = report.reattached,
                    lost = report.lost,
                    failed = report.failed,
                    parked = report.parked,
                    left = report.left,
                    "open lanes were reconciled at startup"
                );
                true
            }
            Err(error) => {
                tracing::error!(
                    %error,
                    "startup lane reconciliation failed; new work stays blocked until a later pass succeeds"
                );
                false
            }
        };
        match crate::lanes::reconcile::build_lead_recovery_summary(&pool).await {
            Ok(summary) => {
                if let Err(error) =
                    crate::lanes::reconcile::persist_lead_recovery_summary(&pool, &summary).await
                {
                    tracing::warn!(%error, "the lead recovery summary was not persisted");
                }
            }
            Err(error) => tracing::warn!(%error, "the lead recovery summary was not built"),
        }
        if reconciled {
            startup.mark_ready();
        }
        let mut policy = NotifyPolicy::from_env();
        policy.mode = crate::sessions::watch::effective_notify_mode(&pool).await?;
        Ok(Self::with_policy(pool, control, config, policy))
    }

    pub fn with_policy(
        pool: SqlitePool,
        control: Arc<dyn AgentControl>,
        config: HubConfig,
        policy: NotifyPolicy,
    ) -> Arc<Self> {
        let watcher = Arc::new(Watcher::new(pool.clone(), policy));
        let summaries = Arc::new(Summarizer::production(Arc::clone(&control)));
        Arc::new(Self {
            pool,
            control,
            watcher,
            config,
            latest: std::sync::Mutex::new(HashMap::new()),
            wakes: std::sync::Mutex::new(HashMap::new()),
            summaries,
            #[cfg(test)]
            timer_applied: tokio::sync::Notify::new(),
            #[cfg(test)]
            timer_retired: tokio::sync::Notify::new(),
        })
    }

    /// The platform owner traffic goes to: the configured one, else the first of the adapter
    /// table.
    fn home_platform(&self) -> String {
        self.config
            .home_platform
            .as_deref()
            .unwrap_or_else(|| crate::chat::adapter::default_home().id())
            .to_owned()
    }

    /// The owner's id on the home platform. Discord DMs address the user id as the channel,
    /// exactly as Slack DMs address the user id, so both platforms post the same way; a
    /// Telegram private chat's id is the user's id, so Telegram does too.
    fn owner_id(&self) -> String {
        self.configured_owner_id().unwrap_or_else(|| "owner".into())
    }

    /// The variable that sets the home platform's owner id, when none is set: without one
    /// owner notices have no DM. `None` when the owner is configured.
    pub fn missing_owner_variable(&self) -> Option<&'static str> {
        if self.configured_owner_id().is_some() {
            return None;
        }
        Some(self.home_adapter().owner_variable())
    }

    fn home_adapter(&self) -> &'static dyn crate::chat::adapter::ChannelAdapter {
        crate::chat::adapter::adapter_for(&self.home_platform())
            .unwrap_or_else(crate::chat::adapter::default_home)
    }

    fn configured_owner_id(&self) -> Option<String> {
        self.config.owner_on(self.home_adapter().id())
    }

    /// Where anything that needs the owner to act goes: approval cards, questions, auto-answer
    /// escalations, cron needs-you, credential and security alerts. Always the owner DM on the
    /// home platform (the owner id as the channel).
    pub fn owner_session(&self) -> SessionKey {
        let owner = self.owner_id();
        SessionKey::new(
            self.home_platform(),
            None::<String>,
            owner.clone(),
            None::<String>,
            owner,
        )
    }

    /// Whether `session` is the owner's own DM, the one messenger place an approval is answered
    /// in. Without a configured owner, or when the configured id names a shared channel, there is
    /// none: the approval is answered in the app, and the messenger only points there.
    fn owner_dm(&self, session: &SessionKey) -> bool {
        self.configured_owner_id()
            .is_some_and(|owner| owner == session.channel_id && session.thread_id.is_none())
            && !crate::chat::adapter::adapter_for(&session.platform)
                .is_some_and(|adapter| adapter.is_shared(&session.channel_id))
    }

    /// Where informational notices go (failures, results, auto-recovered cron jobs): the home
    /// channel of the home platform, or the owner DM when it has none, so nothing is lost.
    pub fn home_session(&self) -> SessionKey {
        let owner = self.owner_id();
        let platform = self.home_platform();
        // A platform without a home channel sends everything to the owner DM.
        let configured = self.home_adapter().home_channel(&self.config);
        let channel = configured
            .filter(|channel| !channel.trim().is_empty())
            .unwrap_or_else(|| owner.clone());
        SessionKey::new(platform, None::<String>, channel, None::<String>, owner)
    }

    /// Apply one observer event. A notice that is not yet due arms a timer for its release
    /// time; when it fires, the latest observation of that target is applied again, so a
    /// question that is still on screen is sent and one that went away is not.
    pub async fn ingest(self: &Arc<Self>, observation: &Observation) -> Result<ObserveOutcome> {
        let previous = self
            .latest
            .lock()
            .expect("hub latest lock")
            .insert(observation.target.clone(), observation.clone());
        if previous.is_some_and(|previous| previous.streaming) && !observation.streaming {
            self.summarize_on_idle(observation);
        }
        let outcome = match self.apply(observation, Utc::now()).await {
            Ok(outcome) => outcome,
            Err(error) => {
                self.arm(
                    observation.target.clone(),
                    Utc::now() + chrono::Duration::seconds(30),
                );
                return Err(error);
            }
        };
        if let Some(at) = outcome.next_wake {
            self.arm(observation.target.clone(), at);
        }
        Ok(outcome)
    }

    /// A turn stopped: run one opt-in summary pass off the ingest path. With summaries OFF (the
    /// default) the spawned task only reads the switch and returns; every other gate lives in
    /// [`Summarizer::on_idle`].
    fn summarize_on_idle(self: &Arc<Self>, observation: &Observation) {
        let hub = Arc::clone(self);
        let session_id = observation.session_id.clone();
        let message_count = observation.message_count;
        crate::running_bot::spawn(async move {
            // The switch is read fresh from the hub env file, so it is read off the runtime.
            let config =
                match crate::running_bot::spawn_blocking(|| SummaryConfig::from_env(None)).await {
                    Ok(config) => config,
                    Err(error) => {
                        tracing::warn!(%error, "session summary settings were not read");
                        return;
                    }
                };
            if !config.enabled {
                return;
            }
            // Only an enabled pass asks mhc for its default model.
            let config = SummaryConfig {
                model: crate::model_policy::default_model().await,
                ..config
            };
            let now_ms = Utc::now().timestamp_millis();
            match hub
                .summaries
                .on_idle(&hub.pool, &config, &session_id, message_count, now_ms)
                .await
            {
                Ok(outcome) => tracing::debug!(?outcome, "session summary pass finished"),
                Err(error) => tracing::warn!(%error, "session summary pass failed"),
            }
        });
    }

    async fn apply(&self, observation: &Observation, now: DateTime<Utc>) -> Result<ObserveOutcome> {
        let outcome = self.watcher.on_observation(observation, now).await?;
        for notice in &outcome.due {
            if owner_post(self.watcher.mode(), &notice.kind) {
                let session = if owner_actionable(&notice.kind) {
                    self.owner_session()
                } else {
                    self.home_session()
                };
                self.post_notice(&session, notice).await?;
            }
            if matches!(notice.kind.as_str(), "completion" | "failure") {
                self.reply_to_origin(observation, &notice.text).await?;
            }
            if self.watcher.deliver(notice, now).await? {
                let level = if matches!(
                    notice.kind.as_str(),
                    "failure" | "error" | "crash" | "failed" | "remediation"
                ) {
                    "error"
                } else {
                    "info"
                };
                if let Err(error) = crate::http::record_log(&self.pool, level, &notice.text).await {
                    tracing::warn!(%error, key = %notice.dedupe_key, "notice was not written to the activity log");
                }
            }
        }
        Ok(outcome)
    }

    async fn post_notice(
        &self,
        session: &SessionKey,
        notice: &crate::sessions::watch::Notice,
    ) -> Result<()> {
        use crate::storage::WriteTx;
        let report = notice_report(notice);
        let mut text = format!("{}\n{}", report.body, notice.text);
        let mut tx = self.pool.begin_write().await?;
        // An approval is answered only in the owner's DM or the app: anywhere else the notice
        // only points there, with no buttons, no numbered options and nothing a reply could answer.
        let pointer = notice.approval.is_some() && !self.owner_dm(session);
        if pointer {
            text = format!(
                "{}\n{}",
                report.body,
                crate::chat::notice::answer_in_app_or_dm()
            );
        }
        // The messenger's answer buttons (stored where the blocks go), or, without buttons, the
        // options numbered in the notice text.
        let adapter = crate::chat::adapter::adapter_for(&session.platform);
        let mut blocks = None;
        if let (Some(adapter), Some(card), false) = (adapter, notice.approval.as_ref(), pointer) {
            text = adapter.notice_text(&text, card);
            blocks = adapter.buttons(&text, card);
            if blocks.is_some() {
                adapter.remember_buttons(&mut tx, card).await?;
            }
        }
        let (_, id) = match blocks.as_ref().and_then(serde_json::Value::as_array) {
            Some(blocks) => {
                crate::report_gate::queue_card_in(
                    &mut tx,
                    &session.storage_key(),
                    &report,
                    false,
                    &text,
                    blocks,
                )
                .await?
            }
            None => {
                crate::report_gate::queue_delivery_in(
                    &mut tx,
                    &session.storage_key(),
                    &report,
                    false,
                    &text,
                    None,
                )
                .await?
            }
        };
        if let (Some(id), true) = (id, owner_actionable(&notice.kind) && !pointer) {
            // The notice's own message is where the owner answers it: record which pane the
            // reply belongs to in this same transaction, so a reply can never outrun the row.
            crate::report_feedback::bind_notice(&mut tx, &session.platform, &report, id, notice)
                .await?;
        }
        tx.commit().await?;
        if let Some(id) = id {
            crate::owner_alert::post_queued(&self.pool, id, &session.storage_key(), &text).await?;
        }
        Ok(())
    }

    /// Final result of a task the owner started from Slack or Discord, in that thread.
    /// Actionable mode does this instead of posting the home-channel turn-complete.
    async fn reply_to_origin(&self, observation: &Observation, notice_text: &str) -> Result<()> {
        use crate::storage::WriteTx;
        // The origin thread gets the pane's answer, never its agent scaffolding.
        let answer = crate::outbound_redact::strip_scaffolding(&observation.last_assistant);
        let text = if answer.trim().is_empty() {
            notice_text
        } else {
            answer.as_str()
        };
        let posted: Result<()> = async {
            let mut tx = self.pool.begin_write().await?;
            let key = format!("chat_origin:{}", observation.session_id);
            let origin: Option<String> =
                sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
                    .bind(&key)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(origin) = origin else {
                return Ok(());
            };
            let report = crate::report_gate::Report::new(
                uuid::Uuid::new_v4().to_string(),
                "session-result",
                format!("session-result:{}:{origin}", observation.target),
                crate::report_gate::Salience::Result,
                text,
            )
            .with_state(&format!(
                "{}:{}",
                observation.message_count, observation.failed
            ));
            let (_, id) =
                crate::report_gate::queue_delivery_in(&mut tx, &origin, &report, false, text, None)
                    .await?;
            sqlx::query("DELETE FROM hub_meta WHERE key = ?")
                .bind(key)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            if let Some(id) = id {
                crate::owner_alert::post_queued(&self.pool, id, &origin, text).await?;
            }
            Ok(())
        }
        .await;
        posted
    }

    fn arm(self: &Arc<Self>, target: String, at: DateTime<Utc>) {
        {
            let mut wakes = self.wakes.lock().expect("hub wakes lock");
            if wakes.get(&target).is_some_and(|armed| *armed <= at) {
                return;
            }
            wakes.insert(target.clone(), at);
        }
        let hub = Arc::clone(self);
        crate::running_bot::spawn(async move {
            let mut at = at;
            loop {
                let wait = (at - Utc::now()).to_std().unwrap_or_default();
                tokio::time::sleep(wait).await;
                {
                    let mut wakes = hub.wakes.lock().expect("hub wakes lock");
                    match wakes.get(&target) {
                        // An earlier timer replaced this one; that timer owns the target now.
                        Some(armed) if *armed < at => return,
                        _ => {
                            wakes.remove(&target);
                        }
                    }
                }
                let latest = hub
                    .latest
                    .lock()
                    .expect("hub latest lock")
                    .get(&target)
                    .cloned();
                let Some(observation) = latest else { return };
                let next = match hub.apply(&observation, Utc::now()).await {
                    Ok(outcome) => {
                        #[cfg(test)]
                        hub.timer_applied.notify_one();
                        outcome.next_wake
                    }
                    Err(error) => {
                        // A parked, swapped or handed-over hub closed this pool for good and a
                        // later open runs on its own pool and timers: this one is retired.
                        if hub.pool.is_closed() {
                            tracing::debug!(%target, "held notice timer retired: its hub database is closed");
                            #[cfg(test)]
                            hub.timer_retired.notify_one();
                            return;
                        }
                        tracing::warn!(%error, %target, "held notice was not applied");
                        Some(Utc::now() + chrono::Duration::seconds(30))
                    }
                };
                let Some(next) = next else { return };
                {
                    let mut wakes = hub.wakes.lock().expect("hub wakes lock");
                    if wakes.get(&target).is_some_and(|armed| *armed <= next) {
                        return;
                    }
                    wakes.insert(target.clone(), next);
                }
                at = next;
            }
        });
    }
}

/// A watcher notice keeps its external prompt as a quote, separate from bot narration.
pub use crate::report_gate::notice_report;

/// Database path for bot `id`: `default` keeps [`default_database_path`] (honoring
/// `FERRYX_HUB_DB`); every other bot uses `<home>/.ferryx/hubs/<id>/hub.sqlite` (D5).
pub use crate::runtime_signals::{database_path_for, default_database_path};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::RecordingControl;
    use crate::sessions::watch::NotifyMode;

    fn hub(pool: SqlitePool, notify_after: std::time::Duration) -> Arc<Hub> {
        hub_with(pool, notify_after, HubConfig::default())
    }

    fn hub_with(
        pool: SqlitePool,
        notify_after: std::time::Duration,
        config: HubConfig,
    ) -> Arc<Hub> {
        hub_mode(pool, notify_after, config, NotifyMode::Actionable)
    }

    fn hub_mode(
        pool: SqlitePool,
        notify_after: std::time::Duration,
        config: HubConfig,
        mode: NotifyMode,
    ) -> Arc<Hub> {
        let control: Arc<dyn AgentControl> = Arc::new(RecordingControl::default());
        Arc::new(Hub {
            pool: pool.clone(),
            summaries: Arc::new(Summarizer::production(Arc::clone(&control))),
            control,
            watcher: Arc::new(Watcher::new(
                pool,
                NotifyPolicy {
                    notify_after,
                    quiet_hours: None,
                    mode,
                },
            )),
            config,
            latest: std::sync::Mutex::new(HashMap::new()),
            wakes: std::sync::Mutex::new(HashMap::new()),
            timer_applied: tokio::sync::Notify::new(),
            timer_retired: tokio::sync::Notify::new(),
        })
    }

    fn blocked(question: Option<&str>) -> Observation {
        Observation {
            target: "local:pane".into(),
            machine: "local".into(),
            session_id: "pane".into(),
            name: "pane".into(),
            message_count: 7,
            streaming: false,
            blocking_question: question.is_none(),
            question: question.map(str::to_owned),
            last_assistant: String::new(),
            watched: true,
            machine_failed: false,
            failed: false,
            approval: None,
        }
    }

    fn turn(streaming: bool, failed: bool) -> Observation {
        Observation {
            target: "local:pane".into(),
            machine: "local".into(),
            session_id: "pane".into(),
            name: "pane".into(),
            message_count: 3,
            streaming,
            blocking_question: false,
            question: None,
            last_assistant: "패치 적용을 완료했습니다.".into(),
            watched: true,
            machine_failed: false,
            failed,
            approval: None,
        }
    }

    fn home_config() -> HubConfig {
        HubConfig {
            messengers: crate::config::messenger_settings([
                ("ownerSlackId", "UOWNER"),
                ("slackHomeChannel", "CHOME"),
            ]),
            ..HubConfig::default()
        }
    }

    async fn notices(pool: &SqlitePool) -> Vec<(String, String)> {
        sqlx::query_as("SELECT dedupe_key, kind FROM session_watch_notices ORDER BY dedupe_key")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_missing_owner_variable_follows_the_home_platform() {
        let pool = crate::storage::memory().await.unwrap();
        let missing = |config: HubConfig| {
            hub_with(pool.clone(), std::time::Duration::ZERO, config).missing_owner_variable()
        };
        assert_eq!(
            missing(HubConfig::default()),
            Some("FERRYX_HUB_SLACK_OWNER")
        );
        assert_eq!(missing(home_config()), None);
        for (platform, variable) in [
            ("discord", "FERRYX_HUB_DISCORD_OWNER"),
            ("telegram", "FERRYX_HUB_TELEGRAM_OWNER"),
        ] {
            let config = HubConfig {
                home_platform: Some(platform.into()),
                // A Slack owner does not stand in for the home platform's.
                messengers: crate::config::messenger_settings([("ownerSlackId", "UOWNER")]),
                ..HubConfig::default()
            };
            assert_eq!(missing(config), Some(variable), "{platform}");
        }
    }

    #[tokio::test]
    async fn actionable_notices_use_the_owner_dm_and_the_rest_the_home_channel() {
        let pool = crate::storage::memory().await.unwrap();
        let dm = hub_with(
            pool.clone(),
            std::time::Duration::ZERO,
            HubConfig {
                messengers: crate::config::messenger_settings([("ownerSlackId", "UOWNER")]),
                ..HubConfig::default()
            },
        );
        let owner = dm.owner_session();
        assert_eq!(owner.channel_id, "UOWNER");
        assert_eq!(owner.user_id, "UOWNER");
        let fallback = dm.home_session();
        assert_eq!(
            fallback.channel_id, "UOWNER",
            "no home channel: FYI falls back to the DM"
        );
        let home = hub_with(
            pool,
            std::time::Duration::ZERO,
            HubConfig {
                messengers: crate::config::messenger_settings([
                    ("ownerSlackId", "UOWNER"),
                    ("slackHomeChannel", " #C0C9XG5FP8W , COTHER "),
                ]),
                ..HubConfig::default()
            },
        );
        let session = home.home_session();
        assert_eq!(session.channel_id, "C0C9XG5FP8W");
        assert_eq!(session.user_id, "UOWNER");
        assert_eq!(home.owner_session().channel_id, "UOWNER");
    }

    /// A Discord hub addresses its owner by Discord user id, and an unset home channel falls
    /// back to that DM instead of the Slack one, so a Discord owner is never sent to Slack.
    #[tokio::test]
    async fn a_discord_hub_addresses_its_owner_on_discord() {
        let pool = crate::storage::memory().await.unwrap();
        let hub = hub_with(
            pool,
            std::time::Duration::ZERO,
            HubConfig {
                messengers: crate::config::messenger_settings([
                    ("ownerSlackId", "UOWNER"),
                    ("ownerDiscordId", "D123"),
                ]),
                home_platform: Some("discord".into()),
                ..HubConfig::default()
            },
        );
        let owner = hub.owner_session();
        assert_eq!(owner.platform, "discord");
        assert_eq!(owner.channel_id, "D123");
        let home = hub.home_session();
        assert_eq!(home.platform, "discord");
        assert_eq!(home.channel_id, "D123", "no Discord home channel: the DM");
        let channel = hub_with(
            crate::storage::memory().await.unwrap(),
            std::time::Duration::ZERO,
            HubConfig {
                messengers: crate::config::messenger_settings([
                    ("ownerDiscordId", "D123"),
                    ("discordHomeChannel", "C456"),
                ]),
                home_platform: Some("discord".into()),
                ..HubConfig::default()
            },
        );
        assert_eq!(channel.home_session().channel_id, "C456");
        assert_eq!(channel.owner_session().channel_id, "D123");
    }

    /// A Telegram hub addresses its owner by Telegram user id, which is the private chat's id,
    /// and has no home channel; an approval card queues its inline keyboard for that chat.
    #[tokio::test]
    async fn a_telegram_hub_addresses_its_owner_in_the_private_chat_with_buttons() {
        let pool = crate::storage::memory().await.unwrap();
        let hub = hub_with(
            pool.clone(),
            std::time::Duration::ZERO,
            HubConfig {
                messengers: crate::config::messenger_settings([
                    ("ownerSlackId", "UOWNER"),
                    ("ownerTelegramId", "4242"),
                ]),
                home_platform: Some("telegram".into()),
                ..HubConfig::default()
            },
        );
        let owner = hub.owner_session();
        assert_eq!(
            (owner.platform.as_str(), owner.channel_id.as_str()),
            ("telegram", "4242")
        );
        let home = hub.home_session();
        assert_eq!(
            (home.platform.as_str(), home.channel_id.as_str()),
            ("telegram", "4242")
        );
        let mut observation = blocked(Some("Proceed?"));
        observation.approval = Some(crate::sessions::watch::ApprovalCard {
            session_id: "pane".into(),
            prompt_id: "prompt-7".into(),
            screen_revision: "rev-1".into(),
            options: vec!["Yes".into(), "No".into()],
        });
        hub.ingest(&observation).await.unwrap();
        let outbox = crate::chat::reply::pending(&pool).await.unwrap();
        assert_eq!(outbox.len(), 1, "{outbox:?}");
        let (platform, blocks): (String, String) =
            sqlx::query_as("SELECT platform, blocks_json FROM chat_outbox WHERE id = ?")
                .bind(outbox[0].0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(platform, "telegram");
        let rows: serde_json::Value = serde_json::from_str(&blocks).unwrap();
        assert_eq!(
            rows[0][0]["callback_data"],
            crate::chat::telegram::callback_data("prompt-7", "rev-1", 0).unwrap()
        );
        assert_eq!(rows[1][0]["text"], "No");
        let remembered: String = sqlx::query_scalar(
            "SELECT value FROM hub_meta WHERE key = 'telegram_approval:prompt-7'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            remembered.contains("\"pane\"") && remembered.contains("\"rev-1\""),
            "{remembered}"
        );
    }

    #[tokio::test]
    async fn a_question_is_queued_for_the_owner_dm_and_not_the_home_channel() {
        let pool = crate::storage::memory().await.unwrap();
        let hub = hub_with(
            pool.clone(),
            std::time::Duration::ZERO,
            HubConfig {
                messengers: crate::config::messenger_settings([
                    ("ownerSlackId", "UOWNER"),
                    ("slackHomeChannel", "CHOME"),
                ]),
                ..HubConfig::default()
            },
        );
        hub.ingest(&blocked(Some("Proceed?"))).await.unwrap();
        let queued: Vec<(String,)> =
            sqlx::query_as("SELECT session_key FROM chat_outbox ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(queued.len(), 1);
        let session = SessionKey::from_storage_key(&queued[0].0).unwrap();
        assert_eq!(session.channel_id, "UOWNER");
    }

    #[tokio::test]
    async fn an_owner_rule_mutes_a_watcher_question_before_queueing() {
        let pool = crate::storage::memory().await.unwrap();
        let scope = crate::report_rules::scope_from_alert(
            "session-watch",
            None,
            None,
            Some("session-watch:local:pane:question"),
        );
        crate::report_rules::record(
            &pool,
            &scope,
            crate::report_rules::Effect::Mute,
            "owner-feedback",
            None,
        )
        .await
        .unwrap();
        let hub = hub_with(pool.clone(), std::time::Duration::ZERO, home_config());
        hub.ingest(&blocked(Some("Proceed?"))).await.unwrap();
        assert!(crate::chat::reply::pending(&pool).await.unwrap().is_empty());
        let decision: String = sqlx::query_scalar(
            "SELECT decision FROM report_suppressions WHERE source = 'session-watch'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(decision, "muted");
    }

    #[tokio::test]
    async fn a_held_notice_is_sent_by_its_timer_without_another_observation() {
        let pool = crate::storage::memory().await.unwrap();
        let hub = hub(pool.clone(), std::time::Duration::from_millis(200));
        let applied = hub.timer_applied.notified();
        let outcome = hub.ingest(&blocked(Some("Proceed?"))).await.unwrap();
        assert!(outcome.due.is_empty(), "not due before the delay");
        assert!(outcome.next_wake.is_some());
        assert!(notices(&pool).await.is_empty());

        tokio::time::timeout(std::time::Duration::from_secs(5), applied)
            .await
            .unwrap();
        let sent = notices(&pool).await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].1, "question");
        let outbox = crate::chat::reply::pending(&pool).await.unwrap();
        assert_eq!(outbox.len(), 1, "the owner notice is queued for chat");
        assert!(outbox[0].2.contains("Proceed?"));
    }

    /// A hub whose database was closed under it (parked, swapped for a staged one, handed over)
    /// must not keep a held-notice timer retrying the closed pool every 30 s forever.
    #[tokio::test]
    async fn a_held_notice_timer_retires_once_its_database_is_closed() {
        let pool = crate::storage::memory().await.unwrap();
        let hub = hub(pool.clone(), std::time::Duration::from_millis(200));
        let retired = hub.timer_retired.notified();
        let outcome = hub.ingest(&blocked(Some("Proceed?"))).await.unwrap();
        assert!(
            outcome.next_wake.is_some(),
            "the notice is held behind a timer"
        );
        pool.close().await;

        tokio::time::timeout(std::time::Duration::from_secs(5), retired)
            .await
            .expect("the timer retires instead of re-arming on a closed pool");
        assert!(hub.wakes.lock().unwrap().is_empty(), "nothing stays armed");
    }

    #[tokio::test]
    async fn one_prompt_with_a_card_is_a_single_notice() {
        let pool = crate::storage::memory().await.unwrap();
        let hub = hub_with(pool.clone(), std::time::Duration::ZERO, home_config());
        let mut observation = blocked(Some("Proceed?"));
        observation.approval = Some(crate::sessions::watch::ApprovalCard {
            session_id: "pane".into(),
            prompt_id: "same-prompt".into(),
            screen_revision: "rev-1".into(),
            options: vec!["Yes".into(), "No".into()],
        });
        hub.ingest(&observation).await.unwrap();
        let outbox = crate::chat::reply::pending(&pool).await.unwrap();
        assert_eq!(outbox.len(), 1, "the card is the only notice: {outbox:?}");
        assert!(outbox[0].2.contains("Proceed?"));
        let blocks: String = sqlx::query_scalar("SELECT blocks_json FROM chat_outbox WHERE id = ?")
            .bind(outbox[0].0)
            .fetch_one(&pool)
            .await
            .unwrap();
        let blocks: serde_json::Value = serde_json::from_str(&blocks).unwrap();
        assert_eq!(
            blocks[1]["elements"][0]["value"],
            "ferryx:approval:pane:same-prompt:rev-1:0:once"
        );
        let reports: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM report_delivery_parts WHERE outbox_id = ?")
                .bind(outbox[0].0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reports, 1);
        assert!(
            !outbox[0].2.contains("needs the owner"),
            "the plain escalation line is not also queued: {}",
            outbox[0].2
        );
    }

    /// An approval is answered only in the owner's DM or the app. With no owner DM (none
    /// configured, or an owner id that names a shared channel) the messenger gets a pointer: no
    /// buttons, no options and no binding a reply could answer, while the approval stays open.
    #[tokio::test]
    async fn an_approval_with_no_owner_dm_is_only_pointed_to() {
        for config in [
            HubConfig::default(),
            HubConfig {
                messengers: crate::config::messenger_settings([("ownerSlackId", "C0SHARED")]),
                ..HubConfig::default()
            },
        ] {
            let pool = crate::storage::memory().await.unwrap();
            let hub = hub_with(pool.clone(), std::time::Duration::ZERO, config);
            let mut observation = blocked(Some("Delete the release branch?"));
            observation.approval = Some(crate::sessions::watch::ApprovalCard {
                session_id: "pane".into(),
                prompt_id: "prompt-1".into(),
                screen_revision: "rev-1".into(),
                options: vec!["Yes".into(), "No".into()],
            });
            hub.ingest(&observation).await.unwrap();
            let outbox = crate::chat::reply::pending(&pool).await.unwrap();
            assert_eq!(outbox.len(), 1, "{outbox:?}");
            assert!(!outbox[0].2.contains("Delete the release branch?"));
            let blocks: Option<String> =
                sqlx::query_scalar("SELECT blocks_json FROM chat_outbox WHERE id = ?")
                    .bind(outbox[0].0)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(blocks, None, "no buttons outside the owner's DM");
            let bindings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM watch_notice_bindings")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(bindings, 0, "a reply to the pointer answers nothing");
        }
    }

    #[tokio::test]
    async fn a_question_that_went_away_is_not_sent_when_the_timer_fires() {
        let pool = crate::storage::memory().await.unwrap();
        let hub = hub(pool.clone(), std::time::Duration::from_millis(200));
        let applied = hub.timer_applied.notified();
        hub.ingest(&blocked(Some("Proceed?"))).await.unwrap();
        let mut answered = blocked(None);
        answered.blocking_question = false;
        hub.ingest(&answered).await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(5), applied)
            .await
            .unwrap();
        assert!(notices(&pool).await.is_empty());
    }

    async fn finish_turn(hub: &Arc<Hub>, failed: bool) {
        hub.ingest(&turn(true, false)).await.unwrap();
        hub.ingest(&turn(false, failed)).await.unwrap();
    }

    #[tokio::test]
    async fn a_turn_complete_is_logged_and_not_posted() {
        let pool = crate::storage::memory().await.unwrap();
        let hub = hub_with(pool.clone(), std::time::Duration::ZERO, home_config());
        finish_turn(&hub, false).await;
        let outbox: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(outbox, 0);
        let logged: String = sqlx::query_scalar("SELECT message FROM hub_log")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            logged.contains(crate::sessions::watch::TURN_ENDED_PREFIX),
            "{logged}"
        );
        assert!(
            !logged.contains('✅'),
            "a turn end is not verified done: {logged}"
        );
        assert!(logged.contains("패치 적용을 완료했습니다."), "{logged}");
        let stored = notices(&pool).await;
        assert_eq!(stored.len(), 1, "{stored:?}");
        assert_eq!(stored[0].1, "completion");
    }

    #[tokio::test]
    async fn a_failed_turn_and_a_crashed_worker_are_posted() {
        let pool = crate::storage::memory().await.unwrap();
        let hub = hub_with(pool.clone(), std::time::Duration::ZERO, home_config());
        finish_turn(&hub, true).await;
        let mut crashed = turn(false, false);
        crashed.target = "local:worker".into();
        crashed.session_id = "worker".into();
        crashed.machine_failed = true;
        hub.ingest(&crashed).await.unwrap();
        let outbox = crate::chat::reply::pending(&pool).await.unwrap();
        assert_eq!(outbox.len(), 2, "{outbox:?}");
        assert!(outbox.iter().any(|row| row.2.contains("turn failed")));
        assert!(outbox
            .iter()
            .any(|row| row.2.contains("worker unavailable")));
        for row in &outbox {
            let session = SessionKey::from_storage_key(&row.1).unwrap();
            assert_eq!(session.channel_id, "CHOME");
        }
    }

    #[tokio::test]
    async fn an_origin_survives_a_failed_result_enqueue() {
        let pool = crate::storage::memory().await.unwrap();
        let origin = SessionKey::new(
            "slack",
            None::<String>,
            "CORIGIN",
            Some("123.456"),
            "UOWNER",
        );
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('chat_origin:pane', ?)")
            .bind(origin.storage_key())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER refuse_result BEFORE INSERT ON chat_outbox BEGIN SELECT RAISE(ABORT, 'disk failure'); END")
            .execute(&pool).await.unwrap();
        let hub = hub_with(pool.clone(), std::time::Duration::ZERO, home_config());
        hub.ingest(&turn(true, false)).await.unwrap();
        assert!(hub.ingest(&turn(false, false)).await.is_err());
        assert!(hub.wakes.lock().unwrap().contains_key("local:pane"));
        assert!(notices(&pool).await.is_empty());
        let kept: String =
            sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = 'chat_origin:pane'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kept, origin.storage_key());
        let topics: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM report_topics")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(topics, 0);
        sqlx::query("DROP TRIGGER refuse_result")
            .execute(&pool)
            .await
            .unwrap();
        let applied = hub.timer_applied.notified();
        hub.arm("local:pane".into(), Utc::now());
        tokio::time::timeout(std::time::Duration::from_secs(5), applied)
            .await
            .unwrap();
        let queued = crate::chat::reply::pending(&pool).await.unwrap();
        assert_eq!(
            queued
                .iter()
                .filter(|(_, key, _)| *key == origin.storage_key())
                .count(),
            1
        );
        assert_eq!(notices(&pool).await.len(), 1);
        hub.ingest(&turn(false, false)).await.unwrap();
        assert_eq!(
            crate::chat::reply::pending(&pool).await.unwrap().len(),
            queued.len()
        );
    }

    #[tokio::test]
    async fn an_explicit_request_result_is_replied_to_its_origin() {
        let pool = crate::storage::memory().await.unwrap();
        let origin = SessionKey::new(
            "slack",
            None::<String>,
            "CORIGIN",
            Some("123.456".to_owned()),
            "UOWNER",
        );
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('chat_origin:pane', ?)")
            .bind(origin.storage_key())
            .execute(&pool)
            .await
            .unwrap();
        let hub = hub_with(pool.clone(), std::time::Duration::ZERO, home_config());
        finish_turn(&hub, false).await;
        let queued: Vec<(String, String)> =
            sqlx::query_as("SELECT session_key, text FROM chat_outbox ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(queued.len(), 1, "{queued:?}");
        let session = SessionKey::from_storage_key(&queued[0].0).unwrap();
        assert_eq!(session.channel_id, "CORIGIN");
        assert_eq!(session.thread_id.as_deref(), Some("123.456"));
        assert_eq!(queued[0].1, "패치 적용을 완료했습니다.");
        let left: Option<String> =
            sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = 'chat_origin:pane'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert!(left.is_none(), "the origin is consumed by the result");
    }

    #[tokio::test]
    async fn all_mode_posts_the_turn_complete_and_the_origin_result() {
        let pool = crate::storage::memory().await.unwrap();
        let origin = SessionKey::new("slack", None::<String>, "CORIGIN", None::<String>, "UOWNER");
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('chat_origin:pane', ?)")
            .bind(origin.storage_key())
            .execute(&pool)
            .await
            .unwrap();
        let hub = hub_mode(
            pool.clone(),
            std::time::Duration::ZERO,
            home_config(),
            NotifyMode::All,
        );
        finish_turn(&hub, false).await;
        let queued: Vec<(String, String)> =
            sqlx::query_as("SELECT session_key, text FROM chat_outbox ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(queued.len(), 2, "{queued:?}");
        let home = SessionKey::from_storage_key(&queued[0].0).unwrap();
        assert_eq!(home.channel_id, "CHOME");
        assert!(queued[0]
            .1
            .contains(crate::sessions::watch::TURN_ENDED_PREFIX));
        assert!(!queued[0].1.contains('✅'));
        let back = SessionKey::from_storage_key(&queued[1].0).unwrap();
        assert_eq!(back.channel_id, "CORIGIN");
        assert_eq!(queued[1].1, "패치 적용을 완료했습니다.");
    }

    /// Regression guard for the 10-23 turn-complete flood: with no home channel the home
    /// session falls back to the owner DM, and a watched turn end still never lands there. Only
    /// the result of a task the owner started from that DM does, without the handoff template.
    #[tokio::test]
    async fn a_watched_completion_reaches_the_owner_dm_only_as_its_origin_result() {
        let pool = crate::storage::memory().await.unwrap();
        let config = HubConfig {
            messengers: crate::config::messenger_settings([("ownerSlackId", "UOWNER")]),
            ..HubConfig::default()
        };
        let hub = hub_with(pool.clone(), std::time::Duration::ZERO, config);
        assert_eq!(hub.home_session().channel_id, "UOWNER");
        finish_turn(&hub, false).await;
        assert!(crate::chat::reply::pending(&pool).await.unwrap().is_empty());

        let origin = hub.owner_session();
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('chat_origin:pane', ?)")
            .bind(origin.storage_key())
            .execute(&pool)
            .await
            .unwrap();
        let mut start = turn(true, false);
        start.message_count = 5;
        let mut end = turn(false, false);
        end.message_count = 5;
        end.last_assistant =
            "Ask: 사진 저장 - wanted: 저장.\nFor you: 사진 3장 보냈어요.\nNow: 없음.\nNext: 없음."
                .into();
        hub.ingest(&start).await.unwrap();
        hub.ingest(&end).await.unwrap();
        let queued: Vec<(String, String)> =
            sqlx::query_as("SELECT session_key, text FROM chat_outbox ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(queued.len(), 1, "{queued:?}");
        let session = SessionKey::from_storage_key(&queued[0].0).unwrap();
        assert_eq!(
            (session.channel_id.as_str(), session.thread_id.as_deref()),
            ("UOWNER", None)
        );
        assert_eq!(queued[0].1, "사진 3장 보냈어요.");
    }

    #[test]
    fn notice_bodies_are_in_the_owner_language() {
        let notice = |kind: &str| crate::sessions::watch::Notice {
            dedupe_key: format!("k-{kind}"),
            target: "local:pane".into(),
            kind: kind.into(),
            text: "pane text".into(),
            approval: None,
        };
        assert_eq!(
            notice_report(&notice("question")).body,
            "진행을 위해 확인이 필요합니다."
        );
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            assert_eq!(
                notice_report(&notice("question")).body,
                "Your confirmation is needed to continue."
            );
            for kind in ["failure", "completion", "working"] {
                let body = notice_report(&notice(kind)).body;
                assert!(
                    !body.chars().any(crate::locale::is_hangul),
                    "{kind}: {body}"
                );
            }
        });
    }
}
