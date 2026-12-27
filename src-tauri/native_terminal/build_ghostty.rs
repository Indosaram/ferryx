use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Ghostty v1.4.0 plus two upstream PageList memory-safety fixes (1b8b3f55b, dcdb1674c) on the
/// `ferryx/v1.4.0-pin-fixes` branch of Indosaram/ghostty. The snapshot wire revision stays
/// `GHOSTTY_CLEAN_REVISION`: neither fix changes the snapshot format.
pub const EXPECTED_GHOSTTY_SHA: &str = "7645eb5efb3c147726fc2104f87f0ac2c49681ee";
pub const REQUIRED_ZIG_VERSION: &str = "0.17.0";

/// Version of the shared libghostty-vt artifact cache layout and of the `zig build`
/// arguments below. Bump it whenever either changes so stale artifacts are never reused.
const ARTIFACT_CACHE_SCHEMA: &str = "v2";
const ARTIFACT_CACHE_COMPLETE_MARKER: &str = ".complete";

/// Result of build environment verification and libghostty-vt compilation.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhosttyBuildConfig {
    pub zig_binary: String,
    pub zig_version: String,
    pub submodule_dir: PathBuf,
    pub resolved_sha: String,
    pub out_dir: PathBuf,
    pub lib_dir: PathBuf,
    pub include_dir: PathBuf,
    pub static_lib_path: PathBuf,
    pub link_lib_stem: String,
    pub target: String,
    pub zig_target: String,
}

pub fn verify_zig(zig_binary: &str) -> Result<String, String> {
    let output = Command::new(zig_binary)
        .arg("version")
        .output()
        .map_err(|e| {
            format!(
                "Missing Zig toolchain: failed to execute '{zig_binary}' ({e}). \\\n\
Zig {REQUIRED_ZIG_VERSION} is required to build libghostty-vt. \\\n\
Please install Zig {REQUIRED_ZIG_VERSION} (e.g. `brew install zig` or from https://ziglang.org/download/) \\\n\
or set the ZIG environment variable."
            )
        })?;

    if !output.status.success() {
        return Err(format!(
            "Failed to query zig version from '{zig_binary}': exited with status {:?}",
            output.status
        ));
    }

    let version_raw = String::from_utf8_lossy(&output.stdout);
    let version = version_raw.trim().to_string();

    if !version.starts_with(REQUIRED_ZIG_VERSION) {
        return Err(format!(
            "Incompatible Zig version '{version}': libghostty-vt requires Zig {REQUIRED_ZIG_VERSION}. \\\n\
Found: '{version}'."
        ));
    }

    Ok(version)
}

pub fn verify_submodule_sha(submodule_dir: &Path) -> Result<String, String> {
    if !submodule_dir.exists() {
        return Err(format!(
            "Ghostty submodule directory not found at '{}'. \\\n\
Run 'git submodule update --init --recursive' to initialize the vendored Ghostty source at commit {EXPECTED_GHOSTTY_SHA}. \\\n\
Silent or automatic upstream network downloads during build are disallowed.",
            submodule_dir.display()
        ));
    }

    let build_zig = submodule_dir.join("build.zig");
    if !build_zig.is_file() {
        return Err(format!(
            "Ghostty source at '{}' appears uninitialized (missing build.zig). \\\n\
Run 'git submodule update --init --recursive' to populate the submodule at commit {EXPECTED_GHOSTTY_SHA}.",
            submodule_dir.display()
        ));
    }

    let submodule_str = submodule_dir.to_str().ok_or_else(|| {
        format!(
            "Submodule path contains invalid UTF-8: {}",
            submodule_dir.display()
        )
    })?;

    let output = Command::new("git")
        .args(["-C", submodule_str, "rev-parse", "HEAD"])
        .output()
        .map_err(|e| {
            format!(
                "Failed to execute git in submodule directory '{}' ({e}). \\\n\
Ensure git is installed and submodule is accessible.",
                submodule_dir.display()
            )
        })?;

    if !output.status.success() {
        return Err(format!(
            "Failed to resolve git HEAD in submodule '{}': git rev-parse returned {:?}",
            submodule_dir.display(),
            output.status
        ));
    }

    let resolved_sha = String::from_utf8_lossy(&output.stdout).trim().to_string();

    if resolved_sha != EXPECTED_GHOSTTY_SHA {
        return Err(format!(
            "Ghostty submodule revision mismatch at '{}': found '{resolved_sha}', expected '{EXPECTED_GHOSTTY_SHA}'. \\\n\
Please checkout the exact pinned revision: (cd '{}' && git checkout {EXPECTED_GHOSTTY_SHA}). \\\n\
Silent or automatic upstream network downloads during build are disallowed.",
            submodule_dir.display(),
            submodule_dir.display()
        ));
    }

    Ok(resolved_sha)
}

