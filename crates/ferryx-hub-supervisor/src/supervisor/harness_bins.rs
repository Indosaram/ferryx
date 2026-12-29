//! The owner's program per harness id (`hub_meta` [`HARNESS_BINS_KEY`]): how a harness
//! compatible with a built-in driver is registered, and which program a job's LLM step runs.
use std::collections::BTreeMap;

use sqlx::SqlitePool;

use crate::error::{HubError, Result};

/// The `hub_meta` key of the owner's binary per harness id.
pub const HARNESS_BINS_KEY: &str = "supervisor_harness_bins";

/// A configured binary of this value is the agent runtime that ships with the hub, wherever this
/// install put it.
pub(super) const BUNDLED_BIN: &str = "@bundled";

/// The owner's binary per harness id.
pub async fn load_bins(pool: &SqlitePool) -> Result<BTreeMap<String, String>> {
    Ok(super::core_agent::read_meta(pool, HARNESS_BINS_KEY)
        .await?
        .unwrap_or_default())
}

pub async fn save_bins(pool: &SqlitePool, bins: &BTreeMap<String, String>) -> Result<()> {
    super::core_agent::write_meta(pool, HARNESS_BINS_KEY, bins).await
}

/// [`BUNDLED_BIN`] entries as the runtime's path; without one the entry is dropped and the driver
/// locates a binary itself.
fn resolve_bins(
    mut bins: BTreeMap<String, String>,
    bundled: impl FnOnce() -> Option<String>,
) -> BTreeMap<String, String> {
    if bins.values().any(|bin| bin == BUNDLED_BIN) {
        let bundled = bundled();
        bins.retain(|_, bin| match (bin.as_str(), &bundled) {
            (BUNDLED_BIN, Some(path)) => {
                bin.clone_from(path);
                true
            }
            (BUNDLED_BIN, None) => false,
            _ => true,
        });
    }
    bins
}

/// The configured binaries as they are now, so one installed after the hub started is used.
pub(crate) async fn current_bins(pool: &SqlitePool) -> Result<BTreeMap<String, String>> {
    let bins = load_bins(pool).await?;
    crate::running_bot::spawn_blocking(move || {
        resolve_bins(bins, crate::meta::supervisor::local_mhc_bin)
    })
    .await
    .map_err(|error| HubError::Agent {
        code: "HARNESS_HOST_FAILED",
        message: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runtime_installed_later_is_used_by_the_next_call() {
        let bins = BTreeMap::from([("core".to_owned(), BUNDLED_BIN.to_owned())]);
        assert!(resolve_bins(bins.clone(), || None).is_empty());
        let installed = resolve_bins(bins, || Some("/opt/agent".to_owned()));
        assert_eq!(installed["core"], "/opt/agent");
    }
}
