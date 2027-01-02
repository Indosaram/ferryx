//! The path carrying this session's media and why, published to every subscribed viewer.
//!
//! The client is the only side that knows its whole route, so the state stays in this process:
//! viewers subscribe with [`ClientSession::subscribe_stream_path`] and nothing is sent to the
//! host, which may not know `ControlMessageType::StreamState`.

use std::sync::Mutex;

use ferryx_rd_proto::{StreamPath, StreamStateUpdate};
use tokio::sync::watch;

use super::{ClientSession, SessionError};
use crate::AbrProfile;

/// Why media uses its current path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPathReason {
    DirectConnected,
    DirectTunnel,
    TunnelUpgradedToDirect,
    DirectUpgraded,
    RelayTunnel,
    TunnelFellBackToRelay,
    RelayResumed,
    DirectConnectFailed,
    DirectConnectSlow,
    DirectNotOffered,
    DirectProbeFailed,
    DirectSlow,
    DirectUnverified,
    DirectStalled,
    DirectSilent,
    DirectEchoesUnanswered,
}

impl StreamPathReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectConnected => "direct connected",
            Self::DirectTunnel => "direct tunnel",
            Self::TunnelUpgradedToDirect => "tunnel upgraded to direct",
            Self::DirectUpgraded => "direct upgraded",
            Self::RelayTunnel => "relay tunnel",
            Self::TunnelFellBackToRelay => "tunnel fell back to relay",
            Self::RelayResumed => "relay resumed",
            Self::DirectConnectFailed => "direct connect failed",
            Self::DirectConnectSlow => "direct connect slower than relay",
            Self::DirectNotOffered => "direct not offered by host",
            Self::DirectProbeFailed => "direct probe failed",
            Self::DirectSlow => "direct slower than tunnel",
            Self::DirectUnverified => "direct not verified",
            Self::DirectStalled => "direct stalled",
            Self::DirectSilent => "direct silent",
            Self::DirectEchoesUnanswered => "direct echoes unanswered",
        }
    }
}

/// Whether the published path is carrying media now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamLink {
    Connected,
    /// The channel dropped; the path is the last known one.
    Reconnecting,
    /// The session ended; the path is the last known one.
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPathState {
    pub update: StreamStateUpdate,
    pub link: StreamLink,
}

/// The path under any direct UDP upgrade.
#[derive(Clone, Copy)]
struct BasePath {
    path: StreamPath,
    reason: StreamPathReason,
    /// The caller's tunnel, whose route the caller reports through the ABR profile.
    tunnel: bool,
}

#[derive(Default)]
struct Route {
    /// Set while the connection being made dials this session's own relay bridge.
    relay_dial: Option<StreamPathReason>,
    base: Option<BasePath>,
    upgraded: bool,
}

pub(super) struct StreamPathCollector {
    /// Held while publishing, so viewers see changes in the order they happened.
    route: Mutex<Route>,
    viewers: watch::Sender<Option<StreamPathState>>,
}

impl Default for StreamPathCollector {
    fn default() -> Self {
        Self {
            route: Mutex::default(),
            viewers: watch::Sender::new(None),
        }
    }
}

impl StreamPathCollector {
    pub(super) fn dialing_relay(&self, reason: Option<StreamPathReason>) {
        self.route().relay_dial = reason;
    }

    /// The session is ready. A `loopback` media address belongs to a tunnel whose route
    /// `profile` names.
    pub(super) fn connected(&self, loopback: bool, profile: AbrProfile) {
        let mut route = self.route();
        let base = match route.relay_dial.take() {
            Some(reason) => BasePath {
                path: StreamPath::Relay,
                reason,
                tunnel: false,
            },
            None if loopback => tunnel_base(route.base, profile),
            None => BasePath {
                path: StreamPath::Direct,
                reason: StreamPathReason::DirectConnected,
                tunnel: false,
            },
        };
        route.base = Some(base);
        route.upgraded = false;
        self.publish(base.path, base.reason, Some(StreamLink::Connected));
    }

    /// The caller's tunnel moved to the route `profile` names. While the link is down the next
    /// [`Self::connected`] reports it instead.
    pub(super) fn tunnel_route(&self, profile: AbrProfile) {
        let mut route = self.route();
        let Some(base) = route.base.filter(|base| base.tunnel) else {
            return;
        };
        if self.link() != Some(StreamLink::Connected) || base.path == path_of(profile) {
            return;
        }
        let base = tunnel_base(Some(base), profile);
        route.base = Some(base);
        if !route.upgraded {
            self.publish(base.path, base.reason, None);
        }
    }