/// Maps a Cargo target triple to the corresponding Zig target triple string.
pub fn cargo_target_to_zig_target(cargo_target: &str) -> Result<&'static str, String> {
    match cargo_target {
        // Windows targets
        "x86_64-pc-windows-msvc" => Ok("x86_64-windows-msvc"),
        "x86_64-pc-windows-gnu" => Ok("x86_64-windows-gnu"),
        "aarch64-pc-windows-msvc" => Ok("aarch64-windows-msvc"),
        "aarch64-pc-windows-gnu" | "aarch64-pc-windows-gnullvm" => Ok("aarch64-windows-gnu"),

        // Linux targets
        "x86_64-unknown-linux-gnu" => Ok("x86_64-linux-gnu"),
        "x86_64-unknown-linux-musl" => Ok("x86_64-linux-musl"),
        "aarch64-unknown-linux-gnu" => Ok("aarch64-linux-gnu"),
        "aarch64-unknown-linux-musl" => Ok("aarch64-linux-musl"),

        // Apple / macOS targets
        "x86_64-apple-darwin" => Ok("x86_64-macos"),
        "aarch64-apple-darwin" | "arm64-apple-darwin" => Ok("aarch64-macos"),

        _ => Err(format!(
            "Unsupported or unmapped Cargo target triple: '{cargo_target}'. \\\n\
No corresponding Zig target mapping is defined for this target."
        )),
    }
}

/// Computes the link stem for a given static library artifact filename.
pub fn compute_link_lib_stem(filename: &str) -> Result<String, String> {
    if let Some(stem) = filename.strip_suffix(".lib") {
        if stem.is_empty() {
            return Err(format!("Invalid library filename: '{filename}'"));
        }
        Ok(stem.to_string())
    } else if let Some(stripped) = filename.strip_prefix("lib") {
        if let Some(stem) = stripped.strip_suffix(".a") {
            if stem.is_empty() {
                return Err(format!("Invalid library filename: '{filename}'"));
            }
            Ok(stem.to_string())
        } else {
            Err(format!(
                "Unrecognized static library extension in filename '{filename}' (expected .a or .lib)"
            ))
        }
    } else {
        Err(format!(
            "Unrecognized static library naming convention for '{filename}' (expected lib*.a or *.lib)"
        ))
    }
}

/// Select a rustc static-library specification without renaming the cached artifact.
/// Zig emits a `.lib` static archive for Windows GNU too, whereas rustc's default
/// GNU search adds `lib`/`.a`. Verbatim lookup preserves static archive bundling.
pub fn static_link_spec(cargo_target: &str, artifact: &Path) -> Result<String, String> {
    let filename = artifact
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "Invalid static library artifact path: {}",
                artifact.display()
            )
        })?;
    let stem = compute_link_lib_stem(filename)?;
    let windows_gnu =
        cargo_target.ends_with("-windows-gnu") || cargo_target.ends_with("-windows-gnullvm");
    if windows_gnu && filename.ends_with(".lib") {
        Ok(format!("static:+verbatim={filename}"))
    } else {
        Ok(format!("static={stem}"))
    }
}

