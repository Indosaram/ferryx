//! Relay data-node registry and machine route table (schema v11).
//!
//! `route_epoch` values pack `(relay_epoch << 32) | counter` within JavaScript's
//! `Number.MAX_SAFE_INTEGER` (`2^53 - 1`) so epochs stay exact as JSON numbers and never collide
//! across standby promotions. Route rows are never deleted, so the largest stored epoch is the
//! high-water mark every new assignment counts up from.
//!
//! The account store's whole-store save only touches its own tables, so it cannot delete or revert
//! the node and route records.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::http::StatusCode;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::account::service::ApiError;
use crate::account::store::store_sqlite::codec::table_exists;
use crate::account::store::store_sqlite::{lease_read, lease_transaction};
use crate::account::store::{now_secs, random_token, token_hash};
use crate::mcp::config::constant_time_eq;
use crate::remote::relay_client::is_loopback_host;
use crate::remote::relay_server::ForwardKey;

pub mod admin;

pub const CONTROL_NODE_ID: &str = "node-0";

pub const ROUTES_UNSUPPORTED: &str = "ROUTES_UNSUPPORTED";

pub const MAX_SAFE_JS_INTEGER: u64 = (1u64 << 53) - 1;
pub const MAX_SAFE_RELAY_EPOCH: u64 = MAX_SAFE_JS_INTEGER >> 32;

/// How long a drain waits for the node's sessions before it reports what remains. It ends nothing.
pub const DRAIN_REPORT_AFTER_SECS: u64 = 600;

const NODES_TABLE: &str = "relay_nodes";
const ROUTES_TABLE: &str = "machine_routes";
const EPOCH_TABLE: &str = "supervisor_relay_epoch";
const COUNTER_MASK: u64 = 0xFFFF_FFFF;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeState {
    Active,
    Draining,
    Down,
}

impl NodeState {
    fn as_str(self) -> &'static str {
        match self {
            NodeState::Active => "active",
            NodeState::Draining => "draining",
            NodeState::Down => "down",
        }
    }

    fn parse(raw: &str) -> Result<Self, RouteError> {
        match raw {
            "active" => Ok(NodeState::Active),
            "draining" => Ok(NodeState::Draining),
            "down" => Ok(NodeState::Down),
            other => Err(RouteError::Store(format!("unknown node state {other:?}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayNodeRecord {
    pub node_id: String,
    pub origin: String,
    pub state: NodeState,
    /// The node's token was revoked: its stored hash is empty and it stays `down`.
    pub revoked: bool,
    pub last_heartbeat: u64,
    /// Set while the node is `draining`, and kept while it is `down` in between.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<NodeDrain>,
}

/// An operator's order to empty a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeDrain {
    pub target_node_id: String,
    pub started_at: u64,
}

impl NodeDrain {
    pub fn is_overdue(&self, now: u64) -> bool {
        now.saturating_sub(self.started_at) >= DRAIN_REPORT_AFTER_SECS
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredNode {
    pub node: RelayNodeRecord,
    pub token: String,
}

impl std::fmt::Debug for RegisteredNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredNode")
            .field("node", &self.node)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineRouteRecord {
    pub machine_id: String,
    pub node_id: String,
    pub route_epoch: u64,
    pub updated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_origin: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineCapabilityStatus {
    Supported,
    Unsupported,
    Offline,
}

/// Asks the live directory channels whether a machine may be routed to a node.
pub type MachineCapabilityProbe = Arc<dyn Fn(&str) -> MachineCapabilityStatus + Send + Sync>;

/// What a node serves right now, as control knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeLoad {
    /// Machines with a live control channel on the node. For `node-0`, whose channels also carry
    /// the directory, only the machines that are not routed to another node.
    pub machines: u64,
    /// Open relay sessions. `None` for a node whose release does not report them.
    pub sessions: Option<u64>,
}

/// Asks the running relay for the load of every node it hears, `node-0` included, given the
/// stored routes.
pub type NodeLoadProbe =
    Arc<dyn Fn(&[MachineRouteRecord]) -> HashMap<String, NodeLoad> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteError {
    Unsupported,
    InvalidNodeId(String),
    InvalidOrigin(String),
    InvalidMachineId(String),
    NodeAlreadyExists(String),
    OriginAlreadyInUse(String),
    UnknownNode(String),
    NodeRevoked(String),
    NodeDraining(String),
    NodeDown(String),
    HomeRelayUnsupported(String),
    MachineOffline(String),
    StaleEpoch {
        expected: u64,
        presented: u64,
    },
    WrongNode {
        expected_node_id: String,
        presented_node_id: String,
    },
    UnauthorizedNode,
    EpochExhausted,
    ReadOnly,
    Store(String),
}

impl RouteError {
    pub fn code(&self) -> &'static str {
        match self {
            RouteError::Unsupported => ROUTES_UNSUPPORTED,
            RouteError::InvalidNodeId(_) => "INVALID_NODE_ID",
            RouteError::InvalidOrigin(_) => "INVALID_NODE_ORIGIN",
            RouteError::InvalidMachineId(_) => "INVALID_MACHINE_ID",
            RouteError::NodeAlreadyExists(_) => "NODE_ALREADY_EXISTS",
            RouteError::OriginAlreadyInUse(_) => "NODE_ORIGIN_IN_USE",
            RouteError::UnknownNode(_) => "NODE_UNKNOWN",
            RouteError::NodeRevoked(_) => "NODE_REVOKED",
            RouteError::NodeDraining(_) => "NODE_DRAINING",
            RouteError::NodeDown(_) => "NODE_DOWN",
            RouteError::HomeRelayUnsupported(_) => "HOME_RELAY_UNSUPPORTED",
            RouteError::MachineOffline(_) => "MACHINE_OFFLINE",
            RouteError::StaleEpoch { .. } => "ROUTE_STALE_EPOCH",
            RouteError::WrongNode { .. } => "ROUTE_WRONG_NODE",
            RouteError::UnauthorizedNode => "NODE_UNAUTHORIZED",
            RouteError::EpochExhausted => "ROUTE_EPOCH_EXHAUSTED",
            RouteError::ReadOnly => crate::account::store::store_sqlite::READ_ONLY_ERROR_CODE,
            RouteError::Store(_) => "ROUTE_STORE_ERROR",
        }
    }

    pub fn into_api_error(self) -> ApiError {
        match self {
            RouteError::ReadOnly => ApiError::read_only(),
            RouteError::Unsupported => ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                ROUTES_UNSUPPORTED,
                "route tables are missing from this pre-v11 account store",
            ),
            RouteError::InvalidNodeId(msg) => {
                ApiError::new(StatusCode::BAD_REQUEST, "INVALID_NODE_ID", msg)
            }
            RouteError::InvalidOrigin(msg) => {
                ApiError::new(StatusCode::BAD_REQUEST, "INVALID_NODE_ORIGIN", msg)
            }
            RouteError::InvalidMachineId(msg) => {
                ApiError::new(StatusCode::BAD_REQUEST, "INVALID_MACHINE_ID", msg)
            }
            RouteError::NodeAlreadyExists(id) => ApiError::new(
                StatusCode::CONFLICT,
                "NODE_ALREADY_EXISTS",
                format!("relay node '{id}' is already registered"),
            ),
            RouteError::OriginAlreadyInUse(origin) => ApiError::new(
                StatusCode::CONFLICT,
                "NODE_ORIGIN_IN_USE",
                format!("relay node origin '{origin}' is already assigned to another node"),
            ),
            RouteError::UnknownNode(id) => ApiError::new(
                StatusCode::NOT_FOUND,
                "NODE_UNKNOWN",
                format!("relay node '{id}' is not registered"),
            ),
            RouteError::NodeRevoked(id) => ApiError::new(
                StatusCode::CONFLICT,
                "NODE_REVOKED",
                format!("relay node '{id}' has been revoked"),
            ),
            RouteError::NodeDraining(id) => ApiError::new(
                StatusCode::CONFLICT,
                "NODE_DRAINING",
                format!("relay node '{id}' is draining and cannot accept new assignments"),
            ),
            RouteError::NodeDown(id) => ApiError::new(
                StatusCode::CONFLICT,
                "NODE_DOWN",
                format!("relay node '{id}' is down and cannot accept new assignments"),
            ),
            RouteError::HomeRelayUnsupported(machine_id) => ApiError::new(
                StatusCode::CONFLICT,
                "HOME_RELAY_UNSUPPORTED",
                format!("machine '{machine_id}' has not advertised homeRelayV1"),
            ),
            RouteError::MachineOffline(machine_id) => ApiError::new(
                StatusCode::CONFLICT,
                "MACHINE_OFFLINE",
                format!("machine '{machine_id}' does not have an active directory channel"),
            ),
            RouteError::StaleEpoch {
                expected,
                presented,
            } => ApiError::new(
                StatusCode::CONFLICT,
                "ROUTE_STALE_EPOCH",
                format!("stale route epoch {presented}; current route epoch is {expected}"),
            )
            .with_details(serde_json::json!({
                "expectedEpoch": expected,
                "presentedEpoch": presented,
            })),
            RouteError::WrongNode {
                expected_node_id,
                presented_node_id,
            } => ApiError::new(
                StatusCode::CONFLICT,
                "ROUTE_WRONG_NODE",
                format!("machine route targets '{expected_node_id}', not '{presented_node_id}'"),
            )
            .with_details(serde_json::json!({
                "expectedNodeId": expected_node_id,
                "presentedNodeId": presented_node_id,
            })),
            RouteError::UnauthorizedNode => ApiError::new(
                StatusCode::UNAUTHORIZED,
                "NODE_UNAUTHORIZED",
                "invalid node token",
            ),
            RouteError::EpochExhausted => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "ROUTE_EPOCH_EXHAUSTED",
                "route epoch space is exhausted",
            ),
            RouteError::Store(msg) => {
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "ROUTE_STORE_ERROR", msg)
            }
        }
    }
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RouteError::Unsupported => f.write_str(ROUTES_UNSUPPORTED),
            RouteError::InvalidNodeId(msg)
            | RouteError::InvalidOrigin(msg)
            | RouteError::InvalidMachineId(msg)
            | RouteError::Store(msg) => write!(f, "{}: {msg}", self.code()),
            RouteError::NodeAlreadyExists(id)
            | RouteError::UnknownNode(id)
            | RouteError::NodeRevoked(id)
            | RouteError::NodeDraining(id)
            | RouteError::NodeDown(id) => write!(f, "{}: {id}", self.code()),
            RouteError::OriginAlreadyInUse(origin) => write!(f, "{}: {origin}", self.code()),
            RouteError::HomeRelayUnsupported(m) | RouteError::MachineOffline(m) => {
                write!(f, "{}: {m}", self.code())
            }
            RouteError::StaleEpoch {
                expected,
                presented,
            } => write!(
                f,
                "{}: presented {presented} < expected {expected}",
                self.code()
            ),
            RouteError::WrongNode {
                expected_node_id,
                presented_node_id,
            } => write!(
                f,
                "{}: expected {expected_node_id}, got {presented_node_id}",
                self.code()
            ),
            RouteError::UnauthorizedNode | RouteError::EpochExhausted | RouteError::ReadOnly => {
                f.write_str(self.code())
            }
        }
    }
}

