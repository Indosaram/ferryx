//! Which relay a paired machine is dialed on.
//!
//! A machine keeps one identity for life: its host id, its saved `relayOrigin` and its token all
//! name the canonical relay. The canonical relay may publish a home node that serves the machine
//! instead, and then only the dialed origin changes. The published homes live beside the inventory
//! in `paired-routes.v1.json`, keyed by host id. An older build ignores that file, and a missing or
//! invalid one means that no machine has a home.
//!
//! [`dial_origin`] is the only place that picks the origin. A home that does not answer for its
//! machine is paused, so the retry and the dials after it go to the canonical relay, which reaches
//! every machine wherever it is homed.
use super::path_select::AttachPath;
use crate::{
    account::relay_routes::validate_node_origin,
    remote::{
        auth::{lock_private_json, write_private_json_locked},
        protocol::HomeRelay,
        relay_client::{check_home_relay, live_relay_url},
    },
};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant},
};

pub(crate) const FILE_NAME: &str = "paired-routes.v1.json";
/// Bound on one allocation, tunnel dial and handshake at a home node, so that a node that accepts
/// connections and answers nothing leaves time for the canonical relay.
pub(crate) const HOME_DIAL_BUDGET: Duration = Duration::from_secs(10);
/// How long a home that did not answer for its machine is left alone. A changed route ends it.
const HOME_PAUSE: Duration = Duration::from_secs(300);
/// Bound on a refusal body that is read to learn why a node did not serve a request.
const MAX_REFUSAL_BODY: u64 = 64 * 1024;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Disk {
    routes: BTreeMap<String, HomeRelay>,
}

struct Slot {
    path: PathBuf,
    route: Option<HomeRelay>,
    paused_until: Option<Instant>,
}

/// The routes of the hosts this process has opened. Never held across I/O.
static ROUTES: LazyLock<parking_lot::Mutex<HashMap<String, Slot>>> =
    LazyLock::new(Default::default);

fn load(path: &Path) -> Disk {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("paired home routes not read: {error}");
            }
            return Disk::default();
        }
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        tracing::warn!("paired home routes ignored: {error}");
        Disk::default()
    })
}

/// The canonical relay a host id names.
fn canonical_origin(host_id: &str) -> String {
    let live = live_relay_url(host_id);
    Url::parse(&live).map_or_else(
        |_| live.into_owned(),
        |url| url.origin().ascii_serialization(),
    )
}

fn checked(host_id: &str, home: &HomeRelay) -> Option<HomeRelay> {
    check_home_relay(&canonical_origin(host_id), home)
        .inspect_err(|refusal| tracing::warn!(%host_id, "ignored a home relay: {refusal}"))
        .ok()
}

/// Makes the saved route of `host_id` known to this process. Blocking: reads the file once per
/// host. Until a service has opened a host, that host is dialed on the canonical relay only.
pub(crate) fn open(directory: &Path, host_id: &str) {
    let path = directory.join(FILE_NAME);
    let is_open =
        |routes: &HashMap<String, Slot>| routes.get(host_id).is_some_and(|slot| slot.path == path);
    if is_open(&ROUTES.lock()) {
        return;
    }
    let route = load(&path)
        .routes
        .get(host_id)
        .and_then(|home| checked(host_id, home));
    let mut routes = ROUTES.lock();
    if !is_open(&routes) {
        routes.insert(
            host_id.to_owned(),
            Slot {
                path,
                route,
                paused_until: None,
            },
        );
    }
}

/// Writes what memory holds for `host_id`, leaving the other hosts of the file as they are.
/// Blocking. The route is read under the file lock, so the last writer writes the last route.
fn save(path: &Path, host_id: &str) -> std::io::Result<()> {
    let lock = lock_private_json(path)?;
    let mut disk = load(path);
    let route = ROUTES
        .lock()
        .get(host_id)
        .filter(|slot| slot.path == path)
        .and_then(|slot| slot.route.clone());
    if disk.routes.get(host_id) == route.as_ref() {
        return Ok(());
    }
    match route {
        Some(route) => disk.routes.insert(host_id.to_owned(), route),
        None => disk.routes.remove(host_id),
    };
    write_private_json_locked(path, &disk, &lock)
}

/// Drops the route of a forgotten host. Blocking.
pub(crate) fn forget(directory: &Path, host_id: &str) {
    let path = directory.join(FILE_NAME);
    ROUTES.lock().remove(host_id);
    if load(&path).routes.contains_key(host_id) {
        if let Err(error) = save(&path, host_id) {
            tracing::warn!(%host_id, "home route of a forgotten host not removed: {error}");
        }
    }
}

/// Applies what the canonical relay said about `host_id`: a higher epoch replaces the saved route,
/// a lower one is older news, and an answer without a usable home clears it.
pub(crate) async fn learn(host_id: &str, published: Option<HomeRelay>) {
    let published = published.and_then(|home| checked(host_id, &home));
    let path = {
        let mut routes = ROUTES.lock();
        let Some(slot) = routes.get_mut(host_id) else {
            return;
        };
        let changes = match (&published, &slot.route) {
            (Some(new), Some(saved)) => new.route_epoch > saved.route_epoch,
            (None, None) => false,
            _ => true,
        };
        if !changes {
            return;
        }
        slot.route = published;
        slot.paused_until = None;
        slot.path.clone()
    };
    let host = host_id.to_owned();
    // The route already serves this process; an unsaved one is learned again after a restart.
    let saved = crate::ipc::run_blocking(move || Ok(save(&path, &host))).await;
    match saved {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%host_id, "home route not saved: {error}"),
        Err(error) => tracing::warn!(%host_id, "home route not saved: {error}"),
    }
}

