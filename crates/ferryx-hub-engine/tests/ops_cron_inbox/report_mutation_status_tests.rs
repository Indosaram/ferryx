use ferryx_hub_engine::report_mutation::*;
use ferryx_hub_engine::storage::WriteTx;
use ferryx_hub_engine::{HubError, Result};
use serde_json::{json, Value};
use sqlx::SqlitePool;

async fn parent(pool: &SqlitePool) -> Request {
    let report = ferryx_hub_engine::report_gate::Report::new(
        "parent",
        "producer",
        "card:1",
        ferryx_hub_engine::report_gate::Salience::Decision,
        "승인해 주세요.",
    );
    let id = ferryx_hub_engine::report_gate::queue(pool, "owner", &report, false)
        .await
        .unwrap()
        .1
        .unwrap();
    sqlx::query("UPDATE chat_outbox SET delivered_at='receipt',posted_channel='C1',posted_ts='1.0' WHERE id=?")
        .bind(id).execute(pool).await.unwrap();
    Request {
        outbox_id: id,
        mutation_id: "attachment:1".into(),
        change: Change::Attachment {
            path: std::env::temp_dir()
                .join(format!(
                    "missing-report-attachment-{}",
                    uuid::Uuid::new_v4()
                ))
                .to_string_lossy()
                .into_owned(),
            name: "preview.png".into(),
            title: "Preview".into(),
        },
    }
}

#[tokio::test]
async fn claimed_mutation_is_not_replayed_and_identity_cannot_change() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let mut request = parent(&pool).await;
    sqlx::query("INSERT INTO report_mutations(outbox_id,mutation_id,request_json,status) VALUES(?,?,?,'claimed')")
        .bind(request.outbox_id).bind(&request.mutation_id).bind(serde_json::to_string(&request).unwrap())
        .execute(&pool).await.unwrap();
    assert_eq!(perform(&pool, &request).await.unwrap(), "uncertain");
    let status = ferryx_hub_engine::control::report_status_reply(&pool, request.outbox_id).await;
    assert_eq!(
        status["mutations"],
        json!([{"mutation_id":"attachment:1","delivery":"uncertain"}])
    );
    request.change = Change::RestoreActions;
    assert!(perform(&pool, &request).await.is_err());
    sqlx::query("UPDATE chat_outbox SET blocks_json='[]' WHERE id=?")
        .bind(request.outbox_id)
        .execute(&pool)
        .await
        .unwrap();
    request.mutation_id = "restore:2".into();
    // The attachment's call ended without an outcome: it is final and no longer holds the
    // parent, so a later edit proceeds (here its transport is not configured, so it asks again).
    assert_eq!(perform(&pool, &request).await.unwrap(), "recovering");
    assert_eq!(reply(&pool, &request).await["blocked_by"], "restore:2");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM report_mutations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
}

async fn claim_as(
    pool: &SqlitePool,
    request: &Request,
    token: &str,
    owner: &str,
    pid: i64,
    until: &str,
) {
    sqlx::query("INSERT INTO report_mutations(outbox_id,mutation_id,request_json,status,owner_token,owner_instance,owner_pid,claim_until) VALUES(?,?,?,'claimed',?,?,?,?)")
        .bind(request.outbox_id).bind(&request.mutation_id).bind(serde_json::to_string(request).unwrap())
        .bind(token).bind(owner).bind(pid).bind(until).execute(pool).await.unwrap();
}

#[tokio::test]
async fn in_flight_attachment_is_pending_until_its_call_ends_then_uncertain() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let mut request = parent(&pool).await;
    sqlx::query("INSERT INTO report_mutations(outbox_id,mutation_id,request_json,status) VALUES(?,?,?,'claimed')")
        .bind(request.outbox_id).bind(&request.mutation_id).bind(serde_json::to_string(&request).unwrap())
        .execute(&pool).await.unwrap();
    sqlx::query("DELETE FROM report_mutations")
        .execute(&pool)
        .await
        .unwrap();
    // The upload is still running in this process: the producer must ask again, not give up.
    let flight = Flight::new();
    let (token, owner, pid, until) = flight.lease();
    claim_as(&pool, &request, &token, owner, pid, &until).await;
    let own = reply(&pool, &request).await;
    assert_eq!(
        (own["delivery"].as_str(), own["progress"].as_str()),
        (Some("pending"), Some("in_flight"))
    );
    let receipt = ferryx_hub_engine::control::report_status_reply(&pool, request.outbox_id).await;
    assert_eq!(
        receipt["mutations"],
        json!([{"mutation_id":"attachment:1","delivery":"pending","progress":"in_flight","stalled":false}])
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM report_mutations WHERE mutation_id='attachment:1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "claimed");
    let attachment = request.clone();
    sqlx::query("UPDATE chat_outbox SET blocks_json='[]' WHERE id=?")
        .bind(request.outbox_id)
        .execute(&pool)
        .await
        .unwrap();
    request.mutation_id = "restore:2".into();
    request.change = Change::RestoreActions;
    let sibling = reply(&pool, &request).await;
    assert_eq!(
        (sibling["delivery"].as_str(), sibling["blocked_by"].as_str()),
        (Some("pending"), Some("restore:2"))
    );
    assert_eq!(sibling["progress"], "recovering");
    // The call ended without an outcome (restart): the completion is final and unknown.
    drop(flight);
    assert_eq!(perform(&pool, &attachment).await.unwrap(), "uncertain");
    assert_eq!(perform(&pool, &attachment).await.unwrap(), "uncertain");
    let status: String =
        sqlx::query_scalar("SELECT status FROM report_mutations WHERE mutation_id='attachment:1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "uncertain");
    // A non-idempotent attachment is never replayed; once final it no longer holds the parent.
    assert_eq!(reply(&pool, &request).await["blocked_by"], "restore:2");
    assert_eq!(perform(&pool, &attachment).await.unwrap(), "uncertain");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM report_mutations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
}
