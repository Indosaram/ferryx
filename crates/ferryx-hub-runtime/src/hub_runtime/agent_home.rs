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
//! there. The pane's `HOME` (and `USERPROFILE`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `APPDATA`,
//! `LOCALAPPDATA`) is a private
//! folder too: measured on maho 2026.12.25, a moved agent folder alone still loads the owner's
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
            home: role_root.join(AGENT_HOME_DIR).join(&launch.agent),
            owner: ferryx_hub::meta::supervisor::agent_dir()?,
        })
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

/// Copies `from` over `to` when `to` is missing or older; removes `to` when `from` is gone. The
/// copy is written beside `to` and renamed over it, owner-only.
/// Writes the bundled agent-state reporter into `dir` unless it already holds this build's copy.
fn write_reporter(dir: &Path) -> std::io::Result<()> {
    let source = ferryx_scope::agent_extension::extension_source_for("omo").ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the bundled extension no longer declares its agent identity",
        )
    })?;
    let target = dir.join(ferryx_scope::agent_extension::EXTENSION_FILE_NAME);
    if std::fs::read(&target).is_ok_and(|existing| existing == source.as_bytes()) {
        return Ok(());
    }
    let staged = target.with_extension("ferryx-tmp");
    write_private(&staged, source.as_bytes())?;
    std::fs::rename(&staged, &target)
}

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
    let staged = to.with_extension("ferryx-tmp");
    write_private(
        &staged,
        serde_json::Value::Object(kept).to_string().as_bytes(),
    )?;
    std::fs::rename(&staged, to)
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
            ["auth.json", "extensions", "models.json", "settings.json"]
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
