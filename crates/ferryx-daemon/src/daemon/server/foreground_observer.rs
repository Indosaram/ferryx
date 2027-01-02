//! Foreground process observation and program status relay.

use super::*;
use crate::remote::state::PaneAgent;

/// Takes the full process listing the foreground observer classifies sessions against.
pub(super) type ProcessSnapshotCapture =
    Arc<dyn Fn() -> std::io::Result<crate::terminal::foreground::ProcessSnapshot> + Send + Sync>;

/// How often the foreground marker of a pane with recent activity is re-read.
pub(super) const FOREGROUND_POLL: Duration = Duration::from_millis(250);

/// How long a paired retry waits for a proxy that is still dialing to report a result.
pub(super) const PAIRED_ATTACH_WAIT: Duration = Duration::from_secs(5);

/// How long after a pane's last input or output its marker keeps being re-read: a program the
/// input started takes the foreground a moment after the echo that woke the observer.
pub(super) const FOREGROUND_ACTIVITY_TRAIL: Duration = Duration::from_secs(1);

/// Quiet time after a pane's activity before the listing it asks for, so the listing sees the
/// state the burst left rather than its first byte.
pub(super) const FOREGROUND_SETTLE: Duration = Duration::from_millis(300);

/// Least time between two activity-driven listings for one pane, however busy it is.
pub(super) const FOREGROUND_LISTING_INTERVAL: Duration = Duration::from_secs(2);

/// Period of the safety listing, which catches a foreground change inside one process group (an
/// `exec`, a job without job control). It runs only while some pane's marker changed within
/// [`FOREGROUND_SAFETY_WINDOW`]: an idle daemon lists nothing.
pub(super) const FOREGROUND_SAFETY_REFRESH: Duration = Duration::from_secs(30);

pub(super) const FOREGROUND_SAFETY_WINDOW: Duration = Duration::from_secs(60);

/// What the foreground observer remembers of one pane's activity.
pub struct ForegroundWatch {
    /// The pane's last input or output, `None` before any.
    pub last_activity: Option<tokio::time::Instant>,
    /// Activity since the last listing asked for one; when it began.
    pub wanted_since: Option<tokio::time::Instant>,
    pub last_listed: Option<tokio::time::Instant>,
    /// Listings in a row that left this pane's foreground unknown.
    pub unknown_answers: u8,
}

impl ForegroundWatch {
    /// When this pane's activity is owed a listing: once the burst settled (or has run for a
    /// whole interval), and never sooner than an interval after the previous listing.
    pub fn listing_due_at(&self) -> Option<tokio::time::Instant> {
        let wanted_since = self.wanted_since?;
        let settled = self
            .last_activity
            .map_or(wanted_since, |at| at + FOREGROUND_SETTLE)
            .min(wanted_since + FOREGROUND_LISTING_INTERVAL);
        Some(
            self.last_listed
                .map_or(settled, |at| settled.max(at + FOREGROUND_LISTING_INTERVAL)),
        )
    }

    /// Takes a listing's answer. An unknown one asks for another listing, so a program that ended
    /// in a pane that stays silent does not wait for the safety listing; a pane whose answer
    /// stays unknown stops asking.
    pub fn answered(&mut self, known: bool, now: tokio::time::Instant) {
        if known {
            self.unknown_answers = 0;
            return;
        }
        self.unknown_answers = self.unknown_answers.saturating_add(1);
        if self.unknown_answers <= crate::terminal::foreground::UNREAD_LISTINGS {
            self.wanted_since.get_or_insert(now);
        }
    }

    /// Whether the pane's marker is still worth re-reading at `now`.
    pub fn trailing(&self, now: tokio::time::Instant) -> bool {
        self.last_activity
            .is_some_and(|at| now < at + FOREGROUND_ACTIVITY_TRAIL)
    }
}

