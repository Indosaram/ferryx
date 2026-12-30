//! Moves machines off nodes that should not serve them: a node that went silent or was revoked
//! loses all of them at once, a draining node one at a time. Control alone runs this.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use tokio::time::Instant;

use super::control::node_silence_limit;
use crate::relay_server::RelayState;
use ferryx_account::relay_routes::{
    assign_machine, failover_node_in, list_nodes, NodeDrain, NodeState, RouteError,
};
use ferryx_account::store::store_sqlite::{is_read_only, lease_read, lease_transaction};
use ferryx_foundation::util::now_secs;
use ferryx_remote_core::relay_routes::CONTROL_NODE_ID;

const CHECK_INTERVAL: Duration = Duration::from_secs(5);

fn check_interval() -> Duration {
    static INTERVAL: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *INTERVAL.get_or_init(|| {
        super::node::env_duration_secs("FERRYX_RELAY_NODE_RECOVERY_CHECK_SECS", CHECK_INTERVAL)
    })
}
const DRAIN_CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// A check this late means control itself stood still, so nobody could reach it either.
const LATE_CHECK: Duration = Duration::from_secs(15);
/// The silence limit of a node this process never heard. After a promotion DNS leads the nodes to
/// the old host for a while, so they arrive later than a restart alone explains.
const FIRST_CONTACT_LIMIT: Duration = Duration::from_secs(150);
/// How long a draining node's next machine waits for the previous one to leave.
const DRAIN_STEP_LIMIT: Duration = Duration::from_secs(30);

fn has_routes_for_node(conn: &Connection, node_id: &str) -> Result<bool, RouteError> {
    let mut stmt = conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM machine_routes WHERE node_id = ?1)")
        .map_err(|error| {
            RouteError::Store(format!("Failed to prepare has_routes_for_node: {error}"))
        })?;
    let exists: i64 = stmt
        .query_row(params![node_id], |row| row.get(0))
        .map_err(|error| {
            RouteError::Store(format!("Failed to query has_routes_for_node: {error}"))
        })?;
    Ok(exists != 0)
}

fn count_routes_for_node(conn: &Connection, node_id: &str) -> Result<usize, RouteError> {
    let mut stmt = conn
        .prepare_cached("SELECT COUNT(*) FROM machine_routes WHERE node_id = ?1")
        .map_err(|error| {
            RouteError::Store(format!("Failed to prepare count_routes_for_node: {error}"))
        })?;
    let count: i64 = stmt
        .query_row(params![node_id], |row| row.get(0))
        .map_err(|error| {
            RouteError::Store(format!("Failed to query count_routes_for_node: {error}"))
        })?;
    Ok(count.max(0) as usize)
}

fn first_route_for_node(conn: &Connection, node_id: &str) -> Result<Option<String>, RouteError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT machine_id FROM machine_routes \
             WHERE node_id = ?1 \
             ORDER BY route_epoch ASC, machine_id ASC \
             LIMIT 1",
        )
        .map_err(|error| {
            RouteError::Store(format!("Failed to prepare first_route_for_node: {error}"))
        })?;
    stmt.query_row(params![node_id], |row| row.get(0))
        .optional()
        .map_err(|error| {
            RouteError::Store(format!("Failed to query first_route_for_node: {error}"))
        })
}

