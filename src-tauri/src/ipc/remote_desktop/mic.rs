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

/// One session's microphone; empty until the session is connected and after it ends.
#[derive(Default)]
pub struct MicPane {
    uplink: Mutex<Option<RdMicUplink>>,
    /// The uplink's switch, readable without waiting for the pane.
    on: AtomicBool,
}

impl MicPane {
    /// Runs `action` on the uplink, if the session has one.
    pub fn with<T>(&self, action: impl FnOnce(&mut RdMicUplink) -> T) -> Option<T> {
        let mut uplink = self.uplink.lock();
        let result = uplink.as_mut().map(action);
        self.publish(uplink.as_ref());
        result
    }

    pub fn install(&self, installed: RdMicUplink) {
        let mut uplink = self.uplink.lock();
        *uplink = Some(installed);
        self.publish(uplink.as_ref());
    }

    /// Stops the microphone for good: the session is over.
    pub fn close(&self) {
        let mut uplink = self.uplink.lock();
        uplink.take();
        self.publish(None);
    }

    fn publish(&self, uplink: Option<&RdMicUplink>) {
        self.on
            .store(uplink.is_some_and(RdMicUplink::enabled), Ordering::SeqCst);
    }
}

pub struct MicSwitchboard {
    panes: Mutex<Vec<Weak<MicPane>>>,
}

impl MicSwitchboard {
    pub const fn new() -> Self {
        Self {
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
        let panes = self.panes.lock();
        if enabled {
            if !pane.with(|uplink| uplink.host_allows())? {
                return Some(());
            }
            for other in others(&panes, pane) {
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
            && others(&self.panes.lock(), pane).any(|other| other.on.load(Ordering::SeqCst))
        {
            state.reason = Some(MicUnavailable::OtherPaneActive);
        }
        Some(state)
    }
}

impl Default for MicSwitchboard {
    fn default() -> Self {
        Self::new()
    }
}

fn others<'a>(
    panes: &'a [Weak<MicPane>],
    pane: &'a Arc<MicPane>,
) -> impl Iterator<Item = Arc<MicPane>> + 'a {
    panes
        .iter()
        .filter_map(Weak::upgrade)
        .filter(move |other| !Arc::ptr_eq(other, pane))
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

    use ferryx_rd_proto::MicSinkState;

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

    /// The UI tests and the QA harness render these exact payloads.
    #[test]
    fn the_event_payload_matches_the_ui_fixture() {
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../ui/src/devtools/fixtures/rd-mic-states.json"
        ))
        .unwrap();
        let event = |available, reason, enabled, level_db, latency_ms| {
            serde_json::to_value(RdMicStateEvent {
                rd_session_id: "rd-qa-1".to_owned(),
                state: RdMicState {
                    available,
                    reason,
                    enabled,
                    level_db,
                    latency_ms,
                    stats: None,
                },
            })
            .unwrap()
        };
        use MicUnavailable::*;
        let mut expected = serde_json::Map::new();
        expected.insert("off".into(), event(true, None, false, None, None));
        expected.insert(
            "on".into(),
            event(true, None, true, Some(-18.0), Some(35.0)),
        );
        for reason in [
            PeerUnsupported,
            NotGranted,
            NotInstalled,
            NeedsUpdate,
            HostUnsupported,
            PermissionDenied,
            DeviceError,
            OtherPaneActive,
        ] {
            // A failed open or a busy microphone leaves the switch usable.
            let usable = reason == OtherPaneActive;
            let payload = event(usable, Some(reason), false, None, None);
            let name = payload["reason"].as_str().unwrap().to_owned();
            expected.insert(name, payload);
        }
        assert_eq!(fixtures, serde_json::Value::Object(expected));
    }
}
