//! Reads the persisted rows of an earlier run once (M1): fault generations move past every
//! stored incident key, so a new incident never reuses (and overwrites) an old row; incident
//! rows left live by the crash are closed once their sessions were seen again (a pane without a
//! typed report is first resumed, or brought to the owner), and so are the rows of legacy goal
//! lanes an earlier version deferred, since nothing retries those any more.
use super::*;

impl State {
    /// Whether a live row of an earlier run still names `r`.
    pub(super) fn left_waiting(&self, r: &SessionRef) -> bool {
        self.interrupted.iter().any(|i| i.waiting.contains(r))
    }
}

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
        if st.left_waiting(r) {
            return true;
        }
        let Some(at) = session.fault_at_ms else {
            return false;
        };
        st.settled.get(r).is_none_or(|settled| at > *settled) && self.deps.pause.overseen(r).await
    }

    /// Follows `panes`, the [`Carried`] ones of this pass, and returns those that are done with:
    /// - one that works, or whose failure is over since its resume, needs nothing;
    /// - an idle one whose transcript ends in a limit or an outage is resumed once, at the reset
    ///   or after the usual wait, and not before a whole confirmation window;
    /// - one that asks something is left to its owner, who sees the question;
    /// - of any other the owner is told once, when it stayed unclear for a confirmation window.
    pub(super) async fn resume_carried(
        &self,
        st: &mut State,
        panes: Vec<FleetSession>,
        rules: &[StandingRule],
        now: i64,
    ) -> HashSet<SessionRef> {
        let confirm = confirm_ms(rules);
        for (r, pane) in &mut st.carried {
            if !panes.iter().any(|s| s.session_ref == *r) {
                pane.unclear_since = None;
            }
        }
        let mut settled = HashSet::new();
        for session in panes {
            let r = session.session_ref.clone();
            // Told already; only its old row could not be written yet.
            if st.refused.contains_key(&r) {
                settled.insert(r);
                continue;
            }
            if self.deps.pause.session_paused(&r).await {
                continue;
            }
            let o = tick::Obs {
                session,
                seq: 0,
                kind: HealthKind::Healthy,
                progress: false,
                last_activity_ms: now,
            };
            let mut pane = st.carried.remove(&r).unwrap_or_else(|| {
                let scope = format!("carried:{r}");
                let generation = st.gens.get(&scope).copied().unwrap_or(0);
                let key = format!("{CARD_PREFIX}{scope}:g{generation}");
                Carried {
                    inc: tick::new_incident(key, scope, Fault::Quota, &o, now, now),
                    due_ms: None,
                    sent: false,
                    unclear_since: None,
                }
            });
            let asks = o.session.pending_prompt.is_some() || o.session.state == "blocked";
            let works = o.session.state == "working" || o.session.screen_working == Some(true);
            let idle = !asks && !works && o.session.state == "idle";
            let fault = o
                .session
                .fault_id
                .clone()
                .filter(|_| idle && tick::typed_fault(&o.session));
            if !asks && works || idle && pane.sent && fault.is_none() {
                settled.insert(r.clone());
                st.carried.insert(r, pane);
                continue;
            }
            let resumable = !pane.sent && resume_for(&o.session.agent).is_ok();
            if let Some(id) = fault.filter(|_| resumable) {
                pane.unclear_since = None;
                let due = *pane.due_ms.get_or_insert_with(|| {
                    let at = match &o.session.health {
                        Some(HealthKind::Quota { reset_at_ms }) => {
                            reset_at_ms.unwrap_or(now + quota_ms(rules))
                        }
                        _ => now + backoff_ms(rules, 0),
                    };
                    at.max(now + confirm)
                });
                if now >= due {
                    // The failure this resume answers is no news once the agent reports again.
                    st.seen_fault.insert(r.clone(), id);
                    let mut none = false;
                    if self.resume(st, &o, rules, false, &mut none, now).await {
                        st.sent.remove(&r);
                        pane.sent = true;
                        let summary = format!("Resumed {} after a restart", pane.inc.title);
                        self.row(&mut pane.inc, ActionKind::Resumed, summary, false, now)
                            .await;
                    } else {
                        pane.inc.attempts += 1;
                        let wait = backoff_ms(rules, pane.inc.attempts as usize);
                        pane.due_ms = Some(now + wait);
                    }
                }
                if pane.inc.attempts < quota_attempts(rules) {
                    st.carried.insert(r, pane);
                    continue;
                }
            } else if now - *pane.unclear_since.get_or_insert(now) < confirm {
                st.carried.insert(r, pane);
                continue;
            }
            settled.insert(r.clone());
            if asks {
                st.carried.insert(r, pane);
                continue;
            }
            let title = pane.inc.title.clone();
            self.escalate(
                &mut pane.inc,
                format!("{title} was waiting for its provider and may need you to continue it."),
                ["Open the session", "Leave it"],
                [Choice::Leave, Choice::Leave],
                "Ferryx restarted during the wait and could not resume the session by itself"
                    .to_owned(),
                now,
            );
            let summary = format!("Could not resume {title} after a restart; asked the owner");
            self.row(&mut pane.inc, ActionKind::Escalated, summary, false, now)
                .await;
            st.refused.insert(r, pane.inc);
        }
        settled
    }

    /// Closes the rows of an earlier run whose sessions were all seen again, are `settled` (see
    /// [`Self::resume_carried`]) or are gone. Until then a row stays live for the others, so that a
    /// second restart does not lose them.
    pub(super) async fn close_interrupted(
        &self,
        st: &mut State,
        obs: &HashMap<SessionRef, tick::Obs>,
        settled: &HashSet<SessionRef>,
        now: i64,
        grace_ms: i64,
    ) {
        for mut left in std::mem::take(&mut st.interrupted) {
            let waiting: HashSet<SessionRef> = left
                .waiting
                .iter()
                .filter(|r| {
                    !obs.contains_key(*r) && !settled.contains(*r) && !st.gone(r, now, grace_ms)
                })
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
                row.summary = format!("{} (interrupted by a restart)", row.summary);
            } else {
                row.evidence
                    .retain(|e| waiting.iter().any(|r| r.as_str() == e.id));
                // The panel shows the row at this pane: never at one that is done with.
                if !row.session_ref.as_ref().is_some_and(|r| waiting.contains(r)) {
                    row.session_ref = waiting
                        .iter()
                        .min_by(|a, b| a.as_str().cmp(b.as_str()))
                        .cloned();
                }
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
        let interrupted = &st.interrupted;
        st.carried
            .retain(|r, _| interrupted.iter().any(|i| i.waiting.contains(r)));
    }
}