/// One pane's cheap foreground marker: its foreground process group on Unix. ConPTY has no
/// equivalent, so there the observer relies on activity-driven listings alone.
pub(super) fn foreground_marker(session: &crate::terminal::session::PtySession) -> Option<u32> {
    #[cfg(unix)]
    {
        session.foreground_process_group().ok().flatten()
    }
    #[cfg(not(unix))]
    {
        let _ = session;
        None
    }
}

/// The earliest moment the foreground observer has work without new activity: the next marker
/// read of a pane with recent activity, a settled pane's listing, a due probe, or the safety
/// listing. `None` when nothing is pending: the observer then waits for activity alone.
pub(super) fn next_foreground_wake(
    now: tokio::time::Instant,
    watches: &HashMap<String, ForegroundWatch>,
    probes: &HashMap<String, MachineIdentityProbe>,
    last_snapshot_at: Option<tokio::time::Instant>,
    last_marker_change: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    let poll = watches
        .values()
        .any(|watch| watch.trailing(now))
        .then(|| now + FOREGROUND_POLL);
    let listing = watches
        .values()
        .filter_map(ForegroundWatch::listing_due_at)
        .min();
    let probe = probes
        .values()
        .filter(|probe| !probe.finished && !probe.in_flight)
        .map(|probe| probe.next_at)
        .min();
    let safety = last_marker_change.and_then(|changed| {
        let at = last_snapshot_at.map_or(now, |at| at + FOREGROUND_SAFETY_REFRESH);
        (at < changed + FOREGROUND_SAFETY_WINDOW).then_some(at)
    });
    [poll, listing, probe, safety].into_iter().flatten().min()
}

/// Publishes OSC 7501 summaries as Protocol states and remembers, per session, which foreground
/// process group reported the last transient one, so the foreground observer can release it when
/// the shell takes the terminal back (see [`crate::terminal::foreground::ProtocolReporters`]).
pub(super) struct ProgramStatusRelay {
    pub(super) states: Arc<AgentStateHub>,
    pub(super) reporters: Arc<crate::terminal::foreground::ProtocolReporters>,
    /// Weak: the terminal service's output hub owns this relay.
    pub(super) terminal_service: std::sync::Weak<TerminalService>,
}

impl ProgramStatusRelay {
    /// The foreground process group of the session now, when known.
    pub(super) fn foreground_group(&self, session_id: &str) -> Option<u32> {
        self.terminal_service
            .upgrade()
            .and_then(|terminal| terminal.get_session(session_id))
            .and_then(|session| foreground_marker(&session))
    }
}

impl crate::terminal::program_status_ingest::ProgramStatusPublisher for ProgramStatusRelay {
    fn publish(
        &self,
        session_id: &str,
        change: &crate::terminal::program_status_ingest::ProgramStatusChange,
    ) {
        use crate::terminal::program_status::ProgramState;
        let transient = change.summary.as_ref().is_some_and(|summary| {
            matches!(
                summary.state,
                ProgramState::Working | ProgramState::Blocked | ProgramState::Idle
            )
        });
        let group = self.foreground_group(session_id);
        self.reporters
            .reported(session_id, change.revision, transient, group);
        self.states
            .publish_protocol(session_id, change.revision, change.summary.as_ref());
    }

    fn transient_applied(&self, session_id: &str, revision: u64) {
        let group = self.foreground_group(session_id);
        self.reporters
            .transient_applied(session_id, revision, group);
    }
}

impl DaemonServer {
    /// Where a pane's transitions start at its first listing: with the agent whose conversation
    /// the daemon before this one handed over, so an exit neither daemon saw is still released
    /// once the shell is in front.
    fn first_transition(&self, id: &str) -> crate::terminal::foreground::ProcessTransition {
        self.agent_states
            .retained_state(id)
            .filter(|state| {
                state.origin == crate::daemon::protocol::AgentStateOrigin::ProcessObserved
                    && state.provider_session.is_some()
            })
            .and_then(|state| state.agent)
            .map(|agent| crate::terminal::foreground::ProcessTransition::handed_over(&agent))
            .unwrap_or_default()
    }