    /// Media moved to a direct UDP path.
    pub(super) fn upgraded(&self) {
        let mut route = self.route();
        route.upgraded = true;
        self.publish(StreamPath::Direct, StreamPathReason::DirectUpgraded, None);
    }

    /// Media stays on, or returned to, the path under the direct upgrade. `reason` explains a
    /// relay; a tunnel that is itself direct needs no excuse.
    pub(super) fn not_upgraded(&self, reason: StreamPathReason) {
        let mut route = self.route();
        route.upgraded = false;
        let Some(base) = route.base else {
            return;
        };
        let reason = match base.path {
            StreamPath::Direct => base.reason,
            StreamPath::Relay => reason,
        };
        self.publish(base.path, reason, None);
    }

    /// Changes only the link, keeping the last known path and reason.
    pub(super) fn set_link(&self, link: StreamLink) {
        let _route = self.route();
        self.viewers.send_if_modified(|state| match state {
            Some(state) if state.link != link => {
                state.link = link;
                true
            }
            _ => false,
        });
    }

    fn route(&self) -> std::sync::MutexGuard<'_, Route> {
        self.route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn link(&self) -> Option<StreamLink> {
        self.viewers.borrow().as_ref().map(|state| state.link)
    }

    /// Callers hold the route lock. `link` of `None` keeps the current one.
    fn publish(&self, path: StreamPath, reason: StreamPathReason, link: Option<StreamLink>) {
        self.viewers.send_if_modified(|state| {
            let link = link
                .or(state.as_ref().map(|state| state.link))
                .unwrap_or(StreamLink::Connected);
            let next = Some(StreamPathState {
                update: StreamStateUpdate {
                    path,
                    reason: reason.as_str().to_owned(),
                },
                link,
            });
            let changed = *state != next;
            *state = next;
            changed
        });
    }
}

fn path_of(profile: AbrProfile) -> StreamPath {
    match profile {
        AbrProfile::Direct => StreamPath::Direct,
        AbrProfile::Relay => StreamPath::Relay,
    }
}

fn tunnel_base(previous: Option<BasePath>, profile: AbrProfile) -> BasePath {
    let path = path_of(profile);
    let previous = previous.filter(|base| base.tunnel);
    let reason = match (previous, path) {
        (Some(previous), _) if previous.path == path => previous.reason,
        (Some(_), StreamPath::Direct) => StreamPathReason::TunnelUpgradedToDirect,
        (Some(_), StreamPath::Relay) => StreamPathReason::TunnelFellBackToRelay,
        (None, StreamPath::Direct) => StreamPathReason::DirectTunnel,
        (None, StreamPath::Relay) => StreamPathReason::RelayTunnel,
    };
    BasePath {
        path,
        reason,
        tunnel: true,
    }
}

impl ClientSession {
    /// The current stream path, or the last known one while the link is down. `None` until the
    /// first connection is ready.
    pub fn stream_path(&self) -> Option<StreamPathState> {
        self.stream_path.viewers.borrow().clone()
    }

    /// A viewer's feed of stream path changes. The current state, if any, counts as unseen, so
    /// the first `changed()` or `has_changed()` delivers it. A slow viewer skips to the latest.
    pub fn subscribe_stream_path(&self) -> watch::Receiver<Option<StreamPathState>> {
        let mut viewer = self.stream_path.viewers.subscribe();
        if viewer.borrow().is_some() {
            viewer.mark_changed();
        }
        viewer
    }