/// Where to dial, and the home it belongs to when that is not the canonical relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DialOrigin {
    pub origin: String,
    pub home: Option<HomeRelay>,
}

impl DialOrigin {
    pub(crate) fn canonical(relay_origin: &str) -> Self {
        Self {
            origin: live_relay_url(relay_origin).into_owned(),
            home: None,
        }
    }
}

/// The home that `host_id` is dialed on now; `None` means the canonical relay.
fn dialed_home(host_id: &str) -> Option<HomeRelay> {
    let routes = ROUTES.lock();
    let slot = routes.get(host_id)?;
    if slot
        .paused_until
        .is_some_and(|until| Instant::now() < until)
    {
        return None;
    }
    slot.route.clone()
}

/// The relay origin to dial for a paired host. `relay_origin` is the host's canonical relay, and
/// the answer when there is no host yet or no home for it.
pub(crate) fn dial_origin(host_id: Option<&str>, relay_origin: &str) -> DialOrigin {
    match host_id.and_then(dialed_home) {
        Some(home) => DialOrigin {
            origin: home.home_origin.clone(),
            home: Some(home),
        },
        None => DialOrigin::canonical(relay_origin),
    }
}

/// Leaves `home` alone for a while: it did not answer for this machine.
pub(crate) fn pause(host_id: &str, home: &HomeRelay) {
    if let Some(slot) = ROUTES.lock().get_mut(host_id) {
        if slot.route.as_ref() == Some(home) {
            slot.paused_until = Some(Instant::now() + HOME_PAUSE);
            tracing::info!(%host_id, home = %home.home_origin, "home relay did not answer for its machine; using the canonical relay");
        }
    }
}

/// How an established session reached its machine. A relay session belongs to the origin and epoch
/// it was dialed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialedVia {
    pub(crate) path: AttachPath,
    pub(crate) home: Option<HomeRelay>,
}

impl From<AttachPath> for DialedVia {
    fn from(path: AttachPath) -> Self {
        Self { path, home: None }
    }
}

impl DialedVia {
    /// Whether a new request may still use the session. A direct path outlives a relay move.
    pub(crate) fn is_current(&self, host_id: &str) -> bool {
        self.path != AttachPath::Relay || self.home == dialed_home(host_id)
    }
}

/// Whether `code` says that a home node did not serve the machine, rather than that the machine or
/// its account refused. `E2E_UNSUPPORTED` is how a server that is no longer a relay node answers.
pub(crate) fn home_failed(code: &str) -> bool {
    matches!(code, "HOST_UNAVAILABLE" | "TIMEOUT" | "E2E_UNSUPPORTED")
}

/// Reads a node's refusal. True when the node names itself as not serving the machine, which it
/// does before anything reaches the machine. `HOME_RELAY_MOVED` also updates the route.
pub(crate) async fn refused(host_id: &str, body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let code = value
        .get("code")
        .or_else(|| value.pointer("/error/code"))
        .and_then(serde_json::Value::as_str);
    if code != Some("HOME_RELAY_MOVED") {
        return code == Some("MACHINE_OFFLINE");
    }
    let details = &value["details"];
    let origin = details["homeOrigin"]
        .as_str()
        .and_then(|origin| validate_node_origin(origin).ok());
    if origin.is_some_and(|origin| origin == canonical_origin(host_id)) {
        learn(host_id, None).await;
    } else if let Some(home) = serde_json::from_value::<HomeRelay>(details.clone())
        .ok()
        .and_then(|home| checked(host_id, &home))
    {
        learn(host_id, Some(home)).await;
    }
    true
}

/// `url` on another origin.
pub(crate) fn at_origin(url: &Url, origin: &str) -> Option<Url> {
    let mut moved = Url::parse(origin).ok()?;
    moved.set_path(url.path());
    moved.set_query(url.query());
    Some(moved)
}

/// Sends one unencrypted request to a relay for `host_id` and answers the home that served it.
///
/// `request` addresses the canonical relay. With a home it goes there first. It is sent once more,
/// on the canonical relay, when it cannot have reached the machine: the connection failed or the
/// node refused it. An `idempotent` one is also sent again after any other transport failure.
pub(crate) async fn execute(
    http: &reqwest::Client,
    host_id: &str,
    request: reqwest::Request,
    idempotent: bool,
) -> reqwest::Result<(reqwest::Response, Option<HomeRelay>)> {
    let on_home = dial_origin(Some(host_id), host_id).home.and_then(|home| {
        let mut copy = request.try_clone()?;
        *copy.url_mut() = at_origin(request.url(), &home.home_origin)?;
        Some((home, copy))
    });
    if let Some((home, copy)) = on_home {
        match http.execute(copy).await {
            Ok(response) => match response.status() {
                StatusCode::NOT_FOUND | StatusCode::CONFLICT
                    if response
                        .content_length()
                        .is_some_and(|length| length <= MAX_REFUSAL_BODY) =>
                {
                    let mut answer = tokio_tungstenite::tungstenite::http::Response::new(());
                    *answer.status_mut() = response.status();
                    *answer.headers_mut() = response.headers().clone();
                    let body = response.bytes().await?;
                    if !refused(host_id, &body).await {
                        return Ok((answer.map(|()| body).into(), Some(home)));
                    }
                }
                // The proxy in front of a stopped node, or a node that lost the machine midway.
                StatusCode::BAD_GATEWAY if idempotent => {}
                _ => return Ok((response, Some(home))),
            },
            Err(error) if error.is_connect() || idempotent => {}
            Err(error) => {
                pause(host_id, &home);
                return Err(error);
            }
        }
        pause(host_id, &home);
    }
    http.execute(request).await.map(|response| (response, None))
}

#[cfg(test)]
#[path = "home_route_tests.rs"]
mod tests;
