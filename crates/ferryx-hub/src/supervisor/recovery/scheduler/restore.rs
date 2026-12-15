//! Reads the persisted rows of an earlier run once (M1): fault generations move past every
//! stored incident key, so a new incident never reuses (and overwrites) an old row; incident
//! rows left live by the crash are closed, and so are the rows of legacy goal lanes an earlier
//! version deferred, since nothing retries those any more.
use super::*;

impl RecoveryScheduler {
    /// `false` when the rows could not be read: the pass is skipped and retried next time, so
    /// no incident is opened with a key that may already exist.
    pub(super) async fn restore(&self, st: &mut State, now: i64) -> bool {
        if st.restored {
            return true;
        }
        let rows = match self.deps.log.list_today(0).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "recovery rows were not read; no recovery pass yet");
                return false;
            }
        };
        let mut interrupted = Vec::new();
        let mut retired = Vec::new();
        for row in rows {
            if row
                .incident_key
                .starts_with(super::super::GOAL_QUOTA_PREFIX)
            {
                if row.live {
                    retired.push(row);
                }
                continue;
            }
            let Some(rest) = row.incident_key.strip_prefix(CARD_PREFIX) else {
                continue;
            };
            let Some((scope, generation)) = rest.rsplit_once(":g") else {
                continue;
            };
            let Ok(generation) = generation.parse::<u32>() else {
                continue;
            };
            let slot = st.gens.entry(scope.to_owned()).or_insert(0);
            *slot = (*slot).max(generation.saturating_add(1));
            if row.live {
                interrupted.push(row);
            }
        }
        for mut row in interrupted {
            row.live = false;
            row.kind = ActionKind::Finished;
            row.summary = format!(
                "{} (interrupted by a restart; recovery starts over if the fault is still there)",
                row.summary
            );
            row.updated_at_ms = now;
            if let Err(error) = self.deps.log.upsert_incident(row).await {
                tracing::warn!(%error, "an interrupted recovery row was not closed");
            }
        }
        for mut row in retired {
            row.live = false;
            row.kind = ActionKind::Finished;
            row.summary = format!(
                "{} (not retried: the legacy goal loop is gone; adopt the lane to continue it)",
                row.summary
            );
            row.updated_at_ms = now;
            if let Err(error) = self.deps.log.upsert_incident(row).await {
                tracing::warn!(%error, "a legacy goal recovery row was not closed");
            }
        }
        st.restored = true;
        true
    }
}
