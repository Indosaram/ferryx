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

    /// The conversation `r` waited in when an earlier run ended, if that is known.
    fn waited_in(&self, r: &SessionRef) -> Option<&str> {
        self.interrupted
            .iter()
            .filter(|i| i.waiting.contains(r))
            .find_map(|i| i.conversation(r))
    }

    /// Whether `session` shows another conversation than the one an earlier run waited with there.
    pub(super) fn moved_on(&self, session: &FleetSession) -> bool {
        self.waited_in(&session.session_ref)
            .zip(session.conversation_id.as_deref())
            .is_some_and(|(waited, now)| waited != now)
    }

    /// Whether an open incident of this run still has `r`.
    pub(super) fn followed(&self, r: &SessionRef) -> bool {
        self.incidents.iter().any(|i| i.waits_for(r))
    }

    /// The fault of the open incident that has `r` and asked the owner about it.
    fn asked(&self, r: &SessionRef) -> Option<Fault> {
        self.incidents
            .iter()
            .find(|i| i.escalated.is_some() && i.waits_for(r))
            .map(|i| i.fault)
    }

    /// When an earlier run sent `r` a resume it did not live to judge.
    fn resumed_before(&self, r: &SessionRef) -> Option<i64> {
        self.interrupted
            .iter()
            .find(|i| i.waiting.contains(r) && i.resumed(r))
            .map(|i| i.row.updated_at_ms)
    }

    /// Whether the idle agent of `session` failed the turn it was last seen running, which
    /// nothing reported: its daemon was replaced in that turn, and Codex has no failure hook.
    pub(super) fn failed_unreported(&self, session: &FleetSession) -> bool {
        let r = &session.session_ref;
        let Some(id) = session.fault_id.as_ref() else {
            return false;
        };
        session.state == "idle"
            && tick::typed_fault(session)
            && resume_for(&session.agent).is_ok()
            && !self.dismissed.contains(r)
            && !self.refused.contains_key(r)
            && self.seen_fault.get(r) != Some(id)
            && self
                .worked
                .get(r)
                .is_some_and(|known| known.as_ref() != Some(id))
    }

    /// Whether `session` still stands at the fault recovery waited for when its agent went away.
    /// When this run never read that fault, the conversation must be the one waited in.
    pub(super) fn reopened(&self, session: &FleetSession) -> bool {
        tick::typed_fault(session)
            && self
                .away
                .get(&session.session_ref)
                .is_some_and(|away| match &away.fault {
                    Some(_) => away.fault == session.fault_id,
                    None => {
                        away.conversation.is_some() && away.conversation == session.conversation_id
                    }
                })
    }

    /// Notes that `r` is gone, if recovery waited with it for a limit or an outage.
    pub(super) fn note_away(&mut self, r: &SessionRef) {
        let carried = self.carried.get(r);
        let waited = carried.is_some()
            || self.left_waiting(r)
            || self
                .incidents
                .iter()
                .any(|i| i.fault != Fault::Stall && i.waits_for(r));
        if waited {
            let fault = carried
                .and_then(|pane| pane.fault.clone())
                .or_else(|| self.seen_fault.get(r).cloned());
            let conversation = self
                .waited_in(r)
                .or_else(|| self.conversations.get(r).map(String::as_str))
                .map(str::to_owned);
            let away = Away {
                fault,
                conversation,
            };
            self.away.entry(r.clone()).or_insert(away);
        }
    }

    /// The open incidents of `r` give it up: a card of its own asks the owner about it.
    fn hand_over(&mut self, r: &SessionRef) {
        for inc in self.incidents.iter_mut().filter(|i| i.waits_for(r)) {
            inc.told.insert(r.clone());
        }
        self.away.remove(r);
        self.release(r, false);
    }

    /// The open incidents of `r` have it no longer: its resume held, or it needs none.
    fn release(&mut self, r: &SessionRef, resumed: bool) {
        self.sent.remove(r);
        for inc in self.incidents.iter_mut().filter(|i| i.waits_for(r)) {
            inc.silent.remove(r);
            if resumed {
                inc.succeeded = true;
                inc.done.insert(r.clone());
            } else {
                inc.left.insert(r.clone());
            }
        }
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
        if st.left_waiting(r) && !st.moved_on(session) {
            return true;
        }
        let Some(at) = session.fault_at_ms else {
            return false;
        };
        st.settled.get(r).is_none_or(|settled| at > *settled) && self.deps.pause.overseen(r).await
    }

    /// Follows `panes`, the [`Carried`] ones of this pass, and returns those that are done with:
    /// - one that works, or whose turn ended well since its resume, needs nothing;
    /// - an idle one whose transcript ends in a limit or an outage is resumed at the reset or
    ///   after the usual wait, and not before a whole confirmation window, if its agent is seen in
    ///   it then. A resume that failed is tried again, as often as one of a usage limit;
    /// - one that asks something is left to its owner, who sees the question;
    /// - of any other, one whose agent is not seen when the resume is due included, the owner is
    ///   told once, when it stayed unclear for a confirmation window.
    ///
    /// A pane whose agent reports again goes back to the open incident that names it.
    pub(super) async fn resume_carried(
        &self,
        st: &mut State,
        panes: Vec<FleetSession>,
        obs: &HashMap<SessionRef, tick::Obs>,
        rules: &[StandingRule],
        now: i64,
    ) -> HashSet<SessionRef> {
        let confirm = confirm_ms(rules);
        let max = quota_attempts(rules);
        let over: Vec<SessionRef> = st
            .carried
            .keys()
            .filter(|r| obs.contains_key(*r) || st.gone(r, now, confirm))
            .cloned()
            .collect();
        for r in over {
            let Some(pane) = st.carried.remove(&r) else {
                continue;
            };
            if obs.contains_key(&r) && st.followed(&r) {
                st.sent.extend(pane.sent_ms.map(|at| (r, at)));
            }
            self.leave(st, pane.inc, now).await;
        }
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
            let mut pane = match st.carried.remove(&r) {
                Some(pane) => pane,
                None => {
                    let scope = format!("carried:{r}");
                    let generation = st.gens.get(&scope).copied().unwrap_or(0);
                    let key = format!("{CARD_PREFIX}{scope}:g{generation}");
                    Carried {
                        inc: tick::new_incident(key, scope, Fault::Quota, &o, now, now),
                        due_ms: None,
                        sent_ms: st.sent.remove(&r).or_else(|| st.resumed_before(&r)),
                        unclear_since: None,
                        fault: None,
                    }
                }
            };
            if let Some(id) = &o.session.conversation_id {
                pane.inc.conversations.insert(r.clone(), id.clone());
            }
            let title = pane.inc.title.clone();
            let asks = o.session.pending_prompt.is_some() || o.session.state == "blocked";
            let works = tick::works(&o.session);
            let idle = !asks && !works && o.session.state == "idle";
            let fault = o
                .session
                .fault_id
                .clone()
                .filter(|_| idle && tick::typed_fault(&o.session));
            pane.fault = fault.clone().or(pane.fault.take());
            // The owner was asked about it: only an outage is retried before he answers.
            let asked = st.asked(&r);
            if !works && asked.is_some_and(|fault| fault != Fault::Upstream) {
                st.carried.insert(r, pane);
                continue;
            }
            let over = match (pane.sent_ms, &fault) {
                (None, _) => works,
                (Some(at), Some(id)) => {
                    if now - at < confirm && st.seen_fault.get(&r) == Some(id) {
                        st.carried.insert(r, pane);
                        continue;
                    }
                    pane.sent_ms = None;
                    pane.due_ms = None;
                    pane.inc.attempts += 1;
                    false
                }
                (Some(at), None) if works || idle => {
                    if now - at < confirm {
                        pane.unclear_since = None;
                        st.carried.insert(r, pane);
                        continue;
                    }
                    true
                }
                (Some(_), None) => false,
            };
            if over {
                st.release(&r, pane.sent_ms.is_some());
                self.leave(st, pane.inc, now).await;
                settled.insert(r);
                continue;
            }
            let failed = fault.is_some();
            if let Some(id) = fault.filter(|_| resume_for(&o.session.agent).is_ok()) {
                let due = match pane.due_ms {
                    Some(due) => due,
                    None => {
                        let wait = match &o.session.health {
                            Some(HealthKind::Quota { reset_at_ms }) => {
                                reset_at_ms.unwrap_or(now + quota_ms(rules))
                            }
                            _ => now + backoff_ms(rules, pane.inc.attempts as usize),
                        };
                        wait.max(now + confirm)
                    }
                };
                pane.due_ms = Some(due);
                let more = pane.inc.attempts < max || asked.is_some();
                if more && !st.left_waiting(&r) && !st.followed(&r) {
                    let summary = format!("Waiting to resume {title} after its turn failed");
                    self.row(&mut pane.inc, ActionKind::Retried, summary, true, now)
                        .await;
                }
                // The agent may have left while no daemon looked: the text would go to the shell or
                // whatever program is there now.
                let unseen = more && now >= due && o.session.agent_present != Some(true);
                if !unseen {
                    pane.unclear_since = None;
                }
                if more && now >= due && !unseen {
                    // The failure this resume answers is no news once the agent reports again.
                    st.seen_fault.insert(r.clone(), id);
                    let mut none = false;
                    if self.resume(st, &o, rules, false, &mut none, now).await {
                        st.sent.remove(&r);
                        pane.sent_ms = Some(now);
                        self.note_resumed(st, &r, now).await;
                        // The row of an open incident says it itself.
                        if !st.followed(&r) {
                            let summary = format!("Resumed {title} after its turn failed");
                            self.row(&mut pane.inc, ActionKind::Resumed, summary, false, now)
                                .await;
                        }
                    } else {
                        pane.inc.attempts += 1;
                        let wait = backoff_ms(rules, pane.inc.attempts as usize);
                        pane.due_ms = Some(now + wait);
                    }
                }
                let given_up = unseen && now - *pane.unclear_since.get_or_insert(now) >= confirm;
                if pane.inc.attempts < max && !given_up {
                    st.carried.insert(r, pane);
                    continue;
                }
            } else if now - *pane.unclear_since.get_or_insert(now) < confirm {
                st.carried.insert(r, pane);
                continue;
            }
            // The open card of its incident asks already.
            if asked.is_some() {
                st.carried.insert(r, pane);
                continue;
            }
            settled.insert(r.clone());
            if asks {
                st.release(&r, pane.sent_ms.is_some());
                self.leave(st, pane.inc, now).await;
                continue;
            }
            st.hand_over(&r);
            let question = if failed {
                format!("{title} was waiting for its provider and may need you to continue it.")
            } else {
                format!("{title} stopped during an update. Check whether it is done.")
            };
            self.escalate(
                &mut pane.inc,
                question,
                ["Open the session", "Leave it"],
                [Choice::Leave, Choice::Leave],
                "Ferryx was updated or restarted and could not resume the session by itself"
                    .to_owned(),
                now,
            );
            let summary = format!("Could not resume {title} by itself; asked the owner");
            self.row(&mut pane.inc, ActionKind::Escalated, summary, false, now)
                .await;
            st.refused.insert(r, pane.inc);
        }
        settled
    }

    /// Ends the following of a carried pane without a card. A row that still says it is live is
    /// closed.
    pub(super) async fn leave(&self, st: &mut State, mut inc: Incident, now: i64) {
        if inc.live_row.is_some() {
            let summary = format!("{} no longer waits for its provider", inc.title);
            self.row(&mut inc, ActionKind::Finished, summary, false, now)
                .await;
        }
        if !inc.last_row.is_empty() {
            st.bump(&inc);
        }
    }

    /// Writes into the rows an earlier run left for `r` that its resume was sent.
    async fn note_resumed(&self, st: &mut State, r: &SessionRef, now: i64) {
        for left in &mut st.interrupted {
            if !left.waiting.contains(r) || left.resumed(r) {
                continue;
            }
            left.row.evidence.push(EvidenceRef {
                kind: RESUME_SENT.to_owned(),
                id: r.to_string(),
            });
            left.row.updated_at_ms = now;
            if let Err(error) = self.deps.log.upsert_incident(left.row.clone()).await {
                tracing::warn!(%error, "an interrupted recovery row was not updated");
            }
        }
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
                row.evidence
                    .retain(|e| e.kind != RESUME_SENT && e.kind != CONVERSATION);
                row.summary = format!("{} (interrupted by a restart)", row.summary);
            } else {
                row.evidence.retain(|e| {
                    waiting
                        .iter()
                        .any(|r| r.as_str() == e.id || conversation_of(e, r).is_some())
                });
                // The panel shows the row at this pane: never at one that is done with.
                if !row
                    .session_ref
                    .as_ref()
                    .is_some_and(|r| waiting.contains(r))
                {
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
    }
}
