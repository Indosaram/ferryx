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
//! every machine wherever it is homed. A canonical connection made because the home failed serves
//! for as long as it lives: only new connections try the home again. A canonical relay that fails
//! during a pause ends it, because the home may be the one that still serves.
use super::path_select::AttachPath;
use ferryx_remote_core::{
    auth::{lock_private_json, write_private_json_locked},
    home_relay::HomeRelay,
    relay_routes::validate_node_origin,
    relay_url::{check_home_relay, live_relay_url},
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock,
    },
    time::{Duration, Instant},
};

pub(crate) const FILE_NAME: &str = "paired-routes.v1.json";
/// Bound on one attempt at a home node that can be made again on the canonical relay. The shortest
/// callers, the fleet calls, have 5 s in all.
pub(crate) const HOME_DIAL_BUDGET: Duration = Duration::from_secs(3);
/// How long a home that did not answer for its machine is left alone after its first failure. The
/// pause doubles with each failure after that, and a changed route ends it.
const HOME_PAUSE: Duration = Duration::from_secs(30);
const HOME_PAUSE_MAX: Duration = Duration::from_secs(300);

#[derive(Debug, Default, Serialize, Deserialize)]
struct Disk {
    routes: BTreeMap<String, Route>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Route {
    #[serde(flatten)]
    home: HomeRelay,
    /// A node named this home when it refused the machine. Any canonical answer replaces it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    from_node: bool,
}

impl Route {
    fn replaces(&self, saved: &Self) -> bool {
        (saved.from_node && !self.from_node) || self.home.route_epoch > saved.home.route_epoch
    }
}

struct Slot {
    path: PathBuf,
    route: Option<Route>,
    paused_until: Option<Instant>,
    /// How many times the home failed since it last served.
    failures: u32,
}

impl Slot {
    /// Failures belong to the home that did not answer, so a changed home starts without them.
    fn set(&mut self, route: Option<Route>) {
        let home = |route: &Option<Route>| route.as_ref().map(|route| route.home.clone());
        if home(&self.route) != home(&route) {
            self.clear_failures();
        }
        self.route = route;
    }

    fn clear_failures(&mut self) {
        self.paused_until = None;
        self.failures = 0;
    }

    fn is_paused(&self, now: Instant) -> bool {
        self.paused_until.is_some_and(|until| now < until)
    }
}

/// The routes of the hosts this process has opened. Never held across I/O.
static ROUTES: LazyLock<parking_lot::Mutex<HashMap<String, Slot>>> = LazyLock::new(|| {
    // Every route is recorded through this map, so the check is installed before any exists.
    ferryx_paired_host::relay_mux::set_home_currency(home_current);
    Default::default()
});

/// A missing or invalid file holds no routes. A file that cannot be read is an error: it may hold
/// the routes of other hosts.
fn load(path: &Path) -> std::io::Result<Disk> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Disk::default()),
        Err(error) => return Err(error),
    };
    Ok(serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        tracing::warn!("paired home routes ignored: {error}");
        Disk::default()
    }))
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
        .inspect_err(|error| tracing::warn!("paired home routes not read: {error}"))
        .ok()
        .and_then(|mut disk| disk.routes.remove(host_id))
        .filter(|route| checked(host_id, &route.home).is_some());
    let mut routes = ROUTES.lock();
    if !is_open(&routes) {
        routes.insert(
            host_id.to_owned(),
            Slot {
                path,
                route,
                paused_until: None,
                failures: 0,
            },
        );
    }
}

