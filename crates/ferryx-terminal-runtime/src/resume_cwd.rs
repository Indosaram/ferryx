use ferryx_daemon_client::daemon::protocol::{AgentProviderSession, ContinueMode, TerminalStartup};
use serde::Deserialize;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct SessionHeader {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    cwd: PathBuf,
}

pub fn resolve_agent_resume_cwd(startup: Option<&TerminalStartup>) -> io::Result<Option<PathBuf>> {
    let (agent_type, provider_session) = match startup {
        Some(TerminalStartup::AgentResume {
            agent_type,
            provider_session,
            ..
        })
        | Some(TerminalStartup::AgentContinue {
            agent_type,
            provider_session,
            mode: ContinueMode::Resume,
        }) => (agent_type, provider_session),
        _ => return Ok(None),
    };
    let agent = agent_type.trim().to_ascii_lowercase();
    // Only omo's store is searched here: omo and maho both write `<ts>_<id>.jsonl` with a `cwd`
    // header into it.
    if !ferryx_daemon_client::daemon::protocol::uses_omo_store(&agent) {
        return Ok(None);
    }

    let mut roots = Vec::new();
    for key in ["OMO_CODING_AGENT_DIR", "SENPI_CODING_AGENT_DIR"] {
        if let Some(dir) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            roots.push(PathBuf::from(dir).join("sessions"));
        }
    }
    for key in [
        "OMO_CODING_AGENT_SESSION_DIR",
        "SENPI_CODING_AGENT_SESSION_DIR",
    ] {
        if let Some(dir) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            roots.push(PathBuf::from(dir));
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = PathBuf::from(home);
        for marker in ferryx_agent_detect::registry::store_markers(&agent).unwrap_or_default() {
            roots.push(home.join(marker.trim_matches('/')));
        }
        let config = home.join(".omo");
        match fs::read_dir(config.join("profiles")) {
            Ok(profiles) => {
                for profile in profiles.flatten() {
                    if profile.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        roots.push(profile.path().join("agent/sessions"));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
    roots.sort();
    roots.dedup();
    // A caller-supplied path is read only after `open_beneath` proves it lies inside these roots.
    resolve_omo_cwd(provider_session, &roots)
}

/// The ONE list of agents a machine may publish (`session_metadata_provider`) and resume
/// (`spawn_machine`). Every listed family resumes from its id alone and is proven by a
/// process-bound adapter, its own per-session store CWD proof (`session_cwd`), or (for
/// antigravity) its own conversation transcript (`antigravity_transcript`). `pi` stays out
/// because `pi --session` requires a host transcript path rather than an id alone.
pub const MACHINE_RESUME_AGENTS: [&str; 16] = [
    "omo",
    "maho",
    "claude",
    "codex",
    "copilot",
    "cursor",
    "cursor-agent",
    "kimi",
    "gjc",
    "omp",
    "grok",
    "droid",
    "cline",
    "crush",
    "antigravity",
    "opencode",
];

/// Admitted agents whose store cannot prove, when they report, that the session belongs to the
/// target cwd. They are still published, but a spawn is refused with `AGENT_RESUME_UNSUPPORTED`.
/// copilot records none: `.omo-parity/facts/copilot-store-cwd-2026-10-22.md`.
pub const MACHINE_RESUME_NO_CWD_PROOF: [&str; 1] = ["copilot"];

pub fn machine_admits_agent(agent: &str) -> bool {
    MACHINE_RESUME_AGENTS.contains(&agent)
}

/// Whether process discovery answers for the pane it is asked about. antigravity's answers with
/// the last conversation of the folder, which two panes in one folder share.
pub fn discovery_names_the_pane(agent: &str) -> bool {
    ferryx_agent_detect::registry::discovery(agent)
        != Some(ferryx_agent_detect::registry::Discovery::AntigravityStore)
}

/// Whether a remote spawn may resume `agent` at all; the cwd proof is still required after this.
pub fn machine_spawn_admits_agent(agent: &str) -> bool {
    machine_admits_agent(agent) && !MACHINE_RESUME_NO_CWD_PROOF.contains(&agent)
}

/// The folder a remote resume of `provider` runs in: the cwd the provider store records for the
/// id. `requested` wins when the store names it; otherwise a recorded cwd inside `scope` does, so a
/// conversation opened from a pane in a parent or sibling folder of its project still comes back.
/// Reads the user's own stores, so call it on a blocking worker. Errors are machine error codes.
pub fn verify_machine_resume_cwd(
    agent: &str,
    provider: &AgentProviderSession,
    requested: &Path,
    scope: &Path,
    // The environment variable and managed home of the account the agent runs under.
    account_home: Option<(&str, &Path)>,
) -> Result<PathBuf, &'static str> {
    let store_backed = ferryx_agent_detect::registry::discovery(agent)
        == Some(ferryx_agent_detect::registry::Discovery::EnvironmentThenOpenFiles);
    let resolved = if store_backed
        && machine_spawn_admits_agent(agent)
        && provider.transcript_path.is_none()
    {
        // omo and maho keep the richer root search (env overrides, profiles).
        let startup = TerminalStartup::AgentResume {
            agent_type: agent.into(),
            provider_session: provider.clone(),
            profile: None,
        };
        resolve_agent_resume_cwd(Some(&startup))
            .map_err(|_| "AGENT_TRANSCRIPT_UNVERIFIED")
            .and_then(|cwd| cwd.ok_or("AGENT_TRANSCRIPT_UNVERIFIED"))
            .map(|cwd| vec![cwd])
    } else {
        let home =
            ferryx_foundation::runtime_paths::home_dir().ok_or("AGENT_TRANSCRIPT_UNVERIFIED")?;
        resolve_machine_resume_cwds_in(
            agent,
            provider,
            &ferryx_scope::agent_discovery::provider_history_roots_with_env(&home, |key| {
                match account_home {
                    Some((name, dir)) if name == key => Some(dir.as_os_str().to_os_string()),
                    _ => std::env::var_os(key),
                }
            }),
        )
    };
    matching_any_cwd(resolved?, requested, scope)
}

/// `verify_machine_resume_cwd` against explicit store roots (the injection seam for tests).
#[cfg(any(test, feature = "test-support"))]
pub fn verify_machine_resume_cwd_in(
    agent: &str,
    provider: &AgentProviderSession,
    roots: &[(
        ferryx_foundation::scoped_contracts::CanonicalProvider,
        PathBuf,
    )],
    requested: &Path,
) -> Result<PathBuf, &'static str> {
    matching_any_cwd(
        resolve_machine_resume_cwds_in(agent, provider, roots)?,
        requested,
        requested,
    )
}

fn resolve_machine_resume_cwds_in(
    agent: &str,
    provider: &AgentProviderSession,
    roots: &[(
        ferryx_foundation::scoped_contracts::CanonicalProvider,
        PathBuf,
    )],
) -> Result<Vec<PathBuf>, &'static str> {
    use ferryx_foundation::scoped_contracts::CanonicalProvider;
    use ferryx_scope::history::{provider_from_wire, session_cwds as store_session_cwds};
    if !machine_spawn_admits_agent(agent) || provider.transcript_path.is_some() {
        return Err("AGENT_RESUME_UNSUPPORTED");
    }
    let wire = if agent == "cursor-agent" {
        "cursor"
    } else {
        agent
    };
    let kind = provider_from_wire(wire).ok_or("AGENT_RESUME_UNSUPPORTED")?;
    if kind == CanonicalProvider::Omo {
        let omo_roots: Vec<PathBuf> = roots
            .iter()
            .filter(|(p, _)| *p == kind)
            .map(|(_, root)| root.clone())
            .collect();
        return resolve_omo_cwd(provider, &omo_roots)
            .map_err(|_| "AGENT_TRANSCRIPT_UNVERIFIED")?
            .ok_or("AGENT_TRANSCRIPT_UNVERIFIED")
            .map(|cwd| vec![cwd]);
    }
    store_session_cwds(roots, kind, &provider.id).map_err(|_| "AGENT_TRANSCRIPT_UNVERIFIED")
}

