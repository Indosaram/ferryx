//! One recovery pass: observe the fleet, open incidents for new faults, advance each one.
use super::*;

mod steps;

/// One live, typed session as this pass sees it. `kind` reads only typed events that arrived
/// after the session's baseline (first sight, or the last resume sent to it), so an old fault
/// report is never read twice. Screen text is never part of an observation.
pub(super) struct Obs {
    pub session: FleetSession,
    /// The session's newest typed event sequence this pass.
    pub seq: u64,
    pub kind: HealthKind,
    /// A typed event arrived since the baseline and the fault handled there no longer stands:
    /// evidence a resume produced something (H3).
    pub progress: bool,
    /// When the hub first saw the session's newest [`Activity`], or this pass without one.
    pub last_activity_ms: i64,
}

fn faulted(kind: &HealthKind) -> bool {
    matches!(
        kind,
        HealthKind::UpstreamError { .. } | HealthKind::Quota { .. } | HealthKind::Stalled { .. }
    )
}

pub(super) fn new_incident(
    key: String,
    scope: String,
    fault: Fault,
    o: &Obs,
    next_at_ms: i64,
    now: i64,
) -> Incident {
    let primary = o.session.session_ref.clone();
    Incident {
        key,
        scope,
        fault,
        host: o.session.host_id.clone(),
        primary: primary.clone(),
        title: o.session.title.clone(),
        started_ms: now,
        budget_from_ms: now,
        attempts: 0,
        next_at_ms,
        failed_try_ms: None,
        succeeded: false,
        closed: false,
        escalated: None,
        ever: HashSet::from([primary]),
        done: HashSet::new(),
        left: HashSet::new(),
        last_row: String::new(),
        silent: HashSet::new(),
        restarts: 0,
        last_restart_ms: 0,
        hold: HashMap::new(),
        stopped_pending: false,
        stopped: HashSet::new(),
        choices: Vec::new(),
    }
}

/// Whether the session's current typed report is an agent fault (error, quota, rate limit).
pub(super) fn typed_fault(session: &FleetSession) -> bool {
    matches!(
        session.health,
        Some(HealthKind::Quota { .. } | HealthKind::UpstreamError { .. })
    )
}

/// The session's newest typed event sequence, or `None` for an observe-only session: without
/// typed provenance nothing about it is trusted, so nothing is done to it.
fn typed_sequence(session: &FleetSession) -> Option<u64> {
    session
        .event_sequence
        .filter(|_| crate::supervisor::health::typed_provenance(session))
}

impl State {
    /// `true` while an open stall incident has restarted `r` and is still confirming it.
    pub(super) fn restarted(&self, r: &SessionRef) -> bool {
        self.incidents
            .iter()
            .any(|i| i.fault == Fault::Stall && i.primary == *r && i.restarts > 0 && !i.closed)
    }

    /// `true` once a session has been out of the fleet for at least `grace_ms`: a one-pass
    /// blip of the fleet listing is not a vanish (L2). A session in the fleet is never gone,
    /// even when this pass could not observe it.
    pub(super) fn gone(&self, r: &SessionRef, now: i64, grace_ms: i64) -> bool {
        !self.present.contains(r)
            && self
                .absent_since
                .get(r)
                .is_none_or(|since| now - *since >= grace_ms)
    }

    /// Takes everything `r` reported up to `seq`, as read at `read_at`, as known: none of it is
    /// news again.
    pub(super) fn consume(&mut self, r: &SessionRef, seq: u64, read_at: i64) {
        self.base.insert(r.clone(), seq);
        self.base_read_at.insert(r.clone(), read_at);
        self.handle_fault(r);
    }

    /// Whether `at` (on the host clock of `r`) is not before the session's baseline.
    fn since_base(&self, r: &SessionRef, at: Option<i64>) -> bool {
        let base = self.base_read_at.get(r);
        at.is_some_and(|at| base.is_none_or(|base| at >= *base))
    }

    fn handle_fault(&mut self, r: &SessionRef) {
        if let Some(fault) = self.seen_fault.get(r) {
            self.handled_fault.insert(r.clone(), fault.clone());
        }
    }

    /// The owner told the supervisor to leave the sessions of `inc` alone, faults included.
    pub(super) fn dismiss(&mut self, inc: &Incident) {
        for r in &inc.ever {
            self.handle_fault(r);
            self.dismissed.insert(r.clone());
        }
    }

