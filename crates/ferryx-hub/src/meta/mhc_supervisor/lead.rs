use super::*;

/// Work the hub must keep the lead awake for. The lead engine may sleep only when none of it
/// exists: an open lane, an open owner question or a waking message nobody consumed yet. A
/// dialog or approval the engine is waiting on is part of the turn that asked for it, so the
/// turn in flight ([`Awake`]) already covers it.
#[async_trait]
pub trait LeadActivity: Send + Sync {
    /// Why the lead must stay awake, or `None` when nothing is outstanding. An unreadable state
    /// is an error: the lead never sleeps on a state the hub could not read.
    async fn outstanding(&self) -> Result<Option<&'static str>, HubError>;
}

impl SqliteLeadActivity {
    pub fn new(pool: sqlx::SqlitePool) -> Self {
        Self { pool }
    }

    pub(super) async fn exists(&self, query: &str) -> Result<bool, HubError> {
        let found: i64 = sqlx::query_scalar(query).fetch_one(&self.pool).await?;
        Ok(found != 0)
    }
}

#[async_trait]
impl LeadActivity for SqliteLeadActivity {
    async fn outstanding(&self) -> Result<Option<&'static str>, HubError> {
        if self
            .exists(
                "SELECT EXISTS(SELECT 1 FROM lanes WHERE status NOT IN ('verified_done','closed','failed'))",
            )
            .await?
        {
            return Ok(Some("open lane"));
        }
        if self
            .exists("SELECT EXISTS(SELECT 1 FROM supervisor_questions WHERE status = 'open')")
            .await?
        {
            return Ok(Some("open owner question"));
        }
        // An approval the owner has not answered yet: the lead is waiting on the owner, not idle.
        // Scoped to the owner-facing origins, so a stale legacy proposal (a loop or github row no
        // lead ever sees) can never hold the engine awake forever.
        if self
            .exists(
                "SELECT EXISTS(SELECT 1 FROM action_proposals
                 WHERE state = 'pending'
                   AND origin IN ('inbox','engine_approval','tool_approval'))",
            )
            .await?
        {
            return Ok(Some("pending approval"));
        }
        if self
            .exists(
                "SELECT EXISTS(SELECT 1 FROM supervisor_pending_wakes WHERE consumed_at IS NULL)",
            )
            .await?
        {
            return Ok(Some("pending waking message"));
        }
        if self
            .exists("SELECT EXISTS(SELECT 1 FROM supervisor_wake_turns WHERE state = 'pending')")
            .await?
        {
            return Ok(Some("pending waking message"));
        }
        Ok(None)
    }
}

impl Awake {
    pub(super) fn enter(inner: Arc<Inner>) -> Self {
        inner.in_flight.fetch_add(1, Ordering::SeqCst);
        inner.note_activity();
        Self { inner }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.inner.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.inner.note_activity();
    }
}

/// How one engine's watch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeadWatch {
    /// The hub ended it after an idle stretch; its sessions are kept.
    Slept,
    /// Its transport ended on its own, or the runtime stopped.
    Ended,
}
