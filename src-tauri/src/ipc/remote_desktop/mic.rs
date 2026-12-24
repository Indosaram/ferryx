//! Which remote desktop pane holds the microphone, and what each pane is told about it.
//!
//! Every viewer session owns a [`MicPane`] around its [`RdMicUplink`]; the [`MicSwitchboard`]
//! keeps at most one of them switched on. Lock order is switchboard, then one pane: a session's
//! receive thread never holds its pane while it takes the switchboard.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;

use super::RdPage;
use crate::ipc::remote_desktop_mic::{MicUnavailable, RdMicState, RdMicUplink};

/// Tauri event carrying [`RdMicStateEvent`].
pub const MIC_STATE_EVENT: &str = "rd-mic-state";
/// An unchanged state is repeated this often, so a viewer that subscribed late catches up.
const REFRESH: Duration = Duration::from_secs(2);

/// The switchboard of every viewer session in this app.
pub static SWITCHBOARD: MicSwitchboard = MicSwitchboard::new();

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RdMicStateEvent {
    pub rd_session_id: String,
    #[serde(flatten)]
    pub state: RdMicState,
}

impl RdMicState {
    /// What a viewer is told once its session is over.
    const ENDED: Self = Self {
        available: false,
        reason: None,
        enabled: false,
        reaching_host: false,
        level_db: None,
        latency_ms: None,
        stats: None,
    };
}

/// Closes a session's microphone and tells the viewer it is off when the session ends, also when
/// the receive thread unwinds.
pub struct MicSessionGuard {
    pane: Arc<MicPane>,
    reporter: Arc<Mutex<MicReporter>>,
}

impl MicSessionGuard {
    pub fn new(pane: Arc<MicPane>, reporter: Arc<Mutex<MicReporter>>) -> Self {
        Self { pane, reporter }
    }
}

impl Drop for MicSessionGuard {
    fn drop(&mut self) {
        self.pane.close();
        self.reporter
            .lock()
            .report(RdMicState::ENDED, Instant::now());
    }
}

/// One session's microphone; empty until the session is connected and after it ends.
#[derive(Default)]
pub struct MicPane {
    uplink: Mutex<Option<RdMicUplink>>,
    /// The uplink's switch, readable without waiting for the pane.
    on: AtomicBool,
    /// The page that shows this session.
    owner: Mutex<Option<RdPage>>,
    /// Set when that page is gone: no microphone is installed after that.
    retired: AtomicBool,
}

impl MicPane {
    /// Runs `action` on the uplink, if the session has one.
    pub fn with<T>(&self, action: impl FnOnce(&mut RdMicUplink) -> T) -> Option<T> {
        let mut uplink = self.uplink.lock();
        let result = uplink.as_mut().map(action);
        self.publish(uplink.as_ref());
        result
    }

    pub fn set_owner(&self, page: RdPage) {
        *self.owner.lock() = Some(page);
    }

    pub fn install(&self, installed: RdMicUplink) {
        let mut uplink = self.uplink.lock();
        if self.retired.load(Ordering::SeqCst) {
            return;
        }
        *uplink = Some(installed);
        self.publish(uplink.as_ref());
    }

    /// Stops the microphone for good: the session is over.
    pub fn close(&self) {
        let closed = {
            let mut uplink = self.uplink.lock();
            // The session may outlive its page, so the host still has to hear that the switch is
            // off. Under the lock, so whoever closes a pane second returns only once it is off.
            if let Some(uplink) = uplink.as_mut() {
                uplink.set_enabled(false);
            }
            self.publish(None);
            uplink.take()
        };
        drop(closed);
    }

    fn publish(&self, uplink: Option<&RdMicUplink>) {
        self.on
            .store(uplink.is_some_and(RdMicUplink::enabled), Ordering::SeqCst);
    }
}

pub struct MicSwitchboard {
    /// Serializes switch changes, which is what keeps a single pane on. No receive loop takes it.
    toggle: Mutex<()>,
    /// Held only to read or change the list, never while a pane is waited for.
    panes: Mutex<Vec<Weak<MicPane>>>,
}

