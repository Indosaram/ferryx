use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};
use tempfile::TempDir;

use super::*;

#[derive(Default)]
struct RecordingCliRunner {
    available: Vec<String>,
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl RecordingCliRunner {
    fn with_available(programs: &[&str]) -> Self {
        Self {
            available: programs.iter().map(|name| (*name).to_owned()).collect(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl CliRunner for RecordingCliRunner {
    fn is_available(&self, program: &str) -> bool {
        self.available.iter().any(|item| item == program)
    }

    fn run(
        &self,
        program: &str,
        args: &[String],
        _home_override: Option<&Path>,
    ) -> Result<CliOutput, std::io::Error> {
        self.calls.lock().unwrap().push((program.to_owned(), args.to_vec()));
        Ok(CliOutput { exit_code: Some(0), stdout: String::new(), stderr: String::new() })
    }
}

fn backups_in(dir: &Path, file_name: &str) -> Vec<PathBuf> {
    let prefix = format!("{file_name}.ferryx-backup-");
    fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&prefix)))
        .collect()
}

fn install_at(agent: McpAgent, home: &Path, cli: &str, runner: &dyn CliRunner) -> Result<InstallResult, McpRegisterError> {
    let opts = InstallOptions { agent, home_override: Some(home), cli_path: Path::new(cli) };
    install_with_options(&opts, runner)
}

#[test]
fn parse_rejects_unsupported_agents() {
    for unknown in ["cursor", "windsurf", "gemini", ""] {
        let err = McpAgent::parse(unknown).unwrap_err();
        assert_eq!(err.code(), "AGENT_UNSUPPORTED");
        assert_eq!(err.details()["agent"], unknown);
    }
    assert_eq!(McpAgent::parse("Claude").unwrap(), McpAgent::Claude);
    assert_eq!(McpAgent::parse("opencode").unwrap(), McpAgent::OpenCode);
}

#[test]
fn claude_install_alongside_mahord_merges_and_creates_backup() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join(".claude.json");
    let initial = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"mahord\": {\n      \"command\": \"/opt/maho-client\",\n      \"args\": [\"--mcp\"]\n    }\n  }\n}\n";
    fs::write(&cfg, initial).unwrap();

    let res = install_at(McpAgent::Claude, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap();
    assert_eq!(res.method, InstallMethod::ConfigFile);
    let backup = res.backup_path.expect("backup must be created before writing");
    assert!(backup.file_name().unwrap().to_str().unwrap().starts_with(".claude.json.ferryx-backup-"));
    assert_eq!(fs::read_to_string(&backup).unwrap(), initial);

    let parsed: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
    assert_eq!(parsed["theme"], "dark");
    assert_eq!(parsed["mcpServers"]["mahord"], json!({ "command": "/opt/maho-client", "args": ["--mcp"] }));
    assert_eq!(parsed["mcpServers"]["ferryx-vault"], json!({ "command": "/opt/ferryx/ferryx-cli", "args": ["vault", "mcp"] }));

    let again = install_at(McpAgent::Claude, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap();
    assert_eq!(again.method, InstallMethod::AlreadyInstalled);
    assert!(again.backup_path.is_none());
}

#[test]
fn claude_uninstall_preserves_mahord_and_creates_backup() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join(".claude.json");
    fs::write(&cfg, "{\n  \"mcpServers\": {\n    \"mahord\": { \"command\": \"/opt/maho-client\", \"args\": [\"--mcp\"] }\n  }\n}\n").unwrap();
    install_at(McpAgent::Claude, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap();

    let removed = uninstall(McpAgent::Claude, Some(home.path())).unwrap();
    assert!(removed.removed);
    assert!(!removed.preserved_user_entry);
    assert!(removed.backup_path.is_some());

    let parsed: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
    assert!(parsed["mcpServers"].get("ferryx-vault").is_none());
    assert_eq!(parsed["mcpServers"]["mahord"], json!({ "command": "/opt/maho-client", "args": ["--mcp"] }));
}

#[test]
fn user_edited_entry_returns_name_taken_on_install_and_survives_uninstall() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join(".claude.json");
    let custom = "{\n  \"mcpServers\": {\n    \"ferryx-vault\": {\n      \"command\": \"/opt/ferryx/ferryx-cli\",\n      \"args\": [\"vault\", \"mcp\"],\n      \"env\": { \"CUSTOM\": \"1\" }\n    }\n  }\n}\n";
    fs::write(&cfg, custom).unwrap();

    let err = install_at(McpAgent::Claude, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap_err();
    assert_eq!(err.code(), "NAME_TAKEN");
    assert_eq!(fs::read_to_string(&cfg).unwrap(), custom);
    assert!(backups_in(home.path(), ".claude.json").is_empty());

    let res = uninstall(McpAgent::Claude, Some(home.path())).unwrap();
    assert!(!res.removed);
    assert!(res.preserved_user_entry);
    assert!(res.backup_path.is_none());
    assert_eq!(fs::read_to_string(&cfg).unwrap(), custom);
    assert!(backups_in(home.path(), ".claude.json").is_empty());

    let list = list_registrations(Some(home.path())).unwrap();
    let claude = list.iter().find(|item| item.agent == McpAgent::Claude).unwrap();
    assert_eq!(claude.state, RegistrationState::UserModified);
}

#[test]
fn unparsable_config_returns_config_unparsable_and_creates_no_backup() {
    let home = TempDir::new().unwrap();
    let claude_cfg = home.path().join(".claude.json");
    let broken_json = "{ not valid json";
    fs::write(&claude_cfg, broken_json).unwrap();

    let err = install_at(McpAgent::Claude, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap_err();
    assert_eq!(err.code(), "CONFIG_UNPARSABLE");
    assert_eq!(fs::read_to_string(&claude_cfg).unwrap(), broken_json);
    assert!(backups_in(home.path(), ".claude.json").is_empty());

    let un_err = uninstall(McpAgent::Claude, Some(home.path())).unwrap_err();
    assert_eq!(un_err.code(), "CONFIG_UNPARSABLE");
    assert!(backups_in(home.path(), ".claude.json").is_empty());

    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let codex_cfg = codex_dir.join("config.toml");
    fs::write(&codex_cfg, "[mcp_servers\nbroken = ").unwrap();
    let codex_err = install_at(McpAgent::Codex, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap_err();
    assert_eq!(codex_err.code(), "CONFIG_UNPARSABLE");
    assert!(backups_in(&codex_dir, "config.toml").is_empty());

    let list = list_registrations(Some(home.path())).unwrap();
    let claude_status = list.iter().find(|item| item.agent == McpAgent::Claude).unwrap();
    assert_eq!(claude_status.error_code.as_deref(), Some("CONFIG_UNPARSABLE"));
}

#[test]
fn stub_claude_and_codex_cli_runners_record_exact_argv() {
    let home = TempDir::new().unwrap();
    fs::write(home.path().join(".claude.json"), "{\"mcpServers\":{\"mahord\":{\"command\":\"/bin/maho\",\"args\":[]}}}\n").unwrap();

    let runner = RecordingCliRunner::with_available(&["claude", "codex"]);
    let claude = install_at(McpAgent::Claude, home.path(), "/usr/local/bin/ferryx-cli", &runner).unwrap();
    assert_eq!(claude.method, InstallMethod::Cli);
    assert!(claude.backup_path.is_some(), "existing config must be backed up before CLI runs");

    let codex = install_at(McpAgent::Codex, home.path(), "/usr/local/bin/ferryx-cli", &runner).unwrap();
    assert_eq!(codex.method, InstallMethod::Cli);

    let calls = runner.recorded();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "claude");
    assert_eq!(calls[0].1, vec!["mcp", "add", "--scope", "user", "ferryx-vault", "--", "/usr/local/bin/ferryx-cli", "vault", "mcp"]);
    assert_eq!(calls[1].0, "codex");
    assert_eq!(calls[1].1, vec!["mcp", "add", "ferryx-vault", "--", "/usr/local/bin/ferryx-cli", "vault", "mcp"]);
}

#[test]
fn codex_toml_merge_and_uninstall_preserve_mahord() {
    let home = TempDir::new().unwrap();
    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let cfg = codex_dir.join("config.toml");
    let initial = "model = \"o3\"\n\n[mcp_servers.mahord]\ncommand = \"/opt/maho-client\"\nargs = [\"--mcp\"]\n";
    fs::write(&cfg, initial).unwrap();

    let ins = install_at(McpAgent::Codex, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap();
    assert_eq!(ins.method, InstallMethod::ConfigFile);
    assert!(ins.backup_path.is_some());
    let table: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
    assert_eq!(table["model"].as_str(), Some("o3"));
    assert_eq!(table["mcp_servers"]["mahord"]["command"].as_str(), Some("/opt/maho-client"));
    assert_eq!(table["mcp_servers"]["ferryx-vault"]["command"].as_str(), Some("/opt/ferryx/ferryx-cli"));

    let removed = uninstall(McpAgent::Codex, Some(home.path())).unwrap();
    assert!(removed.removed);
    let after: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
    assert_eq!(after["model"].as_str(), Some("o3"));
    assert_eq!(after["mcp_servers"]["mahord"]["command"].as_str(), Some("/opt/maho-client"));
    assert!(after["mcp_servers"].as_table().unwrap().get("ferryx-vault").is_none());
}

#[test]
fn opencode_mhc_list_and_uninstall_all_respect_ownership() {
    let home = TempDir::new().unwrap();
    let oc_dir = home.path().join(".config").join("opencode");
    fs::create_dir_all(&oc_dir).unwrap();
    fs::write(oc_dir.join("opencode.json"), "{\"mcp\":{\"mahord\":{\"type\":\"local\",\"command\":[\"/bin/maho\"]}}}\n").unwrap();
    let omo_dir = home.path().join(".omo").join("agent");
    fs::create_dir_all(&omo_dir).unwrap();
    fs::write(omo_dir.join("mcp.json"), "{\"mcpServers\":{\"mahord\":{\"command\":\"/bin/maho\",\"args\":[]}}}\n").unwrap();
    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(codex_dir.join("config.toml"), "[mcp_servers.ferryx-vault]\ncommand = \"/usr/bin/custom\"\nargs = [\"vault\", \"mcp\"]\n").unwrap();

    install_at(McpAgent::Claude, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap();
    install_at(McpAgent::OpenCode, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap();
    install_at(McpAgent::Mhc, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap();

    let list = list_registrations(Some(home.path())).unwrap();
    let state_of = |a: McpAgent| list.iter().find(|r| r.agent == a).unwrap().state;
    assert_eq!(state_of(McpAgent::Claude), RegistrationState::Enabled);
    assert_eq!(state_of(McpAgent::Codex), RegistrationState::UserModified);
    assert_eq!(state_of(McpAgent::OpenCode), RegistrationState::Enabled);
    assert_eq!(state_of(McpAgent::Mhc), RegistrationState::Enabled);

    let removed = uninstall_all(Some(home.path())).unwrap();
    let by_agent = |a: McpAgent| removed.iter().find(|r| r.agent == a).unwrap();
    assert!(by_agent(McpAgent::Claude).removed);
    assert!(by_agent(McpAgent::OpenCode).removed);
    assert!(by_agent(McpAgent::Mhc).removed);
    assert!(!by_agent(McpAgent::Codex).removed);
    assert!(by_agent(McpAgent::Codex).preserved_user_entry);

    let oc_after: Value = serde_json::from_str(&fs::read_to_string(oc_dir.join("opencode.json")).unwrap()).unwrap();
    assert!(oc_after["mcp"].get("mahord").is_some());
    assert!(oc_after["mcp"].get("ferryx-vault").is_none());
}

#[test]
fn upgraded_ferryx_cli_path_stays_owned_and_updates_with_backup() {
    let home = TempDir::new().unwrap();
    install_at(McpAgent::Claude, home.path(), "/opt/ferryx/gen1/ferryx-cli", &NoCliRunner).unwrap();
    let updated = install_at(McpAgent::Claude, home.path(), "/opt/ferryx/gen2/ferryx-cli", &NoCliRunner).unwrap();
    assert_eq!(updated.method, InstallMethod::ConfigFile);
    assert!(updated.backup_path.is_some());
    let parsed: Value = serde_json::from_str(&fs::read_to_string(home.path().join(".claude.json")).unwrap()).unwrap();
    assert_eq!(parsed["mcpServers"]["ferryx-vault"]["command"], "/opt/ferryx/gen2/ferryx-cli");
}

#[cfg(unix)]
#[test]
fn real_stub_claude_script_records_exact_argv_via_system_cli_runner() {
    use std::os::unix::fs::PermissionsExt;
    let home = TempDir::new().unwrap();
    let bin_dir = home.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let argv_log = home.path().join("recorded-argv.txt");
    let stub = bin_dir.join("claude");
    fs::write(&stub, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n", argv_log.display())).unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

    let runner = SystemCliRunner::with_search_dirs(vec![bin_dir]);
    let res = install_at(McpAgent::Claude, home.path(), "/opt/ferryx/ferryx-cli", &runner).unwrap();
    assert_eq!(res.method, InstallMethod::Cli);

    let recorded: Vec<String> = fs::read_to_string(&argv_log).unwrap().lines().map(str::to_owned).collect();
    assert_eq!(recorded, vec!["mcp", "add", "--scope", "user", "ferryx-vault", "--", "/opt/ferryx/ferryx-cli", "vault", "mcp"]);
}
