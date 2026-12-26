//! The paired hosts' agent sessions on the desktop panel stream.
//!
//! The daemon's [`PairedFleetWatcher`] follows every paired host; this forwards its changes to
//! the desktop as `supervisor_panel_event` frames, whatever the hub or the supervisor lease is
//! doing. The frames go to the desktop sink only: the owner panel channel would echo them to the
//! paired hosts' own sockets, and each host already pushes its own sessions to the phone.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use ferryx_hub_proto::supervisor::panel_contract::{
    AttentionGroup, FleetSession, HealthKind, SessionRef,
};
use tokio::sync::broadcast;

use super::{emit_panel_resync, DaemonServer, SUPERVISOR_PANEL_EVENT};
use crate::daemon::protocol::DaemonRemoteEvent;
use crate::paired_host::fleet_watcher::{FleetChange, PairedFleetWatcher};

/// What a panel row shows of a paired session. Rows whose fingerprint did not move are not sent
/// again: the screen clock, the event sequence and the read time change without the row looking
/// any different.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteSessionFingerprint {
    lease_expires_at_ms: Option<i64>,
    completed_at_ms: Option<i64>,
    last_seen_at_ms: Option<i64>,
    episode_id: Option<String>,
    state: String,
    state_since_ms: Option<i64>,
    stale: bool,
    reason: Option<String>,
    pending_prompt_id: Option<String>,
    attention_group: Option<AttentionGroup>,
    health: Option<HealthKind>,
    host_label: String,
    title: String,
    cwd: String,
    branch: Option<String>,
    workspace_id: Option<String>,
    last_assistant_line: Option<String>,
    summary_text: Option<String>,
}

fn remote_fingerprint(session: &FleetSession) -> RemoteSessionFingerprint {
    RemoteSessionFingerprint {
        lease_expires_at_ms: session.lease_expires_at_ms,
        completed_at_ms: session.completed_at_ms,
        last_seen_at_ms: session.last_seen_at_ms,
        episode_id: session.episode_id.clone(),
        state: session.state.clone(),
        state_since_ms: session.state_since_ms,
        stale: session.stale,
        reason: session.reason.clone(),
        pending_prompt_id: session
            .pending_prompt
            .as_ref()
            .map(|prompt| prompt.prompt_id.clone()),
        attention_group: session.attention.as_ref().map(|attention| attention.group),
        health: session.health.clone(),
        host_label: session.host_label.clone(),
        title: session.title.clone(),
        cwd: session.cwd.clone(),
        branch: session.branch.clone(),
        workspace_id: session.workspace_id.clone(),
        last_assistant_line: session.last_assistant_line.clone(),
        summary_text: session.summary_text.clone(),
    }
}

/// Computes which paired-host sessions appeared or changed since `previous`, updating `previous`
/// in place so unchanged ticks emit zero frames. A session of a host in `succeeded` that `next`
/// no longer holds is removed.
pub(crate) fn diff_remote_fleet_sessions(
    previous: &mut HashMap<SessionRef, RemoteSessionFingerprint>,
    next: &[FleetSession],
    succeeded: &HashSet<String>,
) -> (Vec<FleetSession>, Vec<SessionRef>) {
    let mut changed = Vec::new();
    let next_refs: HashSet<_> = next
        .iter()
        .map(|session| session.session_ref.clone())
        .collect();
    let removed: Vec<_> = previous
        .keys()
        .filter(|reference| {
            succeeded.contains(reference.host_id()) && !next_refs.contains(*reference)
        })
        .cloned()
        .collect();
    for reference in &removed {
        previous.remove(reference);
    }
    for session in next {
        let fp = remote_fingerprint(session);
        let moved = previous
            .get(&session.session_ref)
            .is_none_or(|old| *old != fp);
        if moved {
            changed.push(session.clone());
        }
        previous.insert(session.session_ref.clone(), fp);
    }
    (changed, removed)
}

