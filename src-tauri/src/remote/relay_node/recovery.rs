//! Moves machines off nodes that should not serve them: a node that went silent or was revoked
//! loses all of them at once, a draining node one at a time. Control alone runs this.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use tokio::time::Instant;

use super::control::NODE_SILENCE_LIMIT;
use crate::account::relay_routes::{
    assign_machine_in, failover_node_in, list_nodes, list_routes, NodeState, RelayNodeRecord,
    RouteError, CONTROL_NODE_ID,
};
use crate::account::store::now_secs;
use crate::account::store::store_sqlite::{is_read_only, lease_read};
use crate::remote::relay_server::RelayState;

const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const DRAIN_CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// A check this late means control itself stood still, so nobody could reach it either.
const LATE_CHECK: Duration = Duration::from_secs(15);
/// How long a draining node's next machine waits for the previous one to leave.
const DRAIN_STEP_LIMIT: Duration = Duration::from_secs(30);
const DRAIN_REPORT_AFTER: Duration = Duration::from_secs(600);

/// Watches the nodes of the account store in `data_dir` for as long as this process serves it.
pub fn spawn_node_recovery(relay: RelayState, data_dir: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut recovery = Recovery::new(relay, data_dir);
        loop {
            recovery.check().await;
            let pause = match recovery.drains.is_empty() {
                true => CHECK_INTERVAL,
                false => DRAIN_CHECK_INTERVAL,
            };
            tokio::time::sleep(pause).await;
        }
    })
}

pub(super) struct Recovery {
    relay: RelayState,
    data_dir: PathBuf,
    last_check: Option<Instant>,
    /// Since when each node could have reached this control. The stored heartbeat does not say:
    /// after a restart or a promotion it is old for every node.
    reachable_since: HashMap<String, Instant>,
    drains: HashMap<String, Drain>,
}

struct Drain {
    since: Instant,
    /// The machine that was moved last, and when.
    moving: Option<(String, Instant)>,
    reported: bool,
}

impl Recovery {
    pub(super) fn new(relay: RelayState, data_dir: PathBuf) -> Self {
        Self {
            relay,
            data_dir,
            last_check: None,
            reachable_since: HashMap::new(),
            drains: HashMap::new(),
        }
    }

    pub(super) async fn check(&mut self) {
        let now = Instant::now();
        if self
            .last_check
            .replace(now)
            .is_some_and(|last| now - last > LATE_CHECK)
        {
            self.reachable_since.clear();
        }
        if let Err(error) = self.recover(now).await {
            // Without a store no heartbeat was accepted either.
            self.reachable_since.clear();
            tracing::error!(%error, "could not check the relay nodes");
        }
    }

    async fn store<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&std::path::Path) -> Result<T, RouteError> + Send + 'static,
    ) -> Result<T, RouteError> {
        let data_dir = self.data_dir.clone();
        crate::ipc::run_blocking(move || Ok(operation(&data_dir)))
            .await
            .map_err(|error| RouteError::Store(error.to_string()))?
    }

    async fn recover(&mut self, now: Instant) -> Result<(), RouteError> {
        let read = self
            .store(|dir| {
                if is_read_only(dir) {
                    return Ok(None);
                }
                lease_read(dir, |conn| {
                    Ok(Some((list_nodes(conn)?, list_routes(conn)?)))
                })
            })
            .await?;
        let Some((nodes, routes)) = read else {
            self.reachable_since.clear();
            self.drains.clear();
            return Ok(());
        };
        let mut machines: HashMap<String, Vec<String>> = HashMap::new();
        for route in routes {
            machines
                .entry(route.node_id)
                .or_default()
                .push(route.machine_id);
        }
        for node in nodes {
            let machines = machines.remove(&node.node_id).unwrap_or_default();
            if node.revoked || self.is_silent(&node.node_id, now) {
                self.drains.remove(&node.node_id);
                if node.state != NodeState::Down || !machines.is_empty() {
                    self.fail_over(node.node_id).await?;
                }
            } else if node.state == NodeState::Draining {
                self.drain(node, machines, now).await?;
            } else {
                self.drains.remove(&node.node_id);
            }
        }
        Ok(())
    }

    fn is_silent(&mut self, node_id: &str, now: Instant) -> bool {
        let reachable_since = *self
            .reachable_since
            .entry(node_id.to_string())
            .or_insert(now);
        let heard = self
            .relay
            .nodes()
            .last_heartbeat(node_id)
            .map_or(reachable_since, |heartbeat| heartbeat.max(reachable_since));
        now.saturating_duration_since(heard) >= NODE_SILENCE_LIMIT
    }

    async fn fail_over(&self, node_id: String) -> Result<(), RouteError> {
        let failed = node_id.clone();
        let moved = self
            .store(move |dir| failover_node_in(dir, &failed, now_secs()))
            .await?;
        tracing::warn!(%node_id, machines = moved.len(), "relay node is down; its machines moved");
        Ok(())
    }

    /// Moves the node's next machine once the previous one left the node or had its time.
    async fn drain(
        &mut self,
        node: RelayNodeRecord,
        machines: Vec<String>,
        now: Instant,
    ) -> Result<(), RouteError> {
        let drain = self
            .drains
            .entry(node.node_id.clone())
            .or_insert_with(|| Drain {
                since: now,
                moving: None,
                reported: false,
            });
        let nodes = self.relay.nodes();
        if !drain.reported && now - drain.since >= DRAIN_REPORT_AFTER {
            drain.reported = true;
            let held = nodes.held_by(&node.node_id);
            if !machines.is_empty() || !held.is_empty() {
                tracing::warn!(
                    node_id = %node.node_id,
                    not_moved = machines.len(),
                    still_held = ?held,
                    "relay node is still draining"
                );
            }
        }
        let still_leaving = drain.moving.as_ref().is_some_and(|(machine_id, at)| {
            now - *at < DRAIN_STEP_LIMIT
                && nodes
                    .admitted(machine_id)
                    .is_some_and(|(holder, _)| holder == node.node_id)
        });
        let Some(next) = machines.into_iter().next().filter(|_| !still_leaving) else {
            return Ok(());
        };
        drain.moving = Some((next.clone(), now));
        self.store(move |dir| assign_machine_in(dir, &next, CONTROL_NODE_ID, now_secs()))
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