    /// Closes `inc`'s fault generation, so the next incident of the scope has a new key.
    pub(super) fn bump(&mut self, inc: &Incident) {
        *self.gens.entry(inc.scope.clone()).or_insert(0) += 1;
    }
}

impl RecoveryScheduler {
    /// One deterministic pass. Does nothing at all while the owner has paused the supervisor.
    pub async fn tick(&self) {
        if !self.go().await {
            return;
        }
        let now = self.deps.clock.now_ms();
        let rules = self.rules().await;
        let Ok(fleet) = self.deps.fleet.list().await else {
            return;
        };
        let grace = confirm_ms(&rules);
        let mut st = self.state.lock().await;
        // Without the persisted rows, incident keys could repeat: no pass until they are read.
        if !self.restore(&mut st, now).await {
            return;
        }
        // The first pass only sets baselines: nothing it reads was drawn while we watched,
        // whatever a remote host's clock says.
        let since = st.watching_since.unwrap_or(i64::MAX);
        st.watching_since.get_or_insert(now);
        st.present = fleet.iter().map(|s| s.session_ref.clone()).collect();
        let mut obs: HashMap<SessionRef, Obs> = HashMap::new();
        let mut carried = Vec::new();
        for session in fleet {
            if self.deps.pause.observe_held(&session).await {
                continue;
            }
            if session.stale {
                continue;
            }
            // Observe-only: without typed provenance nothing about the session is trusted, so
            // it is never observed, never faulted and, unless an earlier run was on it, never
            // sent anything.
            let typed = typed_sequence(&session);
            if (typed.is_none() || session.pending_prompt.is_some())
                && st.left_waiting(&session.session_ref)
            {
                carried.push(session.clone());
            }
            let Some(seq) = typed else {
                continue;
            };
            let r = session.session_ref.clone();
            let last_activity_ms = match (Activity::of(&session), st.activity.get(&r)) {
                (Some(activity), Some((known, at))) if *known == activity => *at,
                (Some(activity), _) => {
                    st.activity.insert(r.clone(), (activity, now));
                    now
                }
                (None, _) => {
                    st.activity.remove(&r);
                    now
                }
            };
            // A session showing a real prompt is excluded from fault detection (its card is
            // the owner's decision), but one with an outstanding resume, or a restarted stall
            // primary, has plainly started a new turn: that is progress for judging sends.
            if session.pending_prompt.is_some() {
                if st.sent.contains_key(&r) || st.restarted(&r) {
                    obs.insert(
                        r,
                        Obs {
                            session,
                            seq,
                            kind: HealthKind::Healthy,
                            progress: true,
                            last_activity_ms,
                        },
                    );
                }
                continue;
            }
            // A session seen for the first time (startup, or back after its baseline was
            // lost) only sets the baseline: an old fault report is never news (H2). A session
            // first seen after the first pass whose typed state began since then reported while
            // we watched: a 429 it hit between two passes is news (F1). An older peer cannot say
            // that the session itself ran the failed turn, so its fault only sets the baseline.
            let fault = session.fault_id.as_ref().filter(|_| typed_fault(&session));
            let undated = fault.is_none() && typed_fault(&session);
            let mut base = st.base.get(&r).copied();
            let first_sight = base.is_none() && !st.known.contains(&r);
            // A fault an earlier run of the hub was still on, or that nobody looked at, is news
            // once: it is taken up here and closes with its incident.
            let left_standing =
                first_sight && typed_fault(&session) && self.left_standing(&st, &session).await;
            let began = !undated && session.state_since_ms.is_some_and(|at| at > since);
            if left_standing || first_sight && began {
                base = Some(0);
                st.base.insert(r.clone(), 0);
            }
            st.known.insert(r.clone());
            if let Some(id) = fault.filter(|id| st.seen_fault.get(&r) != Some(*id)) {
                // First sight decides: a failure the session did not run, or one from before
                // the baseline, is old and never news.
                if !left_standing && !st.since_base(&r, session.fault_at_ms) {
                    st.handled_fault.insert(r.clone(), id.clone());
                }
                st.seen_fault.insert(r.clone(), id.clone());
            }
            let (fresh_fault, progress) = match base {
                Some(base) => {
                    // An older peer names no fault: its sequence says the report is new, and an
                    // idle session must have settled after the baseline.
                    let old_fault = match fault {
                        Some(id) => st.handled_fault.get(&r) == Some(id),
                        None if undated && session.state == "idle" => {
                            !st.since_base(&r, session.state_since_ms)
                        }
                        None => false,
                    };
                    let moved = seq > base;
                    let fresh = !old_fault && (fault.is_some() || undated && moved);
                    (fresh, moved && !old_fault)
                }
                None => {
                    st.consume(&r, seq, session.updated_at_ms);
                    (false, false)
                }
            };
            let typed = TypedReading {
                fresh_fault,
                quiet_since_ms: Some(last_activity_ms),
            };
            let kind = self.deps.classifier.classify(&session, &typed, &rules, now);
            obs.insert(
                r,
                Obs {
                    session,
                    seq,
                    kind,
                    progress,
                    last_activity_ms,
                },
            );
        }
        self.track_absence(&mut st, now, grace);
        // Dismissed sessions: their handled fault lines are consumed; once a pass reads them
        // healthy (or they are gone) the owner's choice ends.
        for r in st.dismissed.clone() {
            match obs.get(&r) {
                Some(o) if faulted(&o.kind) => {
                    st.consume(&r, o.seq, o.session.updated_at_ms);
                }
                Some(_) => {
                    st.dismissed.remove(&r);
                }
                None if st.gone(&r, now, grace) => {
                    st.dismissed.remove(&r);
                }
                None => {}
            }
        }
        let settled = self.resume_carried(&mut st, carried, &rules, now).await;
        self.refusals(&mut st, &obs, &rules, now).await;
        self.open_incidents(&mut st, &obs, &rules, now);
        let mut incidents = std::mem::take(&mut st.incidents);
        for inc in incidents.iter_mut() {
            if inc.closed {
                continue;
            }
            match inc.fault {
                Fault::Upstream => self.upstream(&mut st, inc, &obs, &rules, now).await,
                Fault::Quota => self.quota(&mut st, inc, &obs, &rules, now).await,
                Fault::Stall => self.stall(&mut st, inc, &obs, &rules, now).await,
            }
        }
        for inc in incidents.iter().filter(|inc| inc.closed) {
            st.bump(inc);
            // The handled fault lines are consumed: they never open the next incident. A
            // member that is faulted right now is never absorbed: its fresh error is news.
            for r in inc.ever.iter().chain([&inc.primary]) {
                if let Some(o) = obs.get(r) {
                    if !faulted(&o.kind) {
                        st.consume(r, o.seq, o.session.updated_at_ms);
                    }
                }
            }
        }
        incidents.retain(|inc| !inc.closed);
        st.incidents = incidents;
        self.close_interrupted(&mut st, &obs, &settled, now, grace)
            .await;
        drop(st);
    }

