//! The private agent folder of a pane run for someone other than the owner (B2-2).
//!
//! maho reads every MCP server in `<agent folder>/mcp.json`, every extension in its `extensions/`,
//! its skills and prompt templates, and no launch flag keeps the hub's own `--mcp-config` while
//! leaving those out (measured on maho 2026.12.25: `--no-mcp` drops `--mcp-config` too). So a
//! channel, person or webhook pane runs maho with its agent folder pointed at a folder the hub
//! owns, `<role panes>/agent-home/<agent>` (owner-only rights), which holds only what the owner's
//! login and model choice need, picked by an allowlist:
//!
//! - `models.json` as it is.
//! - The owner's logins in `auth.json`, kept in step with his own file both ways
//!   ([`super::agent_login`]): maho saves its login by writing a new file and renaming it over the
//!   old one, so a link would be replaced by the first token refresh.
//! - `settings.json` with only the model, provider and retry keys ([`SETTINGS_KEPT`]).
//! - Ferryx's own agent-state extension, so the pane still reports its turns.
//!
//! Nothing else of the owner's (MCP servers, extensions, skills, prompts, memory, sessions) is
//! there.
//!
//! The folder is versioned by the content of what this build writes there,
//! `agent-home/<agent>-<content hash>`: a running agent reloads files that change under it, and
//! input typed during that reload is lost (measured with the reporter on sps-fix3-queue). So a
//! build with other content starts its panes in a new folder, panes already running keep the one
//! they loaded, and a folder is removed once no pane that used it lives
//! ([`PrivateAgent::claim`], [`PrivateAgent::unused_versions`]).
//!
//! The pane's `HOME` (and `USERPROFILE`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `APPDATA`,
//! `LOCALAPPDATA`) is a private folder too: measured on maho 2026.12.25, a moved agent folder alone still loads the owner's
//! `~/.agents/skills`, `~/.claude/skills` and `~/.claude/CLAUDE.md`, and `--no-skills
//! --no-extensions` still loads the latter two. The hub's own tool servers get the owner's home
//! back. All of these are hub variables, set as they are: a launch profile variable reaches the
//! pane only as a `<NAME>_FILE` path, which maho does not read. The pane's conversations stay where every reader of maho's transcripts looks for them,
//! the owner's `sessions/<folder>` for the pane's folder, through maho's session-folder variable;
//! a conversation stored under the folder the pane worked in before is moved there once, so it
//! continues.

use std::path::{Path, PathBuf};

use ferryx_agent_control_proto::PrivateAgentEnv;
use ferryx_hub::supervisor::pane_host::{PaneLaunch, MEMORY_AGENT};

/// The folder under the hub's role-pane folder that holds one private agent folder per agent.
pub const AGENT_HOME_DIR: &str = "agent-home";
/// The private `HOME` of those panes, beside their agent folders.
pub const PRIVATE_HOME_DIR: &str = "home";

/// The folder of a version that names the panes using it, one empty file per pane session id.
const PANES_DIR: &str = "panes";

/// Files of the owner's agent folder copied as they are: his own providers.
const COPIED: [&str; 1] = ["models.json"];

/// The keys of the owner's `settings.json` a private folder keeps: which model and provider, how
/// the agent retries and what it shows at start. Nothing that installs packages, loads extensions
/// or skills, or grants permissions.
pub const SETTINGS_KEPT: [&str; 10] = [
    "defaultProvider",
    "defaultModel",
    "defaultThinkingLevel",
    "favoriteModels",
    "retry",
    "cursorCliOauthProvider",
    "hideThinkingBlock",
    "quietStartup",
    "collapseChangelog",
    "enableInstallTelemetry",
];

/// Where a pane run for someone else keeps its agent folder, and the owner's agent folder its
/// login comes from. `None` for a pane that runs with the owner's own configuration, and for an
/// agent other than maho (those are held to it by their launch flags or refused).
pub struct PrivateAgent {
    pub home: PathBuf,
    pub owner: PathBuf,
}

