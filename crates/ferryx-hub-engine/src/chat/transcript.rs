//! The per-session transcript in `messages`, as omo-gateway's multiplexer kept it: every user
//! message and assistant reply of a Slack or dashboard session, in order. The dashboard's
//! session view and websocket read it.
use crate::storage::WriteTx;
use sqlx::{SqliteConnection, SqlitePool};

use crate::error::Result;
use crate::storage::now_rfc3339;

/// Appends one message with the next global sequence number. Returns its id. An assistant
/// message is what the hub sent out, so it is stored masked ([`crate::outbound_redact::redact`]).
pub async fn record(
    pool: &SqlitePool,
    session_key: &str,
    role: &str,
    content: &str,
) -> Result<String> {
    let mut tx = pool.begin_write().await?;
    let id = record_in(&mut tx, session_key, role, content).await?;
    tx.commit().await?;
    Ok(id)
}

/// [`record`] in the caller's write transaction.
pub(crate) async fn record_in(
    conn: &mut SqliteConnection,
    session_key: &str,
    role: &str,
    content: &str,
) -> Result<String> {
    let content = if role == "assistant" {
        crate::outbound_redact::redact(content)
    } else {
        content.to_owned()
    };
    let id = uuid::Uuid::new_v4().to_string();
    insert(conn, &id, session_key, role, &content).await?;
    Ok(id)
}

/// Appends the owner's message `source_message_id` once, however often its request runs again:
/// a turn that ended before it stored the message leaves that to the next one.
pub async fn record_owner_message(
    pool: &SqlitePool,
    session_key: &str,
    adapter: &str,
    source_message_id: &str,
    content: &str,
) -> Result<()> {
    let id = format!("owner-message:{adapter}:{source_message_id}");
    let mut tx = pool.begin_write().await?;
    insert(&mut tx, &id, session_key, "user", content).await?;
    tx.commit().await?;
    Ok(())
}

/// Appends a message unless `id` is stored already.
async fn insert(
    conn: &mut SqliteConnection,
    id: &str,
    session_key: &str,
    role: &str,
    content: &str,
) -> Result<()> {
    let sequence: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(sequence), 0) + 1 FROM messages")
        .fetch_one(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO messages (id, session_key, role, content, sequence, created_at) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(id)
    .bind(session_key)
    .bind(role)
    .bind(content)
    .bind(sequence)
    .bind(now_rfc3339())
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn messages_are_kept_in_order() {
        let pool = crate::storage::memory().await.unwrap();
        record(&pool, "k", "user", "hi").await.unwrap();
        record(&pool, "k", "assistant", "hello").await.unwrap();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT role, content FROM messages WHERE session_key = 'k' ORDER BY sequence",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                ("user".into(), "hi".into()),
                ("assistant".into(), "hello".into())
            ]
        );
    }
}
