//! The owner's program per harness id (`hub_meta` [`HARNESS_BINS_KEY`]): how a harness
//! compatible with a built-in driver is registered, and which program a job's LLM step runs.
//! Nothing ships with the hub: a harness the owner set no program for runs the one installed on
//! this computer, or the one its driver finds.
use std::collections::BTreeMap;
use std::path::PathBuf;

use sqlx::SqlitePool;

use super::fap_host::{shipped_harnesses, ShippedHarness};
use crate::error::{HubError, Result};

/// The `hub_meta` key of the owner's binary per harness id.
pub const HARNESS_BINS_KEY: &str = "supervisor_harness_bins";

/// The owner's binary per harness id.
pub async fn load_bins(pool: &SqlitePool) -> Result<BTreeMap<String, String>> {
    Ok(super::core_agent::read_meta(pool, HARNESS_BINS_KEY)
        .await?
        .unwrap_or_default())
}

pub async fn save_bins(pool: &SqlitePool, bins: &BTreeMap<String, String>) -> Result<()> {
    super::core_agent::write_meta(pool, HARNESS_BINS_KEY, bins).await
}

/// Adds the shipped program of every harness the owner set no binary for. One that is not
/// installed is left out, and the driver locates a binary itself.
fn with_shipped_programs(
    mut bins: BTreeMap<String, String>,
    shipped: BTreeMap<String, ShippedHarness>,
    installed: impl Fn(&str) -> Option<PathBuf>,
) -> BTreeMap<String, String> {
    for (harness, ShippedHarness { program, .. }) in shipped {
        if bins.contains_key(&harness) {
            continue;
        }
        if let Some(path) = program.and_then(|program| installed(&program)) {
            bins.insert(harness, path.to_string_lossy().into_owned());
        }
    }
    bins
}

fn installed_program(program: &str) -> Option<PathBuf> {
    match program {
        "mhc" => crate::meta::supervisor::installed_mhc(),
        other => crate::child_env::resolve_executable(other),
    }
}

/// The binaries as they are now, so one installed after the hub started is used.
pub(crate) async fn current_bins(pool: &SqlitePool) -> Result<BTreeMap<String, String>> {
    let bins = load_bins(pool).await?;
    let shipped = shipped_harnesses()?;
    crate::running_bot::spawn_blocking(move || {
        with_shipped_programs(bins, shipped, installed_program)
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
    fn the_shipped_program_is_used_once_installed_and_never_over_the_owner_s() {
        let resolve = |bins: BTreeMap<String, String>, installed: Option<&str>| {
            with_shipped_programs(bins, shipped_harnesses().unwrap(), |program| {
                assert_eq!(program, "mhc");
                installed.map(PathBuf::from)
            })
        };
        assert!(resolve(BTreeMap::new(), None).is_empty());
        let installed = resolve(BTreeMap::new(), Some("/opt/mhc"));
        assert_eq!(
            installed,
            BTreeMap::from([("omo-compatible".to_owned(), "/opt/mhc".to_owned())])
        );
        let owner = BTreeMap::from([("omo-compatible".to_owned(), "/opt/omo".to_owned())]);
        assert_eq!(resolve(owner.clone(), Some("/opt/mhc")), owner);
    }
}
