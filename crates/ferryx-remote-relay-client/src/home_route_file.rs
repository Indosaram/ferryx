//! `home-relay-route.v1.json`: the last accepted home route, so that a restarted daemon reaches
//! its home while the canonical relay is down. It is a file of its own, which an older daemon
//! never reads.

use super::{checked_home_route, HomeRoute};
use ferryx_remote_core::auth::{lock_private_json, write_private_json_locked};
use std::path::Path;

pub(super) const FILE_NAME: &str = "home-relay-route.v1.json";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedHomeRoute {
    /// The relay that assigned the route. The route means nothing at another one.
    relay_origin: String,
    route: HomeRoute,
}

/// The route `relay_url` assigned last. A file that is missing, damaged or of another relay
/// holds none.
pub(super) fn load(path: &Path, relay_url: &str) -> Option<HomeRoute> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!("cannot read the saved home relay route: {error}");
            return None;
        }
    };
    let saved = serde_json::from_slice::<SavedHomeRoute>(&bytes)
        .map_err(|error| error.to_string())
        .and_then(|saved| {
            if saved.relay_origin != relay_url {
                return Ok(None);
            }
            checked_home_route(relay_url, saved.route)
                .map(Some)
                .map_err(|refusal| refusal.to_string())
        });
    saved.unwrap_or_else(|error| {
        tracing::warn!("ignored a damaged saved home relay route: {error}");
        None
    })
}

/// Saves `route`, owner-only and atomically, unless the file already holds a newer one.
pub(super) fn save(path: &Path, relay_url: &str, route: &HomeRoute) -> Result<(), String> {
    let lock = lock_private_json(path).map_err(|error| error.to_string())?;
    if load(path, relay_url).is_some_and(|saved| saved.route_epoch >= route.route_epoch) {
        return Ok(());
    }
    let saved = SavedHomeRoute {
        relay_origin: relay_url.to_owned(),
        route: route.clone(),
    };
    write_private_json_locked(path, &saved, &lock).map_err(|error| error.to_string())?;
    // The writer restricts the file on Unix; this adds the owner-only ACL on Windows.
    ferryx_foundation::private_file::private_file(path)
}