impl MicSwitchboard {
    pub const fn new() -> Self {
        Self {
            toggle: Mutex::new(()),
            panes: Mutex::new(Vec::new()),
        }
    }

    pub fn pane(&self) -> Arc<MicPane> {
        let pane = Arc::new(MicPane::default());
        let mut panes = self.panes.lock();
        panes.retain(|known| known.strong_count() > 0);
        panes.push(Arc::downgrade(&pane));
        pane
    }

    /// Turns `pane`'s microphone on or off. Turning it on turns every other pane's off first;
    /// concurrent calls are serialized, so the last one wins and only one stays on. A pane whose
    /// host rules the microphone out takes it from nobody. `None` when the pane has no microphone.
    pub fn set_enabled(&self, pane: &Arc<MicPane>, enabled: bool) -> Option<()> {
        let _toggle = self.toggle.lock();
        if enabled {
            if !pane.with(|uplink| uplink.host_allows())? {
                return Some(());
            }
            for other in self.others(pane) {
                other.with(|uplink| uplink.set_enabled(false));
            }
        }
        pane.with(|uplink| uplink.set_enabled(enabled))
    }

    /// What `pane`'s viewer shows: its uplink's state, plus whether another pane holds the
    /// microphone. That reason leaves the pane available, because switching it on takes over.
    pub fn state(&self, pane: &Arc<MicPane>) -> Option<RdMicState> {
        let mut state = pane.with(|uplink| uplink.state())?;
        if state.reason.is_none()
            && !state.enabled
            && self
                .others(pane)
                .iter()
                .any(|other| other.on.load(Ordering::SeqCst))
        {
            state.reason = Some(MicUnavailable::OtherPaneActive);
        }
        Some(state)
    }

    /// Stops, for good, the microphones of the sessions shown by pages that `page` replaced.
    pub fn close_pages_before(&self, page: &RdPage) {
        let panes: Vec<_> = self.panes.lock().iter().filter_map(Weak::upgrade).collect();
        for pane in panes {
            let replaced = pane
                .owner
                .lock()
                .as_ref()
                .is_some_and(|owner| owner.is_replaced_by(page));
            if replaced {
                pane.retired.store(true, Ordering::SeqCst);
                pane.close();
            }
        }
    }

    fn others(&self, pane: &Arc<MicPane>) -> Vec<Arc<MicPane>> {
        self.panes
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|other| !Arc::ptr_eq(other, pane))
            .collect()
    }
}

impl Default for MicSwitchboard {
    fn default() -> Self {
        Self::new()
    }
}

/// Sends a pane's state to its viewer when it changes, and again every [`REFRESH`].
#[derive(Default)]
pub struct MicReporter {
    listener: Option<Box<dyn Fn(RdMicState) + Send>>,
    last: Option<(RdMicState, Instant)>,
}

impl MicReporter {
    pub fn listen(&mut self, listener: impl Fn(RdMicState) + Send + 'static) {
        self.listener = Some(Box::new(listener));
        self.last = None;
    }