impl std::error::Error for RouteError {}

impl From<String> for RouteError {
    fn from(message: String) -> Self {
        if message.starts_with(crate::account::store::store_sqlite::READ_ONLY_ERROR_CODE) {
            return RouteError::ReadOnly;
        }
        RouteError::Store(message)
    }
}

fn sql_error(context: &str) -> impl Fn(rusqlite::Error) -> RouteError + '_ {
    move |error| RouteError::Store(format!("{context}: {error}"))
}

pub fn build_route_epoch(relay_epoch: u64, counter: u64) -> Result<u64, RouteError> {
    if relay_epoch > MAX_SAFE_RELAY_EPOCH || counter == 0 || counter >= COUNTER_MASK {
        return Err(RouteError::EpochExhausted);
    }
    let epoch = (relay_epoch << 32) | counter;
    if epoch > MAX_SAFE_JS_INTEGER {
        return Err(RouteError::EpochExhausted);
    }
    Ok(epoch)
}

pub fn route_epoch_relay(route_epoch: u64) -> u64 {
    route_epoch >> 32
}

pub fn is_valid_node_id(node_id: &str) -> bool {
    if node_id.is_empty() || node_id.len() > 63 {
        return false;
    }
    let bytes = node_id.as_bytes();
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    is_alnum(bytes[0])
        && is_alnum(bytes[bytes.len() - 1])
        && bytes.iter().all(|&b| is_alnum(b) || b == b'-')
}

pub fn is_valid_machine_id(machine_id: &str) -> bool {
    !machine_id.is_empty()
        && machine_id.len() <= 1024
        && !machine_id.starts_with('-')
        && machine_id != "."
        && machine_id != ".."
        && !machine_id.bytes().any(|b| {
            b.is_ascii_whitespace() || b.is_ascii_control() || matches!(b, b'/' | b'\\' | b'~')
        })
}

fn validate_remote_node_id(node_id: &str) -> Result<(), RouteError> {
    if !is_valid_node_id(node_id) {
        return Err(RouteError::InvalidNodeId(format!(
            "invalid nodeId {node_id:?}; expected 1..=63 lowercase ASCII DNS-label characters [a-z0-9-]"
        )));
    }
    if node_id == CONTROL_NODE_ID {
        return Err(RouteError::InvalidNodeId(format!(
            "nodeId '{CONTROL_NODE_ID}' is reserved for the built-in control node"
        )));
    }
    Ok(())
}

fn validate_assign_node_id(node_id: &str) -> Result<(), RouteError> {
    if !is_valid_node_id(node_id) {
        return Err(RouteError::InvalidNodeId(format!(
            "invalid nodeId {node_id:?}; expected 1..=63 lowercase ASCII DNS-label characters [a-z0-9-]"
        )));
    }
    Ok(())
}

fn validate_machine_id(machine_id: &str) -> Result<(), RouteError> {
    if !is_valid_machine_id(machine_id) {
        return Err(RouteError::InvalidMachineId(format!(
            "invalid machineId {machine_id:?}"
        )));
    }
    Ok(())
}