    /// Points the connection being made at this session's own relay bridge.
    pub(super) fn use_relay(
        &self,
        endpoint: (String, u16, u16),
        reason: StreamPathReason,
    ) -> Result<(), SessionError> {
        *self
            .relay_endpoint
            .lock()
            .map_err(|_| SessionError::Poisoned)? = Some(endpoint);
        self.stream_path.dialing_relay(Some(reason));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> (ClientSession, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = super::super::SessionConfig::direct("127.0.0.1", "stream path unit");
        config.pairing_store_path = Some(dir.path().join("pairings.json"));
        (ClientSession::new(config).unwrap(), dir)
    }

    fn state(path: StreamPath, reason: StreamPathReason, link: StreamLink) -> StreamPathState {
        StreamPathState {
            update: StreamStateUpdate {
                path,
                reason: reason.as_str().into(),
            },
            link,
        }
    }

    /// The one unseen state of `viewer`, if any.
    fn next(viewer: &mut watch::Receiver<Option<StreamPathState>>) -> Option<StreamPathState> {
        viewer
            .has_changed()
            .unwrap()
            .then(|| viewer.borrow_and_update().clone())
            .flatten()
    }

    #[test]
    fn every_viewer_gets_the_current_state_on_subscribe_and_each_change_once() {
        let (session, _dir) = session();
        let mut early = session.subscribe_stream_path();
        assert_eq!(next(&mut early), None, "nothing is known before connecting");
        session.stream_path.connected(true, AbrProfile::Direct);
        let direct = state(
            StreamPath::Direct,
            StreamPathReason::DirectTunnel,
            StreamLink::Connected,
        );
        assert_eq!(next(&mut early), Some(direct.clone()));
        let mut late = session.subscribe_stream_path();
        assert_eq!(next(&mut late), Some(direct));

        session.set_abr_profile(AbrProfile::Relay).unwrap();
        session.set_abr_profile(AbrProfile::Relay).unwrap();
        let relay = state(
            StreamPath::Relay,
            StreamPathReason::TunnelFellBackToRelay,
            StreamLink::Connected,
        );
        for viewer in [&mut early, &mut late] {
            assert_eq!(next(viewer), Some(relay.clone()));
            assert_eq!(next(viewer), None, "an unchanged route is not repeated");
        }
    }

    #[test]
    fn a_dropped_channel_keeps_the_last_state_until_the_next_connection() {
        let (session, _dir) = session();
        session.stream_path.set_link(StreamLink::Reconnecting);
        assert_eq!(session.stream_path(), None);
        session.stream_path.connected(true, AbrProfile::Relay);
        session.stream_path.set_link(StreamLink::Reconnecting);
        let held = state(
            StreamPath::Relay,
            StreamPathReason::RelayTunnel,
            StreamLink::Reconnecting,
        );
        assert_eq!(session.stream_path(), Some(held.clone()));
        // The reopened tunnel reports its route before the session is ready again.
        session.set_abr_profile(AbrProfile::Direct).unwrap();
        assert_eq!(session.stream_path(), Some(held));
        session.stream_path.connected(true, AbrProfile::Direct);
        assert_eq!(
            session.stream_path(),
            Some(state(
                StreamPath::Direct,
                StreamPathReason::TunnelUpgradedToDirect,
                StreamLink::Connected,
            ))
        );
        session.disconnect().unwrap();
        assert_eq!(session.stream_path().unwrap().link, StreamLink::Closed);
    }

    #[test]
    fn a_tunnel_route_change_under_a_direct_upgrade_shows_only_after_the_return() {
        let (session, _dir) = session();
        session.stream_path.connected(true, AbrProfile::Direct);
        session.stream_path.upgraded();
        session.set_abr_profile(AbrProfile::Relay).unwrap();
        let update = session.stream_path().unwrap().update;
        assert_eq!(update.path, StreamPath::Direct);
        assert_eq!(update.reason, "direct upgraded");
        session
            .stream_path
            .not_upgraded(StreamPathReason::DirectStalled);
        let update = session.stream_path().unwrap().update;
        assert_eq!(update.path, StreamPath::Relay);
        assert_eq!(update.reason, "direct stalled");
    }

    #[test]
    fn an_own_relay_dial_names_its_reason_and_ignores_the_tunnel_profile() {
        let (session, _dir) = session();
        session
            .use_relay(
                ("127.0.0.1".into(), 1, 2),
                StreamPathReason::DirectConnectFailed,
            )
            .unwrap();
        session.stream_path.connected(true, AbrProfile::Direct);
        let relay = state(
            StreamPath::Relay,
            StreamPathReason::DirectConnectFailed,
            StreamLink::Connected,
        );
        assert_eq!(session.stream_path(), Some(relay.clone()));
        session.set_abr_profile(AbrProfile::Direct).unwrap();
        assert_eq!(session.stream_path(), Some(relay));
        // The next connection that dials no relay is direct again.
        session.stream_path.connected(false, AbrProfile::Direct);
        assert_eq!(
            session.stream_path().unwrap().update.reason,
            "direct connected"
        );
    }
}