    /// Sessions out of the fleet keep their baseline and pending send for `grace` (so a
    /// transient listing gap never replays a resume or an old fault); then both are dropped.
    fn track_absence(&self, st: &mut State, now: i64, grace: i64) {
        let mut tracked: HashSet<SessionRef> = st.sent.keys().cloned().collect();
        tracked.extend(st.base.keys().cloned());
        tracked.extend(st.refused.keys().cloned());
        tracked.extend(st.dismissed.iter().cloned());
        for inc in &st.incidents {
            tracked.extend(inc.ever.iter().cloned());
            tracked.insert(inc.primary.clone());
        }
        for left in &st.interrupted {
            tracked.extend(left.waiting.iter().cloned());
        }
        for r in tracked.iter().filter(|r| !st.present.contains(*r)) {
            st.absent_since.entry(r.clone()).or_insert(now);
        }
        let present = st.present.clone();
        st.absent_since
            .retain(|r, _| !present.contains(r) && tracked.contains(r));
        let gone: Vec<SessionRef> = tracked
            .into_iter()
            .filter(|r| st.gone(r, now, grace))
            .collect();
        for r in gone {
            st.sent.remove(&r);
            st.base.remove(&r);
            st.base_read_at.remove(&r);
            st.seen_fault.remove(&r);
            st.handled_fault.remove(&r);
            st.activity.remove(&r);
        }
    }