/// Validates and canonicalizes a node's HTTP(S) origin.
///
/// Only `https://` is accepted for non-loopback hosts; `http://` is accepted solely on loopback
/// addresses (`127.0.0.1`, `::1`, `localhost`). Paths, query strings, fragments, and userinfo
/// are rejected. A fully qualified `host.` is the same origin as `host`.
pub fn validate_node_origin(raw: &str) -> Result<String, RouteError> {
    if raw.is_empty() || raw != raw.trim() {
        return Err(RouteError::InvalidOrigin(
            "origin must be a non-empty URL without surrounding whitespace".into(),
        ));
    }
    let mut parsed = parse_origin(raw)?;
    if let Some(host) = parsed.host_str().filter(|host| host.ends_with('.')) {
        let host = host.trim_end_matches('.').to_string();
        parsed.set_host(Some(&host)).map_err(|err| {
            RouteError::InvalidOrigin(format!("invalid origin URL {raw:?}: {err}"))
        })?;
    }
    let scheme = parsed.scheme();
    if !matches!(scheme, "https" | "http") {
        return Err(RouteError::InvalidOrigin(format!(
            "unsupported origin scheme {scheme:?}; expected https (or http on loopback)"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RouteError::InvalidOrigin(
            "origin URL must not contain userinfo".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| RouteError::InvalidOrigin("origin URL is missing a host".into()))?;
    if scheme == "http" && !is_loopback_host(host) {
        return Err(RouteError::InvalidOrigin(format!(
            "plain http origin is allowed only on loopback hosts, got {host:?}"
        )));
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err(RouteError::InvalidOrigin(format!(
            "origin URL must not include a path, got {:?}",
            parsed.path()
        )));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(RouteError::InvalidOrigin(
            "origin URL must not include a query string or fragment".into(),
        ));
    }
    Ok(parsed.origin().ascii_serialization())
}

fn parse_origin(raw: &str) -> Result<Url, RouteError> {
    Url::parse(raw)
        .map_err(|err| RouteError::InvalidOrigin(format!("invalid origin URL {raw:?}: {err}")))
}

/// Where an origin leads: its host, or `None` for any loopback host, and its port.
fn endpoint(origin: &str) -> Result<(Option<String>, Option<u16>), RouteError> {
    let url = parse_origin(origin)?;
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    let host = (!is_loopback_host(host)).then(|| host.to_string());
    Ok((host, url.port_or_known_default()))
}

/// Refuses a valid `origin` that does not fit this control relay: one of control's own origins, or
/// plain http, which control and node may only speak when both are on loopback.
pub fn check_origin_against_control(
    origin: &str,
    control_origins: &[String; 2],
) -> Result<(), RouteError> {
    let node = endpoint(origin)?;
    let mut control_is_loopback = true;
    for control_origin in control_origins {
        let control = endpoint(control_origin)?;
        if control == node {
            return Err(RouteError::InvalidOrigin(format!(
                "origin {origin:?} is the control relay itself"
            )));
        }
        control_is_loopback &= control.0.is_none();
    }
    if origin.starts_with("http://") && !control_is_loopback {
        return Err(RouteError::InvalidOrigin(format!(
            "plain http origin {origin:?} needs a control relay on loopback too"
        )));
    }
    Ok(())
}

fn ensure_route_tables(conn: &Connection) -> Result<(), RouteError> {
    for table in [NODES_TABLE, ROUTES_TABLE, EPOCH_TABLE] {
        if !table_exists(conn, table)? {
            return Err(RouteError::Unsupported);
        }
    }
    Ok(())
}

fn read_relay_epoch(conn: &Connection) -> Result<u64, RouteError> {
    let epoch: Option<i64> = conn
        .query_row("SELECT MAX(epoch) FROM supervisor_relay_epoch", [], |row| {
            row.get(0)
        })
        .map_err(sql_error("Failed to read supervisor relay epoch"))?;
    Ok(epoch.unwrap_or(0) as u64)
}

fn next_route_epoch(conn: &Connection) -> Result<u64, RouteError> {
    let relay_epoch = read_relay_epoch(conn)?;
    let high_water: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(route_epoch), 0) FROM machine_routes",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error("Failed to read max machine route epoch"))?;
    let high_water = high_water.max(0) as u64;
    let counter = match route_epoch_relay(high_water).cmp(&relay_epoch) {
        std::cmp::Ordering::Equal => (high_water & COUNTER_MASK) + 1,
        std::cmp::Ordering::Less => 1,
        std::cmp::Ordering::Greater => return Err(RouteError::EpochExhausted),
    };
    build_route_epoch(relay_epoch, counter)
}

fn node_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(RelayNodeRecord, String)> {
    let state_raw: String = row.get(3)?;
    let state = NodeState::parse(&state_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let token_hash: String = row.get(2)?;
    let drain = match (
        row.get::<_, Option<String>>(5)?,
        row.get::<_, Option<i64>>(6)?,
    ) {
        (Some(target_node_id), Some(started_at)) => Some(NodeDrain {
            target_node_id,
            started_at: started_at.max(0) as u64,
        }),
        _ => None,
    };
    Ok((
        RelayNodeRecord {
            node_id: row.get(0)?,
            origin: row.get(1)?,
            state,
            revoked: token_hash.is_empty(),
            last_heartbeat: row.get::<_, i64>(4)?.max(0) as u64,
            drain,
        },
        token_hash,
    ))
}

fn fetch_node_with_hash(
    conn: &Connection,
    node_id: &str,
) -> Result<Option<(RelayNodeRecord, String)>, RouteError> {
    conn.query_row(
        "SELECT node_id, origin, token_hash, state, last_heartbeat, drain_target, \
         drain_started_at FROM relay_nodes WHERE node_id = ?1",
        params![node_id],
        node_from_row,
    )
    .optional()
    .map_err(sql_error("Failed to query relay_nodes"))
}

fn route_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MachineRouteRecord> {
    Ok(MachineRouteRecord {
        machine_id: row.get(0)?,
        node_id: row.get(1)?,
        route_epoch: row.get::<_, i64>(2)?.max(0) as u64,
        updated_at: row.get::<_, i64>(3)?.max(0) as u64,
        node_origin: row.get(4)?,
    })
}

pub fn register_node(
    conn: &Connection,
    node_id: &str,
    origin: &str,
) -> Result<RegisteredNode, RouteError> {
    ensure_route_tables(conn)?;
    validate_remote_node_id(node_id)?;
    let canonical_origin = validate_node_origin(origin)?;

    if let Some((existing, _)) = fetch_node_with_hash(conn, node_id)? {
        return Err(if existing.revoked {
            RouteError::NodeRevoked(node_id.to_string())
        } else {
            RouteError::NodeAlreadyExists(node_id.to_string())
        });
    }

    let origin_taken: Option<String> = conn
        .query_row(
            "SELECT node_id FROM relay_nodes WHERE origin = ?1 AND token_hash != '' LIMIT 1",
            params![&canonical_origin],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error("Failed to check origin uniqueness"))?;
    if origin_taken.is_some() {
        return Err(RouteError::OriginAlreadyInUse(canonical_origin));
    }

    let raw_token = random_token();
    let hash = token_hash(&raw_token);
    conn.execute(
        "INSERT INTO relay_nodes (node_id, origin, token_hash, state, last_heartbeat) \
         VALUES (?1, ?2, ?3, 'active', 0)",
        params![node_id, &canonical_origin, &hash],
    )
    .map_err(sql_error("Failed to insert relay node"))?;

    Ok(RegisteredNode {
        node: RelayNodeRecord {
            node_id: node_id.to_string(),
            origin: canonical_origin,
            state: NodeState::Active,
            revoked: false,
            last_heartbeat: 0,
            drain: None,
        },
        token: raw_token,
    })
}

/// The stored record of a node whose token has not been revoked.
fn live_node(conn: &Connection, node_id: &str) -> Result<RelayNodeRecord, RouteError> {
    validate_remote_node_id(node_id)?;
    let (node, _) = fetch_node_with_hash(conn, node_id)?
        .ok_or_else(|| RouteError::UnknownNode(node_id.to_string()))?;
    if node.revoked {
        return Err(RouteError::NodeRevoked(node_id.to_string()));
    }
    Ok(node)
}

/// Clears the node's token hash, so its bearer never verifies again, and marks it `down`.
pub fn revoke_node(conn: &Connection, node_id: &str) -> Result<RelayNodeRecord, RouteError> {
    ensure_route_tables(conn)?;
    let mut node = live_node(conn, node_id)?;
    conn.execute(
        "UPDATE relay_nodes SET state = 'down', token_hash = '', drain_target = NULL, \
         drain_started_at = NULL WHERE node_id = ?1",
        params![node_id],
    )
    .map_err(sql_error("Failed to revoke relay node"))?;
    node.state = NodeState::Down;
    node.revoked = true;
    node.drain = None;
    Ok(node)
}

pub fn heartbeat(
    conn: &Connection,
    node_id: &str,
    now: u64,
) -> Result<RelayNodeRecord, RouteError> {
    ensure_route_tables(conn)?;
    let mut node = live_node(conn, node_id)?;
    node.last_heartbeat = node.last_heartbeat.max(now);
    if node.state == NodeState::Down {
        // It was silent and is back. The machines it lost stay where they went, and an order to
        // drain it still stands.
        node.state = match node.drain {
            Some(_) => NodeState::Draining,
            None => NodeState::Active,
        };
    }
    conn.execute(
        "UPDATE relay_nodes SET last_heartbeat = ?1, state = ?2 WHERE node_id = ?3",
        params![node.last_heartbeat as i64, node.state.as_str(), node_id],
    )
    .map_err(sql_error("Failed to update node heartbeat"))?;
    Ok(node)
}

/// Sets the node's state. `draining` drains it to `node-0`; every other state ends its drain.
pub fn set_state(
    conn: &Connection,
    node_id: &str,
    state: NodeState,
) -> Result<RelayNodeRecord, RouteError> {
    if state == NodeState::Draining {
        return drain_node(conn, node_id, CONTROL_NODE_ID, now_secs());
    }
    ensure_route_tables(conn)?;
    let mut node = live_node(conn, node_id)?;
    conn.execute(
        "UPDATE relay_nodes SET state = ?1, drain_target = NULL, drain_started_at = NULL \
         WHERE node_id = ?2",
        params![state.as_str(), node_id],
    )
    .map_err(sql_error("Failed to update node state"))?;
    node.state = state;
    node.drain = None;
    Ok(node)
}

/// Orders the node to give its machines to `target_node_id`. It takes no new assignment from now
/// on. A repeated order replaces the target and starts the wait for its report again.
pub fn drain_node(
    conn: &Connection,
    node_id: &str,
    target_node_id: &str,
    now: u64,
) -> Result<RelayNodeRecord, RouteError> {
    ensure_route_tables(conn)?;
    let mut node = live_node(conn, node_id)?;
    if target_node_id == node_id {
        return Err(RouteError::InvalidNodeId(format!(
            "relay node '{node_id}' cannot drain to itself"
        )));
    }
    assignable_origin(conn, target_node_id)?;
    conn.execute(
        "UPDATE relay_nodes SET state = 'draining', drain_target = ?1, drain_started_at = ?2 \
         WHERE node_id = ?3",
        params![target_node_id, now as i64, node_id],
    )
    .map_err(sql_error("Failed to drain relay node"))?;
    node.state = NodeState::Draining;
    node.drain = Some(NodeDrain {
        target_node_id: target_node_id.to_string(),
        started_at: now,
    });
    Ok(node)
}

pub fn list_nodes(conn: &Connection) -> Result<Vec<RelayNodeRecord>, RouteError> {
    ensure_route_tables(conn)?;
    let mut stmt = conn
        .prepare(
            "SELECT node_id, origin, token_hash, state, last_heartbeat, drain_target, \
             drain_started_at FROM relay_nodes ORDER BY node_id ASC",
        )
        .map_err(sql_error("Failed to prepare list_nodes query"))?;
    let rows = stmt
        .query_map([], node_from_row)
        .map_err(sql_error("Failed to query relay_nodes"))?;
    let mut out = Vec::new();
    for row in rows {
        let (node, _) = row.map_err(sql_error("Failed to decode relay_node row"))?;
        out.push(node);
    }
    Ok(out)
}

pub fn verify_node_token(
    conn: &Connection,
    node_id: &str,
    bearer_token: &str,
) -> Result<RelayNodeRecord, RouteError> {
    ensure_route_tables(conn)?;
    validate_remote_node_id(node_id)?;
    if bearer_token.is_empty() {
        return Err(RouteError::UnauthorizedNode);
    }
    let Some((node, stored_hash)) = fetch_node_with_hash(conn, node_id)? else {
        return Err(RouteError::UnauthorizedNode);
    };
    if node.revoked {
        return Err(RouteError::UnauthorizedNode);
    }
    let presented_hash = token_hash(bearer_token);
    if !constant_time_eq(presented_hash.as_bytes(), stored_hash.as_bytes()) {
        return Err(RouteError::UnauthorizedNode);
    }
    Ok(node)
}

/// The origin of a node that takes assignments; `None` for `node-0`, which always does.
fn assignable_origin(conn: &Connection, node_id: &str) -> Result<Option<String>, RouteError> {
    validate_assign_node_id(node_id)?;
    if node_id == CONTROL_NODE_ID {
        return Ok(None);
    }
    let node = live_node(conn, node_id)?;
    match node.state {
        NodeState::Active => Ok(Some(node.origin)),
        NodeState::Draining => Err(RouteError::NodeDraining(node_id.to_string())),
        NodeState::Down => Err(RouteError::NodeDown(node_id.to_string())),
    }
}

pub fn assign_machine(
    conn: &Connection,
    machine_id: &str,
    node_id: &str,
    now: u64,
) -> Result<MachineRouteRecord, RouteError> {
    ensure_route_tables(conn)?;
    validate_machine_id(machine_id)?;
    let node_origin = assignable_origin(conn, node_id)?;

    let route_epoch = next_route_epoch(conn)?;
    conn.execute(
        "INSERT INTO machine_routes (machine_id, node_id, route_epoch, updated_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(machine_id) DO UPDATE SET \
         node_id = excluded.node_id, route_epoch = excluded.route_epoch, updated_at = excluded.updated_at",
        params![machine_id, node_id, route_epoch as i64, now as i64],
    )
    .map_err(sql_error("Failed to upsert machine route"))?;

    Ok(MachineRouteRecord {
        machine_id: machine_id.to_string(),
        node_id: node_id.to_string(),
        route_epoch,
        updated_at: now,
        node_origin,
    })
}

pub fn get_route(
    conn: &Connection,
    machine_id: &str,
) -> Result<Option<MachineRouteRecord>, RouteError> {
    ensure_route_tables(conn)?;
    validate_machine_id(machine_id)?;
    conn.query_row(
        "SELECT mr.machine_id, mr.node_id, mr.route_epoch, mr.updated_at, \
         CASE WHEN mr.node_id = 'node-0' THEN NULL ELSE rn.origin END \
         FROM machine_routes mr \
         LEFT JOIN relay_nodes rn ON mr.node_id = rn.node_id \
         WHERE mr.machine_id = ?1",
        params![machine_id],
        route_from_row,
    )
    .optional()
    .map_err(sql_error("Failed to read machine route"))
}

/// The data node a machine is routed to.
#[derive(Clone)]
pub(crate) struct HomeNode {
    pub(crate) node_id: String,
    pub(crate) origin: String,
    pub(crate) route_epoch: u64,
    token_hash: String,
}

impl HomeNode {
    pub(crate) fn forward_key(&self) -> ForwardKey {
        ForwardKey::new(self.node_id.clone(), self.token_hash.clone())
    }
}

/// The data node `machine_id` is routed to, unless that is control itself or a node that is down
/// or revoked. A draining node still serves the machines it has.
fn home_node(conn: &Connection, machine_id: &str) -> Result<Option<HomeNode>, RouteError> {
    let Some(route) =
        get_route(conn, machine_id)?.filter(|route| route.node_id != CONTROL_NODE_ID)
    else {
        return Ok(None);
    };
    let node = fetch_node_with_hash(conn, &route.node_id)?;
    Ok(node
        .filter(|(node, _)| !node.revoked && node.state != NodeState::Down)
        .map(|(node, token_hash)| HomeNode {
            node_id: node.node_id,
            origin: node.origin,
            route_epoch: route.route_epoch,
            token_hash,
        }))
}

pub fn list_routes(conn: &Connection) -> Result<Vec<MachineRouteRecord>, RouteError> {
    ensure_route_tables(conn)?;
    let mut stmt = conn
        .prepare(
            "SELECT mr.machine_id, mr.node_id, mr.route_epoch, mr.updated_at, \
             CASE WHEN mr.node_id = 'node-0' THEN NULL ELSE rn.origin END \
             FROM machine_routes mr \
             LEFT JOIN relay_nodes rn ON mr.node_id = rn.node_id \
             ORDER BY mr.route_epoch ASC, mr.machine_id ASC",
        )
        .map_err(sql_error("Failed to prepare list_routes query"))?;
    let rows = stmt
        .query_map([], route_from_row)
        .map_err(sql_error("Failed to query machine_routes"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(sql_error("Failed to decode machine route row"))
}

/// Moves a stored route to `node_id` under a fresh epoch.
fn rewrite_route(
    conn: &Connection,
    machine_id: &str,
    node_id: &str,
    now: u64,
) -> Result<u64, RouteError> {
    let route_epoch = next_route_epoch(conn)?;
    conn.execute(
        "UPDATE machine_routes SET node_id = ?1, route_epoch = ?2, updated_at = ?3 \
         WHERE machine_id = ?4",
        params![node_id, route_epoch as i64, now as i64, machine_id],
    )
    .map_err(sql_error("Failed to rewrite machine route"))?;
    Ok(route_epoch)
}

/// Marks `node_id` down and moves its machines to `node-0`.
pub fn failover_node(
    conn: &Connection,
    node_id: &str,
    now: u64,
) -> Result<Vec<MachineRouteRecord>, RouteError> {
    ensure_route_tables(conn)?;
    validate_remote_node_id(node_id)?;
    let marked = conn
        .execute(
            "UPDATE relay_nodes SET state = 'down' WHERE node_id = ?1",
            params![node_id],
        )
        .map_err(sql_error("Failed to mark node down during failover"))?;
    if marked == 0 {
        return Err(RouteError::UnknownNode(node_id.to_string()));
    }

    list_routes(conn)?
        .into_iter()
        .filter(|route| route.node_id == node_id)
        .map(|route| {
            let route_epoch = rewrite_route(conn, &route.machine_id, CONTROL_NODE_ID, now)?;
            Ok(MachineRouteRecord {
                machine_id: route.machine_id,
                node_id: CONTROL_NODE_ID.to_string(),
                route_epoch,
                updated_at: now,
                node_origin: None,
            })
        })
        .collect()
}

pub fn verify_route_epoch(
    conn: &Connection,
    machine_id: &str,
    node_id: &str,
    presented_epoch: u64,
) -> Result<(), RouteError> {
    ensure_route_tables(conn)?;
    validate_machine_id(machine_id)?;
    validate_assign_node_id(node_id)?;
    match get_route(conn, machine_id)? {
        None => {
            if node_id != CONTROL_NODE_ID {
                return Err(RouteError::WrongNode {
                    expected_node_id: CONTROL_NODE_ID.to_string(),
                    presented_node_id: node_id.to_string(),
                });
            }
            Ok(())
        }
        Some(route) => {
            if route.node_id != node_id {
                return Err(RouteError::WrongNode {
                    expected_node_id: route.node_id,
                    presented_node_id: node_id.to_string(),
                });
            }
            if presented_epoch < route.route_epoch {
                return Err(RouteError::StaleEpoch {
                    expected: route.route_epoch,
                    presented: presented_epoch,
                });
            }
            Ok(())
        }
    }
}

/// Reissues every stored route in the current relay epoch, inside the caller's transaction
/// (`supervisor_lease::bump_relay_epoch`, after it has advanced the epoch).
pub fn reissue_routes(conn: &Connection, now: u64) -> Result<(), RouteError> {
    ensure_route_tables(conn)?;
    if read_relay_epoch(conn)? > MAX_SAFE_RELAY_EPOCH {
        return Err(RouteError::EpochExhausted);
    }
    for route in list_routes(conn)? {
        rewrite_route(conn, &route.machine_id, &route.node_id, now)?;
    }
    Ok(())
}

pub fn register_node_in(
    dir: &Path,
    node_id: &str,
    origin: &str,
) -> Result<RegisteredNode, RouteError> {
    lease_transaction(dir, |tx| register_node(tx, node_id, origin))
}

pub fn revoke_node_in(dir: &Path, node_id: &str) -> Result<RelayNodeRecord, RouteError> {
    lease_transaction(dir, |tx| revoke_node(tx, node_id))
}

pub fn heartbeat_in(dir: &Path, node_id: &str, now: u64) -> Result<RelayNodeRecord, RouteError> {
    lease_transaction(dir, |tx| heartbeat(tx, node_id, now))
}

pub fn set_node_state_in(
    dir: &Path,
    node_id: &str,
    state: NodeState,
) -> Result<RelayNodeRecord, RouteError> {
    lease_transaction(dir, |tx| set_state(tx, node_id, state))
}

pub fn drain_node_in(
    dir: &Path,
    node_id: &str,
    target_node_id: &str,
    now: u64,
) -> Result<RelayNodeRecord, RouteError> {
    lease_transaction(dir, |tx| drain_node(tx, node_id, target_node_id, now))
}

pub fn list_nodes_in(dir: &Path) -> Result<Vec<RelayNodeRecord>, RouteError> {
    lease_read(dir, list_nodes)
}

pub fn assign_machine_in(
    dir: &Path,
    machine_id: &str,
    node_id: &str,
    now: u64,
) -> Result<MachineRouteRecord, RouteError> {
    lease_transaction(dir, |tx| assign_machine(tx, machine_id, node_id, now))
}

pub fn get_route_in(
    dir: &Path,
    machine_id: &str,
) -> Result<Option<MachineRouteRecord>, RouteError> {
    lease_read(dir, |conn| get_route(conn, machine_id))
}

pub(crate) fn home_node_in(dir: &Path, machine_id: &str) -> Result<Option<HomeNode>, RouteError> {
    lease_read(dir, |conn| home_node(conn, machine_id))
}

pub fn list_routes_in(dir: &Path) -> Result<Vec<MachineRouteRecord>, RouteError> {
    lease_read(dir, list_routes)
}

pub fn failover_node_in(
    dir: &Path,
    node_id: &str,
    now: u64,
) -> Result<Vec<MachineRouteRecord>, RouteError> {
    lease_transaction(dir, |tx| failover_node(tx, node_id, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::store::store_sqlite::codec::table_exists;
    use crate::account::store::store_sqlite::schema::{init_schema, CURRENT_SCHEMA_VERSION};
    use crate::account::store::store_sqlite::{
        check_schema_version, open_sqlite_connection, sqlite_store_path, STANDBY_MARKER_FILENAME,
    };
    use crate::account::store::{AccountStore, MachineRecord, UserRecord};
    use crate::account::supervisor_lease;
    use rusqlite::Connection;
    use std::sync::Arc;

    const T0: u64 = 1_700_000_000;

    fn seeded_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        drop(open_sqlite_connection(dir.path()).expect("init sqlite"));
        dir
    }

    #[test]
    fn schema_migration_from_v10_and_newer_schema_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let mut conn = open_sqlite_connection(dir.path()).expect("open");
            conn.execute_batch(
                "INSERT INTO users (user_id, email, created_at) VALUES ('u-v10', 'u@test.local', 1);
                 DROP TABLE machine_routes;
                 DROP TABLE relay_nodes;
                 PRAGMA user_version = 10;",
            )
            .expect("downgrade to v10");
            // A read-only v10 standby skips migration and refuses writes.
            init_schema(&mut conn, true).expect("standby open v10");
            assert!(!table_exists(&conn, NODES_TABLE).unwrap());
            assert!(!table_exists(&conn, ROUTES_TABLE).unwrap());
            assert_eq!(list_nodes(&conn), Err(RouteError::Unsupported));
            assert_eq!(get_route(&conn, "m1"), Err(RouteError::Unsupported));

            init_schema(&mut conn, false).expect("migrate v10 -> v11");
            assert!(table_exists(&conn, NODES_TABLE).unwrap());
            assert!(table_exists(&conn, ROUTES_TABLE).unwrap());
            let version: u32 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, CURRENT_SCHEMA_VERSION);
            let users: i64 = conn
                .query_row(
                    "SELECT count(*) FROM users WHERE user_id = 'u-v10'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(users, 1);
        }

        {
            let mut conn = Connection::open(sqlite_store_path(dir.path())).expect("raw open");
            conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
                .expect("bump user_version");
            let err = init_schema(&mut conn, false).expect_err("init_schema refuses newer");
            assert!(
                err.starts_with(crate::account::store::store_sqlite::SCHEMA_TOO_NEW_ERROR_CODE),
                "{err}"
            );
        }
        let err = check_schema_version(dir.path()).expect_err("newer schema must be refused");
        assert!(
            err.starts_with(crate::account::store::store_sqlite::SCHEMA_TOO_NEW_ERROR_CODE),
            "{err}"
        );
    }

    #[test]
    fn node_token_is_256_bit_stored_only_as_sha256_and_debug_redacted() {
        let dir = seeded_dir();
        let reg = register_node_in(dir.path(), "node-1", "https://node-1.relay.ferryx.dev")
            .expect("register node");
        assert_eq!(reg.token.len(), 64);
        assert!(reg.token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!format!("{reg:?}").contains(&reg.token));

        let conn = open_sqlite_connection(dir.path()).unwrap();
        let stored_hash: String = conn
            .query_row(
                "SELECT token_hash FROM relay_nodes WHERE node_id = 'node-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(stored_hash, reg.token);
        assert_eq!(stored_hash, token_hash(&reg.token));
        assert!(verify_node_token(&conn, "node-1", &reg.token).is_ok());
        assert_eq!(
            verify_node_token(&conn, "node-1", "wrong-token"),
            Err(RouteError::UnauthorizedNode)
        );

        let revoked = revoke_node(&conn, "node-1").expect("revoke");
        assert_eq!((revoked.state, revoked.revoked), (NodeState::Down, true));
        assert_eq!(
            verify_node_token(&conn, "node-1", &reg.token),
            Err(RouteError::UnauthorizedNode)
        );
        let refused = Err(RouteError::NodeRevoked("node-1".into()));
        assert_eq!(heartbeat(&conn, "node-1", T0), refused);
        assert_eq!(set_state(&conn, "node-1", NodeState::Active), refused);
        assert_eq!(revoke_node(&conn, "node-1"), refused);
        assert_eq!(
            register_node(&conn, "node-1", "https://node-1-new.relay.ferryx.dev"),
            Err(RouteError::NodeRevoked("node-1".into()))
        );
    }

    #[test]
    fn register_rejects_reserved_duplicate_and_heartbeat_never_moves_back() {
        let dir = seeded_dir();
        assert!(matches!(
            register_node_in(dir.path(), CONTROL_NODE_ID, "https://node-0.example.com"),
            Err(RouteError::InvalidNodeId(_))
        ));
        register_node_in(dir.path(), "node-1", "https://node-1.example.com").unwrap();
        assert_eq!(
            register_node_in(dir.path(), "node-1", "https://node-other.example.com"),
            Err(RouteError::NodeAlreadyExists("node-1".into()))
        );
        assert_eq!(
            register_node_in(dir.path(), "node-2", "https://node-1.example.com"),
            Err(RouteError::OriginAlreadyInUse(
                "https://node-1.example.com".into()
            ))
        );
        let hb1 = heartbeat_in(dir.path(), "node-1", T0 + 100).unwrap();
        assert_eq!(hb1.last_heartbeat, T0 + 100);
        let hb2 = heartbeat_in(dir.path(), "node-1", T0 + 50).unwrap();
        assert_eq!(hb2.last_heartbeat, T0 + 100);
    }

    #[test]
    fn assign_needs_no_account_and_refuses_unknown_revoked_draining_down() {
        let dir = seeded_dir();
        register_node_in(dir.path(), "node-1", "https://node-1.example.com").unwrap();
        register_node_in(dir.path(), "node-2", "https://node-2.example.com").unwrap();
        register_node_in(dir.path(), "node-3", "https://node-3.example.com").unwrap();

        let route = assign_machine_in(dir.path(), "unaccounted-machine-1", "node-1", T0 + 1)
            .expect("unaccounted machine gets a route");
        assert_eq!(route.route_epoch, build_route_epoch(0, 1).unwrap());
        assert_eq!(
            route.node_origin.as_deref(),
            Some("https://node-1.example.com")
        );

        set_node_state_in(dir.path(), "node-2", NodeState::Draining).unwrap();
        set_node_state_in(dir.path(), "node-3", NodeState::Down).unwrap();
        revoke_node_in(dir.path(), "node-1").unwrap();

        assert_eq!(
            assign_machine_in(dir.path(), "unaccounted-machine-1", "missing-node", T0 + 2),
            Err(RouteError::UnknownNode("missing-node".into()))
        );
        assert_eq!(
            assign_machine_in(dir.path(), "unaccounted-machine-1", "node-1", T0 + 2),
            Err(RouteError::NodeRevoked("node-1".into()))
        );
        assert_eq!(
            assign_machine_in(dir.path(), "unaccounted-machine-1", "node-2", T0 + 2),
            Err(RouteError::NodeDraining("node-2".into()))
        );
        assert_eq!(
            assign_machine_in(dir.path(), "unaccounted-machine-1", "node-3", T0 + 2),
            Err(RouteError::NodeDown("node-3".into()))
        );

        let current = get_route_in(dir.path(), "unaccounted-machine-1")
            .unwrap()
            .unwrap();
        assert_eq!(current.route_epoch, route.route_epoch);
        assert_eq!(current.node_id, "node-1");
        // No refusal consumed an epoch.
        let next = assign_machine_in(dir.path(), "another", CONTROL_NODE_ID, T0 + 3).unwrap();
        assert_eq!(next.route_epoch, route.route_epoch + 1);
    }

    #[test]
    fn a_drain_keeps_its_order_until_the_state_changes() {
        let dir = seeded_dir();
        for id in ["node-1", "node-2"] {
            register_node_in(dir.path(), id, &format!("https://{id}.example.com")).unwrap();
        }
        let drain = |target: &str, now| drain_node_in(dir.path(), "node-1", target, now);
        let stored = || list_nodes_in(dir.path()).unwrap().remove(0);
        assert!(matches!(
            drain("node-1", T0),
            Err(RouteError::InvalidNodeId(_))
        ));
        let unknown = Err(RouteError::UnknownNode("node-3".into()));
        assert_eq!(drain("node-3", T0), unknown);
        assert_eq!(stored().state, NodeState::Active, "nothing changed");

        let ordered = drain("node-2", T0).unwrap();
        assert_eq!(ordered.state, NodeState::Draining);
        let order = NodeDrain {
            target_node_id: "node-2".into(),
            started_at: T0,
        };
        assert_eq!(ordered.drain.as_ref(), Some(&order));
        assert!(!order.is_overdue(T0 + DRAIN_REPORT_AFTER_SECS - 1));
        assert!(order.is_overdue(T0 + DRAIN_REPORT_AFTER_SECS));
        assert_eq!(
            drain_node_in(dir.path(), "node-2", "node-1", T0),
            Err(RouteError::NodeDraining("node-1".into())),
            "two nodes cannot drain into each other"
        );
        heartbeat_in(dir.path(), "node-1", T0 + 5).unwrap();
        assert_eq!(stored().drain, Some(order), "a heartbeat keeps the order");

        let order = drain(CONTROL_NODE_ID, T0 + 9).unwrap().drain.unwrap();
        assert_eq!(order.target_node_id, CONTROL_NODE_ID);
        assert_eq!(order.started_at, T0 + 9);
        set_node_state_in(dir.path(), "node-1", NodeState::Active).unwrap();
        assert_eq!(stored().drain, None);
        let order = drain("node-2", T0).unwrap().drain;
        failover_node_in(dir.path(), "node-1", T0).unwrap();
        assert_eq!(
            (stored().state, stored().drain),
            (NodeState::Down, order.clone())
        );
        heartbeat_in(dir.path(), "node-1", T0 + 60).unwrap();
        assert_eq!(
            (stored().state, stored().drain),
            (NodeState::Draining, order),
            "a silence does not cancel the operator's order"
        );
        drain("node-2", T0).unwrap();
        assert_eq!(revoke_node_in(dir.path(), "node-1").unwrap().drain, None);
        assert_eq!(stored().drain, None);
    }

    #[test]
    fn concurrent_assignments_mint_strictly_increasing_epochs() {
        let dir = seeded_dir();
        register_node_in(dir.path(), "node-1", "https://node-1.example.com").unwrap();
        register_node_in(dir.path(), "node-2", "https://node-2.example.com").unwrap();

        let workers = 8usize;
        let per_worker = 15usize;
        let barrier = Arc::new(std::sync::Barrier::new(workers));
        let path = dir.path().to_path_buf();
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let b = Arc::clone(&barrier);
                let p = path.clone();
                std::thread::spawn(move || {
                    b.wait();
                    let mut epochs = Vec::with_capacity(per_worker);
                    for i in 0..per_worker {
                        // Even rounds contend for one machine, odd rounds add new rows.
                        let machine = if i % 2 == 0 {
                            "m-shared".to_string()
                        } else {
                            format!("m-{w}-{i}")
                        };
                        let node = if (w + i) % 2 == 0 { "node-1" } else { "node-2" };
                        let r = assign_machine_in(&p, &machine, node, T0 + i as u64)
                            .expect("concurrent assign");
                        epochs.push(r.route_epoch);
                    }
                    epochs
                })
            })
            .collect();

        let mut all_epochs = Vec::with_capacity(workers * per_worker);
        let mut last_shared = 0;
        for h in handles {
            let epochs = h.join().expect("worker join");
            assert!(
                epochs.windows(2).all(|pair| pair[0] < pair[1]),
                "{epochs:?}"
            );
            last_shared = epochs.iter().step_by(2).fold(last_shared, |a, &b| a.max(b));
            all_epochs.extend(epochs);
        }
        assert_eq!(
            get_route_in(dir.path(), "m-shared")
                .unwrap()
                .unwrap()
                .route_epoch,
            last_shared
        );
        all_epochs.sort_unstable();
        let expected: Vec<u64> = (1..=(workers * per_worker) as u64)
            .map(|c| build_route_epoch(0, c).unwrap())
            .collect();
        assert_eq!(all_epochs, expected);
    }

    #[test]
    fn stale_epoch_and_wrong_node_are_refused() {
        let dir = seeded_dir();
        register_node_in(dir.path(), "node-1", "https://node-1.example.com").unwrap();
        register_node_in(dir.path(), "node-2", "https://node-2.example.com").unwrap();

        let r1 = assign_machine_in(dir.path(), "m1", "node-1", T0).unwrap();
        let r2 = assign_machine_in(dir.path(), "m1", "node-1", T0 + 1).unwrap();
        assert!(r2.route_epoch > r1.route_epoch);

        let conn = open_sqlite_connection(dir.path()).unwrap();
        assert_eq!(
            verify_route_epoch(&conn, "m1", "node-1", r2.route_epoch),
            Ok(())
        );
        assert_eq!(
            verify_route_epoch(&conn, "m1", "node-1", r1.route_epoch),
            Err(RouteError::StaleEpoch {
                expected: r2.route_epoch,
                presented: r1.route_epoch
            })
        );
        assert_eq!(
            verify_route_epoch(&conn, "m1", "node-2", r2.route_epoch),
            Err(RouteError::WrongNode {
                expected_node_id: "node-1".into(),
                presented_node_id: "node-2".into(),
            })
        );
        assert_eq!(
            verify_route_epoch(&conn, "unassigned-m", "node-1", 1),
            Err(RouteError::WrongNode {
                expected_node_id: "node-0".into(),
                presented_node_id: "node-1".into(),
            })
        );
    }

    #[test]
    fn failover_to_node_0_marks_node_down_and_bumps_epochs() {
        let dir = seeded_dir();
        register_node_in(dir.path(), "node-1", "https://node-1.example.com").unwrap();
        register_node_in(dir.path(), "node-2", "https://node-2.example.com").unwrap();

        let r1 = assign_machine_in(dir.path(), "m1", "node-1", T0).unwrap();
        let r2 = assign_machine_in(dir.path(), "m2", "node-1", T0 + 1).unwrap();
        let r3 = assign_machine_in(dir.path(), "m3", "node-2", T0 + 2).unwrap();

        let moved = failover_node_in(dir.path(), "node-1", T0 + 50).expect("failover");
        assert_eq!(moved.len(), 2);
        assert_eq!(moved[0].machine_id, "m1");
        assert_eq!(moved[0].node_id, CONTROL_NODE_ID);
        assert_eq!(moved[0].node_origin, None);
        assert!(moved[0].route_epoch > r3.route_epoch);
        assert_eq!(moved[1].machine_id, "m2");
        assert_eq!(moved[1].node_id, CONTROL_NODE_ID);
        assert!(moved[1].route_epoch > moved[0].route_epoch);

        assert_eq!(list_nodes_in(dir.path()).unwrap()[0].state, NodeState::Down);
        assert_eq!(
            failover_node_in(dir.path(), "missing", T0),
            Err(RouteError::UnknownNode("missing".into()))
        );
        assert_eq!(get_route_in(dir.path(), "m3").unwrap().unwrap(), r3);
        assert!(moved[0].route_epoch > r1.route_epoch && moved[1].route_epoch > r2.route_epoch);
    }

    #[test]
    fn restored_store_lost_assignment_gets_higher_epoch_after_promotion_including_node_0() {
        let primary = seeded_dir();
        register_node_in(primary.path(), "node-1", "https://node-1.example.com").unwrap();
        register_node_in(primary.path(), "node-2", "https://node-2.example.com").unwrap();

        let base_r1 = assign_machine_in(primary.path(), "m1", "node-1", T0).unwrap();
        assert_eq!(base_r1.route_epoch, build_route_epoch(0, 1).unwrap());

        let standby = tempfile::tempdir().expect("standby");
        std::fs::copy(
            sqlite_store_path(primary.path()),
            sqlite_store_path(standby.path()),
        )
        .expect("copy replica");

        let lost_m1 = assign_machine_in(primary.path(), "m1", "node-2", T0 + 1).unwrap();
        let lost_m2 = assign_machine_in(primary.path(), "m2", "node-1", T0 + 2).unwrap();
        assert_eq!(lost_m1.route_epoch, build_route_epoch(0, 2).unwrap());
        assert_eq!(lost_m2.route_epoch, build_route_epoch(0, 3).unwrap());

        let new_relay_epoch =
            lease_transaction(standby.path(), |tx| supervisor_lease::bump_relay_epoch(tx))
                .expect("bump relay epoch");
        assert_eq!(new_relay_epoch, 1);

        let reissued_m1 = get_route_in(standby.path(), "m1").unwrap().unwrap();
        assert_eq!(route_epoch_relay(reissued_m1.route_epoch), 1);
        assert!(reissued_m1.route_epoch > lost_m1.route_epoch);

        let returned_m1 =
            assign_machine_in(standby.path(), "m1", CONTROL_NODE_ID, T0 + 10).unwrap();
        assert_eq!(returned_m1.node_id, CONTROL_NODE_ID);
        assert!(returned_m1.route_epoch > reissued_m1.route_epoch);
        assert!(returned_m1.route_epoch > lost_m1.route_epoch);

        let returned_m2 =
            assign_machine_in(standby.path(), "m2", CONTROL_NODE_ID, T0 + 11).unwrap();
        assert!(returned_m2.route_epoch > lost_m2.route_epoch);
        assert_eq!(route_epoch_relay(returned_m2.route_epoch), 1);
    }

    #[test]
    fn whole_store_save_and_mutate_never_delete_or_revert_nodes_or_routes() {
        let dir = seeded_dir();
        let stale_store = AccountStore::load(dir.path()).expect("load empty");

        AccountStore::mutate_transaction(dir.path(), |store| {
            store.users.insert(
                "u1".into(),
                UserRecord {
                    user_id: "u1".into(),
                    email: "u1@example.com".into(),
                    created_at: T0,
                },
            );
            store.machines.insert(
                "m-enrolled".into(),
                MachineRecord {
                    machine_record_id: "rec-1".into(),
                    owner_user_id: "u1".into(),
                    machine_id: "m-enrolled".into(),
                    display_name: "Dev".into(),
                    public_key: "pk".into(),
                    attach_public_key: "apk".into(),
                    relay_origin: "https://relay.example.com".into(),
                    platform: "linux".into(),
                    enrollment_epoch: 1,
                    enrolled_at: T0,
                    last_seen_at: T0,
                    device_key: None,
                },
            );
            Ok::<_, String>(())
        })
        .expect("seed user and machine");
        let snapshot_with_user = AccountStore::load(dir.path()).expect("load populated");

        let reg = register_node_in(dir.path(), "node-1", "https://node-1.example.com").unwrap();
        let route_enrolled = assign_machine_in(dir.path(), "m-enrolled", "node-1", T0 + 1).unwrap();
        let route_unaccounted =
            assign_machine_in(dir.path(), "m-unaccounted", "node-1", T0 + 2).unwrap();

        stale_store
            .save(dir.path())
            .expect("save stale empty store");
        snapshot_with_user
            .save(dir.path())
            .expect("save snapshot with user");
        AccountStore::mutate_transaction(dir.path(), |store| {
            store.machines.clear();
            store.users.clear();
            Ok::<_, String>(())
        })
        .expect("delete all users and machines");

        assert_eq!(list_nodes_in(dir.path()).unwrap(), vec![reg.node]);
        assert_eq!(
            get_route_in(dir.path(), "m-enrolled").unwrap(),
            Some(route_enrolled)
        );
        assert_eq!(
            get_route_in(dir.path(), "m-unaccounted").unwrap(),
            Some(route_unaccounted)
        );
    }

    #[test]
    fn read_only_standby_refuses_every_write_and_allows_reads() {
        let dir = seeded_dir();
        register_node_in(dir.path(), "node-1", "https://node-1.example.com").unwrap();
        let route = assign_machine_in(dir.path(), "m1", "node-1", T0 + 1).unwrap();

        std::fs::write(dir.path().join(STANDBY_MARKER_FILENAME), b"").expect("standby marker");

        assert_eq!(
            register_node_in(dir.path(), "node-2", "https://node-2.example.com"),
            Err(RouteError::ReadOnly)
        );
        assert_eq!(
            revoke_node_in(dir.path(), "node-1"),
            Err(RouteError::ReadOnly)
        );
        assert_eq!(
            heartbeat_in(dir.path(), "node-1", T0 + 2),
            Err(RouteError::ReadOnly)
        );
        assert_eq!(
            set_node_state_in(dir.path(), "node-1", NodeState::Draining),
            Err(RouteError::ReadOnly)
        );
        assert_eq!(
            assign_machine_in(dir.path(), "m1", CONTROL_NODE_ID, T0 + 2),
            Err(RouteError::ReadOnly)
        );
        assert_eq!(
            failover_node_in(dir.path(), "node-1", T0 + 2),
            Err(RouteError::ReadOnly)
        );
        assert!(matches!(
            lease_transaction(dir.path(), |tx| supervisor_lease::bump_relay_epoch(tx)),
            Err(supervisor_lease::LeaseError::Store(msg))
                if msg.starts_with(crate::account::store::store_sqlite::READ_ONLY_ERROR_CODE)
        ));

        assert_eq!(list_nodes_in(dir.path()).unwrap().len(), 1);
        assert_eq!(get_route_in(dir.path(), "m1").unwrap(), Some(route));
    }

    #[test]
    fn route_epoch_fits_js_safe_integer_and_serializes_as_exact_json_number() {
        let max_epoch = build_route_epoch(MAX_SAFE_RELAY_EPOCH, 1).unwrap();
        assert!(max_epoch <= MAX_SAFE_JS_INTEGER);
        let max_counter = u64::from(u32::MAX) - 1;
        assert!(
            build_route_epoch(MAX_SAFE_RELAY_EPOCH, max_counter).unwrap() <= MAX_SAFE_JS_INTEGER
        );
        assert_eq!(
            build_route_epoch(MAX_SAFE_RELAY_EPOCH + 1, 1),
            Err(RouteError::EpochExhausted)
        );
        let record = MachineRouteRecord {
            machine_id: "m1".into(),
            node_id: "node-1".into(),
            route_epoch: max_epoch,
            updated_at: T0,
            node_origin: Some("https://node-1.example.com".into()),
        };
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["routeEpoch"].as_u64(), Some(max_epoch));
    }

    #[test]
    fn bump_relay_epoch_rolls_back_when_epoch_space_is_exhausted() {
        let dir = seeded_dir();
        {
            let conn = open_sqlite_connection(dir.path()).unwrap();
            conn.execute("DELETE FROM supervisor_relay_epoch", [])
                .unwrap();
            conn.execute(
                "INSERT INTO supervisor_relay_epoch (epoch) VALUES (?1)",
                params![MAX_SAFE_RELAY_EPOCH as i64],
            )
            .unwrap();
        }
        let err = lease_transaction(dir.path(), |tx| supervisor_lease::bump_relay_epoch(tx))
            .expect_err("must refuse unsafe JS relay epoch");
        assert_eq!(err, supervisor_lease::LeaseError::FenceExhausted);
        let conn = open_sqlite_connection(dir.path()).unwrap();
        assert_eq!(read_relay_epoch(&conn).unwrap(), MAX_SAFE_RELAY_EPOCH);
    }

    #[test]
    fn origin_validation_accepts_https_and_loopback_http_only() {
        assert_eq!(
            validate_node_origin("https://Node-1.Relay.Ferryx.Dev:443/").unwrap(),
            "https://node-1.relay.ferryx.dev"
        );
        assert_eq!(
            validate_node_origin("http://127.0.0.1:9001").unwrap(),
            "http://127.0.0.1:9001"
        );
        assert_eq!(
            validate_node_origin("http://localhost:8787").unwrap(),
            "http://localhost:8787"
        );
        assert_eq!(
            validate_node_origin("http://[::1]:8787").unwrap(),
            "http://[::1]:8787"
        );
        for bad in [
            "",
            " https://a.example",
            "ftp://a.example",
            "http://a.example",
            "http://10.0.0.1:8787",
            "https://user:pass@a.example",
            "https://a.example/path",
            "https://a.example?q=1",
            "https://a.example#frag",
        ] {
            assert!(validate_node_origin(bad).is_err(), "{bad:?} must fail");
        }
    }

    #[test]
    fn a_trailing_dot_does_not_make_another_origin() {
        assert_eq!(
            validate_node_origin("https://Node-1.example.com.:8443/").unwrap(),
            "https://node-1.example.com:8443"
        );
        assert!(validate_node_origin("https://.").is_err());
        assert!(validate_node_origin("http://node-1.example.com.").is_err());
        let dir = seeded_dir();
        register_node_in(dir.path(), "node-1", "https://node-1.example.com.").unwrap();
        assert_eq!(
            register_node_in(dir.path(), "node-2", "https://node-1.example.com"),
            Err(RouteError::OriginAlreadyInUse(
                "https://node-1.example.com".into()
            ))
        );
    }

    #[test]
    fn a_node_origin_has_to_fit_the_control_relay() {
        let check = |origin: &str, control: [&str; 2]| {
            let origin = validate_node_origin(origin).unwrap();
            check_origin_against_control(&origin, &control.map(str::to_string))
        };
        let public = ["https://relay.ferryx.dev", "https://account.ferryx.dev."];
        let local = ["http://127.0.0.1:8787", "http://localhost:8787"];
        for (origin, control) in [
            ("https://node-1.relay.ferryx.dev", public),
            ("https://relay.ferryx.dev:8443", public),
            ("https://node-1.relay.ferryx.dev", local),
            ("http://127.0.0.1:9001", local),
        ] {
            assert_eq!(check(origin, control), Ok(()), "{origin} {control:?}");
        }
        for (origin, control) in [
            ("https://relay.ferryx.dev", public),
            ("https://Relay.Ferryx.dev.:443", public),
            ("https://account.ferryx.dev", public),
            ("http://127.0.0.1:9001", public),
            (
                "http://127.0.0.1:9001",
                ["http://127.0.0.1:8787", public[0]],
            ),
            ("http://[::1]:8787", local),
            // Control's own origin cannot be compared, so nothing is known to be safe.
            (
                "https://node-1.relay.ferryx.dev",
                ["relay.ferryx.dev", public[0]],
            ),
        ] {
            assert!(
                matches!(check(origin, control), Err(RouteError::InvalidOrigin(_))),
                "{origin} {control:?}"
            );
        }
    }
}