impl PrivateAgent {
    /// The private agent folder of `launch`, when it needs one; `role_root` is the hub's role-pane
    /// folder.
    pub fn of(launch: &PaneLaunch, role_root: &Path) -> Option<Self> {
        if !launch.memory.runs_for_others() || launch.agent != MEMORY_AGENT {
            return None;
        }
        Some(Self {
            home: role_root.join(AGENT_HOME_DIR).join(format!(
                "{}-{}",
                launch.agent,
                content_version()?
            )),
            owner: ferryx_hub::meta::supervisor::agent_dir()?,
        })
    }

    /// Records that the pane `session_id` runs on this folder. Blocking.
    pub fn claim(&self, session_id: &str) -> std::io::Result<()> {
        let panes = self.home.join(PANES_DIR);
        std::fs::create_dir_all(&panes)?;
        write_private(&panes.join(session_id), b"")
    }

    /// The pane `session_id` no longer runs on the folder `home`. Blocking.
    pub fn release(home: &Path, session_id: &str) {
        let _ = std::fs::remove_file(home.join(PANES_DIR).join(session_id));
    }

    /// The other versions of this agent's folder (an older build's, or the unversioned folder of
    /// a build before versions), each with the pane sessions recorded on it; `None` for a folder
    /// that records none (made before folders recorded their panes), whose users are unknown.
    /// Blocking.
    pub fn unused_versions(&self) -> Vec<(PathBuf, Option<Vec<String>>)> {
        let (Some(parent), Some(name)) = (self.home.parent(), self.home.file_name()) else {
            return Vec::new();
        };
        let Some(agent) = name
            .to_str()
            .and_then(|name| name.rsplit_once('-'))
            .map(|(agent, _)| agent.to_owned())
        else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(parent) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| *path != self.home && path.is_dir())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name == agent
                            || name.strip_prefix(&format!("{agent}-")).is_some_and(|hash| {
                                !hash.is_empty() && hash.chars().all(|c| c.is_ascii_hexdigit())
                            })
                    })
            })
            .map(|path| {
                let panes = std::fs::read_dir(path.join(PANES_DIR)).ok().map(|panes| {
                    panes
                        .flatten()
                        .filter_map(|entry| entry.file_name().into_string().ok())
                        .collect()
                });
                (path, panes)
            })
            .collect()
    }

    /// The hub variables (set as they are, never as files) that point the pane's agent at its
    /// private folder and its private home, and keep its conversations for `cwd` where the
    /// owner's are.
    pub fn env(&self, cwd: &str) -> PrivateAgentEnv {
        PrivateAgentEnv {
            agent_dir: self.home.to_string_lossy().into_owned(),
            session_dir: self.session_dir(cwd).to_string_lossy().into_owned(),
            home: self.private_home().to_string_lossy().into_owned(),
        }
    }

    /// The pane's `HOME` (M3): empty of the owner's skills (`~/.agents/skills`, `~/.claude`),
    /// instructions (`~/.claude/CLAUDE.md`), git and ssh identity. Its tools see no git author and
    /// no ssh key of the owner's: a commit names no one, a push over ssh is refused.
    pub fn private_home(&self) -> PathBuf {
        self.home.with_file_name(PRIVATE_HOME_DIR)
    }

    /// The owner's own home variables, for the hub's tool servers the pane's agent starts.
    pub fn owner_home_variables(&self) -> Vec<(String, String)> {
        let Some(home) = ferryx_hub::hub_env::home() else {
            return Vec::new();
        };
        let var = |name: &str, default: PathBuf| {
            let value = std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or(default);
            (name.to_owned(), value.to_string_lossy().into_owned())
        };
        vec![
            var("HOME", home.clone()),
            var("USERPROFILE", home.clone()),
            var("XDG_CONFIG_HOME", home.join(".config")),
            var("XDG_DATA_HOME", home.join(".local").join("share")),
        ]
        .into_iter()
        // Windows: the owner's own settings folders, which the pane's agent has private ones of.
        .chain(["APPDATA", "LOCALAPPDATA"].into_iter().filter_map(|name| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(|value| (name.to_owned(), value.to_string_lossy().into_owned()))
        }))
        .collect()
    }

    fn session_dir(&self, cwd: &str) -> PathBuf {
        ferryx_scope::agent_discovery::pi_session_dir(&self.owner, cwd)
    }

    /// Makes the private folder and brings it up to date (see the module documentation), and
    /// moves the conversation `resume` into the session folder of `cwd` when it is stored under
    /// another folder of the owner's. Answers which logins the pane holds. Blocking: run it
    /// through `run_blocking`.
    pub fn prepare(
        &self,
        cwd: &str,
        resume: Option<&str>,
    ) -> std::io::Result<super::agent_login::SyncReport> {
        let parent = self.home.parent().unwrap_or(&self.home);
        let private_home = self.private_home();
        std::fs::create_dir_all(self.home.join("extensions"))?;
        std::fs::create_dir_all(self.home.join(PANES_DIR))?;
        // Every folder its variables name exists, so a program that writes there at once starts.
        for part in [
            &[".config"][..],
            &[".local", "share"],
            &["AppData", "Roaming"],
            &["AppData", "Local"],
        ] {
            std::fs::create_dir_all(
                part.iter()
                    .fold(private_home.clone(), |path, part| path.join(part)),
            )?;
        }
        for dir in [parent, self.home.as_path(), private_home.as_path()] {
            owner_only(dir, 0o700)?;
        }
        for name in COPIED {
            copy_if_newer(&self.owner.join(name), &self.home.join(name))?;
        }
        let logins = super::agent_login::sync(&self.owner, &self.home)?;
        write_settings(
            &self.owner.join("settings.json"),
            &self.home.join("settings.json"),
        )?;
        // Ferryx's own reporter, from this build rather than the owner's folder: without it the
        // pane's state comes from its screen only, and the daemon's ready wait outlasted the
        // hub's request (sps-iv4). The owner's copy exists only where his daemon found an
        // `extensions` folder to install into.
        write_reporter(&self.home.join("extensions"))?;
        if let Some(conversation) = resume {
            adopt_conversation(
                &self.owner.join("sessions"),
                &self.session_dir(cwd),
                conversation,
            )?;
        }
        Ok(logins)
    }
}