fn matching_any_cwd(
    recorded: Vec<PathBuf>,
    requested: &Path,
    scope: &Path,
) -> Result<PathBuf, &'static str> {
    let canonical_recorded: Vec<PathBuf> = recorded
        .into_iter()
        .filter_map(|candidate| fs::canonicalize(candidate).ok())
        .collect();
    if canonical_recorded.is_empty() {
        return Err("AGENT_TRANSCRIPT_UNVERIFIED");
    }
    let requested = fs::canonicalize(requested).map_err(|_| "INVALID_PATH")?;
    if canonical_recorded.contains(&requested) {
        return Ok(requested);
    }
    let scope = fs::canonicalize(scope).map_err(|_| "INVALID_PATH")?;
    canonical_recorded
        .into_iter()
        .find(|canonical| canonical.starts_with(&scope))
        .ok_or("AGENT_CWD_MISMATCH")
}

/// Windows has no `openat`, so the non-Unix containment walk ends by reopening the checked path.
#[cfg(not(unix))]
fn open_readonly(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(not(unix))]
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Session transcript must be a regular file",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    options.open(path)
}

/// The recorded project directory of the session `expected_id` in an already-open record.
///
/// Takes the handle, not a path, so the bytes are read from the same file whose provenance the
/// caller checked: a path re-opened here could name a different file by then.
fn session_header_cwd(file: std::fs::File, expected_id: &str) -> io::Result<PathBuf> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Session transcript must be a regular file",
        ));
    }
    let mut header_line = String::new();
    BufReader::new(file.take(65537)).read_line(&mut header_line)?;
    if header_line.len() > 65536 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Session header exceeds 64 KiB",
        ));
    }
    let header: SessionHeader = serde_json::from_str(&header_line)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if header.kind != "session" || header.id != expected_id || !header.cwd.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Session header must match the requested id and contain an absolute CWD",
        ));
    }
    Ok(header.cwd)
}

fn resolve_omo_cwd(
    provider: &AgentProviderSession,
    session_roots: &[PathBuf],
) -> io::Result<Option<PathBuf>> {
    if let Some(path) = &provider.transcript_path {
        let file = open_beneath(Path::new(path), session_roots)?;
        return session_header_cwd(file, provider.id.trim()).map(Some);
    }
    let suffix = format!("_{}.jsonl", provider.id.trim());
    let mut found = None;
    for root in session_roots {
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if let Ok(sub_entries) = fs::read_dir(entry.path()) {
                    for file in sub_entries.flatten() {
                        files.push(file.path());
                    }
                }
            } else {
                files.push(entry.path());
            }
        }
        for path in files {
            if !path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(&suffix))
            {
                continue;
            }
            let cwd = match open_beneath(&path, session_roots)
                .and_then(|file| session_header_cwd(file, provider.id.trim()))
            {
                Ok(cwd) => cwd,
                // One unreadable record must not hide the id's real record under another root: a
                // file whose name merely ends in this id, or a header that does not match, is not
                // this session. A failure that no root can satisfy surfaces at the end as
                // `NotFound` rather than as this candidate's error.
                Err(_) => continue,
            };
            if found.as_ref().is_some_and(|previous| previous != &cwd) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Conflicting project directories for the requested session id",
                ));
            }
            found = Some(cwd);
        }
    }
    found.map(Some).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Cannot find the requested OMO session's original project directory",
        )
    })
}