/// Watches the nodes of the account store in `data_dir` for as long as this process serves it.
pub fn spawn_node_recovery(relay: RelayState, data_dir: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut recovery = Recovery::new(relay, data_dir);
        loop {
            recovery.check().await;
            let pause = match recovery.drains.is_empty() {
                true => check_interval(),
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

/// How far the current order of a draining node came.
struct Drain {
    order: NodeDrain,
    moving: Option<Move>,
    reported: bool,
}

/// The machine that was moved last.
struct Move {
    machine_id: String,
    route_epoch: u64,
    at: Instant,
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
        ferryx_foundation::blocking::run_blocking(move || Ok(operation(&data_dir)))
            .await
            .map_err(|error| RouteError::Store(error.to_string()))?
    }

    async fn recover(&mut self, now: Instant) -> Result<(), RouteError> {
        let read = self
            .store(|dir| {
                if is_read_only(dir) {
                    return Ok(None);
                }
                lease_read(dir, |conn| Ok(Some(list_nodes(conn)?)))
            })
            .await?;
        let Some(nodes) = read else {
            self.reachable_since.clear();
            self.drains.clear();
            return Ok(());
        };
        for node in nodes {
            let node_id = node.node_id;
            let step = if node.revoked || self.is_silent(&node_id, now) {
                self.drains.remove(&node_id);
                let needs_failover = if node.state != NodeState::Down {
                    true
                } else {
                    let check_id = node_id.clone();
                    self.store(move |dir| {
                        lease_read(dir, |conn| has_routes_for_node(conn, &check_id))
                    })
                    .await?
                };
                if needs_failover {
                    self.fail_over(&node_id).await
                } else {
                    Ok(())
                }
            } else if let Some(order) = node.drain {
                self.drain(&node_id, order, now).await
            } else {
                self.drains.remove(&node_id);
                Ok(())
            };
            // The next check repeats the step; the other nodes do not wait for it.
            if let Err(error) = step {
                tracing::error!(%node_id, %error, "could not move machines off a relay node");
            }
        }
        Ok(())
    }

    fn is_silent(&mut self, node_id: &str, now: Instant) -> bool {
        let reachable_since = *self
            .reachable_since
            .entry(node_id.to_string())
            .or_insert(now);
        let (heard, limit) = match self.relay.nodes().last_heartbeat(node_id) {
            Some(heartbeat) => (heartbeat.max(reachable_since), node_silence_limit()),
            None => (reachable_since, FIRST_CONTACT_LIMIT),
        };
        now.saturating_duration_since(heard) >= limit
    }

    async fn fail_over(&self, node_id: &str) -> Result<(), RouteError> {
        let failed = node_id.to_string();
        let moved = self
            .store(move |dir| failover_node_in(dir, &failed, now_secs()))
            .await?;
        tracing::warn!(%node_id, machines = moved.len(), "relay node is down; its machines moved");
        Ok(())
    }

    /// Moves the node's next machine once the previous one uses its new route or had its time.
    /// Sessions that are open stay open: the operator decides when to stop the node's process.
    async fn drain(
        &mut self,
        node_id: &str,
        order: NodeDrain,
        now: Instant,
    ) -> Result<(), RouteError> {
        let should_report = {
            let begin = || Drain {
                order: order.clone(),
                moving: None,
                reported: false,
            };
            let drain = self.drains.entry(node_id.to_string()).or_insert_with(begin);
            if drain.order != order {
                *drain = begin();
            }
            if !drain.reported && order.is_overdue(now_secs()) {
                drain.reported = true;
                true
            } else {
                false
            }
        };
        if should_report {
            let nodes = self.relay.nodes();
            let held = nodes.held_by(node_id);
            let count_id = node_id.to_string();
            let not_moved = self
                .store(move |dir| lease_read(dir, |conn| count_routes_for_node(conn, &count_id)))
                .await?;
            if not_moved > 0 || !held.is_empty() {
                tracing::warn!(
                    %node_id,
                    not_moved,
                    still_held = ?held,
                    sessions = nodes.loads().get(node_id).and_then(|load| load.sessions),
                    "relay node is still draining"
                );
            }
        }
        // The machine's old channel can outlast the move, for the sessions that are open on it.
        let still_leaving = self
            .drains
            .get(node_id)
            .and_then(|drain| drain.moving.as_ref())
            .is_some_and(|last| {
                now - last.at < DRAIN_STEP_LIMIT
                    && !self.relay.reported_home(&last.machine_id, last.route_epoch)
                    && self
                        .relay
                        .nodes()
                        .admitted(&last.machine_id)
                        .is_some_and(|(holder, _)| holder == node_id)
            });
        if still_leaving {
            return Ok(());
        }
        let lookup_id = node_id.to_string();
        let Some(next) = self
            .store(move |dir| lease_read(dir, |conn| first_route_for_node(conn, &lookup_id)))
            .await?
        else {
            return Ok(());
        };
        let target = order.target_node_id;
        let moved = self
            .store(move |dir| {
                lease_transaction(dir, |tx| {
                    match assign_machine(tx, &next, &target, now_secs()) {
                        // The target takes no machines any more.
                        Err(
                            RouteError::NodeDraining(_)
                            | RouteError::NodeDown(_)
                            | RouteError::NodeRevoked(_),
                        ) => assign_machine(tx, &next, CONTROL_NODE_ID, now_secs()),
                        assigned => assigned,
                    }
                })
            })
            .await?;
        tracing::info!(
            machine_id = %moved.machine_id,
            from = %node_id,
            to = %moved.node_id,
            route_epoch = moved.route_epoch,
            "relay node drain moved a machine"
        );
        if let Some(drain) = self.drains.get_mut(node_id) {
            drain.moving = Some(Move {
                machine_id: moved.machine_id,
                route_epoch: moved.route_epoch,
                at: now,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
