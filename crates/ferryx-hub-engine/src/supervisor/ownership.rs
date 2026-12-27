//! Ownership of supervisor-owned agent sessions: the owner's per-goal pause.
//!
//! Silence of an owned session (launched by the supervisor, or handed over by the owner) is
//! watched by one system only: lane oversight ([`crate::lanes::oversight`]). It measures quiet
//! from new evidence, never from a pane's state changes or screen, reminds an idle worker at 10
//! and 20 quiet minutes (at most two reminders), sends the lead one stall alert at 40, applies
//! the stuck rule and the ceilings, and is silenced by exhausted quota. A handed-over goal's lane
//! is moved to `working` when it is admitted, so it is overseen like a dispatched one.
//!
//! What remains here is the owner's per-goal pause key ([`PAUSE_KEY_PREFIX`]), which lane
//! oversight reads before reminding or alerting, and the legacy keys of the retired nudge
//! loop, which a release still clears.

/// The legacy `hub_meta` key of the retired ownership nudge (unix seconds). Cleared on release.
pub const NUDGE_KEY_PREFIX: &str = "supervisor_owned_nudge:";
/// The `hub_meta` key whose presence pauses an owned goal ("잠깐 멈춰").
pub const PAUSE_KEY_PREFIX: &str = "supervisor_owned_pause:";
/// The legacy `hub_meta` key of the retired ownership stall escalation. Cleared on release.
pub const STALL_KEY_PREFIX: &str = "supervisor_owned_stall:";

/// Whether `text` is safe to type into an agent session.
///
/// Backticks and `$(` would be interpreted by the terminal/shell, so we refuse them.
pub fn safe_to_send(text: &str) -> bool {
    !text.contains('`') && !text.contains("$(")
}

/// Pauses (`true`) or resumes (`false`) one owned goal, by writing [`PAUSE_KEY_PREFIX`].
///
/// Lane oversight reads the key on every pass: a paused goal's lane is never reminded or
/// alerted, and resuming restores it with the quiet clock it had.
pub async fn set_paused(
    pool: &sqlx::SqlitePool,
    goal_id: &str,
    paused: bool,
) -> Result<(), sqlx::Error> {
    let key = format!("{PAUSE_KEY_PREFIX}{goal_id}");
    if paused {
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, '1')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .execute(pool)
        .await?;
    } else {
        sqlx::query("DELETE FROM hub_meta WHERE key = ?")
            .bind(key)
            .execute(pool)
            .await?;
    }
    super::super::lanes::oversight::poke();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_text_is_refused() {
        assert!(safe_to_send("Please report progress."));
        assert!(!safe_to_send("run `rm -rf`"));
        assert!(!safe_to_send("echo $(whoami)"));
    }

    #[tokio::test]
    async fn the_pause_key_is_written_and_cleared() {
        let pool = crate::storage::memory().await.unwrap();
        let read = || async {
            sqlx::query_scalar::<_, String>("SELECT value FROM hub_meta WHERE key = ?")
                .bind(format!("{PAUSE_KEY_PREFIX}g-1"))
                .fetch_optional(&pool)
                .await
                .unwrap()
        };
        set_paused(&pool, "g-1", true).await.unwrap();
        assert_eq!(read().await.as_deref(), Some("1"));
        set_paused(&pool, "g-1", false).await.unwrap();
        assert_eq!(read().await, None);
    }
}
