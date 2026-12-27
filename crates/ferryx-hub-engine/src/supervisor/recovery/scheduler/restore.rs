//! Reads the persisted rows of an earlier run once (M1): fault generations move past every
//! stored incident key, so a new incident never reuses (and overwrites) an old row; incident
//! rows left live by the crash are closed once their sessions were seen again, and so are the rows
//! of legacy goal lanes an earlier version deferred, since nothing retries those any more.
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
            let sessions = row
                .evidence
                .iter()
                .filter(|evidence| evidence.kind == "session")
                .filter_map(|evidence| SessionRef::parse(&evidence.id).ok());
            if row.live {
                let waiting = sessions.collect();
                st.interrupted.push(Interrupted { row, waiting });
            } else {
                for r in sessions {
                    let at = st.settled.entry(r).or_insert(row.updated_at_ms);
                    *at = (*at).max(row.updated_at_ms);
                }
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

    /// Whether the fault `session` shows at first sight was left standing by an earlier run: that
    /// run was still on it, or it happened to the pane of an open lane while no hub looked.
    pub(super) async fn left_standing(&self, st: &State, session: &FleetSession) -> bool {
        let r = &session.session_ref;
        if st.interrupted.iter().any(|i| i.waiting.contains(r)) {
            return true;
        }
        let Some(at) = session.fault_at_ms else {
            return false;
        };
        st.settled.get(r).is_none_or(|settled| at > *settled) && self.deps.pause.overseen(r).await
    }

    /// Closes the rows of an earlier run whose sessions were all seen again or are gone. Until
    /// then a row stays live for the others, so that a second restart does not lose them.
    pub(super) async fn close_interrupted(
        &self,
        st: &mut State,
        obs: &HashMap<SessionRef, tick::Obs>,
        now: i64,
        grace_ms: i64,
    ) {
        for mut left in std::mem::take(&mut st.interrupted) {
            let waiting: HashSet<SessionRef> = left
                .waiting
                .iter()
                .filter(|r| !obs.contains_key(*r) && !st.gone(r, now, grace_ms))
                .cloned()
                .collect();
            if !waiting.is_empty() && waiting.len() == left.waiting.len() {
                st.interrupted.push(left);
                continue;
            }
            let mut row = left.row.clone();
            row.updated_at_ms = now;
            if waiting.is_empty() {
                row.live = false;
                row.kind = ActionKind::Finished;
                row.summary = format!(
                    "{} (interrupted by a restart; recovery starts over if the fault is still \
                     there)",
                    row.summary
                );
            } else {
                row.evidence
                    .retain(|e| waiting.iter().any(|r| r.as_str() == e.id));
            }
            let closed = waiting.is_empty();
            match self.deps.log.upsert_incident(row).await {
                Ok(_) if closed => {}
                Ok(_) => {
                    left.waiting = waiting;
                    st.interrupted.push(left);
                }
                Err(error) => {
                    tracing::warn!(%error, "an interrupted recovery row was not updated");
                    st.interrupted.push(left);
                }
            }
        }
    }
}