/// Writes `bytes` to a new file `path` that only the owner's user can read from the moment it
/// exists (an existing one is replaced).
pub(super) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let _ = std::fs::remove_file(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn owner_only(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        // Under the owner's own data folder, which only his account can read.
        let _ = (path, mode);
        Ok(())
    }
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

/// The version of what this build writes into a private folder: a hash of the bundled reporter
/// and the settings keys it keeps. `None` when the bundle has no reporter.
fn content_version() -> Option<String> {
    use sha2::{Digest as _, Sha256};
    let reporter = ferryx_scope::agent_extension::extension_source_for("omo")?;
    let mut hash = Sha256::new();
    hash.update(reporter.as_bytes());
    for key in SETTINGS_KEPT {
        hash.update([0]);
        hash.update(key.as_bytes());
    }
    Some(
        hash.finalize()
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// Writes `bytes` to `to` (staged beside it and renamed over it, owner-only) unless it already
/// holds them: a running agent never sees an unchanged file rewritten.
fn write_if_changed(to: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::read(to).is_ok_and(|existing| existing == bytes) {
        return Ok(());
    }
    let staged = to.with_extension("ferryx-tmp");
    write_private(&staged, bytes)?;
    std::fs::rename(&staged, to)
}

/// Writes the bundled agent-state reporter into `dir` unless it already holds this build's copy.
fn write_reporter(dir: &Path) -> std::io::Result<()> {
    let source = ferryx_scope::agent_extension::extension_source_for("omo").ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the bundled extension no longer declares its agent identity",
        )
    })?;
    write_if_changed(
        &dir.join(ferryx_scope::agent_extension::EXTENSION_FILE_NAME),
        source.as_bytes(),
    )
}

