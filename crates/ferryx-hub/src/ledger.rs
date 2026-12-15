//! Approval ledger. An allowlisted signature is auto-allowed. Yolo auto-allows a clean
//! action and still holds a tainted one for the owner. A destructive or external signature
//! ([`crate::security::destructive_signature`]) is never stored, listed or auto-allowed: the
//! owner approves it once at a time.
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Pending,
    AutoAllowed,
    AutoDenied,
    Approved,
    Declined,
}

impl Decision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::AutoAllowed => "auto_allowed",
            Self::AutoDenied => "auto_denied",
            Self::Approved => "approved",
            Self::Declined => "declined",
        }
    }
}

pub async fn allow(pool: &SqlitePool, pattern: &str) -> Result<()> {
    if let Some(why) = crate::security::destructive_signature(pattern) {
        return Err(HubError::message(format!(
            "a destructive or external action ({why}) needs the owner's approval every time; it cannot be always allowed"
        )));
    }
    sqlx::query("INSERT OR IGNORE INTO approval_allowlist(pattern_key, created_at) VALUES(?, ?)")
        .bind(pattern)
        .bind(now_rfc3339())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn is_allowed(pool: &SqlitePool, pattern: &str) -> Result<bool> {
    if crate::security::destructive_signature(pattern).is_some() {
        return Ok(false);
    }
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM approval_allowlist WHERE pattern_key = ? AND disabled_at IS NULL",
    )
    .bind(pattern)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

pub async fn set_yolo(pool: &SqlitePool, session_key: &str, on: bool) -> Result<()> {
    sqlx::query(
        "INSERT INTO action_loop_state(session_key, yolo, updated_at) VALUES(?,?,?)
         ON CONFLICT(session_key) DO UPDATE SET yolo = excluded.yolo, updated_at = excluded.updated_at",
    )
    .bind(session_key)
    .bind(i64::from(on))
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn yolo(pool: &SqlitePool, session_key: &str) -> Result<bool> {
    let flag: Option<i64> =
        sqlx::query_scalar("SELECT yolo FROM action_loop_state WHERE session_key = ?")
            .bind(session_key)
            .fetch_optional(pool)
            .await?;
    Ok(flag == Some(1))
}

pub async fn propose(
    pool: &SqlitePool,
    origin: &str,
    session_key: &str,
    signature: &str,
    effect: &str,
    tainted: bool,
) -> Result<i64> {
    let yolo_on = yolo(pool, session_key).await?;
    let allowed = is_allowed(pool, signature).await?;
    let destructive = crate::security::destructive_signature(signature).is_some();
    let decision = if allowed || (yolo_on && !tainted && !destructive) {
        Decision::AutoAllowed
    } else {
        Decision::Pending
    };
    let id = sqlx::query(
        "INSERT INTO action_proposals(origin, session_key, signature, effect, tainted, state, created_at) VALUES(?,?,?,?,?,?,?)",
    )
    .bind(origin)
    .bind(session_key)
    .bind(signature)
    .bind(effect)
    .bind(i64::from(tainted))
    .bind(decision.as_str())
    .bind(now_rfc3339())
    .execute(pool)
    .await?
    .last_insert_rowid();
    Ok(id)
}

pub async fn resolve(
    pool: &SqlitePool,
    id: i64,
    allow: bool,
    owner_words: Option<&str>,
) -> Result<()> {
    let state = if allow {
        Decision::Approved
    } else {
        Decision::Declined
    };
    sqlx::query(
        "UPDATE action_proposals SET state = ?, owner_words = ?, decided_at = ? WHERE id = ?",
    )
    .bind(state.as_str())
    .bind(owner_words)
    .bind(now_rfc3339())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn remember(
    pool: &SqlitePool,
    signature: &str,
    scope: &str,
    decision: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO action_precedents(signature, effect, decision, scope, origin, created_at, updated_at)
         VALUES(?, ?, ?, ?, 'owner', ?, ?)
         ON CONFLICT(signature, scope) DO UPDATE SET decision = excluded.decision, updated_at = excluded.updated_at",
    )
    .bind(signature)
    .bind(signature)
    .bind(decision)
    .bind(scope)
    .bind(now_rfc3339())
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn allowlist_and_yolo_skip_the_owner_and_taint_does_not() {
        let pool = crate::storage::memory().await.unwrap();
        allow(&pool, "git status").await.unwrap();
        let allowed = propose(&pool, "loop", "s", "git status", "read", false)
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM action_proposals WHERE id = ?")
            .bind(allowed)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "auto_allowed");
        set_yolo(&pool, "s", true).await.unwrap();
        let clean = propose(&pool, "loop", "s", "cargo test", "test", false)
            .await
            .unwrap();
        let clean_state: String =
            sqlx::query_scalar("SELECT state FROM action_proposals WHERE id = ?")
                .bind(clean)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(clean_state, "auto_allowed");
        let tainted = propose(&pool, "loop", "s", "rm -rf", "delete", true)
            .await
            .unwrap();
        let tainted_state: String =
            sqlx::query_scalar("SELECT state FROM action_proposals WHERE id = ?")
                .bind(tainted)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(tainted_state, "pending");
        resolve(&pool, tainted, false, Some("no")).await.unwrap();
        remember(&pool, "rm -rf", "exact", "deny").await.unwrap();
        remember(&pool, "rm -rf", "exact", "deny").await.unwrap();
        let precedents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action_precedents")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(precedents, 1);
    }

    async fn state(pool: &SqlitePool, id: i64) -> String {
        sqlx::query_scalar("SELECT state FROM action_proposals WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn destructive_signatures_are_never_stored_listed_or_yolo_allowed() {
        let pool = crate::storage::memory().await.unwrap();
        let logout = "unknown:gh:/repo|gh auth logout --hostname github.com";
        let error = allow(&pool, logout).await.unwrap_err();
        assert!(error.to_string().contains("logout"), "{error}");
        for signature in [
            "spend:xenoci spend:/repo",
            "external_send:zele mail send:a@b.c|zele mail send --to a@b.c",
            "vcs_protected:git push:/repo|git push --force origin feature",
            "unknown:pkill:/repo|pkill -f node",
        ] {
            assert!(allow(&pool, signature).await.is_err(), "{signature}");
        }
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approval_allowlist")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 0);
        // A row stored before this rule (or imported) is ignored.
        sqlx::query("INSERT INTO approval_allowlist(pattern_key, created_at) VALUES(?, '')")
            .bind(logout)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!is_allowed(&pool, logout).await.unwrap());
        set_yolo(&pool, "s", true).await.unwrap();
        let held = propose(&pool, "loop", "s", logout, "unknown", false)
            .await
            .unwrap();
        assert_eq!(state(&pool, held).await, "pending");
        // Non-destructive approvals are unchanged.
        let push = "vcs_remote:git push:/repo";
        allow(&pool, push).await.unwrap();
        assert!(is_allowed(&pool, push).await.unwrap());
        let edit = "write_local:sed -i:/repo/a.rs";
        let clean = propose(&pool, "loop", "s", edit, "write_local", false)
            .await
            .unwrap();
        assert_eq!(state(&pool, clean).await, "auto_allowed");
    }

    #[tokio::test]
    async fn migration_disables_stored_destructive_allows() {
        let pool = crate::storage::memory().await.unwrap();
        let disabled: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('approval_allowlist') WHERE name = 'disabled_at'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(disabled, 1);
        let migration = sqlx::migrate!("./migrations")
            .iter()
            .find(|m| m.description == "disable destructive allows")
            .expect("the migration is embedded")
            .sql
            .to_string();
        sqlx::query("UPDATE approval_allowlist SET disabled_at = NULL")
            .execute(&pool)
            .await
            .unwrap();
        for key in [
            "git status",
            "vcs_remote:git push:/repo",
            "unknown:gh:/repo|gh auth logout",
            "spend:xenoci spend:/repo",
            "vcs_protected:git push:/repo|git push --force origin x",
            "external_send:imsg:+1|imsg send",
            "unknown:pkill:/repo|pkill -f node",
        ] {
            sqlx::query("INSERT INTO approval_allowlist(pattern_key, created_at) VALUES(?, '')")
                .bind(key)
                .execute(&pool)
                .await
                .unwrap();
        }
        // Re-run only the UPDATE statements of the migration against the seeded rows.
        for statement in migration.split(';').filter(|s| s.contains("UPDATE")) {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let live: Vec<String> = sqlx::query_scalar(
            "SELECT pattern_key FROM approval_allowlist WHERE disabled_at IS NULL ORDER BY pattern_key",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(live, vec!["git status", "vcs_remote:git push:/repo"]);
    }
}