/// Resolves the platform-correct static library artifact in `lib_dir` for `cargo_target`.
pub fn resolve_static_lib(lib_dir: &Path, cargo_target: &str) -> Result<(PathBuf, String), String> {
    let candidates: &[&str] = if cargo_target.contains("windows") {
        &["ghostty-vt-static.lib", "ghostty-vt.lib", "libghostty-vt.a"]
    } else {
        &["libghostty-vt.a", "ghostty-vt-static.lib", "ghostty-vt.lib"]
    };

    for &candidate in candidates {
        let candidate_path = lib_dir.join(candidate);
        if candidate_path.is_file() {
            let stem = compute_link_lib_stem(candidate)?;
            return Ok((candidate_path, stem));
        }
    }

    Err(format!(
        "libghostty-vt build completed successfully, but expected static library was not found in '{}' for target '{}'. \\\n\
Checked candidates: {}",
        lib_dir.display(),
        cargo_target,
        candidates.join(", ")
    ))
}

pub fn build_ghostty_vt_with_target_and_env(
    manifest_dir: &Path,
    out_dir: &Path,
    cargo_target: &str,
    zig_override: Option<&str>,
) -> Result<GhosttyBuildConfig, String> {
    let zig_binary = zig_override
        .map(|s| s.to_string())
        .or_else(|| env::var("ZIG").ok())
        .unwrap_or_else(|| "zig".to_string());

    let zig_version = verify_zig(&zig_binary)?;

    let submodule_dir = manifest_dir.join("vendor/ghostty");
    let resolved_sha = verify_submodule_sha(&submodule_dir)?;

    let zig_target = cargo_target_to_zig_target(cargo_target)?;

    let ghostty_prefix = out_dir.join("ghostty_vt");

    // Every worktree and every CARGO_TARGET_DIR gets a fresh OUT_DIR, so without a shared
    // cache each one recompiles libghostty-vt from scratch. The pinned SHA, Zig version and
    // target fully determine the artifact, so it is built once per host and reused. The
    // exclusive lock makes concurrent builds wait for the first one instead of duplicating it.
    let cache_entry = artifact_cache_entry(&submodule_dir, &resolved_sha, &zig_version, zig_target);
    let _cache_lock = cache_entry
        .as_ref()
        .and_then(|entry| lock_cache_entry(entry));
    let cache_entry = cache_entry.filter(|_| _cache_lock.is_some());
    if let Some(entry) = &cache_entry {
        if entry.join(ARTIFACT_CACHE_COMPLETE_MARKER).is_file() {
            match restore_cached_artifact(entry, &ghostty_prefix) {
                Ok(()) => {
                    return finish_build_config(
                        zig_binary,
                        zig_version,
                        submodule_dir,
                        resolved_sha,
                        out_dir,
                        &ghostty_prefix,
                        cargo_target,
                        zig_target,
                    );
                }
                Err(e) => println!(
                    "cargo:warning=Ignoring unusable libghostty-vt cache entry '{}': {e}",
                    entry.display()
                ),
            }
        }
    }

    let zig_cache_dir = out_dir.join("ghostty_zig_cache");
    let zig_global_cache_dir = out_dir.join("ghostty_zig_global_cache");

    fs::create_dir_all(&ghostty_prefix).map_err(|e| {
        format!(
            "Failed to create Ghostty prefix directory '{}': {e}",
            ghostty_prefix.display()
        )
    })?;
    fs::create_dir_all(&zig_cache_dir).map_err(|e| {
        format!(
            "Failed to create Ghostty Zig cache directory '{}': {e}",
            zig_cache_dir.display()
        )
    })?;
    fs::create_dir_all(&zig_global_cache_dir).map_err(|e| {
        format!(
            "Failed to create Ghostty Zig global cache directory '{}': {e}",
            zig_global_cache_dir.display()
        )
    })?;

    let ghostty_prefix_str = ghostty_prefix.to_str().ok_or_else(|| {
        format!(
            "Ghostty prefix path is not valid UTF-8: {}",
            ghostty_prefix.display()
        )
    })?;
    let zig_cache_dir_str = zig_cache_dir.to_str().ok_or_else(|| {
        format!(
            "Ghostty Zig cache path is not valid UTF-8: {}",
            zig_cache_dir.display()
        )
    })?;
    let zig_global_cache_dir_str = zig_global_cache_dir.to_str().ok_or_else(|| {
        format!(
            "Ghostty Zig global cache path is not valid UTF-8: {}",
            zig_global_cache_dir.display()
        )
    })?;

    let target_flag = format!("-Dtarget={zig_target}");

    let mut cmd = Command::new(&zig_binary);
    cmd.current_dir(&submodule_dir);
    // Zig 0.17 removed `zig build --global-cache-dir`; the frontend now resolves the global
    // cache from ZIG_GLOBAL_CACHE_DIR and hands it to the build runner itself.
    cmd.env("ZIG_GLOBAL_CACHE_DIR", zig_global_cache_dir_str);
    cmd.args([
        "build",
        "-Demit-lib-vt=true",
        "-Demit-xcframework=false",
        "-Demit-docs=false",
        "-Demit-exe=false",
        "-Demit-test-exe=false",
        "-Doptimize=ReleaseFast",
        &target_flag,
        "-p",
        ghostty_prefix_str,
        "--cache-dir",
        zig_cache_dir_str,
    ]);

    let output = cmd.output().map_err(|e| {
        format!("Failed to spawn `zig build` for libghostty-vt using binary '{zig_binary}': {e}")
    })?;

    if !output.status.success() {
        return Err(format!(
            "`zig build` for libghostty-vt failed with status {:?}:\nStdout:\n{}\nStderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    if cfg!(target_os = "linux") && cargo_target.ends_with("-apple-darwin") {
        fixup_darwin_cross_duplicate_memset(&ghostty_prefix, out_dir)?;
    }

    if let Some(entry) = &cache_entry {
        if let Err(e) = publish_cached_artifact(&ghostty_prefix, entry) {
            println!(
                "cargo:warning=Failed to publish libghostty-vt to shared cache '{}': {e}",
                entry.display()
            );
        }
    }

    finish_build_config(
        zig_binary,
        zig_version,
        submodule_dir,
        resolved_sha,
        out_dir,
        &ghostty_prefix,
        cargo_target,
        zig_target,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_build_config(
    zig_binary: String,
    zig_version: String,
    submodule_dir: PathBuf,
    resolved_sha: String,
    out_dir: &Path,
    ghostty_prefix: &Path,
    cargo_target: &str,
    zig_target: &str,
) -> Result<GhosttyBuildConfig, String> {
    let lib_dir = ghostty_prefix.join("lib");
    let include_dir = ghostty_prefix.join("include");
    let (static_lib_path, link_lib_stem) = resolve_static_lib(&lib_dir, cargo_target)?;

    Ok(GhosttyBuildConfig {
        zig_binary,
        zig_version,
        submodule_dir,
        resolved_sha,
        out_dir: out_dir.to_path_buf(),
        lib_dir,
        include_dir,
        static_lib_path,
        link_lib_stem,
        target: cargo_target.to_string(),
        zig_target: zig_target.to_string(),
    })
}

/// Zig's static `libghostty-vt.a` for macOS bundles both `compiler_rt.o` and
/// `ghostty-vt-static_zcu.o` (`quirks_memset.zig`), each defining `_memset`.
/// Apple's `ld64` tolerates this, whereas `ld64.lld` (used when cross-compiling
/// from Linux) rejects it with `duplicate symbol: memset`. Rename `_memset` inside
/// `compiler_rt.o` so `quirks_memset.zig` remains the sole definition.
fn fixup_darwin_cross_duplicate_memset(ghostty_prefix: &Path, out_dir: &Path) -> Result<(), String> {
    let archive = ghostty_prefix.join("lib").join("libghostty-vt.a");
    if !archive.is_file() {
        return Ok(());
    }

    let find_tool = |candidates: &[&str]| -> Result<String, String> {
        for &name in candidates {
            if Command::new(name)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                return Ok(name.to_string());
            }
        }
        Err(format!(
            "None of {} found on PATH for Mach-O libghostty-vt.a memset fixup",
            candidates.join(", ")
        ))
    };

    let llvm_ar = find_tool(&["llvm-ar-18", "llvm-ar"])?;
    let llvm_objcopy = find_tool(&["llvm-objcopy-18", "llvm-objcopy"])?;
    let llvm_ranlib = find_tool(&["llvm-ranlib-18", "llvm-ranlib"])?;

    let list_out = Command::new(&llvm_ar)
        .arg("t")
        .arg(&archive)
        .output()
        .map_err(|e| format!("Failed to list '{}' with {llvm_ar}: {e}", archive.display()))?;
    if !list_out.status.success() {
        return Err(format!(
            "{llvm_ar} t '{}' failed: {}",
            archive.display(),
            String::from_utf8_lossy(&list_out.stderr)
        ));
    }

    let members = String::from_utf8_lossy(&list_out.stdout);
    if !members.lines().any(|line| line.trim() == "compiler_rt.o") {
        return Ok(());
    }

    let fixup_dir = out_dir.join("ghostty_ar_fixup");
    if fixup_dir.exists() {
        fs::remove_dir_all(&fixup_dir).map_err(|e| {
            format!("Failed to clean fixup dir '{}': {e}", fixup_dir.display())
        })?;
    }
    fs::create_dir_all(&fixup_dir).map_err(|e| {
        format!("Failed to create fixup dir '{}': {e}", fixup_dir.display())
    })?;

    let run_checked = |tool: &str, args: &[&std::ffi::OsStr], cwd: &Path| -> Result<(), String> {
        let out = Command::new(tool)
            .args(args)
            .current_dir(cwd)
            .output()
            .map_err(|e| format!("Failed to spawn {tool}: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "{tool} {:?} failed:\nstdout: {}\nstderr: {}",
                args,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(())
    };

    run_checked(
        &llvm_ar,
        &[
            std::ffi::OsStr::new("x"),
            archive.as_os_str(),
            std::ffi::OsStr::new("compiler_rt.o"),
        ],
        &fixup_dir,
    )?;
    run_checked(
        &llvm_objcopy,
        &[
            std::ffi::OsStr::new("--redefine-sym"),
            std::ffi::OsStr::new("_memset=__zig_compiler_rt_memset"),
            std::ffi::OsStr::new("compiler_rt.o"),
        ],
        &fixup_dir,
    )?;
    run_checked(
        &llvm_ar,
        &[
            std::ffi::OsStr::new("r"),
            archive.as_os_str(),
            std::ffi::OsStr::new("compiler_rt.o"),
        ],
        &fixup_dir,
    )?;
    run_checked(&llvm_ranlib, &[archive.as_os_str()], &fixup_dir)?;

    let _ = fs::remove_dir_all(&fixup_dir);
    Ok(())
}

/// Host-wide cache root for prebuilt libghostty-vt artifacts. `FERRYX_GHOSTTY_CACHE_DIR`
/// overrides it; setting that variable to an empty string disables the cache.
fn artifact_cache_root() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("FERRYX_GHOSTTY_CACHE_DIR") {
        return (!dir.is_empty()).then(|| PathBuf::from(dir));
    }
    let base = if cfg!(target_os = "windows") {
        env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        env::var_os("HOME").map(|home| PathBuf::from(home).join("Library").join("Caches"))
    } else {
        env::var_os("XDG_CACHE_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
    };
    base.map(|base| base.join("ferryx").join("ghostty-vt"))
}

/// Returns the cache entry for this exact build, or `None` when the cache is disabled or
/// the vendored source has local modifications (a dirty tree must never hit or seed it).
fn artifact_cache_entry(
    submodule_dir: &Path,
    resolved_sha: &str,
    zig_version: &str,
    zig_target: &str,
) -> Option<PathBuf> {
    let root = artifact_cache_root()?;
    let pristine = Command::new("git")
        .arg("-C")
        .arg(submodule_dir)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .map(|output| output.status.success() && output.stdout.is_empty())
        .unwrap_or(false);
    if !pristine {
        println!(
            "cargo:warning=Ghostty source at '{}' has local changes; building libghostty-vt without the shared cache",
            submodule_dir.display()
        );
        return None;
    }
    Some(root.join(format!(
        "{resolved_sha}-zig{zig_version}-{zig_target}-ReleaseFast-{ARTIFACT_CACHE_SCHEMA}"
    )))
}

fn lock_cache_entry(entry: &Path) -> Option<fs::File> {
    let result = (|| -> std::io::Result<fs::File> {
        let parent = entry.parent().unwrap_or(entry);
        fs::create_dir_all(parent)?;
        let mut lock_path = entry.as_os_str().to_owned();
        lock_path.push(".lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(PathBuf::from(lock_path))?;
        file.lock()?;
        Ok(file)
    })();
    match result {
        Ok(file) => Some(file),
        Err(e) => {
            println!(
                "cargo:warning=Cannot lock libghostty-vt cache entry '{}' ({e}); building without the shared cache",
                entry.display()
            );
            None
        }
    }
}

fn restore_cached_artifact(entry: &Path, ghostty_prefix: &Path) -> std::io::Result<()> {
    if ghostty_prefix.exists() {
        fs::remove_dir_all(ghostty_prefix)?;
    }
    fs::create_dir_all(ghostty_prefix)?;
    for sub in ["lib", "include"] {
        copy_dir_recursive(&entry.join(sub), &ghostty_prefix.join(sub))?;
    }
    Ok(())
}

/// Copies the installed prefix into a temporary sibling and renames it into place, so a
/// reader never observes a half-written entry. Called with the entry lock held.
fn publish_cached_artifact(ghostty_prefix: &Path, entry: &Path) -> std::io::Result<()> {
    let mut staging = entry.as_os_str().to_owned();
    staging.push(format!(".tmp-{}", std::process::id()));
    let staging = PathBuf::from(staging);
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    for sub in ["lib", "include"] {
        copy_dir_recursive(&ghostty_prefix.join(sub), &staging.join(sub))?;
    }
    fs::write(staging.join(ARTIFACT_CACHE_COMPLETE_MARKER), b"")?;
    if entry.exists() {
        fs::remove_dir_all(entry)?;
    }
    fs::rename(&staging, entry)
}

fn copy_dir_recursive(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for item in fs::read_dir(from)? {
        let item = item?;
        let target = to.join(item.file_name());
        if item.file_type()?.is_dir() {
            copy_dir_recursive(&item.path(), &target)?;
        } else {
            fs::copy(item.path(), &target)?;
        }
    }
    Ok(())
}

#[allow(dead_code)]
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub const DEFAULT_HOST_TARGET: &str = "aarch64-apple-darwin";
#[allow(dead_code)]
#[cfg(all(target_arch = "x86_64", target_os = "macos"))]
pub const DEFAULT_HOST_TARGET: &str = "x86_64-apple-darwin";
#[allow(dead_code)]
#[cfg(all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"))]
pub const DEFAULT_HOST_TARGET: &str = "x86_64-unknown-linux-gnu";
#[allow(dead_code)]
#[cfg(all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"))]
pub const DEFAULT_HOST_TARGET: &str = "aarch64-unknown-linux-gnu";
#[allow(dead_code)]
#[cfg(all(target_arch = "x86_64", target_os = "windows", target_env = "msvc"))]
pub const DEFAULT_HOST_TARGET: &str = "x86_64-pc-windows-msvc";
#[allow(dead_code)]
#[cfg(all(target_arch = "x86_64", target_os = "windows", target_env = "gnu"))]
pub const DEFAULT_HOST_TARGET: &str = "x86_64-pc-windows-gnu";
#[allow(dead_code)]
#[cfg(not(any(
    all(target_arch = "aarch64", target_os = "macos"),
    all(target_arch = "x86_64", target_os = "macos"),
    all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"),
    all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"),
    all(target_arch = "x86_64", target_os = "windows", target_env = "msvc"),
    all(target_arch = "x86_64", target_os = "windows", target_env = "gnu"),
)))]
pub const DEFAULT_HOST_TARGET: &str = "unknown";

#[allow(dead_code)]
pub fn build_ghostty_vt_with_env(
    manifest_dir: &Path,
    out_dir: &Path,
    zig_override: Option<&str>,
) -> Result<GhosttyBuildConfig, String> {
    let cargo_target = env::var("TARGET")
        .or_else(|_| env::var("HOST"))
        .unwrap_or_else(|_| DEFAULT_HOST_TARGET.to_string());

    build_ghostty_vt_with_target_and_env(manifest_dir, out_dir, &cargo_target, zig_override)
}

/// Builds libghostty-vt from `<manifest_dir>/vendor/ghostty` and emits the Cargo directives that
/// link it. Called only by the build script of `crates/ferryx-vt`, which owns the Ghostty build.
pub fn build_ghostty_vt(manifest_dir: &Path) -> Result<GhosttyBuildConfig, String> {
    let out_dir = PathBuf::from(
        env::var("OUT_DIR").map_err(|e| format!("OUT_DIR environment variable is not set: {e}"))?,
    );
    let cargo_target =
        env::var("TARGET").map_err(|e| format!("TARGET environment variable is not set: {e}"))?;

    let config = build_ghostty_vt_with_target_and_env(manifest_dir, &out_dir, &cargo_target, None)?;

    // Export link search path and library
    println!(
        "cargo:rustc-link-search=native={}",
        config.lib_dir.display()
    );
    println!(
        "cargo:rustc-link-lib={}",
        static_link_spec(&config.target, &config.static_lib_path)?
    );
    println!("cargo:include={}", config.include_dir.display());
    println!("cargo:ghostty_lib_dir={}", config.lib_dir.display());
    println!("cargo:ghostty_include_dir={}", config.include_dir.display());
    println!("cargo:ghostty_sha={}", config.resolved_sha);
    println!("cargo:ghostty_zig_version={}", config.zig_version);
    println!("cargo:ghostty_target={}", config.target);
    println!("cargo:ghostty_zig_target={}", config.zig_target);
    println!(
        "cargo:ghostty_artifact={}",
        config.static_lib_path.display()
    );

    // Watch triggers for Cargo
    for watched in [
        "native_terminal/build_ghostty.rs",
        "native_terminal/ghostty_source_lock.json",
        "vendor/ghostty/build.zig",
        "vendor/ghostty/src",
        "vendor/ghostty/include",
    ] {
        println!(
            "cargo:rerun-if-changed={}",
            manifest_dir.join(watched).display()
        );
    }
    println!("cargo:rerun-if-env-changed=TARGET");
    println!("cargo:rerun-if-env-changed=HOST");
    println!("cargo:rerun-if-env-changed=ZIG");
    println!("cargo:rerun-if-env-changed=FERRYX_GHOSTTY_CACHE_DIR");

    Ok(config)
}