/// Copies `from` over `to` when `to` is missing or older; removes `to` when `from` is gone. The
/// copy is written beside `to` and renamed over it, owner-only.
fn copy_if_newer(from: &Path, to: &Path) -> std::io::Result<()> {
    let Some(source) = modified(from) else {
        return match std::fs::remove_file(to) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    };
    if modified(to).is_some_and(|copy| copy >= source) {
        return Ok(());
    }
    let staged = to.with_extension("ferryx-tmp");
    write_private(&staged, &std::fs::read(from)?)?;
    std::fs::rename(&staged, to)
}

/// Writes the owner's settings with only [`SETTINGS_KEPT`]; none when he has none.
fn write_settings(from: &Path, to: &Path) -> std::io::Result<()> {
    let kept = match std::fs::read(from) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::Object(settings)) => settings
                .into_iter()
                .filter(|(key, _)| SETTINGS_KEPT.contains(&key.as_str()))
                .collect::<serde_json::Map<_, _>>(),
            // Settings maho could not read either: start the pane on its defaults.
            _ => serde_json::Map::new(),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(error) => return Err(error),
    };
    write_if_changed(to, serde_json::Value::Object(kept).to_string().as_bytes())
}

/// Whether `name` is the transcript of `conversation` (`<started at>_<conversation>.jsonl`).
fn is_transcript_of(name: &str, conversation: &str) -> bool {
    name.strip_suffix(".jsonl")
        .is_some_and(|stem| stem == conversation || stem.ends_with(&format!("_{conversation}")))
}