    fn open_incidents(
        &self,
        st: &mut State,
        obs: &HashMap<SessionRef, Obs>,
        rules: &[StandingRule],
        now: i64,
    ) {
        let mut refs: Vec<&SessionRef> = obs.keys().collect();
        refs.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for r in refs {
            let o = &obs[r];
            if !faulted(&o.kind)
                || resume_for(&o.session.agent).is_err()
                || st.dismissed.contains(r)
            {
                continue;
            }
            let (fault, scope, at) = match &o.kind {
                HealthKind::UpstreamError { .. } => (
                    Fault::Upstream,
                    format!("upstream:{}", o.session.host_id),
                    now + backoff_ms(rules, 0),
                ),
                HealthKind::Quota { reset_at_ms } => (
                    Fault::Quota,
                    format!("quota:{r}"),
                    reset_at_ms.unwrap_or(now + quota_ms(rules)),
                ),
                _ => (Fault::Stall, format!("stall:{r}"), now),
            };
            if st.incidents.iter().any(|i| i.scope == scope) {
                continue;
            }
            let generation = st.gens.get(&scope).copied().unwrap_or(0);
            let key = format!("{CARD_PREFIX}{scope}:g{generation}");
            st.incidents
                .push(new_incident(key, scope, fault, o, at, now));
        }
    }

    pub(super) async fn row(
        &self,
        inc: &mut Incident,
        kind: ActionKind,
        summary: String,
        live: bool,
        now: i64,
    ) {
        // An open incident names only the sessions it still has, its own pane included: one
        // that works again is overseen and shown like any other.
        let refs = if live {
            inc.open_members()
        } else {
            let mut refs: Vec<&SessionRef> = inc.ever.iter().collect();
            refs.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            refs
        };
        let named = refs
            .iter()
            .copied()
            .find(|r| **r == inc.primary)
            .or(refs.first().copied())
            .unwrap_or(&inc.primary)
            .clone();
        let marker = format!("{kind:?}|{summary}|{live}|{refs:?}");
        if inc.last_row == marker {
            return;
        }
        let entry = ActionEntry {
            id: 0,
            incident_key: inc.key.clone(),
            session_ref: Some(named),
            kind,
            summary,
            basis: "default recovery policy (D2): act first, ask only after the retry budget"
                .to_owned(),
            evidence: refs
                .into_iter()
                .map(|r| EvidenceRef {
                    kind: "session".to_owned(),
                    id: r.to_string(),
                })
                .collect(),
            undo: None,
            live,
            created_at_ms: inc.started_ms,
            updated_at_ms: now,
        };
        match self.deps.log.upsert_incident(entry).await {
            Ok(_) => inc.last_row = marker,
            Err(error) => tracing::warn!(%error, "recovery action row was not written"),
        }
    }

    /// Hands the incident to the owner once, with a recommended option and a reason.
    /// `choices` says what tapping each option does (see [`Self::answer_card`]).
    pub(super) fn escalate(
        &self,
        inc: &mut Incident,
        question: String,
        options: [&str; 2],
        choices: [Choice; 2],
        reason: String,
        now: i64,
    ) {
        if inc.escalated.is_some() {
            return;
        }
        inc.escalated = Some(inc.primary.clone());
        inc.choices = choices.to_vec();
        self.deps.escalations.open(Escalation {
            session_ref: inc.primary.clone(),
            prompt: PendingPrompt {
                origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
                prompt_id: format!("{CARD_PREFIX}{}", inc.key),
                kind: "recovery".to_owned(),
                question,
                command: None,
                options: options.iter().map(|o| (*o).to_owned()).collect(),
                // Owner surfaces (HTTP, desktop) require a revision string on an answer; a
                // recovery card has no screen, so its id stands in and is never compared.
                screen_revision: Some(format!("{CARD_PREFIX}{}", inc.key)),
            },
            recommended_index: 0,
            reason,
            created_at_ms: now,
        });
    }

    pub(super) fn finish(&self, inc: &mut Incident) {
        if let Some(session) = inc.escalated.take() {
            self.deps.escalations.resolve(&session);
        }
        inc.closed = true;
    }

    /// Stop (optionally) then send the resume text. `stopped` records a delivered Ctrl-C: a
    /// failed send leaves it set, so the retry sends the text only and never interrupts the
    /// agent twice (L3). `false` when refused or failed.
    pub(super) async fn resume(
        &self,
        st: &mut State,
        o: &Obs,
        rules: &[StandingRule],
        stop_first: bool,
        stopped: &mut bool,
        now: i64,
    ) -> bool {
        if !self.go().await || self.deps.pause.session_paused(&o.session.session_ref).await {
            return false;
        }
        let Some(text) = resume_text_for(rules, &o.session.agent) else {
            return false;
        };
        let r = &o.session.session_ref;
        if stop_first && !*stopped {
            if self.deps.control.stop(r).await.is_err() {
                return false;
            }
            *stopped = true;
        }
        if self.deps.control.send(r, &text).await.is_err() {
            return false;
        }
        *stopped = false;
        st.sent.insert(r.clone(), now);
        st.consume(r, o.seq, o.session.updated_at_ms);
        true
    }

