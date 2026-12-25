//! The Bun and fap-drivers the macOS and Linux apps ship (`scripts/fetch-fap.mjs`, pinned in
//! `src-tauri/resources/fap/pin.json`), laid out as `fap/<host triple>/{bun,fap-drivers}`. Only the
//! install and, in debug builds, the source checkout are searched: never PATH or the user's home.
//! Every function here checks files, so call it off the async runtime threads.

use std::path::{Path, PathBuf};

use crate::meta::supervisor::{host_triple, resource_dirs_near};

/// Resource dir name of the bundled runtime.
pub const BUNDLED_FAP_DIR: &str = "fap";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FapAssets {
    /// The pinned bun executable.
    pub bun: PathBuf,
    /// The fap-drivers `scripts` dir, which holds `cli.ts`.
    pub scripts_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FapAssetsError {
    #[error("running agents through fap-drivers is not supported on Windows: it needs unix sockets and /bin/sh")]
    UnsupportedPlatform,
    #[error("the bundled Bun and fap-drivers are not installed (searched {searched:?}); reinstall Ferryx, or in a source checkout run `bun scripts/fetch-fap.mjs`")]
    NotInstalled { searched: Vec<PathBuf> },
}

/// The runtime of the running install or checkout.
pub fn fap_assets() -> Result<FapAssets, FapAssetsError> {
    let checkout = cfg!(debug_assertions).then(|| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src-tauri/resources/fap/payload")
    });
    fap_assets_near(
        std::env::current_exe().ok().as_deref(),
        checkout.as_deref(),
    )
}

/// [`fap_assets`] with its inputs explicit: the dirs next to `executable` first, then `checkout`
/// (a `fap` payload dir).
pub fn fap_assets_near(
    executable: Option<&Path>,
    checkout: Option<&Path>,
) -> Result<FapAssets, FapAssetsError> {
    if cfg!(windows) {
        return Err(FapAssetsError::UnsupportedPlatform);
    }
    let mut searched: Vec<PathBuf> = executable
        .and_then(|exe| resource_dirs_near(exe, BUNDLED_FAP_DIR))
        .map(Vec::from)
        .unwrap_or_default();
    searched.extend(checkout.map(Path::to_path_buf));
    match searched.iter().find_map(|dir| fap_assets_in(dir)) {
        Some(assets) => Ok(assets),
        None => Err(FapAssetsError::NotInstalled { searched }),
    }
}

/// The runtime in one `fap` dir, only when both bun and the fap-drivers CLI are there.
pub fn fap_assets_in(dir: &Path) -> Option<FapAssets> {
    let root = dir.join(host_triple());
    let bun = root.join("bun").join("bun");
    let scripts_dir = root.join("fap-drivers").join("scripts");
    (bun.is_file() && scripts_dir.join("cli.ts").is_file())
        .then_some(FapAssets { bun, scripts_dir })
}

/// The bundled `fap` resource dir next to `executable`, for the daemon's runtime staging.
pub fn bundled_fap_dir_near(executable: &Path) -> Option<PathBuf> {
    resource_dirs_near(executable, BUNDLED_FAP_DIR)?
        .into_iter()
        .find(|dir| fap_assets_in(dir).is_some())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ferryx-hub-fap-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn payload(dir: &Path, files: &[&str]) {
        for file in files {
            let path = dir.join(host_triple()).join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
    }

    #[test]
    fn an_install_wins_over_the_checkout_and_a_partial_one_is_not_used() {
        let temp = TempDir::new();
        let app = temp.0.join("Ferryx.app/Contents");
        std::fs::create_dir_all(app.join("MacOS")).unwrap();
        let exe = app.join("MacOS/ferryx");
        let checkout = temp.0.join("checkout");
        payload(&checkout, &["bun/bun", "fap-drivers/scripts/cli.ts"]);
        payload(&app.join("Resources/fap"), &["bun/bun"]);

        let found = fap_assets_near(Some(&exe), Some(&checkout)).unwrap();
        assert!(found.bun.starts_with(&checkout));

        payload(&app.join("Resources/fap"), &["fap-drivers/scripts/cli.ts"]);
        let found = fap_assets_near(Some(&exe), Some(&checkout)).unwrap();
        assert!(!found.bun.starts_with(&checkout));
        assert!(found.scripts_dir.join("cli.ts").is_file());
    }

    #[test]
    fn nothing_installed_names_every_searched_dir() {
        let temp = TempDir::new();
        let error = fap_assets_near(Some(&temp.0.join("bin/ferryx")), None).unwrap_err();
        assert!(matches!(error, FapAssetsError::NotInstalled { searched } if searched.len() == 4));
    }
}