/// Moves the transcript of `conversation` from another folder under `sessions` into `target`,
/// unless `target` already holds it. A rename on this computer, never a copy.
fn adopt_conversation(sessions: &Path, target: &Path, conversation: &str) -> std::io::Result<()> {
    let holds = |dir: &Path| -> Option<PathBuf> {
        std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| is_transcript_of(name, conversation))
            })
    };
    if holds(target).is_some() {
        return Ok(());
    }
    let Ok(folders) = std::fs::read_dir(sessions) else {
        return Ok(());
    };
    let found = folders
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| dir != target && dir.is_dir())
        .find_map(|dir| holds(&dir));
    let Some(found) = found else {
        return Ok(());
    };
    std::fs::create_dir_all(target)?;
    let name = found.file_name().expect("a transcript has a file name");
    // maho keeps a transcript's tool output beside it, in `<transcript stem>-artifacts/`.
    let artifacts_name = format!(
        "{}-artifacts",
        found.file_stem().unwrap_or_default().to_string_lossy()
    );
    let artifacts = found.with_file_name(&artifacts_name);
    if artifacts.is_dir() {
        std::fs::rename(&artifacts, target.join(&artifacts_name))?;
    }
    std::fs::rename(&found, target.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(root: &Path) -> PrivateAgent {
        PrivateAgent {
            home: root.join("role-panes").join(AGENT_HOME_DIR).join("maho"),
            owner: root.join("owner-agent"),
        }
    }

    fn owner_folder(owner: &Path) {
        std::fs::create_dir_all(owner.join("extensions")).unwrap();
        std::fs::create_dir_all(owner.join("skills/mine")).unwrap();
        std::fs::write(
            owner.join("auth.json"),
            r#"{"anthropic":{"type":"oauth","access":"a","refresh":"r1","expires":1000}}"#,
        )
        .unwrap();
        std::fs::write(owner.join("models.json"), r#"{"providers":{}}"#).unwrap();
        std::fs::write(
            owner.join("mcp.json"),
            r#"{"mcpServers":{"ownerglobal":{}}}"#,
        )
        .unwrap();
        std::fs::write(
            owner.join("settings.json"),
            r#"{"defaultModel":"m","defaultProvider":"p","packages":["x"],"permission":{"allow":["*"]}}"#,
        )
        .unwrap();
        std::fs::write(owner.join("extensions/tps.js"), "owner's own").unwrap();
        std::fs::write(
            owner
                .join("extensions")
                .join(ferryx_scope::agent_extension::EXTENSION_FILE_NAME),
            "ferryx",
        )
        .unwrap();
    }

    /// B2-2: the private folder holds the login, the providers, the model settings and Ferryx's
    /// own reporter, and none of the owner's MCP servers, extensions, skills or permissions.
    #[test]
    fn the_private_folder_holds_only_the_login_and_the_model_choice() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path());
        owner_folder(&agent.owner);

        agent.prepare("/work/channel", None).unwrap();

        let mut names: Vec<String> = std::fs::read_dir(&agent.home)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "auth.json",
                "extensions",
                "models.json",
                "panes",
                "settings.json"
            ]
        );
        let extensions: Vec<String> = std::fs::read_dir(agent.home.join("extensions"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            extensions,
            [ferryx_scope::agent_extension::EXTENSION_FILE_NAME]
        );
        assert_eq!(
            std::fs::read_to_string(
                agent
                    .home
                    .join("extensions")
                    .join(ferryx_scope::agent_extension::EXTENSION_FILE_NAME)
            )
            .unwrap(),
            ferryx_scope::agent_extension::extension_source_for("omo").unwrap(),
            "this build's reporter, whatever the owner's folder holds"
        );
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(agent.home.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            settings,
            serde_json::json!({"defaultModel":"m","defaultProvider":"p"})
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&agent.home), 0o700);
            assert_eq!(mode(agent.home.parent().unwrap()), 0o700);
            assert_eq!(mode(&agent.home.join("auth.json")), 0o600);
        }
    }

    /// sps-fix3-answers B: a build with other content starts its panes in a folder of its own, so
    /// the reporter a running pane loaded is never rewritten under it; the older folders are
    /// listed with the panes still on them, for removal once none lives.
    #[test]
    fn a_running_pane_keeps_the_folder_it_loaded_and_older_ones_are_listed_for_removal() {
        let root = tempfile::tempdir().unwrap();
        let homes = root.path().join("role-panes").join(AGENT_HOME_DIR);
        let owner = root.path().join("owner-agent");
        owner_folder(&owner);
        let reporter = |home: &Path| {
            std::fs::read_to_string(
                home.join("extensions")
                    .join(ferryx_scope::agent_extension::EXTENSION_FILE_NAME),
            )
            .unwrap()
        };
        let old = PrivateAgent {
            home: homes.join("maho-0123abcd"),
            owner: owner.clone(),
        };
        old.prepare("/work/channel", None).unwrap();
        old.claim("pane-old").unwrap();
        std::fs::write(
            old.home
                .join("extensions")
                .join(ferryx_scope::agent_extension::EXTENSION_FILE_NAME),
            "the older build's reporter",
        )
        .unwrap();
        let legacy = homes.join("maho");
        std::fs::create_dir_all(&legacy).unwrap();

        let new = PrivateAgent {
            home: homes.join(format!("maho-{}", content_version().unwrap())),
            owner,
        };
        new.prepare("/work/channel", None).unwrap();

        assert_eq!(reporter(&old.home), "the older build's reporter");
        assert_eq!(
            reporter(&new.home),
            ferryx_scope::agent_extension::extension_source_for("omo").unwrap()
        );
        let mut unused = new.unused_versions();
        unused.sort();
        assert_eq!(
            unused,
            [
                (legacy.clone(), None),
                (old.home.clone(), Some(vec!["pane-old".to_owned()]))
            ],
            "the private home beside them is no version, and the unversioned folder's users are unknown"
        );
        PrivateAgent::release(&old.home, "pane-old");
        let mut unused = new.unused_versions();
        unused.sort();
        assert_eq!(
            unused,
            [(legacy, None), (old.home.clone(), Some(Vec::new()))]
        );
    }

    /// Preparing the folder again for the next pane writes nothing a running pane loaded.
    #[cfg(unix)]
    #[test]
    fn preparing_again_rewrites_no_unchanged_file() {
        use std::os::unix::fs::MetadataExt as _;
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path());
        owner_folder(&agent.owner);
        agent.prepare("/work/channel", None).unwrap();
        let inode = |name: &str| std::fs::metadata(agent.home.join(name)).unwrap().ino();
        let reporter = format!(
            "extensions/{}",
            ferryx_scope::agent_extension::EXTENSION_FILE_NAME
        );
        let before = (
            inode("settings.json"),
            inode(&reporter),
            inode("models.json"),
        );
        agent.prepare("/work/channel", None).unwrap();
        assert_eq!(
            (
                inode("settings.json"),
                inode(&reporter),
                inode("models.json")
            ),
            before
        );
    }

    /// A conversation stored under the folder the session worked in before moves to the folder
    /// of its new one, so resuming it finds it; the variables point maho at both folders.
    #[test]
    fn a_conversation_from_the_old_folder_continues_in_the_new_one() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path());
        owner_folder(&agent.owner);
        let old = ferryx_scope::agent_discovery::pi_session_dir(&agent.owner, "/hub/channels");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("2026-12-01T00-00-00-000Z_c0ffee.jsonl"), "{}\n").unwrap();
        std::fs::write(old.join("2026-12-02T00-00-00-000Z_other.jsonl"), "{}\n").unwrap();
        let artifacts = old.join("2026-12-01T00-00-00-000Z_c0ffee-artifacts");
        std::fs::create_dir_all(&artifacts).unwrap();
        std::fs::write(artifacts.join("tool-1.log"), "out").unwrap();

        agent.prepare("/hub/channels/a1", Some("c0ffee")).unwrap();

        let new = ferryx_scope::agent_discovery::pi_session_dir(&agent.owner, "/hub/channels/a1");
        assert!(new.join("2026-12-01T00-00-00-000Z_c0ffee.jsonl").is_file());
        assert!(!old.join("2026-12-01T00-00-00-000Z_c0ffee.jsonl").exists());
        assert!(new
            .join("2026-12-01T00-00-00-000Z_c0ffee-artifacts/tool-1.log")
            .is_file());
        assert!(
            !artifacts.exists(),
            "the transcript's artifacts move with it"
        );
        assert!(old.join("2026-12-02T00-00-00-000Z_other.jsonl").is_file());
        let env = agent.env("/hub/channels/a1");
        assert_eq!(PathBuf::from(&env.agent_dir), agent.home);
        assert_eq!(PathBuf::from(&env.session_dir), new);
        // M3: the pane's home is its own, beside the agent folder, not the owner's.
        assert_eq!(
            PathBuf::from(&env.home),
            agent.home.with_file_name(PRIVATE_HOME_DIR)
        );
        let variables = ferryx_agent_control_proto::HubPaneEnv {
            private_agent: Some(env.clone()),
            ..Default::default()
        }
        .variables();
        let value = |name: &str| {
            variables
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| PathBuf::from(value))
        };
        for name in ferryx_agent_control_proto::AGENT_DIR_VARIABLES {
            assert_eq!(value(name), Some(agent.home.clone()), "{name}");
        }
        assert_eq!(
            value("MAHO_CODING_AGENT_SESSION_DIR"),
            Some(PathBuf::from(&env.session_dir))
        );
        assert_eq!(value("HOME"), Some(PathBuf::from(&env.home)));
        assert_eq!(
            value("XDG_CONFIG_HOME"),
            Some(PathBuf::from(&env.home).join(".config"))
        );
        assert_eq!(
            value("LOCALAPPDATA"),
            Some(PathBuf::from(&env.home).join("AppData").join("Local"))
        );
        assert_eq!(
            value("APPDATA"),
            Some(PathBuf::from(&env.home).join("AppData").join("Roaming"))
        );
    }
}