/// Writes what memory holds for `host_id`, leaving the other hosts of the file as they are.
/// Blocking. A newer route that another process saved is kept and adopted; no route in memory
/// means that the canonical relay cleared it or the host was forgotten, which always wins.
fn save(path: &Path, host_id: &str) -> std::io::Result<()> {
    let lock = lock_private_json(path)?;
    let mut disk = load(path)?;
    let saved = disk
        .routes
        .get(host_id)
        .filter(|route| checked(host_id, &route.home).is_some())
        .cloned();
    let route = {
        let mut routes = ROUTES.lock();
        let slot = routes.get_mut(host_id).filter(|slot| slot.path == path);
        slot.and_then(|slot| {
            let newer = saved.filter(|saved| {
                let held = slot.route.as_ref();
                held.is_some_and(|held| saved.replaces(held) && !held.replaces(saved))
            });
            if newer.is_some() {
                slot.set(newer);
            }
            slot.route.clone()
        })
    };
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
    let removed = load(&path).and_then(|disk| match disk.routes.contains_key(host_id) {
        true => save(&path, host_id),
        false => Ok(()),
    });
    if let Err(error) = removed {
        tracing::warn!(%host_id, "home route of a forgotten host not removed: {error}");
    }
}

/// Drops the routes of multiple forgotten hosts in one lock/load/write pass. Blocking.
pub(crate) fn forget_many(directory: &Path, host_ids: &[String]) {
    if host_ids.is_empty() {
        return;
    }
    let path = directory.join(FILE_NAME);
    {
        let mut routes = ROUTES.lock();
        for host_id in host_ids {
            routes.remove(host_id);
        }
    }
    let removed = (|| -> std::io::Result<()> {
        let lock = lock_private_json(&path)?;
        let mut disk = load(&path)?;
        let mut changed = false;
        for host_id in host_ids {
            if disk.routes.remove(host_id).is_some() {
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        write_private_json_locked(&path, &disk, &lock)
    })();
    if let Err(error) = removed {
        tracing::warn!(
            count = host_ids.len(),
            "home routes of forgotten hosts not removed: {error}"
        );
    }
}

/// Applies what the canonical relay said about `host_id`: a higher epoch replaces the saved route,
/// a lower one is older news unless a node named the saved route, and an answer without a usable
/// home clears it.
pub(crate) async fn learn(host_id: &str, published: Option<HomeRelay>) {
    apply(host_id, published, false).await;
}

async fn apply(host_id: &str, published: Option<HomeRelay>, from_node: bool) {
    let published = published
        .and_then(|home| checked(host_id, &home))
        .map(|home| Route { home, from_node });
    let path = {
        let mut routes = ROUTES.lock();
        let Some(slot) = routes.get_mut(host_id) else {
            return;
        };
        let changes = match (&published, &slot.route) {
            (Some(new), Some(saved)) => new.replaces(saved),
            (None, None) => false,
            _ => true,
        };
        if !changes {
            return;
        }
        slot.set(published);
        slot.path.clone()
    };
    let host = host_id.to_owned();
    // The route already serves this process; an unsaved one is learned again after a restart.
    let saved = ferryx_foundation::blocking::run_blocking(move || Ok(save(&path, &host))).await;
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
    if slot.is_paused(Instant::now()) {
        return None;
    }
    slot.route.as_ref().map(|route| route.home.clone())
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

/// Leaves `home` alone for a while: it did not answer for this machine. Attempts that fail during
/// a pause began before it, so they count as one failure with the attempt that caused it.
fn pause(host_id: &str, home: &HomeRelay) {
    let now = Instant::now();
    if let Some(slot) = ROUTES.lock().get_mut(host_id) {
        if slot.route.as_ref().is_some_and(|route| route.home == *home) && !slot.is_paused(now) {
            let pause = (HOME_PAUSE * (1 << slot.failures.min(4))).min(HOME_PAUSE_MAX);
            slot.paused_until = Some(now + pause);
            slot.failures = slot.failures.saturating_add(1);
            tracing::info!(%host_id, home = %home.home_origin, pause_secs = pause.as_secs(), "home relay did not answer for its machine; using the canonical relay");
        }
    }
}

/// Lets the next dial try the home again. Its failures still count.
fn end_pause(host_id: &str) {
    if let Some(slot) = ROUTES.lock().get_mut(host_id) {
        slot.paused_until = None;
    }
}

fn home_served(host_id: &str, home: &HomeRelay) {
    if let Some(slot) = ROUTES.lock().get_mut(host_id) {
        if slot.route.as_ref().is_some_and(|route| route.home == *home) {
            slot.clear_failures();
        }
    }
}

/// One attempt at the relay that [`dial_origin`] picked. Unless the relay served it, a home is
/// paused when the attempt ends, and a pause ends when the canonical relay was tried because of it.
/// An attempt also ends when the caller gives up and drops it.
pub(crate) struct DialAttempt {
    host_id: String,
    /// `None` for the canonical relay.
    home: Option<HomeRelay>,
    /// Set when another path reached the machine first: then an unfinished attempt says nothing.
    overtaken: Option<Arc<AtomicBool>>,
    served: bool,
}

impl DialAttempt {
    pub(crate) fn start(
        host_id: &str,
        home: Option<HomeRelay>,
        overtaken: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            host_id: host_id.to_owned(),
            home,
            overtaken,
            served: false,
        }
    }

    pub(crate) fn served(mut self) {
        self.served = true;
    }
}

impl Drop for DialAttempt {
    fn drop(&mut self) {
        let overtaken = self
            .overtaken
            .as_ref()
            .is_some_and(|overtaken| overtaken.load(Ordering::SeqCst));
        match &self.home {
            Some(home) if self.served => home_served(&self.host_id, home),
            Some(home) if !overtaken => pause(&self.host_id, home),
            None if !self.served && !overtaken => end_pause(&self.host_id),
            _ => {}
        }
    }
}

/// How an established session reached its machine. A relay session belongs to the origin and epoch
/// it was dialed on.
pub use ferryx_paired_host::relay_mux::DialedVia;

/// A canonical session outlives the pause of a home that has not served since it failed.
fn home_current(host_id: &str, home: Option<&HomeRelay>) -> bool {
    if home.is_some() {
        return home == dialed_home(host_id).as_ref();
    }
    let routes = ROUTES.lock();
    let slot = routes.get(host_id);
    slot.is_none_or(|slot| slot.route.is_none() || slot.failures > 0)
}

/// Whether `code` can mean that a home node did not serve the machine. The canonical relay is asked
/// then, and repeats the answer if it was the machine's. `REPAIR_REQUIRED` and `REMOTE_SUSPENDED`
/// are verdicts about the machine or its account and stay final.
pub(crate) fn home_failed(code: &str) -> bool {
    matches!(
        code,
        "HOST_UNAVAILABLE"
            | "TIMEOUT"
            | "RATE_LIMITED"
            | "UNAUTHORIZED"
            | "E2E_UNSUPPORTED"
            | "PAIRED_HOST_WRONG_MACHINE"
            | "PAIRED_HOST_INVALID_RESPONSE"
            | "PAIRED_HOST_REMOTE_ERROR"
    )
}

/// Whether `code` can mean that the canonical relay is out of reach. It also stands for a machine
/// that is offline there, which may still be on its home.
pub(crate) fn canonical_failed(code: &str) -> bool {
    matches!(
        code,
        "HOST_UNAVAILABLE" | "TIMEOUT" | "PAIRED_HOST_REMOTE_ERROR"
    )
}

/// Follows a node that refused the machine with `HOME_RELAY_MOVED`: the home it names replaces the
/// route. Any other refusal says nothing about the route.
pub(crate) async fn refused(host_id: &str, body: &[u8]) {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return;
    };
    let code = value
        .get("code")
        .or_else(|| value.pointer("/error/code"))
        .and_then(serde_json::Value::as_str);
    if code != Some("HOME_RELAY_MOVED") {
        return;
    }
    let details = &value["details"];
    let origin = details["homeOrigin"]
        .as_str()
        .and_then(|origin| validate_node_origin(origin).ok());
    if origin.is_some_and(|origin| origin == canonical_origin(host_id)) {
        apply(host_id, None, true).await;
    } else if let Some(home) = serde_json::from_value::<HomeRelay>(details.clone())
        .ok()
        .and_then(|home| checked(host_id, &home))
    {
        apply(host_id, Some(home), true).await;
    }
}

#[cfg(test)]
#[path = "home_route_tests.rs"]
mod tests;