/// Opens a caller-supplied session record, refusing anything that leaves an admitted store root.
///
/// `session_header_cwd` reads a header off whatever handle it is given, so a path alone is
/// self-certifying: a header-valid file anywhere on the disk would pass the id and cwd checks. The
/// root is therefore the trust anchor - it is this process's own construction (the home directory
/// plus a registry marker), opened once by path - and the claim's components *below* that root are
/// then walked with `openat` and `O_NOFOLLOW` at every step, the leaf read through the same handle
/// that was checked. Never `canonicalize`-then-open: a swapped intermediate directory redirects
/// between those two calls, and `O_NOFOLLOW` on the final component alone does not help.
///
/// `.`, `..` and empty components are refused before any syscall, so the filesystem never gets to
/// interpret a traversal token.
#[cfg(unix)]
fn open_beneath(claimed: &Path, roots: &[PathBuf]) -> io::Result<std::fs::File> {
    use std::os::unix::io::{AsRawFd, FromRawFd};

    /// The plain names of `path`, dropping only the leading root/prefix marker.
    fn plain_components(path: &Path) -> io::Result<Vec<std::ffi::OsString>> {
        path.components()
            .filter(|component| {
                !matches!(
                    component,
                    std::path::Component::RootDir | std::path::Component::Prefix(_)
                )
            })
            .map(|component| match component {
                std::path::Component::Normal(name) => Ok(name.to_os_string()),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Session transcript path must name plain path components",
                )),
            })
            .collect()
    }

    if !claimed.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Session transcript path must be absolute",
        ));
    }
    let components = plain_components(claimed)?;
    let name = |component: &std::ffi::OsStr| {
        std::ffi::CString::new(component.as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid path component"))
    };
    let from_fd = |fd: libc::c_int| {
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a freshly opened descriptor this branch alone owns.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    };

    let mut last = io::Error::new(
        io::ErrorKind::NotFound,
        "No admitted store root holds this session",
    );
    for root in roots {
        // The root itself is opened by path: its own leading components (`/var` on macOS, a home
        // directory below a symlink) are not part of the claim and are not ours to reject.
        let mut current = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(root)
        {
            Ok(dir) => dir,
            Err(error) => {
                last = error;
                continue;
            }
        };
        let root_components = plain_components(root)?;
        // The claim must literally live under this root; anything else is another store's file.
        if components.len() <= root_components.len()
            || !root_components
                .iter()
                .zip(&components)
                .all(|(root, claim)| root == claim)
        {
            last = io::Error::new(
                io::ErrorKind::InvalidInput,
                "Session transcript is outside every admitted store root",
            );
            continue;
        }
        let below = &components[root_components.len()..];
        let mut walked = Ok(());
        for (index, component) in below.iter().enumerate() {
            let is_leaf = index + 1 == below.len();
            let step = name(component).and_then(|position| {
                // The leaf is a file, so `O_DIRECTORY` there would fail every legitimate resume;
                // `O_NONBLOCK` matches the by-path open so a fifo cannot stall it either.
                let flags = libc::O_RDONLY
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC
                    | libc::O_NONBLOCK
                    | if is_leaf { 0 } else { libc::O_DIRECTORY };
                // SAFETY: `position` is a valid NUL-terminated C string and `current` is live.
                from_fd(unsafe { libc::openat(current.as_raw_fd(), position.as_ptr(), flags) })
            });
            match step {
                Ok(opened) if is_leaf => return Ok(opened),
                Ok(opened) => current = opened,
                Err(error) => {
                    walked = Err(error);
                    break;
                }
            }
        }
        // Reaching here with `Ok` means the claim named the root itself, not a file under it.
        last = walked.err().unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Session transcript path must name a file below its store root",
            )
        });
    }
    Err(last)
}

