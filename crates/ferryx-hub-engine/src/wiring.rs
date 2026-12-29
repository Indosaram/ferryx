//! The one implementation of every port a hub crate declares for a crate above it.
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferryx_hub_chat::{chat, report_mutation};
use ferryx_hub_lanes::lanes::signals::SignalResult;
use ferryx_hub_ops::{cron_remediate, inbox_cards, inbox_watch, schedule};
use ferryx_hub_supervisor::chat::notice::ClickReply;
use ferryx_hub_supervisor::chat::router::Inbound;
use ferryx_hub_supervisor::supervisor::model_turn::ModelTurn;
use ferryx_hub_supervisor::supervisor::settlement::{self, ClaimClose, Verification};
use ferryx_hub_supervisor::supervisor::{
    core_model, goal_report, owner_commands, SupervisorError, SupervisorRuntime,
};
use ferryx_hub_supervisor::HubError;
use serde_json::Value;
use sqlx::SqlitePool;

/// Gives every hub crate its messengers and ports. Each process that touches the hub calls this
/// first; later calls change nothing.
pub fn install() {
    chat::adapter::register(chat::ADAPTERS);
    ferryx_hub_policy::ports::install(&Wiring);
    ferryx_hub_lanes::ports::install(&Wiring);
    ferryx_hub_supervisor::ports::install(&Wiring);
    ferryx_hub_chat::ports::install(&Wiring);
}

/// A test binary has no `main` of its own to call [`install`], so linking this crate does it.
#[cfg(any(test, feature = "test-support", feature = "test-env-isolation"))]
#[ctor::ctor]
fn install_for_tests() {
    install();
}

struct Wiring;

#[async_trait]
impl ferryx_hub_policy::ports::PolicyPorts for Wiring {
    fn configured_model(&self) -> Option<Arc<dyn ModelTurn>> {
        core_model::configured_model()
    }

    fn installed_model(&self) -> Arc<dyn ModelTurn> {
        Arc::new(core_model::InstalledModel)
    }

    async fn owner_command(&self, pool: &SqlitePool, text: &str) -> Option<String> {
        owner_commands::handle(pool, text).await
    }

    async fn reconcile_uncertain_reports(&self, pool: &SqlitePool) -> Result<(), HubError> {
        goal_report::reconcile_uncertain(pool)
            .await
            .map(|_| ())
            .map_err(|error| HubError::message(error.to_string()))
    }

    async fn drain_deferred_attachments(&self, pool: &SqlitePool) -> Result<(), HubError> {
        report_mutation::drain_deferred(pool).await
    }

    async fn reconcile_report_cards(&self, pool: &SqlitePool) -> Result<(), HubError> {
        report_mutation::reconcile_cards(pool).await
    }

    async fn held_once_jobs(
        &self,
        conn: &mut sqlx::SqliteConnection,
    ) -> Result<Vec<(String, String)>, HubError> {
        schedule::held_once_jobs(conn).await
    }
}

#[async_trait]
impl ferryx_hub_lanes::ports::LanePorts for Wiring {
    async fn complete_claim(
        &self,
        pool: &SqlitePool,
        rt: &SupervisorRuntime,
        lane: &str,
        close_at: DateTime<Utc>,
    ) -> Result<ClaimClose, HubError> {
        settlement::complete_claim(pool, rt, lane, close_at).await
    }

    async fn reject_claim(
        &self,
        pool: &SqlitePool,
        rt: &SupervisorRuntime,
        lane: &str,
        reasons: &[String],
    ) -> Result<Option<Verification>, SupervisorError> {
        settlement::reject_claim(pool, rt, lane, reasons).await
    }

    async fn report_settled(
        &self,
        pool: &SqlitePool,
        rt: &SupervisorRuntime,
        goal_id: &str,
    ) -> Result<(), SupervisorError> {
        goal_report::report_settled(pool, rt, goal_id)
            .await
            .map(|_| ())
    }

    async fn cron_event(&self, body: &str, lead: &str) -> Result<bool, HubError> {
        cron_remediate::handle_event(body, lead).await
    }

    async fn cron_lane_checks(
        &self,
        pool: &SqlitePool,
        lane: &str,
    ) -> Result<Option<Vec<SignalResult>>, HubError> {
        cron_remediate::settle_lane(pool, lane).await
    }
}

#[async_trait]
impl ferryx_hub_supervisor::ports::SupervisorPorts for Wiring {
    async fn cron_publish_hold(
        &self,
        pool: &SqlitePool,
        lane: &str,
    ) -> Result<Option<String>, HubError> {
        cron_remediate::publish_hold(pool, lane).await
    }

    async fn measure_reply_claims(
        &self,
        pool: &SqlitePool,
        session: &chat::session::SessionKey,
        reply: &str,
    ) {
        #[cfg(feature = "hub-slack")]
        chat::report_claims::measure_reply(pool, session, reply).await;
        #[cfg(not(feature = "hub-slack"))]
        let _ = (pool, session, reply);
    }
}

#[async_trait]
impl ferryx_hub_chat::ports::ChatPorts for Wiring {
    async fn note_inbound(
        &self,
        pool: &SqlitePool,
        inbound: &Inbound,
        owner_id: &str,
    ) -> Result<(), HubError> {
        inbox_watch::note_gateway(pool, inbound, owner_id).await
    }

    async fn inbox_card_click(
        &self,
        pool: &SqlitePool,
        payload: &Value,
        owner_id: &str,
    ) -> Result<Option<ClickReply>, HubError> {
        inbox_cards::approval::handle_click(pool, payload, owner_id).await
    }

    async fn schedule_health_lines(&self, pool: &SqlitePool) -> Result<Vec<String>, HubError> {
        schedule::health_lines(pool).await
    }
}