    pub fn spawn_foreground_observer(self: &Arc<Self>) {
        self.spawn_foreground_observer_with(Arc::new(
            crate::terminal::foreground::capture_process_snapshot,
        ));
    }

    /// The observer with its full process listing injected, so a test can count how often
    /// the expensive capture runs.
    ///
    /// The observer is event driven: it sleeps until a pane produces output or receives input
    /// ([`TerminalOutputHub::touch_activity`]). A touched pane has its cheap marker re-read for
    /// [`FOREGROUND_ACTIVITY_TRAIL`]; a marker change is listed at once, and the activity itself
    /// asks for one listing once it settles, at most one per [`FOREGROUND_LISTING_INTERVAL`] per
    /// pane (the only listings ConPTY gets). A pane that does nothing costs nothing.
    pub fn spawn_foreground_observer_with(self: &Arc<Self>, capture: ProcessSnapshotCapture) {
        let server = Arc::downgrade(self);
        let mut activity = self.terminal_service.output_hub().subscribe_activity();
        ferryx_foundation::task::spawn(async move {
            let mut transitions =
                HashMap::<String, crate::terminal::foreground::ProcessTransition>::new();
            // Per session: whether a program other than the shell held the terminal. When the
            // shell owns it again, that program's exit is proven and the input modes it may
            // have enabled are restored (a killed program cannot restore them itself).
            let mut keyboard_modes =
                HashMap::<String, crate::terminal::foreground::KeyboardModeTransition>::new();
            // Each session's cheap foreground marker (tcgetpgrp on Unix) as of the last full
            // listing, and as last read. A foreground change shows in the marker, so a changed
            // marker is listed at once.
            let mut sampled_markers = HashMap::<String, Option<u32>>::new();
            let mut markers = HashMap::<String, Option<u32>>::new();
            let mut watches = HashMap::<String, ForegroundWatch>::new();
            let mut requested_revisions = HashMap::<String, u64>::new();
            let mut last_snapshot_at: Option<tokio::time::Instant> = None;
            let mut last_marker_change: Option<tokio::time::Instant> = None;
            let mut last_pass: Option<tokio::time::Instant> = None;
            // Re-explore-4 G2: per-pane discovery of the provider session an agent that reports
            // nothing holds. Probes run off the pass and post back whether to stop.
            let mut probes = HashMap::<String, MachineIdentityProbe>::new();
            let mut seen_agents = HashMap::<String, std::collections::HashSet<u32>>::new();
            let (probe_done_tx, mut probe_done) =
                tokio::sync::mpsc::unbounded_channel::<(String, u32, bool)>();
            let mut wake_at: Option<tokio::time::Instant> = None;
            loop {
                // Sleep until a pane is touched, a probe finishes or the earliest pending deadline.
                // Neither elapsed time nor silence can release activity: deadlines only collect
                // positive process evidence.
                if last_pass.is_some() {
                    let deadline = async {
                        match wake_at {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        changed = activity.changed() => {
                            // The hub is gone with its server.
                            if changed.is_err() {
                                break;
                            }
                        }
                        Some(done) = probe_done.recv() => {
                            let (id, agent_pid, finished) = done;
                            if let Some(probe) = probes.get_mut(&id).filter(|p| p.agent_pid == agent_pid) {
                                probe.in_flight = false;
                                probe.finished |= finished;
                            }
                        }
                        () = deadline => {}
                    }
                }
                // A streaming pane touches the hub continuously: at most one pass per poll period.
                if let Some(previous) = last_pass {
                    tokio::time::sleep_until(previous + FOREGROUND_POLL).await;
                }
                let now = tokio::time::Instant::now();
                last_pass = Some(now);
                wake_at = None;
                let Some(server) = server.upgrade() else {
                    break;
                };
                activity.borrow_and_update();
                let touched = server.terminal_service.output_hub().take_activity();
                let sessions: Vec<_> = server
                    .terminal_service
                    .list_sessions()
                    .into_iter()
                    .filter_map(|id| {
                        server
                            .terminal_service
                            .get_session(&id)
                            .map(|session| (id, session))
                    })
                    .collect();
                {
                    let live_ids: std::collections::HashSet<&str> =
                        sessions.iter().map(|(id, _)| id.as_str()).collect();
                    transitions.retain(|id, _| live_ids.contains(id.as_str()));
                    keyboard_modes.retain(|id, _| live_ids.contains(id.as_str()));
                    probes.retain(|id, _| live_ids.contains(id.as_str()));
                    seen_agents.retain(|id, _| live_ids.contains(id.as_str()));
                    watches.retain(|id, _| live_ids.contains(id.as_str()));
                    sampled_markers.retain(|id, _| live_ids.contains(id.as_str()));
                    markers.retain(|id, _| live_ids.contains(id.as_str()));
                    server.protocol_reporters.retain(|id| live_ids.contains(id));
                    server
                        .remote_state
                        .retain_pane_agents(|id| live_ids.contains(id));
                }
                while let Ok((id, agent_pid, finished)) = probe_done.try_recv() {
                    if let Some(probe) = probes.get_mut(&id).filter(|p| p.agent_pid == agent_pid) {
                        probe.in_flight = false;
                        probe.finished |= finished;
                    }
                }
                // No live session means nothing to classify: skip the process listing.
                if sessions.is_empty() {
                    requested_revisions.clear();
                    continue;
                }
                for (id, _) in &sessions {
                    // A pane seen for the first time (or at startup) is listed at once.
                    let watch = watches
                        .entry(id.clone())
                        .or_insert_with(|| ForegroundWatch {
                            last_activity: None,
                            wanted_since: Some(now),
                            last_listed: None,
                            unknown_answers: 0,
                        });
                    if touched.contains(id) {
                        watch.last_activity = Some(now);
                        watch.wanted_since.get_or_insert(now);
                    }
                }
                // The cheap marker, only for panes with recent activity.
                let mut marker_changed = false;
                for (id, session) in &sessions {
                    if !watches.get(id).is_some_and(|watch| watch.trailing(now)) {
                        continue;
                    }
                    let marker = foreground_marker(session);
                    // A child group sampled before an OSC 7501 report attributed to the shell's
                    // group marks that report as the child's.
                    server.protocol_reporters.sampled(id, marker);
                    // ConPTY has no marker, so a missing one never counts as a change.
                    marker_changed |=
                        marker.is_some() && sampled_markers.get(id).copied().flatten() != marker;
                    markers.insert(id.clone(), marker);
                }
                if marker_changed {
                    last_marker_change = Some(now);
                }
                let probe_due = probes
                    .values()
                    .any(|probe| !probe.finished && !probe.in_flight && now >= probe.next_at);
                let activity_due = watches
                    .values()
                    .any(|watch| watch.listing_due_at().is_some_and(|at| now >= at));
                let safety_due = last_marker_change.is_some_and(|changed| {
                    now.duration_since(changed) < FOREGROUND_SAFETY_WINDOW
                        && last_snapshot_at
                            .is_none_or(|at| now.duration_since(at) >= FOREGROUND_SAFETY_REFRESH)
                });
                if !(marker_changed || probe_due || activity_due || safety_due) {
                    wake_at = next_foreground_wake(
                        now,
                        &watches,
                        &probes,
                        last_snapshot_at,
                        last_marker_change,
                    );
                    continue;
                }
                // The listing classifies every pane, so each one's marker is read now, not when
                // it was last active.
                for (id, session) in &sessions {
                    if !watches.get(id).is_some_and(|watch| watch.trailing(now)) {
                        let marker = foreground_marker(session);
                        server.protocol_reporters.sampled(id, marker);
                        markers.insert(id.clone(), marker);
                    }
                }
                sampled_markers.clone_from(&markers);
                last_snapshot_at = Some(now);
                for watch in watches.values_mut() {
                    watch.wanted_since = None;
                    watch.last_listed = Some(now);
                }
                // Each session's newest OSC 7501 revision, read before the listing is requested:
                // a report applied by then was written by a process that already existed, so a
                // listing without any such process proves it gone. A report applied later is
                // never released by this listing. The mirror's own revision also covers records
                // that changed no summary and so never reached the reporters.
                requested_revisions.clear();
                for (id, _) in &sessions {
                    let mirror = server
                        .terminal_service
                        .output_hub()
                        .program_status_revision(id);
                    requested_revisions
                        .insert(id.clone(), server.protocol_reporters.newest(id).max(mirror));
                }
                let capture = Arc::clone(&capture);
                let observations = ferryx_foundation::blocking::run_blocking(move || {
                    // One process listing per pass, shared by every session: it walks the whole
                    // process table, so a per-session listing would multiply that cost by the
                    // pane count. A failed capture is unknown ownership for all of them, which
                    // is the same evidence a failed per-session inspection already produced.
                    let snapshot = capture();
                    Ok(sessions
                        .into_iter()
                        .map(|(id, session)| {
                            let observation = match &snapshot {
                                Ok(snapshot) => crate::terminal::foreground::observe_with_snapshot(
                                    &session, snapshot,
                                ),
                                Err(error) => {
                                    Err(std::io::Error::new(error.kind(), error.to_string()))
                                }
                            };
                            (id, observation)
                        })
                        .collect::<Vec<_>>())
                })
                .await;
                match observations {
                    Ok(observations) => {
                        for (id, observation) in observations {
                            match observation {
                                Ok(observed) => {
                                    if let Some(watch) = watches.get_mut(&id) {
                                        watch.answered(observed.is_some(), now);
                                    }
                                    let observation = observed.map(|observed| observed.foreground);
                                    let alone_after = observed
                                        .filter(|observed| observed.shell_alone)
                                        .and_then(|_| requested_revisions.get(&id).copied());
                                    let edge = transitions
                                        .entry(id.clone())
                                        .or_insert_with(|| server.first_transition(&id))
                                        .observe(observation);
                                    // A program that took the terminal may have enabled the kitty
                                    // keyboard protocol or modifyOtherKeys and been killed before it
                                    // could undo them. Restore both as soon as the shell owns the
                                    // foreground again, so the next keys are not encoded in a format
                                    // the shell cannot parse. The listing's `shell_alone` is not
                                    // required: a leftover background child keeps it false for the
                                    // rest of the pane's life, which would suppress the restore in
                                    // exactly the panes that ran a killable program.
                                    // An exported session publishes nothing; the edge waits for
                                    // the end of the pause, so an aborted handover restores too.
                                    // An adopted session starts as if a program may have exited
                                    // during the handover pause, so its first shell sample restores
                                    // once without changing the handover wire format.
                                    let session = server.terminal_service.get_session(&id);
                                    let exported = session
                                        .as_ref()
                                        .is_some_and(|session| session.is_pause_requested());
                                    if !exported {
                                        use crate::terminal::foreground::{
                                            KeyboardModeTransition, KEYBOARD_MODE_RESET,
                                        };
                                        let adopted = session
                                            .as_ref()
                                            .is_some_and(|session| session.is_adopted());
                                        keyboard_modes
                                            .entry(id.clone())
                                            .or_insert_with(|| {
                                                if adopted {
                                                    KeyboardModeTransition::adopted()
                                                } else {
                                                    KeyboardModeTransition::default()
                                                }
                                            })
                                            .observe_and_publish(observation, |_| {
                                                // Publish returns None when the hub is frozen or
                                                // gone; only a delivered reset consumes the edge.
                                                server
                                                    .terminal_service
                                                    .output_hub()
                                                    .publish(&id, KEYBOARD_MODE_RESET.to_vec())
                                                    .is_some()
                                            });
                                    }
                                    match observation {
                                        Some(crate::terminal::foreground::Foreground::Agent {
                                            pid,
                                            agent,
                                        }) => {
                                            server.schedule_machine_identity_probe(
                                                &mut probes,
                                                &mut seen_agents,
                                                &probe_done_tx,
                                                &id,
                                                pid,
                                                agent,
                                            );
                                        }
                                        // The agent left the foreground: stop probing for it.
                                        Some(_) => {
                                            probes.remove(&id);
                                        }
                                        None => {}
                                    }
                                    // A program that reported a transient OSC 7501 state may
                                    // never have been sampled as an agent (it lived shorter
                                    // than a tick, or is no agent at all), so it has no
                                    // Released edge. The shell owning the foreground again from
                                    // a group other than the reporter's ends it, and so does a
                                    // listing requested after the report that shows the shell
                                    // alone, for a report not attributed to the shell's own
                                    // group: that covers ConPTY, which has no group at all.
                                    // `Some` when the pending report is proven gone.
                                    let released = server.protocol_reporters.foreground_returned(
                                        &id,
                                        observation,
                                        sampled_markers.get(&id).copied().flatten(),
                                        alone_after,
                                        || {
                                            server
                                                .terminal_service
                                                .get_session(&id)
                                                .and_then(|session| foreground_marker(&session))
                                        },
                                    );
                                    if server.terminal_service.get_session(&id).is_some() {
                                        // The mirror drops only records applied before this
                                        // listing was requested (or the released report): one
                                        // parsed since may belong to a program it never saw.
                                        let through = requested_revisions
                                            .get(&id)
                                            .copied()
                                            .unwrap_or(0)
                                            .max(released.unwrap_or(0));
                                        // The agent the listing proved, for a sighting edge.
                                        let sighted = match observation {
                                            Some(
                                                crate::terminal::foreground::Foreground::Agent {
                                                    agent,
                                                    ..
                                                },
                                            ) => Some(agent),
                                            _ => None,
                                        };
                                        match edge {
                                        Some(crate::terminal::foreground::AgentProcessEdge::Released) => {
                                            server.agent_states.release_foreground(&id);
                                            if server.session_service.agent_control_failed(&id) {
                                                publish_failed_session(&server, &id);
                                            }
                                            server.session_service.release_provider_claim(&id);
                                            server.program_exited(&id, through);
                                        }
                                        Some(crate::terminal::foreground::AgentProcessEdge::Observed) => {
                                            server.agent_states.observe_foreground_agent(&id, sighted, false);
                                        }
                                        // A different agent took the pane with no prompt in
                                        // between: end the previous agent exactly as a release
                                        // would, then record the new one as the pane's identity.
                                        Some(crate::terminal::foreground::AgentProcessEdge::Replaced) => {
                                            server.agent_states.release_foreground(&id);
                                            if server.session_service.agent_control_failed(&id) {
                                                publish_failed_session(&server, &id);
                                            }
                                            server.session_service.release_provider_claim(&id);
                                            server.program_exited(&id, through);
                                            server.agent_states.observe_foreground_agent(&id, sighted, true);
                                        }
                                        None if released.is_some() => {
                                            server.program_exited(&id, through)
                                        }
                                        None => {}
                                    }
                                        let agent =
                                            if server.session_service.session_agent_released(&id) {
                                                Some(PaneAgent::Left)
                                            } else {
                                                transitions
                                                    .get(&id)
                                                    .filter(|transition| transition.holds_agent())
                                                    .map(|_| PaneAgent::Listed)
                                            };
                                        server.remote_state.note_pane_agent(&id, agent);
                                    }
                                }
                                Err(error) => {
                                    tracing::debug!(session_id = id, %error, "foreground inspection unavailable; holding state")
                                }
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "foreground observer failed; holding state")
                    }
                }
                wake_at = next_foreground_wake(
                    tokio::time::Instant::now(),
                    &watches,
                    &probes,
                    last_snapshot_at,
                    last_marker_change,
                );
            }
        });
    }
}
