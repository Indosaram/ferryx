use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};
use tempfile::TempDir;

use super::formats::is_ferryx_cli_executable;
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
        self.calls
            .lock()
            .unwrap()
            .push((program.to_owned(), args.to_vec()));
        Ok(CliOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

fn backups_in(dir: &Path, file_name: &str) -> Vec<PathBuf> {
    let prefix = format!("{file_name}.ferryx-backup-");
    fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .collect()
}

fn install_at(
    agent: McpAgent,
    home: &Path,
    cli: &str,
    runner: &dyn CliRunner,
) -> Result<InstallResult, McpRegisterError> {
    let opts = InstallOptions {
        agent,
        home_override: Some(home),
        cli_path: Path::new(cli),
    };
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
fn parse_round_trips_every_supported_agent() {
    for agent in McpAgent::ALL {
        assert_eq!(McpAgent::parse(agent.as_str()).unwrap(), agent);
    }
}

#[test]
fn list_registrations_names_every_unsupported_agent_explicitly() {
    let home = TempDir::new().unwrap();
    let list = list_registrations(Some(home.path())).unwrap();

    for agent in McpAgent::ALL {
        let row = list
            .iter()
            .find(|item| item.agent == agent.as_str())
            .expect("supported row");
        assert!(row.supported, "{agent} is supported");
    }
    for name in UNSUPPORTED_AGENTS {
        let row = list
            .iter()
            .find(|item| item.agent == name)
            .expect("unsupported row");
        assert!(!row.supported, "{name} must be listed as unsupported");
        assert!(!row.enabled, "{name} is never enableable");
        assert_eq!(row.state, RegistrationState::Disabled);
        assert!(
            row.config_path.as_os_str().is_empty(),
            "{name} names no config path"
        );
    }
    assert_eq!(list.len(), McpAgent::ALL.len() + UNSUPPORTED_AGENTS.len());

    let mut names: Vec<&str> = list.iter().map(|row| row.agent.as_str()).collect();
    let sorted = {
        let mut copy = names.clone();
        copy.sort_unstable();
        copy
    };
    assert_ne!(names, sorted, "rows keep supported-first order");
    names.dedup();
    assert_eq!(names.len(), list.len(), "no agent is listed twice");
}

#[test]
fn install_and_uninstall_leave_non_ferryx_bytes_identical() {
    let home = TempDir::new().unwrap();
    let json_path = home.path().join(".claude.json");
    let json_initial = concat!(
        "{\n",
        "  \"$schema\": \"https://example.invalid/claude.json\",\n",
        "  \"theme\" :   \"dark\",\n",
        "  \"mcpServers\": {\n",
        "    \"mahord\": { \"command\": \"/opt/maho-client\", \"args\": [\"--mcp\"], \"env\": {\"A\": \"1\"} },\n",
        "    \"zeta\": {\n",
        "      \"command\": \"/usr/bin/zeta\",\n",
        "      \"args\": []\n",
        "    }\n",
        "  },\n",
        "  \"permissions\": {\"allow\": [\"Bash\"]}\n",
        "}\n",
    );
    fs::write(&json_path, json_initial).unwrap();

    install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    let installed = fs::read_to_string(&json_path).unwrap();
    // Everything the user wrote survives verbatim, including the odd spacing after "theme".
    for fragment in [
        "\"$schema\": \"https://example.invalid/claude.json\"",
        "\"theme\" :   \"dark\"",
        "\"mahord\": { \"command\": \"/opt/maho-client\", \"args\": [\"--mcp\"], \"env\": {\"A\": \"1\"} }",
        "      \"command\": \"/usr/bin/zeta\",\n      \"args\": []\n",
        "\"permissions\": {\"allow\": [\"Bash\"]}",
    ] {
        assert!(installed.contains(fragment), "install preserved {fragment:?} in:\n{installed}");
    }

    uninstall(McpAgent::Claude, Some(home.path())).unwrap();
    assert_eq!(
        fs::read_to_string(&json_path).unwrap(),
        json_initial,
        "uninstall restores the original bytes exactly"
    );
}

#[test]
fn codex_install_and_uninstall_preserve_comments_and_layout_byte_for_byte() {
    let home = TempDir::new().unwrap();
    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let cfg = codex_dir.join("config.toml");
    let initial = concat!(
        "# Codex config, hand written.\n",
        "model = \"o3\"   # pinned on purpose\n",
        "\n",
        "[mcp_servers.mahord]\n",
        "# the editor bridge\n",
        "command = \"/opt/maho-client\"\n",
        "args = [\"--mcp\"]\n",
        "\n",
        "[profiles.fast]\n",
        "model = \"o4-mini\"\n",
    );
    fs::write(&cfg, initial).unwrap();

    install_at(
        McpAgent::Codex,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    let installed = fs::read_to_string(&cfg).unwrap();
    for fragment in [
        "# Codex config, hand written.\n",
        "model = \"o3\"   # pinned on purpose\n",
        "[mcp_servers.mahord]\n# the editor bridge\ncommand = \"/opt/maho-client\"\nargs = [\"--mcp\"]\n",
        "[profiles.fast]\nmodel = \"o4-mini\"\n",
        "[mcp_servers.ferryx-vault]\ncommand = \"/opt/ferryx/ferryx-cli\"\n",
    ] {
        assert!(installed.contains(fragment), "install preserved {fragment:?} in:\n{installed}");
    }
    let table: toml::Table = toml::from_str(&installed).unwrap();
    assert_eq!(
        table["mcp_servers"]["ferryx-vault"]["command"].as_str(),
        Some("/opt/ferryx/ferryx-cli")
    );

    uninstall(McpAgent::Codex, Some(home.path())).unwrap();
    assert_eq!(
        fs::read_to_string(&cfg).unwrap(),
        initial,
        "comments, spacing and the separator blank line survive uninstall"
    );
}

#[test]
fn opencode_install_and_uninstall_preserve_sibling_bytes() {
    let home = TempDir::new().unwrap();
    let oc_dir = home.path().join(".config").join("opencode");
    fs::create_dir_all(&oc_dir).unwrap();
    let cfg = oc_dir.join("opencode.json");
    let initial = "{\n\t\"$schema\": \"https://opencode.ai/config.json\",\n\t\"mcp\": {\n\t\t\"mahord\": {\"type\": \"local\", \"command\": [\"/bin/maho\"]}\n\t}\n}\n";
    fs::write(&cfg, initial).unwrap();

    install_at(
        McpAgent::OpenCode,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    let installed = fs::read_to_string(&cfg).unwrap();
    assert!(
        installed.contains("\"mahord\": {\"type\": \"local\", \"command\": [\"/bin/maho\"]}"),
        "{installed}"
    );
    assert!(
        installed.contains("\"$schema\": \"https://opencode.ai/config.json\""),
        "{installed}"
    );

    uninstall(McpAgent::OpenCode, Some(home.path())).unwrap();
    assert_eq!(fs::read_to_string(&cfg).unwrap(), initial);
}

#[test]
fn stale_ferryx_entry_is_replaced_and_only_its_bytes_change() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join(".claude.json");
    let initial = concat!(
        "{\n",
        "  \"mcpServers\": {\n",
        "    \"mahord\": {\"command\": \"/opt/maho-client\", \"args\": []},\n",
        "    \"ferryx-vault\": {\n",
        "      \"command\": \"/old/gen/ferryx-cli\",\n",
        "      \"args\": [\"vault\", \"mcp\"]\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    fs::write(&cfg, initial).unwrap();

    let updated = install_at(
        McpAgent::Claude,
        home.path(),
        "/new/gen/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    assert_eq!(updated.method, InstallMethod::ConfigFile);
    let installed = fs::read_to_string(&cfg).unwrap();
    assert!(
        installed.contains("\"mahord\": {\"command\": \"/opt/maho-client\", \"args\": []}"),
        "{installed}"
    );
    assert!(
        installed.starts_with("{\n  \"mcpServers\": {\n    \"mahord\": {\"command\": \"/opt/maho-client\", \"args\": []},\n    \"ferryx-vault\": {\n"),
        "the preceding bytes are untouched and the entry only swaps its value:\n{installed}"
    );
    assert!(
        installed.ends_with("\n  }\n}\n"),
        "the trailing bytes are untouched:\n{installed}"
    );
    assert!(
        installed.contains("\"command\": \"/new/gen/ferryx-cli\""),
        "{installed}"
    );

    uninstall(McpAgent::Claude, Some(home.path())).unwrap();
    let after = fs::read_to_string(&cfg).unwrap();
    assert!(
        after.contains("\"mahord\": {\"command\": \"/opt/maho-client\", \"args\": []}"),
        "{after}"
    );
    assert!(!after.contains("ferryx-vault"), "{after}");
    let parsed: Value = serde_json::from_str(&after).unwrap();
    assert_eq!(parsed["mcpServers"].as_object().unwrap().len(), 1);
}

#[test]
fn an_unrelated_ferryx_binary_is_not_treated_as_owned() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join(".claude.json");
    let foreign = concat!(
        "{\n",
        "  \"mcpServers\": {\n",
        "    \"ferryx-vault\": {\"command\": \"/opt/other/ferryx\", \"args\": [\"vault\", \"mcp\"]}\n",
        "  }\n",
        "}\n",
    );
    fs::write(&cfg, foreign).unwrap();

    let err = install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap_err();
    assert_eq!(
        err.code(),
        "NAME_TAKEN",
        "another vendor's `ferryx` binary is not ours"
    );
    assert_eq!(fs::read_to_string(&cfg).unwrap(), foreign);

    let removed = uninstall(McpAgent::Claude, Some(home.path())).unwrap();
    assert!(!removed.removed);
    assert!(removed.preserved_user_entry);
    assert_eq!(fs::read_to_string(&cfg).unwrap(), foreign);
}

#[test]
fn only_the_cli_basename_counts_as_a_ferryx_executable() {
    for owned in [
        "ferryx-cli",
        "/usr/local/bin/ferryx-cli",
        "C:\\Ferryx\\ferryx-cli.exe",
        "  ferryx-cli  ",
    ] {
        assert!(is_ferryx_cli_executable(owned), "{owned} is the CLI");
    }
    for foreign in [
        "",
        "ferryx",
        "/opt/ferryx/ferryx",
        "ferryx-daemon",
        "my-ferryx-cli",
        "ferryx-cli-helper",
        "ferryx-cli.bak",
        "/opt/ferryx/tools/ferryx-cli-wrapper",
    ] {
        assert!(
            !is_ferryx_cli_executable(foreign),
            "{foreign:?} is not the CLI"
        );
    }
}

#[test]
fn claude_install_alongside_mahord_merges_and_creates_backup() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join(".claude.json");
    let initial = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"mahord\": {\n      \"command\": \"/opt/maho-client\",\n      \"args\": [\"--mcp\"]\n    }\n  }\n}\n";
    fs::write(&cfg, initial).unwrap();

    let res = install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    assert_eq!(res.method, InstallMethod::ConfigFile);
    let backup = res
        .backup_path
        .expect("backup must be created before writing");
    assert!(backup
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with(".claude.json.ferryx-backup-"));
    assert_eq!(fs::read_to_string(&backup).unwrap(), initial);

    let parsed: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
    assert_eq!(parsed["theme"], "dark");
    assert_eq!(
        parsed["mcpServers"]["mahord"],
        json!({ "command": "/opt/maho-client", "args": ["--mcp"] })
    );
    assert_eq!(
        parsed["mcpServers"]["ferryx-vault"],
        json!({ "command": "/opt/ferryx/ferryx-cli", "args": ["vault", "mcp"] })
    );

    let again = install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    assert_eq!(again.method, InstallMethod::AlreadyInstalled);
    assert!(again.backup_path.is_none());
}

#[test]
fn claude_uninstall_preserves_mahord_and_creates_backup() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join(".claude.json");
    fs::write(&cfg, "{\n  \"mcpServers\": {\n    \"mahord\": { \"command\": \"/opt/maho-client\", \"args\": [\"--mcp\"] }\n  }\n}\n").unwrap();
    install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();

    let removed = uninstall(McpAgent::Claude, Some(home.path())).unwrap();
    assert!(removed.removed);
    assert!(!removed.preserved_user_entry);
    assert!(removed.backup_path.is_some());

    let parsed: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
    assert!(parsed["mcpServers"].get("ferryx-vault").is_none());
    assert_eq!(
        parsed["mcpServers"]["mahord"],
        json!({ "command": "/opt/maho-client", "args": ["--mcp"] })
    );
}

#[test]
fn user_edited_entry_returns_name_taken_on_install_and_survives_uninstall() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join(".claude.json");
    let custom = "{\n  \"mcpServers\": {\n    \"ferryx-vault\": {\n      \"command\": \"/opt/ferryx/ferryx-cli\",\n      \"args\": [\"vault\", \"mcp\"],\n      \"env\": { \"CUSTOM\": \"1\" }\n    }\n  }\n}\n";
    fs::write(&cfg, custom).unwrap();

    let err = install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap_err();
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
    let claude = list
        .iter()
        .find(|item| item.agent == McpAgent::Claude.as_str())
        .unwrap();
    assert_eq!(claude.state, RegistrationState::UserModified);
}

#[test]
fn unparsable_config_returns_config_unparsable_and_creates_no_backup() {
    let home = TempDir::new().unwrap();
    let claude_cfg = home.path().join(".claude.json");
    let broken_json = "{ not valid json";
    fs::write(&claude_cfg, broken_json).unwrap();

    let err = install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap_err();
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
    let codex_err = install_at(
        McpAgent::Codex,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap_err();
    assert_eq!(codex_err.code(), "CONFIG_UNPARSABLE");
    assert!(backups_in(&codex_dir, "config.toml").is_empty());

    let list = list_registrations(Some(home.path())).unwrap();
    let claude_status = list
        .iter()
        .find(|item| item.agent == McpAgent::Claude.as_str())
        .unwrap();
    assert_eq!(
        claude_status.error_code.as_deref(),
        Some("CONFIG_UNPARSABLE")
    );
}

#[test]
fn claude_registers_through_its_cli_and_codex_with_a_tool_timeout() {
    let home = TempDir::new().unwrap();

    let runner = RecordingCliRunner::with_available(&["claude", "codex"]);
    let claude = install_at(
        McpAgent::Claude,
        home.path(),
        "/usr/local/bin/ferryx-cli",
        &runner,
    )
    .unwrap();
    assert_eq!(claude.method, InstallMethod::Cli);
    assert!(
        claude.backup_path.is_none(),
        "a first registration has nothing to back up"
    );

    let codex = install_at(
        McpAgent::Codex,
        home.path(),
        "/usr/local/bin/ferryx-cli",
        &runner,
    )
    .unwrap();
    assert_eq!(
        codex.method,
        InstallMethod::ConfigFile,
        "the Codex CLI cannot set the tool timeout"
    );
    let codex_config = home.path().join(".codex").join("config.toml");
    let written = fs::read_to_string(&codex_config).unwrap();
    let timeout = "tool_timeout_sec = 360\n";
    assert!(written.contains(timeout), "{written}");

    // An entry of an older build gains the timeout; the next install leaves it alone.
    fs::write(&codex_config, written.replace(timeout, "")).unwrap();
    for method in [InstallMethod::ConfigFile, InstallMethod::AlreadyInstalled] {
        let again = install_at(
            McpAgent::Codex,
            home.path(),
            "/usr/local/bin/ferryx-cli",
            &runner,
        )
        .unwrap();
        assert_eq!(again.method, method);
        assert_eq!(fs::read_to_string(&codex_config).unwrap(), written);
    }

    let calls = runner.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "claude");
    assert_eq!(
        calls[0].1,
        vec![
            "mcp",
            "add",
            "--scope",
            "user",
            "ferryx-vault",
            "--",
            "/usr/local/bin/ferryx-cli",
            "vault",
            "mcp"
        ]
    );
}

#[test]
fn an_existing_config_is_spliced_byte_identically_instead_of_handed_to_the_agent_cli() {
    let home = TempDir::new().unwrap();
    // The user's own file: unusual spacing and an inline section the agent CLI would rewrite/reorder.
    let original = "{\n    \"mcpServers\": {\"mahord\" : {\"command\":\"/bin/maho\",\"args\":[]}},\n    \"theme\": \"dark\"\n}\n";
    let cfg = home.path().join(".claude.json");
    fs::write(&cfg, original).unwrap();

    let runner = RecordingCliRunner::with_available(&["claude"]);
    let outcome = install_at(
        McpAgent::Claude,
        home.path(),
        "/usr/local/bin/ferryx-cli",
        &runner,
    )
    .unwrap();
    assert_eq!(
        outcome.method,
        InstallMethod::ConfigFile,
        "the agent CLI would rewrite the file"
    );
    assert!(
        runner.recorded().is_empty(),
        "the agent CLI must not run over a user file"
    );
    assert!(
        outcome.backup_path.is_some(),
        "an existing config is backed up before the write"
    );

    let after = fs::read_to_string(&cfg).unwrap();
    // Everything the user wrote outside the Ferryx entry is byte-identical.
    // The user's own member keeps its exact bytes; the Ferryx entry is appended after it inside
    // the same section, so only the section's closing brace moves.
    assert!(
        after.contains("{\"mahord\" : {\"command\":\"/bin/maho\",\"args\":[]}"),
        "{after}"
    );
    assert!(after.contains("\"theme\": \"dark\""), "{after}");
    assert!(
        after.starts_with(
            "{\n    \"mcpServers\": {\"mahord\" : {\"command\":\"/bin/maho\",\"args\":[]},\n"
        ),
        "{after}"
    );
    assert!(after.ends_with("}\n"), "{after}");
    let parsed: Value = serde_json::from_str(&after).unwrap();
    assert!(parsed["mcpServers"].get("ferryx-vault").is_some());
}

#[test]
fn codex_toml_merge_and_uninstall_preserve_mahord() {
    let home = TempDir::new().unwrap();
    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let cfg = codex_dir.join("config.toml");
    let initial = "model = \"o3\"\n\n[mcp_servers.mahord]\ncommand = \"/opt/maho-client\"\nargs = [\"--mcp\"]\n";
    fs::write(&cfg, initial).unwrap();

    let ins = install_at(
        McpAgent::Codex,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    assert_eq!(ins.method, InstallMethod::ConfigFile);
    assert!(ins.backup_path.is_some());
    let table: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
    assert_eq!(table["model"].as_str(), Some("o3"));
    assert_eq!(
        table["mcp_servers"]["mahord"]["command"].as_str(),
        Some("/opt/maho-client")
    );
    assert_eq!(
        table["mcp_servers"]["ferryx-vault"]["command"].as_str(),
        Some("/opt/ferryx/ferryx-cli")
    );

    let removed = uninstall(McpAgent::Codex, Some(home.path())).unwrap();
    assert!(removed.removed);
    let after: toml::Table = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
    assert_eq!(after["model"].as_str(), Some("o3"));
    assert_eq!(
        after["mcp_servers"]["mahord"]["command"].as_str(),
        Some("/opt/maho-client")
    );
    assert!(after["mcp_servers"]
        .as_table()
        .unwrap()
        .get("ferryx-vault")
        .is_none());
}

#[test]
fn opencode_mhc_list_and_uninstall_all_respect_ownership() {
    let home = TempDir::new().unwrap();
    let oc_dir = home.path().join(".config").join("opencode");
    fs::create_dir_all(&oc_dir).unwrap();
    fs::write(
        oc_dir.join("opencode.json"),
        "{\"mcp\":{\"mahord\":{\"type\":\"local\",\"command\":[\"/bin/maho\"]}}}\n",
    )
    .unwrap();
    let omo_dir = home.path().join(".omo").join("agent");
    fs::create_dir_all(&omo_dir).unwrap();
    fs::write(
        omo_dir.join("mcp.json"),
        "{\"mcpServers\":{\"mahord\":{\"command\":\"/bin/maho\",\"args\":[]}}}\n",
    )
    .unwrap();
    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "[mcp_servers.ferryx-vault]\ncommand = \"/usr/bin/custom\"\nargs = [\"vault\", \"mcp\"]\n",
    )
    .unwrap();

    install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    install_at(
        McpAgent::OpenCode,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    install_at(
        McpAgent::Mhc,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();

    let list = list_registrations(Some(home.path())).unwrap();
    let state_of = |a: McpAgent| list.iter().find(|r| r.agent == a.as_str()).unwrap().state;
    assert_eq!(state_of(McpAgent::Claude), RegistrationState::Enabled);
    assert_eq!(state_of(McpAgent::Codex), RegistrationState::UserModified);
    assert_eq!(state_of(McpAgent::OpenCode), RegistrationState::Enabled);
    assert_eq!(state_of(McpAgent::Mhc), RegistrationState::Enabled);

    let sweep = uninstall_all(Some(home.path()));
    assert!(
        sweep.error.is_none(),
        "every config here parses: {:?}",
        sweep.error
    );
    let by_agent = |a: McpAgent| sweep.outcomes.iter().find(|r| r.agent == a).unwrap();
    assert!(by_agent(McpAgent::Claude).removed);
    assert!(by_agent(McpAgent::OpenCode).removed);
    assert!(by_agent(McpAgent::Mhc).removed);
    assert!(!by_agent(McpAgent::Codex).removed);
    assert!(by_agent(McpAgent::Codex).preserved_user_entry);

    let oc_after: Value =
        serde_json::from_str(&fs::read_to_string(oc_dir.join("opencode.json")).unwrap()).unwrap();
    assert!(oc_after["mcp"].get("mahord").is_some());
    assert!(oc_after["mcp"].get("ferryx-vault").is_none());
}

#[test]
fn mhc_uninstall_also_removes_the_entry_an_older_build_wrote() {
    let home = TempDir::new().unwrap();
    let legacy_dir = home.path().join(".maho").join("agent");
    fs::create_dir_all(&legacy_dir).unwrap();
    let legacy = legacy_dir.join("mcp.json");
    let owned = concat!(
        "{\"mcpServers\": {\n",
        "  \"mahord\": {\"command\": \"/bin/maho\", \"args\": []},\n",
        "  \"ferryx-vault\": {\"command\": \"/opt/ferryx/ferryx-cli\", \"args\": [\"vault\", \"mcp\"]}\n",
        "}}\n",
    );
    let servers = |path: &Path| {
        let config: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        config["mcpServers"].clone()
    };

    let listed = || {
        let rows = list_registrations(Some(home.path())).unwrap();
        rows.into_iter().find(|row| row.agent == "mhc").unwrap()
    };

    // Only the old file has an entry: it is not a registration, but the list names it.
    fs::write(&legacy, owned).unwrap();
    assert_eq!(listed().state, RegistrationState::Disabled);
    assert_eq!(listed().legacy_config_path.as_ref(), Some(&legacy));
    let outcome = uninstall(McpAgent::Mhc, Some(home.path())).unwrap();
    assert!(outcome.removed);
    assert_eq!(outcome.config_path, legacy);
    assert_eq!(
        fs::read_to_string(outcome.backup_path.unwrap()).unwrap(),
        owned
    );
    assert!(servers(&legacy).get("ferryx-vault").is_none());
    assert!(servers(&legacy).get("mahord").is_some());
    assert_eq!(listed().legacy_config_path, None);

    // Both files have one.
    fs::write(&legacy, owned).unwrap();
    install_at(
        McpAgent::Mhc,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&legacy).unwrap(),
        owned,
        "install leaves the old file alone"
    );
    let outcome = uninstall(McpAgent::Mhc, Some(home.path())).unwrap();
    assert!(outcome.removed);
    let current = home.path().join(".omo").join("agent").join("mcp.json");
    assert_eq!(outcome.config_path, current);
    assert!(servers(&current).get("ferryx-vault").is_none());
    assert!(servers(&legacy).get("ferryx-vault").is_none());

    // An entry the user edited stays.
    let edited = owned.replace("/opt/ferryx/ferryx-cli", "/usr/bin/custom");
    fs::write(&legacy, &edited).unwrap();
    assert_eq!(listed().legacy_config_path, None);
    let outcome = uninstall(McpAgent::Mhc, Some(home.path())).unwrap();
    assert!(!outcome.removed);
    assert_eq!(fs::read_to_string(&legacy).unwrap(), edited);

    // A broken old file never fails the uninstall of the current entry.
    fs::write(&legacy, "{ not valid json").unwrap();
    install_at(
        McpAgent::Mhc,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    let outcome = uninstall(McpAgent::Mhc, Some(home.path())).unwrap();
    assert!(outcome.removed);
    assert_eq!(outcome.config_path, current);
    assert!(servers(&current).get("ferryx-vault").is_none());
}

#[test]
fn uninstall_all_keeps_successful_cleanups_when_one_config_is_unparsable() {
    let home = TempDir::new().unwrap();
    fs::write(home.path().join(".claude.json"), "{ not valid json").unwrap();
    let oc_dir = home.path().join(".config").join("opencode");
    fs::create_dir_all(&oc_dir).unwrap();
    fs::write(
        oc_dir.join("opencode.json"),
        "{\"mcp\":{\"mahord\":{\"type\":\"local\",\"command\":[\"/bin/maho\"]}}}\n",
    )
    .unwrap();
    install_at(
        McpAgent::OpenCode,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();

    let sweep = uninstall_all(Some(home.path()));
    let error = sweep
        .error
        .expect("the unparsable claude config is reported");
    assert_eq!(error.code(), "CONFIG_UNPARSABLE");

    let opencode = sweep
        .outcomes
        .iter()
        .find(|item| item.agent == McpAgent::OpenCode)
        .expect("opencode was still cleaned up");
    assert!(
        opencode.removed,
        "a sibling failure must not discard this cleanup"
    );
    assert!(
        !sweep
            .outcomes
            .iter()
            .any(|item| item.agent == McpAgent::Claude),
        "the failed agent contributes no outcome"
    );

    let oc_after: Value =
        serde_json::from_str(&fs::read_to_string(oc_dir.join("opencode.json")).unwrap()).unwrap();
    assert!(oc_after["mcp"].get("mahord").is_some());
    assert!(oc_after["mcp"].get("ferryx-vault").is_none());
    assert_eq!(
        fs::read_to_string(home.path().join(".claude.json")).unwrap(),
        "{ not valid json",
        "an unparsable config is never rewritten"
    );
    assert!(backups_in(home.path(), ".claude.json").is_empty());
}

#[test]
fn upgraded_ferryx_cli_path_stays_owned_and_updates_with_backup() {
    let home = TempDir::new().unwrap();
    install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/gen1/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    let updated = install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/gen2/ferryx-cli",
        &NoCliRunner,
    )
    .unwrap();
    assert_eq!(updated.method, InstallMethod::ConfigFile);
    assert!(updated.backup_path.is_some());
    let parsed: Value =
        serde_json::from_str(&fs::read_to_string(home.path().join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(
        parsed["mcpServers"]["ferryx-vault"]["command"],
        "/opt/ferryx/gen2/ferryx-cli"
    );
}

#[cfg(unix)]
#[test]
fn registration_names_the_stable_install_alias_not_a_build_artifact() {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os(FERRYX_CLI_PATH_ENV).is_some_and(|value| !value.is_empty()) {
        return; // the override wins by contract; this test covers the alias path
    }
    let home = TempDir::new().unwrap();
    let alias_dir = home.path().join(".local").join("bin");
    fs::create_dir_all(&alias_dir).unwrap();
    let alias = alias_dir.join("ferryx-cli");
    fs::write(&alias, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&alias, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        stable_ferryx_cli_path(Some(home.path())),
        alias,
        "the install alias wins over any build path"
    );

    let outcome = install(McpAgent::Claude, Some(home.path()), &NoCliRunner).unwrap();
    let config: Value =
        serde_json::from_str(&fs::read_to_string(&outcome.config_path).unwrap()).unwrap();
    assert_eq!(
        config["mcpServers"]["ferryx-vault"]["command"],
        alias.to_string_lossy().as_ref(),
        "the config names the alias that survives updates"
    );
}

#[test]
fn the_resolved_cli_path_is_never_the_running_build_artifact() {
    if std::env::var_os(FERRYX_CLI_PATH_ENV).is_some_and(|value| !value.is_empty()) {
        return;
    }
    let home = TempDir::new().unwrap();
    let resolved = stable_ferryx_cli_path(Some(home.path()));
    let build_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    if let Some(build_dir) = build_dir {
        assert!(
            resolved.parent() != Some(build_dir.as_path()),
            "{} must not name the generation-keyed build directory {}",
            resolved.display(),
            build_dir.display()
        );
    }
    assert!(
        resolved == Path::new("ferryx-cli")
            || resolved.ends_with("bin/ferryx-cli")
            || resolved.ends_with("ferryx-cli.exe"),
        "{} is either a PATH lookup or an install alias",
        resolved.display()
    );
}

#[test]
fn unparsable_configs_are_never_written_or_backed_up() {
    let home = TempDir::new().unwrap();
    let cases: &[(McpAgent, PathBuf, &str)] = &[
        (
            McpAgent::Claude,
            home.path().join(".claude.json"),
            "{\"mcpServers\": {oops}}\n",
        ),
        (
            McpAgent::Codex,
            home.path().join(".codex").join("config.toml"),
            "[mcp_servers.ferryx-vault\ncommand = \"x\"\n",
        ),
        (
            McpAgent::OpenCode,
            home.path()
                .join(".config")
                .join("opencode")
                .join("opencode.json"),
            "{\"mcp\": {\"ferryx-vault\": }}\n",
        ),
    ];
    for (agent, path, broken) in cases {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, broken).unwrap();

        let err =
            install_at(*agent, home.path(), "/opt/ferryx/ferryx-cli", &NoCliRunner).unwrap_err();
        assert_eq!(
            err.code(),
            "CONFIG_UNPARSABLE",
            "{agent} install must refuse to write"
        );
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            *broken,
            "{agent} keeps the file as found"
        );

        let err = uninstall(*agent, Some(home.path())).unwrap_err();
        assert_eq!(
            err.code(),
            "CONFIG_UNPARSABLE",
            "{agent} uninstall must refuse to write"
        );
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            *broken,
            "{agent} keeps the file as found"
        );

        if let Some(dir) = path.parent() {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            assert!(
                backups_in(dir, &name).is_empty(),
                "{agent} created no backup"
            );
        }
    }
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
    fs::write(
        &stub,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
            argv_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

    let runner = SystemCliRunner::with_search_dirs(vec![bin_dir]);
    let res = install_at(
        McpAgent::Claude,
        home.path(),
        "/opt/ferryx/ferryx-cli",
        &runner,
    )
    .unwrap();
    assert_eq!(res.method, InstallMethod::Cli);

    let recorded: Vec<String> = fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        recorded,
        vec![
            "mcp",
            "add",
            "--scope",
            "user",
            "ferryx-vault",
            "--",
            "/opt/ferryx/ferryx-cli",
            "vault",
            "mcp"
        ]
    );
}

fn auto_action(outcomes: &[AutoRegisterOutcome], agent: McpAgent) -> &AutoRegisterAction {
    &outcomes
        .iter()
        .find(|outcome| outcome.agent == agent)
        .expect("every supported agent has an outcome")
        .action
}

#[test]
fn auto_register_leaves_an_undetected_home_untouched() {
    let home = TempDir::new().unwrap();
    let outcomes = auto_register(Some(home.path()), &NoCliRunner);
    assert_eq!(outcomes.len(), McpAgent::ALL.len());
    for agent in McpAgent::ALL {
        assert_eq!(
            auto_action(&outcomes, agent),
            &AutoRegisterAction::NotDetected,
            "{agent}"
        );
    }
    assert_eq!(
        fs::read_dir(home.path()).unwrap().count(),
        0,
        "nothing is created for agents that are not installed"
    );
}

#[test]
fn auto_register_installs_detected_agents_and_a_second_run_is_a_no_op() {
    let home = TempDir::new().unwrap();
    fs::create_dir_all(home.path().join(".codex")).unwrap();
    fs::create_dir_all(home.path().join(".config").join("opencode")).unwrap();
    let runner = RecordingCliRunner::with_available(&["claude"]);

    let first = auto_register(Some(home.path()), &runner);
    for agent in [McpAgent::Codex, McpAgent::OpenCode] {
        assert!(
            matches!(
                auto_action(&first, agent),
                AutoRegisterAction::Installed {
                    method: InstallMethod::ConfigFile,
                    ..
                }
            ),
            "{agent}: {:?}",
            auto_action(&first, agent)
        );
    }
    assert!(
        matches!(
            auto_action(&first, McpAgent::Claude),
            AutoRegisterAction::Installed {
                method: InstallMethod::Cli,
                ..
            }
        ),
        "a CLI on PATH counts as installed: {:?}",
        auto_action(&first, McpAgent::Claude)
    );
    assert_eq!(
        runner.recorded().len(),
        1,
        "claude was registered through its CLI"
    );
    assert_eq!(
        auto_action(&first, McpAgent::Mhc),
        &AutoRegisterAction::NotDetected
    );

    let codex_path = home.path().join(".codex").join("config.toml");
    let codex = fs::read_to_string(&codex_path).unwrap();
    assert!(codex.contains("ferryx-vault"), "{codex}");
    let opencode_path = home
        .path()
        .join(".config")
        .join("opencode")
        .join("opencode.json");
    let opencode = fs::read_to_string(&opencode_path).unwrap();
    assert!(opencode.contains("ferryx-vault"), "{opencode}");

    let second = auto_register(Some(home.path()), &NoCliRunner);
    for agent in [McpAgent::Codex, McpAgent::OpenCode] {
        assert_eq!(
            auto_action(&second, agent),
            &AutoRegisterAction::AlreadyEnabled,
            "{agent}"
        );
    }
    assert_eq!(fs::read_to_string(&codex_path).unwrap(), codex);
    assert_eq!(fs::read_to_string(&opencode_path).unwrap(), opencode);
    let codex_dir = home.path().join(".codex");
    assert!(backups_in(&codex_dir, "config.toml").is_empty());
    assert_eq!(runner.recorded().len(), 1, "the second run ran no CLI");
}

#[test]
fn auto_register_never_touches_an_opted_out_agent() {
    let home = TempDir::new().unwrap();
    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let codex_path = codex_dir.join("config.toml");
    let original = "model = \"o3\"\n";
    fs::write(&codex_path, original).unwrap();
    set_opted_out(&opt_out_path(Some(home.path())), McpAgent::Codex, true).unwrap();

    let outcomes = auto_register(Some(home.path()), &NoCliRunner);
    assert_eq!(
        auto_action(&outcomes, McpAgent::Codex),
        &AutoRegisterAction::OptedOut
    );
    assert_eq!(fs::read_to_string(&codex_path).unwrap(), original);
    assert!(backups_in(&codex_dir, "config.toml").is_empty());
}

#[test]
fn remove_codex_toml_preserves_crlf_without_double_cr() {
    let original = "model = \"o3\"\r\n";
    let added = super::formats::apply_config(
        ConfigFormat::CodexToml,
        Some(original),
        McpServerSpec::Vault,
        Path::new("/usr/local/bin/ferryx-cli"),
    )
    .unwrap();
    let crlf_added = added.replace("\r\n", "\n").replace('\n', "\r\n");
    let removed =
        super::formats::remove_config(ConfigFormat::CodexToml, &crlf_added, McpServerSpec::Vault)
            .unwrap();
    assert!(
        !removed.contains("\r\r\n"),
        "CRLF removal must not emit \\r\\r\\n: {removed:?}"
    );
    assert_eq!(removed, original);
}

#[test]
fn auto_register_never_overwrites_a_user_modified_entry() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join(".claude.json");
    let user_entry = concat!(
        "{\n",
        "  \"mcpServers\": {\n",
        "    \"ferryx-vault\": {\n",
        "      \"command\": \"/opt/ferryx/ferryx-cli\",\n",
        "      \"args\": [\"vault\", \"mcp\"],\n",
        "      \"env\": { \"CUSTOM\": \"1\" }\n",
        "    }\n",
        "  }\n",
        "}\n"
    );
    fs::write(&cfg, user_entry).unwrap();

    let outcomes = auto_register(Some(home.path()), &NoCliRunner);
    assert_eq!(
        auto_action(&outcomes, McpAgent::Claude),
        &AutoRegisterAction::UserModified
    );
    assert_eq!(fs::read_to_string(&cfg).unwrap(), user_entry);
    assert!(backups_in(home.path(), ".claude.json").is_empty());
}

#[test]
fn opt_out_set_round_trips_and_tolerates_a_corrupt_file() {
    let home = TempDir::new().unwrap();
    let path = opt_out_path(Some(home.path()));
    assert!(load_opted_out(&path).is_empty(), "a missing file is empty");

    set_opted_out(&path, McpAgent::Codex, true).unwrap();
    set_opted_out(&path, McpAgent::Claude, true).unwrap();
    let stored: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(stored, json!({ "optedOut": ["claude", "codex"] }));
    set_opted_out(&path, McpAgent::Codex, false).unwrap();
    assert_eq!(
        load_opted_out(&path).into_iter().collect::<Vec<_>>(),
        vec![McpAgent::Claude]
    );

    fs::write(&path, "{ not json").unwrap();
    assert!(
        load_opted_out(&path).is_empty(),
        "a corrupt file reads as empty"
    );
    fs::create_dir_all(home.path().join(".codex")).unwrap();
    let outcomes = auto_register(Some(home.path()), &NoCliRunner);
    assert!(
        matches!(
            auto_action(&outcomes, McpAgent::Codex),
            AutoRegisterAction::Installed { .. }
        ),
        "a corrupt opt-out file does not block registration: {:?}",
        auto_action(&outcomes, McpAgent::Codex)
    );

    set_opted_out(&path, McpAgent::Mhc, true).unwrap();
    let stored: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        stored,
        json!({ "optedOut": ["mhc"] }),
        "the next write replaces the corrupt file"
    );
}