impl DaemonServer {
    /// Starts sending this daemon's paired fleet changes to the desktop. The subscription is
    /// taken before the task starts; rows the watcher held before it are sent from its snapshot.
    pub(super) fn spawn_paired_fleet_forwarder(&self) {
        let Some(watcher) = self.paired_fleet.get() else {
            return;
        };
        ferryx_foundation::task::spawn(forward(
            Arc::downgrade(watcher),
            watcher.subscribe(),
            self.remote_event_tx.clone(),
        ));
    }
}

/// Relays `changes` to `desktop` until the watcher is gone. The watcher is held weakly so this
/// task never keeps its change feed open.
async fn forward(
    watcher: Weak<PairedFleetWatcher>,
    mut changes: broadcast::Receiver<FleetChange>,
    desktop: broadcast::Sender<DaemonRemoteEvent>,
) {
    let mut seen = HashMap::new();
    if !send_snapshot(&watcher, &mut seen, &desktop).await {
        return;
    }
    loop {
        match changes.recv().await {
            Ok(FleetChange::Upserted(session)) => {
                let session = crate::hub_runtime::overlay_paired_session(session).await;
                let fingerprint = remote_fingerprint(&session);
                if seen.get(&session.session_ref) == Some(&fingerprint) {
                    continue;
                }
                seen.insert(session.session_ref.clone(), fingerprint);
                send_session(&desktop, &session);
                tracing::info!(
                    target: "ferryx::panel_latency",
                    stage = "desktop_fwd",
                    session_ref = %session.session_ref,
                    sequence = session.event_sequence,
                    state = %session.state,
                    unix_ms = crate::paired_host::direct_wire::unix_now_ms(),
                );
            }
            Ok(FleetChange::Removed(reference)) => {
                seen.remove(&reference);
                send_removed(&desktop, &reference);
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                emit_panel_resync(&desktop, "pairedFleetLagged");
                if !send_snapshot(&watcher, &mut seen, &desktop).await {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Sends what the watcher's rows changed against `seen`; false once the watcher is gone. The
/// snapshot is authoritative for every host, stale rows included, so a row it lacks is removed.
async fn send_snapshot(
    watcher: &Weak<PairedFleetWatcher>,
    seen: &mut HashMap<SessionRef, RemoteSessionFingerprint>,
    desktop: &broadcast::Sender<DaemonRemoteEvent>,
) -> bool {
    let Some(rows) = watcher.upgrade().map(|watcher| watcher.snapshot()) else {
        return false;
    };
    let mut overlaid = Vec::with_capacity(rows.len());
    for row in rows {
        overlaid.push(crate::hub_runtime::overlay_paired_session(row).await);
    }
    let hosts: HashSet<String> = seen
        .keys()
        .map(|reference| reference.host_id().to_owned())
        .chain(overlaid.iter().map(|session| session.host_id.clone()))
        .collect();
    let (changed, removed) = diff_remote_fleet_sessions(seen, &overlaid, &hosts);
    for gone in removed {
        send_removed(desktop, &gone);
    }
    for session in changed {
        send_session(desktop, &session);
    }
    true
}

fn send_session(desktop: &broadcast::Sender<DaemonRemoteEvent>, session: &FleetSession) {
    send(
        desktop,
        serde_json::json!({
            "type": "panel.session",
            "sessionRef": session.session_ref,
            "session": session,
        }),
    );
}

fn send_removed(desktop: &broadcast::Sender<DaemonRemoteEvent>, reference: &SessionRef) {
    send(
        desktop,
        serde_json::json!({
            "type": "panel.sessionRemoved",
            "sessionRef": reference,
        }),
    );
}

fn send(desktop: &broadcast::Sender<DaemonRemoteEvent>, payload: serde_json::Value) {
    let _ = desktop.send(DaemonRemoteEvent {
        event: SUPERVISOR_PANEL_EVENT.to_owned(),
        payload,
    });
}

#[cfg(test)]
#[path = "paired_fleet_tests.rs"]
mod tests;