    /// An unknown agent is refused with one typed, owner-visible row and card; nothing is sent.
    /// Row and card are cleared when the session recovers, ends, or the owner answers (L1).
    /// Both wait a confirmation window: a refusal whose session moved on or ended inside it
    /// opens no card and writes no row, so the log keeps only incidents the owner saw.
    async fn refusals(
        &self,
        st: &mut State,
        obs: &HashMap<SessionRef, Obs>,
        rules: &[StandingRule],
        now: i64,
    ) {
        let grace = confirm_ms(rules);
        let mut open: Vec<SessionRef> = st.refused.keys().cloned().collect();
        open.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for r in open {
            // Cleared when the session moved on (fresh healthy output), became resumable, or
            // is gone; the raised fault line itself was consumed when the card opened.
            let cleared = match obs.get(&r) {
                Some(o) => {
                    resume_for(&o.session.agent).is_ok() || (o.progress && !faulted(&o.kind))
                }
                None => st.gone(&r, now, grace),
            };
            if !cleared {
                continue;
            }
            let Some(mut inc) = st.refused.remove(&r) else {
                continue;
            };
            // Never shown, or shown for less than a window and never logged: the card is
            // withdrawn and nothing was written.
            if inc.last_row.is_empty() {
                self.finish(&mut inc);
                st.bump(&inc);
                continue;
            }
            let summary = format!("{} moved on after the owner was asked", inc.title);
            self.row(&mut inc, ActionKind::Finished, summary, false, now)
                .await;
            self.finish(&mut inc);
            st.bump(&inc);
        }
        // Still refused after the confirmation window: the owner is asked, once. The card's
        // open time is kept in `next_at_ms` (a refusal never schedules a retry).
        let mut waiting: Vec<SessionRef> = st
            .refused
            .iter()
            .filter(|(r, inc)| {
                inc.escalated.is_none() && now - inc.started_ms >= grace && obs.contains_key(*r)
            })
            .map(|(r, _)| r.clone())
            .collect();
        waiting.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for r in waiting {
            let Some(inc) = st.refused.get_mut(&r) else {
                continue;
            };
            let agent = obs[&r].session.agent.clone();
            let reason = Refusal::UnknownAgent { agent }.to_string();
            let title = inc.title.clone();
            self.escalate(
                inc,
                format!("{title} needs recovery but cannot be resumed automatically."),
                ["Open the session", "Leave it"],
                [Choice::Leave, Choice::Leave],
                format!("{reason}; nothing was sent"),
                now,
            );
            inc.next_at_ms = now;
        }
        // The Escalated row follows once the card has been visible for a whole window.
        let mut shown: Vec<SessionRef> = st
            .refused
            .iter()
            .filter(|(r, inc)| {
                inc.escalated.is_some()
                    && inc.last_row.is_empty()
                    && now - inc.next_at_ms >= grace
                    && obs.contains_key(*r)
            })
            .map(|(r, _)| r.clone())
            .collect();
        shown.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for r in shown {
            let Some(mut inc) = st.refused.remove(&r) else {
                continue;
            };
            let agent = obs[&r].session.agent.clone();
            let reason = Refusal::UnknownAgent { agent }.to_string();
            let summary = format!("Left {} alone: {reason}", inc.title);
            self.row(&mut inc, ActionKind::Escalated, summary, true, now)
                .await;
            st.refused.insert(r, inc);
        }
        let mut refs: Vec<&SessionRef> = obs.keys().collect();
        refs.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for r in refs {
            let o = &obs[r];
            if resume_for(&o.session.agent).is_ok() {
                continue;
            }
            if !faulted(&o.kind) || st.refused.contains_key(r) || st.dismissed.contains(r) {
                continue;
            }
            // Tracked without card or row until it outlasts the confirmation window.
            let scope = format!("refused:{r}");
            let generation = st.gens.get(&scope).copied().unwrap_or(0);
            let key = format!("{CARD_PREFIX}{scope}:g{generation}");
            let inc = new_incident(key, scope, Fault::Stall, o, now, now);
            st.consume(r, o.seq, o.session.updated_at_ms);
            st.refused.insert(r.clone(), inc);
        }
    }
}
