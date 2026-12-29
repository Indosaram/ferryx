//! The private agent folder of a pane run for someone other than the owner (B2-2).
//!
//! maho reads every MCP server in `<agent folder>/mcp.json`, every extension in its `extensions/`,
//! its skills and prompt templates, and no launch flag keeps the hub's own `--mcp-config` while
//! leaving those out (measured on maho 2026.12.25: `--no-mcp` drops `--mcp-config` too). So a
//! channel, person or webhook pane runs maho with its agent folder pointed at a folder the hub
//! owns, `<role panes>/agent-home/<agent>` (owner-only rights), which holds only what the owner's
//! login and model choice need, picked by an allowlist:
//!
//! - `auth.json` and `models.json` as they are. maho saves its login by writing a new file and
//!   renaming it over the old one, so a link would be replaced by the first token refresh; the
//!   owner's file is copied again whenever it is newer than the pane's copy, and a copy the pane
//!   refreshed itself is kept.
//! - `settings.json` with only the model, provider and retry keys ([`SETTINGS_KEPT`]).
//! - Ferryx's own agent-state extension, so the pane still reports its turns.
//!
//! Nothing else of the owner's (MCP servers, extensions, skills, prompts, memory, sessions) is
//! there. The pane's conversations stay where every reader of maho's transcripts looks for them,
//! the owner's `sessions/<folder>` for the pane's folder, through maho's session-folder variable;
//! a conversation stored under the folder the pane worked in before is moved there once, so it
//! continues.

use std::path::{Path, PathBuf};

use ferryx_hub::supervisor::pane_host::{PaneLaunch, MEMORY_AGENT};

/// The folder under the hub's role-pane folder that holds one private agent folder per agent.
pub const AGENT_HOME_DIR: &str = "agent-home";

/// Every variable maho takes its agent folder from (its brand's prefix first, then the legacy
/// ones), all set so that an owner's own value of any of them cannot win.
const AGENT_DIR_VARIABLES: [&str; 4] = [
    "MAHO_CODING_AGENT_DIR",
    "OMO_CODING_AGENT_DIR",
    "SENPI_CODING_AGENT_DIR",
    "PI_CODING_AGENT_DIR",
];
/// The same for the folder of the conversations.
const SESSION_DIR_VARIABLES: [&str; 4] = [
    "MAHO_CODING_AGENT_SESSION_DIR",
    "OMO_CODING_AGENT_SESSION_DIR",
    "SENPI_CODING_AGENT_SESSION_DIR",
    "PI_CODING_AGENT_SESSION_DIR",
];

/// Files of the owner's agent folder copied as they are: the login and his own providers.
const COPIED: [&str; 2] = ["auth.json", "models.json"];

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

    /// The variables that point the pane's agent at its private folder and keep its
    /// conversations for `cwd` where the owner's are.
    pub fn variables(&self, cwd: &str) -> Vec<(String, String)> {
        let home = self.home.to_string_lossy().into_owned();
        let sessions = self.session_dir(cwd).to_string_lossy().into_owned();
        AGENT_DIR_VARIABLES
            .iter()
            .map(|name| ((*name).to_owned(), home.clone()))
            .chain(
                SESSION_DIR_VARIABLES
                    .iter()
                    .map(|name| ((*name).to_owned(), sessions.clone())),
            )
            .collect()
    }

    fn session_dir(&self, cwd: &str) -> PathBuf {
        ferryx_scope::agent_discovery::pi_session_dir(&self.owner, cwd)
    }

    /// Makes the private folder and brings it up to date (see the module documentation), and
    /// moves the conversation `resume` into the session folder of `cwd` when it is stored under
    /// another folder of the owner's. Blocking: run it through `run_blocking`.
    pub fn prepare(&self, cwd: &str, resume: Option<&str>) -> std::io::Result<()> {
        let parent = self.home.parent().unwrap_or(&self.home);
        std::fs::create_dir_all(self.home.join("extensions"))?;
        for dir in [parent, self.home.as_path()] {
            owner_only(dir, 0o700)?;
        }
        for name in COPIED {
            copy_if_newer(&self.owner.join(name), &self.home.join(name))?;
        }
        write_settings(
            &self.owner.join("settings.json"),
            &self.home.join("settings.json"),
        )?;
        let extension = ferryx_scope::agent_extension::EXTENSION_FILE_NAME;
        copy_if_newer(
            &self.owner.join("extensions").join(extension),
            &self.home.join("extensions").join(extension),
        )?;
        if let Some(conversation) = resume {
            adopt_conversation(
                &self.owner.join("sessions"),
                &self.session_dir(cwd),
                conversation,
            )?;
        }
        Ok(())
    }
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
    std::fs::copy(from, &staged)?;
    owner_only(&staged, 0o600)?;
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
    std::fs::write(&staged, serde_json::Value::Object(kept).to_string())?;
    owner_only(&staged, 0o600)?;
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
        std::fs::write(owner.join("auth.json"), r#"{"anthropic":{"refresh":"r1"}}"#).unwrap();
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

    /// The owner's refreshed login reaches the pane at its next start; a login the pane refreshed
    /// itself is not overwritten by the owner's older one.
    #[test]
    fn a_newer_login_is_taken_and_the_panes_own_refresh_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let agent = agent(root.path());
        owner_folder(&agent.owner);
        agent.prepare("/work/channel", None).unwrap();
        let auth = agent.home.join("auth.json");
        let later = |path: &Path, seconds: u64| {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(
                std::time::SystemTime::now() + std::time::Duration::from_secs(seconds),
            )
            .unwrap();
        };

        std::fs::write(
            agent.owner.join("auth.json"),
            r#"{"anthropic":{"refresh":"r2"}}"#,
        )
        .unwrap();
        later(&agent.owner.join("auth.json"), 60);
        agent.prepare("/work/channel", None).unwrap();
        assert!(std::fs::read_to_string(&auth).unwrap().contains("r2"));

        std::fs::write(&auth, r#"{"anthropic":{"refresh":"pane"}}"#).unwrap();
        later(&auth, 120);
        agent.prepare("/work/channel", None).unwrap();
        assert!(std::fs::read_to_string(&auth).unwrap().contains("pane"));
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

        agent.prepare("/hub/channels/a1", Some("c0ffee")).unwrap();

        let new = ferryx_scope::agent_discovery::pi_session_dir(&agent.owner, "/hub/channels/a1");
        assert!(new.join("2026-12-01T00-00-00-000Z_c0ffee.jsonl").is_file());
        assert!(!old.join("2026-12-01T00-00-00-000Z_c0ffee.jsonl").exists());
        assert!(old.join("2026-12-02T00-00-00-000Z_other.jsonl").is_file());
        let variables = agent.variables("/hub/channels/a1");
        let value = |name: &str| {
            variables
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| PathBuf::from(value))
        };
        assert_eq!(value("MAHO_CODING_AGENT_DIR"), Some(agent.home.clone()));
        assert_eq!(value("SENPI_CODING_AGENT_DIR"), Some(agent.home.clone()));
        assert_eq!(value("MAHO_CODING_AGENT_SESSION_DIR"), Some(new));
    }
}
