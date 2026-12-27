use axum::{extract::State, http::StatusCode, routing::post, Json, Router};

pub use ferryx_remote_core::account_grants::{
    submission_signing_input, verify_grant_signature, GrantSubmission, GRANT_SUBMISSION_DOMAIN,
};

#[derive(Clone)]
pub struct GrantGate {
    pub account_public_key: Option<String>,
    pub delivery: crate::relay_server::RelayState,
}

impl GrantGate {
    pub async fn accept(
        &self,
        submission: GrantSubmission,
    ) -> Result<Json<serde_json::Value>, StatusCode> {
        verify_grant_signature(&self.account_public_key, &submission)?;
        let delivered = self
            .delivery
            .deliver_grant_offer(
                &submission.machine_id,
                submission.envelope,
                Some(submission.signature),
            )
            .await?;
        Ok(Json(serde_json::json!({
            "accepted": true,
            "delivered": delivered,
        })))
    }
}

pub fn grant_gate_router(gate: GrantGate) -> Router {
    Router::new()
        .route("/api/v1/attach/grant", post(accept_grant))
        .with_state(gate)
}

async fn accept_grant(
    State(gate): State<GrantGate>,
    Json(submission): Json<GrantSubmission>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    gate.accept(submission).await
}