    pub fn report(&mut self, state: RdMicState, now: Instant) {
        let Some(listener) = &self.listener else {
            return;
        };
        if self
            .last
            .as_ref()
            .is_some_and(|(last, at)| *last == state && now.duration_since(*at) < REFRESH)
        {
            return;
        }
        listener(state.clone());
        self.last = Some((state, now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    use ferryx_rd_app::SessionError;
    use ferryx_rd_proto::{MicFrame, MicSinkState};
    use ferryx_rd_render::AudioQueue;

    use crate::ipc::remote_desktop_mic::MicTransport;

    use crate::ipc::remote_desktop_mic::tests::{granted, speech, uplink, FakeMic, LoopbackHost};

    fn connected(board: &MicSwitchboard) -> (Arc<MicPane>, Arc<LoopbackHost>, FakeMic) {
        let pane = board.pane();
        let (mut uplink, host, mic) = uplink(true);
        uplink.on_status(granted(MicSinkState::Ready));
        pane.install(uplink);
        (pane, host, mic)
    }

    fn settle(pane: &MicPane) {
        pane.with(|uplink| uplink.settle(Instant::now()));
    }

    fn state(board: &MicSwitchboard, pane: &Arc<MicPane>) -> RdMicState {
        board.state(pane).expect("the pane has a microphone")
    }

    #[test]
    fn switching_one_pane_on_switches_the_other_off_and_says_why() {
        let board = MicSwitchboard::new();
        let (first, first_host, first_mic) = connected(&board);
        let (second, second_host, _second_mic) = connected(&board);
        assert_eq!(state(&board, &second).reason, None);

        board.set_enabled(&first, true).unwrap();
        settle(&first);
        assert!(first_mic.push(0, 20, speech));
        let sent = first_host.frames().len();
        assert!(sent > 0);
        assert_eq!(state(&board, &first).reason, None);
        let waiting = state(&board, &second);
        assert_eq!(waiting.reason, Some(MicUnavailable::OtherPaneActive));
        assert!(waiting.available && !waiting.enabled);

        board.set_enabled(&second, true).unwrap();
        first_mic.push(20, 20, speech);
        assert_eq!(
            first_host.frames().len(),
            sent,
            "the old pane stops at once"
        );
        first.with(|uplink| uplink.flush_states());
        second.with(|uplink| uplink.flush_states());
        assert_eq!(first_host.states(), vec![true, false]);
        assert_eq!(second_host.states(), vec![true]);
        assert!(state(&board, &second).enabled);
        assert_eq!(
            state(&board, &first).reason,
            Some(MicUnavailable::OtherPaneActive)
        );
    }

    #[test]
    fn two_panes_switching_on_at_once_leave_exactly_one_on() {
        let board = MicSwitchboard::new();
        let (first, ..) = connected(&board);
        let (second, ..) = connected(&board);
        for round in 0..100 {
            let start = Barrier::new(2);
            std::thread::scope(|scope| {
                for pane in [&first, &second] {
                    let (board, start) = (&board, &start);
                    scope.spawn(move || {
                        start.wait();
                        board.set_enabled(pane, true).unwrap();
                    });
                }
            });
            let on = [&first, &second]
                .iter()
                .filter(|pane| state(&board, pane).enabled)
                .count();
            assert_eq!(on, 1, "round {round}");
        }
    }

    #[test]
    fn a_pane_its_host_refuses_takes_the_microphone_from_nobody() {
        let board = MicSwitchboard::new();
        let (holder, ..) = connected(&board);
        board.set_enabled(&holder, true).unwrap();
        let refused = board.pane();
        refused.install(uplink(true).0);

        board.set_enabled(&refused, true).unwrap();

        assert!(state(&board, &holder).enabled);
        assert_eq!(
            state(&board, &refused).reason,
            Some(MicUnavailable::NotGranted)
        );
    }

    #[test]
    fn ending_the_holding_session_frees_the_microphone() {
        let board = MicSwitchboard::new();
        let (holder, ..) = connected(&board);
        let (other, ..) = connected(&board);
        board.set_enabled(&holder, true).unwrap();

        holder.close();

        assert_eq!(state(&board, &other).reason, None);
        assert_eq!(board.set_enabled(&holder, true), None);
    }

    #[test]
    fn a_state_is_reported_on_change_and_repeated_for_late_viewers() {
        let board = MicSwitchboard::new();
        let (pane, ..) = connected(&board);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let mut reporter = MicReporter::default();
        reporter.listen(move |state| sink.lock().push(state.enabled));
        let now = Instant::now();

        reporter.report(state(&board, &pane), now);
        reporter.report(state(&board, &pane), now + REFRESH / 2);
        assert_eq!(*seen.lock(), [false]);
        reporter.report(state(&board, &pane), now + REFRESH);
        board.set_enabled(&pane, true).unwrap();
        reporter.report(state(&board, &pane), now + REFRESH);
        assert_eq!(*seen.lock(), [false, false, true]);
    }

    #[test]
    fn a_failed_device_stays_on_until_the_viewer_or_another_pane_switches_it_off() {
        let board = MicSwitchboard::new();
        let (first, _, first_mic) = connected(&board);
        let (second, ..) = connected(&board);
        board.set_enabled(&first, true).unwrap();
        settle(&first);
        first_mic.unplug();
        first.with(|uplink| uplink.poll(Instant::now()));
        let failing = state(&board, &first);
        assert_eq!(failing.reason, Some(MicUnavailable::DeviceError));
        assert!(failing.enabled, "the backend keeps retrying");

        board.set_enabled(&first, false).unwrap();
        assert_eq!(state(&board, &first).reason, None);

        board.set_enabled(&first, true).unwrap();
        settle(&first);
        first_mic.unplug();
        first.with(|uplink| uplink.poll(Instant::now()));
        board.set_enabled(&second, true).unwrap();
        assert_eq!(
            state(&board, &first).reason,
            Some(MicUnavailable::OtherPaneActive),
            "an old device failure does not hide the other pane"
        );
    }

    /// A link whose control channel stalls until released.
    struct StalledHost {
        epoch: Instant,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl MicTransport for StalledHost {
        fn send_mic_frame(&self, _frame: &MicFrame) -> Result<(), SessionError> {
            Ok(())
        }

        fn send_mic_state(&self, _enabled: bool) -> Result<(), SessionError> {
            // Returns when the test drops the sender.
            let _ = self.release.lock().recv();
            Ok(())
        }

        fn clock_epoch(&self) -> Result<Instant, SessionError> {
            Ok(self.epoch)
        }
    }

    #[test]
    fn a_stalled_link_in_one_pane_blocks_no_other_pane() {
        let board = Arc::new(MicSwitchboard::new());
        let (release, stalled) = std::sync::mpsc::channel();
        let slow = board.pane();
        let mut slow_uplink = RdMicUplink::new(
            Arc::new(StalledHost {
                epoch: Instant::now(),
                release: Mutex::new(stalled),
            }),
            Arc::new(FakeMic::default()),
            AudioQueue::default(),
            true,
        )
        .unwrap();
        slow_uplink.on_status(granted(MicSinkState::Ready));
        slow.install(slow_uplink);
        let (other, ..) = connected(&board);
        let (done, finished) = std::sync::mpsc::channel();
        let toggles = std::thread::spawn({
            let (board, slow, other) = (Arc::clone(&board), Arc::clone(&slow), Arc::clone(&other));
            move || {
                board.set_enabled(&slow, true).unwrap();
                board.set_enabled(&other, true).unwrap();
                let on = (state(&board, &slow).enabled, state(&board, &other).enabled);
                done.send(on).unwrap();
            }
        });

        let on = finished.recv_timeout(std::time::Duration::from_secs(10));
        drop(release);
        toggles.join().unwrap();

        assert_eq!(on, Ok((false, true)), "nothing waited for the stalled link");
    }

    fn page(window_label: &str, generation: u64) -> RdPage {
        RdPage {
            window_label: window_label.to_owned(),
            generation,
        }
    }

    #[test]
    fn replacing_a_page_stops_its_sessions_and_no_others() {
        let board = MicSwitchboard::new();
        let (closed, _, closed_mic) = connected(&board);
        let (other_window, ..) = connected(&board);
        let (next_page, ..) = connected(&board);
        closed.set_owner(page("popout", 1));
        other_window.set_owner(page("main", 1));
        next_page.set_owner(page("popout", 2));
        board.set_enabled(&closed, true).unwrap();
        settle(&closed);
        assert!(closed_mic.is_open());
        let stream_closed = closed_mic.watch_close();

        board.close_pages_before(&page("popout", 2));

        stream_closed
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the capture stream closes");
        assert_eq!(board.set_enabled(&closed, true), None);
        closed.install(uplink(true).0);
        assert_eq!(
            board.state(&closed),
            None,
            "a late connect installs nothing"
        );
        assert!(board.state(&other_window).is_some());
        assert!(board.state(&next_page).is_some());
    }

    /// Reports each microphone state as the host receives it.
    struct ReportingHost {
        epoch: Instant,
        states: std::sync::mpsc::Sender<bool>,
    }

    impl MicTransport for ReportingHost {
        fn send_mic_frame(&self, _frame: &MicFrame) -> Result<(), SessionError> {
            Ok(())
        }

        fn send_mic_state(&self, enabled: bool) -> Result<(), SessionError> {
            // The test may have stopped listening.
            let _ = self.states.send(enabled);
            Ok(())
        }

        fn clock_epoch(&self) -> Result<Instant, SessionError> {
            Ok(self.epoch)
        }
    }

    #[test]
    fn closing_a_window_tells_the_host_the_microphone_is_off() {
        let board = MicSwitchboard::new();
        let (states, received) = std::sync::mpsc::channel();
        let pane = board.pane();
        let mut live = RdMicUplink::new(
            Arc::new(ReportingHost {
                epoch: Instant::now(),
                states,
            }),
            Arc::new(FakeMic::default()),
            AudioQueue::default(),
            true,
        )
        .unwrap();
        live.on_status(granted(MicSinkState::Ready));
        pane.install(live);
        pane.set_owner(page("popout", 1));
        board.set_enabled(&pane, true).unwrap();
        let next = || received.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(next(), Ok(true));

        board.close_pages_before(&page("popout", 2));

        assert_eq!(next(), Ok(false));
    }

    #[test]
    fn a_session_that_unwinds_reports_off_and_closes_its_microphone() {
        let board = MicSwitchboard::new();
        let (pane, ..) = connected(&board);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let reporter = Arc::new(Mutex::new(MicReporter::default()));
        reporter
            .lock()
            .listen(move |state| sink.lock().push(state.enabled));
        board.set_enabled(&pane, true).unwrap();
        reporter.lock().report(state(&board, &pane), Instant::now());

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = MicSessionGuard::new(Arc::clone(&pane), Arc::clone(&reporter));
            panic!("receive thread failed");
        }));

        assert!(unwound.is_err());
        assert_eq!(*seen.lock(), [true, false]);
        assert_eq!(board.state(&pane), None);
    }

    /// The UI tests and the QA harness render these exact payloads.
    #[test]
    fn the_event_payload_matches_the_ui_fixture() {
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../ui/src/devtools/fixtures/rd-mic-states.json"
        ))
        .unwrap();
        let event = |available, reason, enabled, reaching_host, level_db, latency_ms| {
            serde_json::to_value(RdMicStateEvent {
                rd_session_id: "rd-qa-1".to_owned(),
                state: RdMicState {
                    available,
                    reason,
                    enabled,
                    reaching_host,
                    level_db,
                    latency_ms,
                    stats: None,
                },
            })
            .unwrap()
        };
        use MicUnavailable::*;
        // The states a switched-on or contended microphone reaches come from real panes.
        let payload = |state: RdMicState| {
            event(
                state.available,
                state.reason,
                state.enabled,
                state.reaching_host,
                state.level_db,
                state.latency_ms,
            )
        };
        let board = MicSwitchboard::new();
        let (opening, _, opening_mic) = connected(&board);
        let (_started, release) = opening_mic.hold_next_open();
        board.set_enabled(&opening, true).unwrap();
        let opening_state = state(&board, &opening);
        let (waiting, ..) = connected(&board);
        let waiting_state = state(&board, &waiting);
        release.send(()).unwrap();
        settle(&opening);
        opening_mic.unplug();
        opening.with(|uplink| uplink.poll(Instant::now()));
        let failed_state = state(&board, &opening);
        let mut expected = serde_json::Map::new();
        expected.insert("off".into(), event(true, None, false, false, None, None));
        expected.insert(
            "on".into(),
            event(true, None, true, true, Some(-18.0), Some(35.0)),
        );
        expected.insert("opening".into(), payload(opening_state));
        expected.insert("device_error".into(), payload(failed_state));
        expected.insert("other_pane_active".into(), payload(waiting_state));
        for reason in [
            PeerUnsupported,
            NotGranted,
            NotInstalled,
            NeedsUpdate,
            HostUnsupported,
            PermissionDenied,
        ] {
            let refused = event(false, Some(reason), false, false, None, None);
            let name = refused["reason"].as_str().unwrap().to_owned();
            expected.insert(name, refused);
        }
        assert_eq!(fixtures, serde_json::Value::Object(expected));
    }
}