/// Opens a caller-supplied session record, refusing anything outside an admitted store root.
///
/// Windows has no `openat`, so containment is checked by comparing canonical paths after a
/// per-component reparse-point refusal. That leaves the window the Unix walk closes - the file is
/// reopened by path - so it is stated here rather than implied: this target does not harden the
/// local spawn path against a concurrent swap, and nothing on it claims to.
#[cfg(not(unix))]
fn open_beneath(claimed: &Path, roots: &[PathBuf]) -> io::Result<std::fs::File> {
    if !claimed.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Session transcript path must be absolute",
        ));
    }
    if claimed.components().any(|component| {
        !matches!(
            component,
            std::path::Component::Normal(_)
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Session transcript path must name plain path components",
        ));
    }
    let inside = roots.iter().find_map(|root| {
        let (Ok(root), Ok(claim)) = (fs::canonicalize(root), fs::canonicalize(claimed)) else {
            return None;
        };
        (claim != root && claim.starts_with(&root)).then_some((root, claim))
    });
    let Some((root, claim)) = inside else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Session transcript is outside every admitted store root",
        ));
    };
    // Only the components *below* the root are the claim's: an ancestor of the root is where the
    // store was installed, not something a session record chose, and the Unix walk leaves it alone
    // for the same reason.
    let mut current = root.clone();
    for component in claim
        .strip_prefix(&root)
        .map(|below| below.components())
        .into_iter()
        .flatten()
    {
        current.push(component);
        let is_link = fs::symlink_metadata(&current)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false);
        if is_link {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Session transcript path must not contain a link",
            ));
        }
    }
    open_readonly(&claim)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_daemon_client::daemon::protocol::AgentProviderSessionKey;
    use std::fs;
    use std::path::Path;

    const SESSION_ID: &str = "01a07b36-eb98-70e4-a432-c631ea4af1fe";

    fn transcript(root: &Path, id: &str, cwd: &Path) -> PathBuf {
        let project = root.join("encoded-project");
        fs::create_dir_all(&project).unwrap();
        let path = project.join(format!("2026-09-07T09-33-11-960Z_{id}.jsonl"));
        let header = serde_json::json!({"type": "session", "id": id, "cwd": cwd});
        fs::write(&path, format!("{header}\n{{\"type\":\"message\"}}\n")).unwrap();
        path
    }

    fn provider(path: Option<&Path>) -> AgentProviderSession {
        AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: SESSION_ID.to_string(),
            transcript_path: path.map(|p| p.to_string_lossy().into_owned()),
        }
    }

    #[test]
    fn restores_nested_project_from_reported_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project/vuev.net");
        let path = transcript(dir.path(), SESSION_ID, &cwd);
        let roots = [dir.path().to_path_buf()];
        assert_eq!(
            resolve_omo_cwd(&provider(Some(&path)), &roots).unwrap(),
            Some(cwd)
        );
    }

    #[test]
    fn repairs_legacy_id_only_state_from_exact_session_header() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project/vuev.net");
        transcript(dir.path(), SESSION_ID, &cwd);
        transcript(dir.path(), "another-session", &dir.path().join("unrelated"));
        assert_eq!(
            resolve_omo_cwd(&provider(None), &[dir.path().to_path_buf()]).unwrap(),
            Some(cwd)
        );
    }

    #[test]
    fn rejects_transcript_belonging_to_another_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript(dir.path(), "another-session", dir.path());
        assert!(resolve_omo_cwd(&provider(Some(&path)), &[dir.path().to_path_buf()]).is_err());
    }

    #[test]
    fn rejects_missing_legacy_session_instead_of_using_pane_root() {
        let dir = tempfile::tempdir().unwrap();
        let error = resolve_omo_cwd(&provider(None), &[dir.path().to_path_buf()]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn rejects_relative_project_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript(dir.path(), SESSION_ID, Path::new("relative/project"));
        assert!(resolve_omo_cwd(&provider(Some(&path)), &[dir.path().to_path_buf()]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifo_transcripts() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        let mut stream = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        writeln!(
            stream,
            "{}",
            serde_json::json!({
                "type": "session", "id": SESSION_ID, "cwd": dir.path(),
            })
        )
        .unwrap();
        assert!(resolve_omo_cwd(&provider(Some(&path)), &[dir.path().to_path_buf()]).is_err());
    }

    #[test]
    fn rejects_conflicting_project_directories_for_same_id() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        transcript(first.path(), SESSION_ID, first.path());
        transcript(second.path(), SESSION_ID, second.path());
        assert!(resolve_omo_cwd(
            &provider(None),
            &[first.path().to_path_buf(), second.path().to_path_buf()],
        )
        .is_err());
    }

    #[test]
    fn non_omo_startups_keep_their_existing_directory_contract() {
        assert_eq!(resolve_agent_resume_cwd(None).unwrap(), None);
        let startup = TerminalStartup::AgentResume {
            agent_type: "claude".to_string(),
            provider_session: provider(None),
            profile: None,
        };
        assert_eq!(resolve_agent_resume_cwd(Some(&startup)).unwrap(), None);
    }

    /// A harness over the two environment variables `resolve_agent_resume_cwd` reads, so a test can
    /// point the builder at a temporary home without touching the real one and without two tests
    /// fighting over the process globals.
    struct ResumeEnv {
        _guard: std::sync::MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    /// The process environment is global, so every test that rewrites it must hold one lock. A
    /// per-constructor `static` would let `new` and `without_home` run at the same time and each
    /// would restore a HOME the other never saw.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl ResumeEnv {
        const KEYS: [&'static str; 6] = [
            "HOME",
            "USERPROFILE",
            "OMO_CODING_AGENT_DIR",
            "SENPI_CODING_AGENT_DIR",
            "OMO_CODING_AGENT_SESSION_DIR",
            "SENPI_CODING_AGENT_SESSION_DIR",
        ];

        fn new(home: &Path) -> Self {
            let guard = ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let saved = Self::KEYS
                .iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect();
            for key in Self::KEYS {
                std::env::remove_var(key);
            }
            std::env::set_var("HOME", home);
            std::env::set_var("USERPROFILE", home);
            Self {
                _guard: guard,
                saved,
            }
        }

        fn without_home() -> Self {
            let guard = ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let saved = Self::KEYS
                .iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect();
            for key in Self::KEYS {
                std::env::remove_var(key);
            }
            Self {
                _guard: guard,
                saved,
            }
        }
    }

    impl Drop for ResumeEnv {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    /// A `maho` provider as the post-split report carries it: mhc hosts the pane, so the record may
    /// sit in maho's store or in omo's pre-split one.
    fn maho_session(id: &str) -> AgentProviderSession {
        AgentProviderSession {
            launcher: Some(ferryx_daemon_client::daemon::protocol::AgentLauncher::Mhc),
            key: AgentProviderSessionKey::SessionId,
            id: id.to_string(),
            transcript_path: None,
        }
    }

    fn startup(agent: &str, provider_session: AgentProviderSession) -> TerminalStartup {
        TerminalStartup::AgentResume {
            agent_type: agent.to_string(),
            provider_session,
            profile: None,
        }
    }

    #[test]
    fn a_pathless_maho_session_is_found_in_omos_pre_split_store() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project/ferryx");
        let store = home.path().join(".omo/agent/sessions");
        fs::create_dir_all(&store).unwrap();
        let path = transcript(&store, SESSION_ID, &cwd);
        assert!(
            path.is_file(),
            "fixture must write the record mhc writes today"
        );

        let _env = ResumeEnv::new(home.path());
        assert_eq!(
            resolve_agent_resume_cwd(Some(&startup("maho", maho_session(SESSION_ID)))).unwrap(),
            Some(cwd)
        );
    }

    #[test]
    fn a_maho_session_without_a_launcher_resumes_from_omos_store() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project/ferryx");
        let store = home.path().join(".omo/agent/sessions");
        fs::create_dir_all(&store).unwrap();
        let path = transcript(&store, SESSION_ID, &cwd);

        let _env = ResumeEnv::new(home.path());
        for reported in [None, Some(path.to_string_lossy().into_owned())] {
            let mut session = maho_session(SESSION_ID);
            session.launcher = None;
            session.transcript_path = reported;
            assert_eq!(
                resolve_agent_resume_cwd(Some(&startup("maho", session))).unwrap(),
                Some(cwd.clone())
            );
        }
    }

    #[test]
    fn a_reloaded_mhc_pane_resumes_from_the_transcript_path_it_reported() {
        // The state a reloaded mhc pane persists: agent `maho`, launcher `mhc`, and the path of the
        // record mhc opened under omo's store. Refusing it left the pane unrestartable.
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project/ferryx");
        let store = home.path().join(".omo/agent/sessions");
        fs::create_dir_all(&store).unwrap();
        let path = transcript(&store, SESSION_ID, &cwd);

        let _env = ResumeEnv::new(home.path());
        let mut reported = maho_session(SESSION_ID);
        reported.transcript_path = Some(path.to_string_lossy().into_owned());
        assert_eq!(
            resolve_agent_resume_cwd(Some(&startup("maho", reported))).unwrap(),
            Some(cwd)
        );
    }

    #[test]
    fn a_reported_mhc_transcript_outside_every_store_root_is_never_read() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project/ferryx");
        let path = transcript(elsewhere.path(), SESSION_ID, &cwd);

        let _env = ResumeEnv::new(home.path());
        let mut escape = maho_session(SESSION_ID);
        escape.launcher = None;
        escape.transcript_path = Some(path.to_string_lossy().into_owned());
        assert!(
            resolve_agent_resume_cwd(Some(&startup("maho", escape))).is_err(),
            "admitting maho's path must not admit a record outside the store roots"
        );
    }

    #[test]
    fn a_maho_session_found_in_two_stores_with_different_cwds_stays_unverified() {
        let home = tempfile::tempdir().unwrap();
        let own = home.path().join("project/own");
        let pre_split = home.path().join("project/pre-split");
        for (root, cwd) in [("agent/sessions", &own), ("sessions", &pre_split)] {
            let store = home.path().join(".omo").join(root);
            fs::create_dir_all(&store).unwrap();
            transcript(&store, SESSION_ID, cwd);
        }

        let _env = ResumeEnv::new(home.path());
        assert!(
            resolve_agent_resume_cwd(Some(&startup("maho", maho_session(SESSION_ID)))).is_err(),
            "two records for one id must never let the builder pick one silently"
        );
    }

    #[test]
    fn a_transcript_outside_every_store_root_is_never_read() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project/ferryx");
        // Header-valid, right id, absolute cwd: everything the old path check asked for.
        let path = transcript(elsewhere.path(), SESSION_ID, &cwd);

        let _env = ResumeEnv::new(home.path());
        let mut escape = provider(Some(&path));
        escape.id = SESSION_ID.to_string();
        assert!(
            resolve_agent_resume_cwd(Some(&startup("omo", escape))).is_err(),
            "a header-valid record outside the store roots is not a session of this store"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_transcript_reached_through_a_link_is_never_read() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project/ferryx");
        let real = transcript(elsewhere.path(), SESSION_ID, &cwd);
        let store = home.path().join(".omo/agent/sessions");
        fs::create_dir_all(&store).unwrap();
        let linked = store.join(real.file_name().unwrap());
        std::os::unix::fs::symlink(&real, &linked).unwrap();

        let _env = ResumeEnv::new(home.path());
        assert!(
            resolve_agent_resume_cwd(Some(&startup("omo", provider(Some(&linked))))).is_err(),
            "a link out of the store must not be followed, however valid its target"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_intermediate_directory_that_is_a_link_is_never_followed() {
        // `O_NOFOLLOW` on the leaf alone misses this: the leaf is a regular file inside a real
        // directory, and only the directory the claim names is the link.
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project/ferryx");
        let real = transcript(elsewhere.path(), SESSION_ID, &cwd);
        let real_dir = real.parent().unwrap();
        let store = home.path().join(".omo/agent/sessions");
        fs::create_dir_all(&store).unwrap();
        let linked_dir = store.join("proj");
        std::os::unix::fs::symlink(real_dir, &linked_dir).unwrap();
        let via_link = linked_dir.join(real.file_name().unwrap());
        assert!(
            via_link.is_file(),
            "the claim must name a file that really opens"
        );

        let _env = ResumeEnv::new(home.path());
        assert!(
            resolve_agent_resume_cwd(Some(&startup("omo", provider(Some(&via_link))))).is_err(),
            "a link in an intermediate component redirects the walk and must be refused"
        );
    }

    #[test]
    fn a_traversal_component_is_refused_without_touching_the_filesystem() {
        let home = tempfile::tempdir().unwrap();
        let store = home.path().join(".omo/agent/sessions");
        fs::create_dir_all(&store).unwrap();
        let cwd = home.path().join("project/ferryx");
        let path = transcript(&store, SESSION_ID, &cwd);
        let lexical = store
            .join("..")
            .join("sessions")
            .join(path.file_name().unwrap());

        let _env = ResumeEnv::new(home.path());
        assert!(
            resolve_agent_resume_cwd(Some(&startup("omo", provider(Some(&lexical))))).is_err(),
            "`..` must be refused before any syscall, even when it resolves inside the store"
        );
    }

    #[test]
    fn a_pathless_provider_with_no_home_proves_nothing() {
        // No store to search means no proof of the session's project, and a resume that cannot
        // prove where the conversation lives must be refused rather than started elsewhere.
        let _env = ResumeEnv::without_home();
        assert!(
            resolve_agent_resume_cwd(Some(&startup("maho", maho_session(SESSION_ID)))).is_err()
        );
    }

    #[test]
    fn resolved_resume_directory_is_used_by_a_real_process() {
        // A caller-supplied record is only read from inside an admitted store root, so the fixture
        // lives in omo's own store rather than in a bare temp directory.
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project/vuev.net");
        fs::create_dir_all(&cwd).unwrap();
        let cwd = fs::canonicalize(cwd).unwrap();
        let store = home.path().join(".omo/agent/sessions");
        fs::create_dir_all(&store).unwrap();
        let path = transcript(&store, SESSION_ID, &cwd);
        let startup = TerminalStartup::AgentResume {
            agent_type: "omo".to_string(),
            provider_session: provider(Some(&path)),
            profile: None,
        };
        let _env = ResumeEnv::new(home.path());
        let resolved = resolve_agent_resume_cwd(Some(&startup)).unwrap().unwrap();
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd.exe");
            command.args(["/D", "/C", "cd"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = std::process::Command::new("/bin/pwd");
        let output = command.current_dir(&resolved).output().unwrap();
        assert!(output.status.success());
        let printed = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        assert_eq!(fs::canonicalize(printed).unwrap(), cwd);
    }

    #[cfg(unix)]
    #[test]
    fn regression_local_pty_create_7_resolve_omo_cwd_ignores_unreadable_entries() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let unreadable_dir = dir.path().join("unreadable_dir");
        fs::create_dir(&unreadable_dir).unwrap();
        fs::set_permissions(&unreadable_dir, fs::Permissions::from_mode(0o000)).unwrap();

        let cwd = dir.path().join("project/vuev.net");
        transcript(dir.path(), SESSION_ID, &cwd);

        let result = resolve_omo_cwd(
            &provider(None),
            &[unreadable_dir.clone(), dir.path().to_path_buf()],
        );
        let _ = fs::set_permissions(&unreadable_dir, fs::Permissions::from_mode(0o755));
        assert_eq!(result.unwrap(), Some(cwd));
    }

    // Gap C27: a remote machine spawn resumes a non-omo agent only in the cwd its own store
    // records for the session. Each store below copies the shape the history readers parse
    // (`ferryx_scope/history/fixtures`, `ferryx_scope/history/tests.rs`).
    use ferryx_foundation::scoped_contracts::CanonicalProvider;

    const UNKNOWN_ID: &str = "0f0f0f0f-0000-4000-8000-0000000000ff";

    #[test]
    fn a_conversation_resumes_in_its_recorded_folder_inside_the_scope() {
        let workspace = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(workspace.path()).unwrap();
        let (project, sibling) = (root.join("playstore"), root.join("other"));
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        let recorded = || vec![project.clone()];

        assert_eq!(
            matching_any_cwd(recorded(), &root, &root),
            Ok(project.clone())
        );
        assert_eq!(
            matching_any_cwd(recorded(), &sibling, &root),
            Ok(project.clone())
        );
        assert_eq!(
            matching_any_cwd(vec![project.clone(), sibling.clone()], &sibling, &root),
            Ok(sibling.clone())
        );
        assert_eq!(
            matching_any_cwd(recorded(), &sibling, &sibling),
            Err("AGENT_CWD_MISMATCH")
        );
    }

    fn stored(id: &str) -> AgentProviderSession {
        AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: id.to_string(),
            transcript_path: None,
        }
    }

    fn put(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    /// A history fixture with its `"__CWD__"` placeholder replaced by `cwd` as a JSON string.
    fn fill(body: &str, cwd: &Path) -> String {
        body.replace(
            "\"__CWD__\"",
            &serde_json::to_string(&cwd.to_string_lossy()).unwrap(),
        )
    }

    /// The C27 contract over a store at `root` that records session `id` in `project`: the
    /// recorded cwd admits the spawn, any other directory is a mismatch, and an id the store
    /// does not hold is unverified.
    fn assert_spawn_contract(
        agent: &str,
        kind: CanonicalProvider,
        root: &Path,
        id: &str,
        project: &Path,
    ) {
        let roots = [(kind, root.to_path_buf())];
        let other = tempfile::tempdir().unwrap();
        assert_eq!(
            verify_machine_resume_cwd_in(agent, &stored(id), &roots, project),
            Ok(fs::canonicalize(project).unwrap()),
            "{agent}: the store's own cwd must admit the spawn"
        );
        assert_eq!(
            verify_machine_resume_cwd_in(agent, &stored(id), &roots, other.path()),
            Err("AGENT_CWD_MISMATCH"),
            "{agent}: another directory must be refused"
        );
        assert_eq!(
            verify_machine_resume_cwd_in(agent, &stored(UNKNOWN_ID), &roots, project),
            Err("AGENT_TRANSCRIPT_UNVERIFIED"),
            "{agent}: an id the store does not hold must be refused"
        );
    }

    #[test]
    fn machine_resume_claude_requires_its_store_cwd() {
        let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "63ba88ec-b3cb-4a70-8a32-f5d1ad07e749";
        let record = serde_json::json!({"type":"user","uuid":"a","parentUuid":null,"sessionId":id,"cwd":project.path(),"version":"2.1.251","message":{"role":"user","content":[{"type":"text","text":"hi"}]}});
        put(
            &root
                .path()
                .join("-encoded-project")
                .join(format!("{id}.jsonl")),
            &format!("{record}\n"),
        );
        assert_spawn_contract(
            "claude",
            CanonicalProvider::Claude,
            root.path(),
            id,
            project.path(),
        );
    }

    #[test]
    fn machine_resume_codex_requires_its_store_cwd() {
        let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "019ec598-c800-7000-8000-000000000001";
        let meta = serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":project.path(),"cli_version":"0.153.2"}});
        put(
            &root
                .path()
                .join("2026/10/22")
                .join(format!("rollout-2026-10-22T00-00-00-{id}.jsonl")),
            &format!("{meta}\n"),
        );
        assert_spawn_contract(
            "codex",
            CanonicalProvider::Codex,
            root.path(),
            id,
            project.path(),
        );
    }

    #[test]
    fn machine_resume_omo_omp_gjc_require_their_session_header_cwd() {
        for (agent, kind, body, id) in [
            (
                "omo",
                CanonicalProvider::Omo,
                ferryx_scope::history::fixtures::OMO_SESSION,
                "01a16281-1b66-764d-87a3-4ea9321c5bd8",
            ),
            (
                "omp",
                CanonicalProvider::Omp,
                ferryx_scope::history::fixtures::OMP_SESSION,
                "01a16270-e358-7635-88e4-1b2f84460057",
            ),
            (
                "gjc",
                CanonicalProvider::Gjc,
                ferryx_scope::history::fixtures::GJC_SESSION,
                "01a16274-abd4-7581-8f9c-22214661ef6a",
            ),
        ] {
            let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            put(
                &root
                    .path()
                    .join("--slug--")
                    .join(format!("2026-10-22T07-26-30-758Z_{id}.jsonl")),
                &fill(body, project.path()),
            );
            assert_spawn_contract(agent, kind, root.path(), id, project.path());
        }
    }

    #[test]
    fn machine_resume_kimi_requires_the_kimi_json_cwd_of_its_md5_folder() {
        use md5::{Digest as _, Md5};
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "cb0ab2dd-f2e4-4a49-9c8b-843d866bb8f2";
        let cwd = project.path().to_string_lossy().into_owned();
        let root = home.path().join(".kimi").join("sessions");
        put(
            &root
                .join(format!("{:x}", Md5::digest(cwd.as_bytes())))
                .join(id)
                .join("context.jsonl"),
            ferryx_scope::history::fixtures::KIMI_CONTEXT,
        );
        put(
            &home.path().join(".kimi").join("kimi.json"),
            &serde_json::json!({"work_dirs":[{"path":cwd,"kaos":"local","last_session_id":id}]})
                .to_string(),
        );
        assert_spawn_contract("kimi", CanonicalProvider::Kimi, &root, id, project.path());
    }

    /// A minimal cursor `store.db`: the hex JSON `meta` row names the root blob, and the root
    /// tree node carries the workspace as field 21 { field 1: path } with no child entries.
    #[cfg(unix)]
    fn write_cursor_store(root: &Path, id: &str, cwd: &str) {
        use md5::{Digest as _, Md5};
        fn varint(out: &mut Vec<u8>, mut value: usize) {
            loop {
                let byte = (value & 0x7f) as u8;
                value >>= 7;
                if value == 0 {
                    out.push(byte);
                    return;
                }
                out.push(byte | 0x80);
            }
        }
        let mut workspace = vec![0x0a];
        varint(&mut workspace, cwd.len());
        workspace.extend_from_slice(cwd.as_bytes());
        let mut node = vec![0xaa, 0x01];
        varint(&mut node, workspace.len());
        node.extend(workspace);
        let meta = serde_json::json!({"agentId": id, "latestRootBlobId": "root"}).to_string();
        let encoded = meta
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let store = root
            .join(format!("{:x}", Md5::digest(cwd.as_bytes())))
            .join(id);
        fs::create_dir_all(&store).unwrap();
        let connection = rusqlite::Connection::open(store.join("store.db")).unwrap();
        connection.execute_batch("CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB); CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);").unwrap();
        connection
            .execute(
                "INSERT INTO meta VALUES ('0', ?1)",
                rusqlite::params![encoded],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO blobs VALUES ('root', ?1)",
                rusqlite::params![node],
            )
            .unwrap();
    }

    /// cursor's reader only trusts a `/`-rooted workspace path, so this store is unix-only.
    #[cfg(unix)]
    #[test]
    fn machine_resume_cursor_and_cursor_agent_require_the_root_node_workspace() {
        for agent in ["cursor", "cursor-agent"] {
            let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let id = "41ae0fb1-b55f-4592-a462-343915618791";
            write_cursor_store(root.path(), id, &project.path().to_string_lossy());
            assert_spawn_contract(
                agent,
                CanonicalProvider::Cursor,
                root.path(),
                id,
                project.path(),
            );
        }
    }

    #[test]
    fn machine_resume_grok_requires_its_summary_cwd() {
        let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "01a16274-a688-7e73-b6fc-434bc7781be4";
        put(
            &root
                .path()
                .join("%2Ftmp%2Fproj")
                .join(id)
                .join("summary.json"),
            &fill(
                ferryx_scope::history::fixtures::GROK_SUMMARY,
                project.path(),
            ),
        );
        assert_spawn_contract(
            "grok",
            CanonicalProvider::Grok,
            root.path(),
            id,
            project.path(),
        );
    }

    #[test]
    fn machine_resume_droid_requires_its_session_start_cwd() {
        let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "d08d895d-058f-4f86-aa21-48d7dbdcaa9f";
        put(
            &root.path().join("-tmp-work").join(format!("{id}.jsonl")),
            &fill(
                ferryx_scope::history::fixtures::DROID_SESSION,
                project.path(),
            ),
        );
        assert_spawn_contract(
            "droid",
            CanonicalProvider::Droid,
            root.path(),
            id,
            project.path(),
        );
    }

    #[test]
    fn machine_resume_cline_requires_its_metadata_cwd() {
        let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "1792653340197_ys4yu";
        put(
            &root.path().join(id).join(format!("{id}.json")),
            &fill(
                ferryx_scope::history::fixtures::CLINE_SESSION,
                project.path(),
            ),
        );
        assert_spawn_contract(
            "cline",
            CanonicalProvider::Cline,
            root.path(),
            id,
            project.path(),
        );
    }

    #[test]
    fn machine_resume_crush_requires_its_project_index_cwd() {
        let (share, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "3df112d9-0000-4000-8000-000000000001";
        let data_dir = project.path().join(".crush");
        fs::create_dir_all(&data_dir).unwrap();
        put(&share.path().join("projects.json"), &serde_json::json!({"projects":[{"path":project.path(),"data_dir":data_dir,"last_accessed":"2026-10-22T16:06:02+09:00"}]}).to_string());
        let connection = rusqlite::Connection::open(data_dir.join("crush.db")).unwrap();
        connection.execute_batch("CREATE TABLE sessions (id TEXT PRIMARY KEY, parent_session_id TEXT, title TEXT, created_at INTEGER, updated_at INTEGER); CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT, role TEXT, parts TEXT, created_at INTEGER);").unwrap();
        connection
            .execute(
                "INSERT INTO sessions VALUES (?1, NULL, 'redacted-title', 1, 2)",
                rusqlite::params![id],
            )
            .unwrap();
        drop(connection);
        assert_spawn_contract(
            "crush",
            CanonicalProvider::Crush,
            share.path(),
            id,
            project.path(),
        );
    }

    #[test]
    fn machine_resume_copilot_is_published_but_never_spawned() {
        let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "5793c06c-5bee-4b34-883b-589051286cfd";
        put(
            &root.path().join(format!("{id}.jsonl")),
            ferryx_scope::history::fixtures::COPILOT_SESSION,
        );
        assert!(
            machine_admits_agent("copilot"),
            "copilot sessions are still published"
        );
        assert!(!machine_spawn_admits_agent("copilot"));
        assert_eq!(
            verify_machine_resume_cwd_in(
                "copilot",
                &stored(id),
                &[(CanonicalProvider::Copilot, root.path().to_path_buf())],
                project.path()
            ),
            Err("AGENT_RESUME_UNSUPPORTED"),
            "copilot's store records no cwd, so no spawn can be proven"
        );
    }

    #[test]
    fn machine_resume_antigravity_requires_its_summary_index_cwd() {
        let (root, project, secondary) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let id = "76a07aec-16fc-4700-9d83-0726bad9de7f";
        let conn =
            rusqlite::Connection::open(root.path().join("conversation_summaries.db")).unwrap();
        conn.execute_batch("CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, step_count INTEGER, last_modified_time TEXT, workspace_uris TEXT, parent_conversation_id TEXT);").unwrap();
        let uri_primary = format!(
            "file://{}",
            project.path().to_string_lossy().replace('\\', "/")
        );
        let uri_secondary = format!(
            "file://localhost{}",
            secondary.path().to_string_lossy().replace('\\', "/")
        );
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 't', 'p', 1, '2026-10-22T00:00:00Z', ?2, NULL)",
            rusqlite::params![id, serde_json::json!([uri_primary, uri_secondary]).to_string()],
        )
        .unwrap();
        drop(conn);
        assert_spawn_contract(
            "antigravity",
            CanonicalProvider::Antigravity,
            root.path(),
            id,
            project.path(),
        );
        // A multi-workspace conversation also proves its secondary workspace URI.
        assert_eq!(
            verify_machine_resume_cwd_in(
                "antigravity",
                &stored(id),
                &[(CanonicalProvider::Antigravity, root.path().to_path_buf())],
                secondary.path(),
            ),
            Ok(fs::canonicalize(secondary.path()).unwrap())
        );
    }

    #[test]
    fn machine_resume_opencode_requires_its_session_db_cwd() {
        let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "ses_1234567890abcdef";
        let conn = rusqlite::Connection::open(root.path().join("opencode.db")).unwrap();
        conn.execute_batch("CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL, version TEXT);").unwrap();
        conn.execute(
            "INSERT INTO session VALUES (?1, NULL, ?2, '1.18')",
            rusqlite::params![id, project.path().to_string_lossy().into_owned()],
        )
        .unwrap();
        drop(conn);
        assert_spawn_contract(
            "opencode",
            CanonicalProvider::Opencode,
            root.path(),
            id,
            project.path(),
        );
    }

    #[test]
    fn machine_resume_refuses_agents_without_id_only_machine_resume() {
        let project = tempfile::tempdir().unwrap();
        for agent in ["pi", "aider", ""] {
            assert!(!machine_spawn_admits_agent(agent), "{agent}");
            assert_eq!(
                verify_machine_resume_cwd_in(agent, &stored(SESSION_ID), &[], project.path()),
                Err("AGENT_RESUME_UNSUPPORTED"),
                "{agent} must stay unsupported"
            );
        }
    }

    #[test]
    fn machine_resume_refuses_a_transcript_path_for_admitted_agents() {
        let (root, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = "01a16270-e358-7635-88e4-1b2f84460057";
        let path = root
            .path()
            .join("--slug--")
            .join(format!("2026-10-22T07-09-30-231Z_{id}.jsonl"));
        put(
            &path,
            &fill(ferryx_scope::history::fixtures::OMP_SESSION, project.path()),
        );
        let mut provider = stored(id);
        provider.transcript_path = Some(path.to_string_lossy().into_owned());
        for agent in ["omp", "claude", "omo"] {
            assert_eq!(
                verify_machine_resume_cwd_in(
                    agent,
                    &provider,
                    &[(CanonicalProvider::Omp, root.path().to_path_buf())],
                    project.path()
                ),
                Err("AGENT_RESUME_UNSUPPORTED"),
                "{agent}: a caller-supplied transcript path is never trusted on a machine spawn"
            );
        }
    }
}
