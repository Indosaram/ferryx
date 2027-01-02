use crate::cli::{
    api_catalog::{run_api_cli, CLI_GROUPS},
    dispatch,
    join_link::{parse_join_cli, run_join_cli},
    parse_account_cli, parse_session_cli, run_account_cli, AccountCliError,
    SESSION_EXIT_INVALID_OR_UNAVAILABLE,
};

const USAGE: &str = "ferryx-cli <up [--key-stdin|--key-env] [--email <hint>] [--origin <url>] [--name <name>] [--no-service] [--json]|service <install|status|restart|uninstall> [--json]|daemon crash-report [--ips <path>] [--dsym <dir>] [--out <dir>] [--json]|notify diag [--json]|agents|agent-accounts quota [--host <id>] [--provider claude|codex] [--json]|supervisor goal <set|show|mode|approve|discard|accept-revision|reject-revision>|supervisor setup --owner <p> --project <name> --repo-identity <id> --host <id> --git-common-dir <dir>|supervisor bots <list|create <name>|rename <id> <name>|host <id>|unhost|move <id> --to <machine>|delete <id>|sync-group <id>|none>|mcp [--bot <id>|status|register <agent|--all>|unregister <agent|--all>]|hub migrate --from-omo <db>|account <enroll|login>|cloud <create|list|stop|resume|delete|socket|exec|reconcile>|vault <mcp|list|add|edit|rm|reveal|request|exec|http|leases|revoke|policy|audit|import|devices|status|whoami>|pair|remote|session <list|send --id <sessionId> <text>> [--json]|direct-trust|direct <status [--json]|probe --machine <id> --route <relay|direct> [--samples <n>]|nat [--json]>|browser|rd <status|info|screenshot|wait-change|display|click|move|drag|scroll|key|hotkey|type|release-all|clipboard|driver|handoff|share|disconnect|mcp>|file cp <src> <dst> [--json]|exec --host <id> -- <cmd...>|tunnel --host <id> -L <local:remote_host:remote_port>|ssh [<user>@]<host> [-- <ssh args...>]|ssh-proxy --host <id>|ssh-config [--install] [--json]|theme <show|set|clear|guide>|mail <list|search <query>|read <email-id>|send --account <id> --to <addr> --subject <text> --body <text>|queue|cancel <id>|import-maho [--from <dir>]>|api <list|describe <command>>|ask \"<question>\" [--option <text>] [--no-wait] [--json]|ask --secret <name> [--reason <text>] [--raw]|why <sha> [--repo <path>] [--json]|worktree checkpoint <create [--label <text>]|list|restore <ref-or-id>|delete <ref-or-id>> [--path <dir>] [--json]|run --window <heavy|quiet> [--timeout <secs>] -- <cmd...>|rd-host|--daemon>";

pub fn main() -> std::process::ExitCode {
    crate::daemon::client::ensure_server_lifecycle_registered();
    if let Some(code) = dispatch::run_internal_mode(dispatch::Program::Cli) {
        std::process::exit(code);
    }
    let args: Vec<String> = std::env::args().collect();
    if args
        .get(1)
        .is_some_and(|arg| matches!(arg.as_str(), "--version" | "-V" | "version"))
    {
        println!("{}", crate::cli::cli_version_line());
        return std::process::ExitCode::SUCCESS;
    }
    // An explicit help request is a success, not a usage error: installers and wrappers probe
    // `--help` to check that the binary runs at all.
    if args
        .get(1)
        .is_some_and(|arg| matches!(arg.as_str(), "--help" | "-h" | "help"))
    {
        println!("{}\nUsage: {USAGE}", crate::cli::cli_version_line());
        return std::process::ExitCode::SUCCESS;
    }
    // `cloud` dispatches by name, before the host prefix: `cloud exec <name> -- ...` must not be
    // read as `<host=cloud> exec`. It is still a catalogued group, so `api describe cloud` and
    // the refusal of `ferryx <host> cloud` both know it.
    if args.get(1).map(String::as_str) == Some("cloud") {
        #[cfg(feature = "cloud-host")]
        {
            match crate::cloud_host::cli::parse_cloud_cli(&args) {
                Ok(command) => std::process::exit(crate::cloud_host::cli::run_cloud_cli(command)),
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(crate::cloud_host::cli::EXIT_USAGE);
                }
            }
        }
        #[cfg(not(feature = "cloud-host"))]
        {
            eprintln!("CLOUD_HOST_FEATURE_NOT_COMPILED: cloud requires the cloud-host feature");
            std::process::exit(2);
        }
    }
    // `vault` also dispatches by name and must run before the host prefix: `vault` is not a
    // group, so `vault mcp` / `vault exec` would otherwise read as `<host=vault> mcp|exec` and
    // print a TARGET_UNSUPPORTED refusal (or route to a paired host) instead of the vault verb.
    if args.get(1).map(String::as_str) == Some("vault") {
        return crate::vault::cli::run_vault_cli(&args);
    }
    // A core turn's tools, before the host prefix for the same reason: `core-tools mcp` would
    // otherwise read as `<host=core-tools> mcp`.
    if args.get(1).map(String::as_str) == Some("core-tools") {
        if let Some(code) = dispatch::run_shared_command(&args) {
            std::process::exit(code);
        }
    }
    // `ferryx-cli <host> <group> ...`: the paired host may lead, and a group that cannot
    // reach one is refused here instead of running against this machine under a host name.
    let args = match crate::cli::host_ref::apply_host_prefix(&args) {
        Ok(args) => args,
        Err(refusal) => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": false,
                    "code": refusal.code,
                    "message": refusal.message,
                })
            );
            std::process::exit(crate::cli::host_ref::EXIT_REFUSED);
        }
    };
    if let Some(code) = dispatch::run_shared_command(&args) {
        std::process::exit(code);
    }
    // Only the groups named in CLI_GROUPS dispatch here; everything else falls through to
    // the launch-mode handling below.
    let group = args
        .get(1)
        .map(String::as_str)
        .filter(|arg| CLI_GROUPS.contains(arg));
    if group == Some("api") {
        std::process::exit(run_api_cli(&args));
    }
    if group == Some("theme") {
        std::process::exit(crate::cli::theme::run_theme_cli(&args));
    }
    // Before the generic `supervisor` dispatch: `supervisor engine` has its own parser.
    if group == Some("supervisor") && args.get(2).is_some_and(|arg| arg == "engine") {
        #[cfg(feature = "hub")]
        std::process::exit(crate::cli::supervisor_engine::run_supervisor_engine_cli(
            &args,
        ));
        #[cfg(not(feature = "hub"))]
        {
            eprintln!("HUB_FEATURE_NOT_COMPILED: supervisor requires the hub feature");
            std::process::exit(2);
        }
    }
    if group == Some("agents") {
        std::process::exit(crate::agent_control::run_agents_cli(&args));
    }
    if group == Some("agent-accounts") {
        std::process::exit(crate::cli::accounts_quota::run_agent_accounts_cli(&args));
    }
    if group == Some("supervisor") {
        #[cfg(feature = "hub")]
        std::process::exit(crate::cli::supervisor_goal::run_supervisor_cli(&args));
        #[cfg(not(feature = "hub"))]
        {
            eprintln!("HUB_FEATURE_NOT_COMPILED: supervisor requires the hub feature");
            std::process::exit(2);
        }
    }
    if group == Some("mail") {
        #[cfg(feature = "mail")]
        std::process::exit(crate::cli::mail::run_mail_cli(&args));
        #[cfg(not(feature = "mail"))]
        {
            eprintln!("MAIL_FEATURE_NOT_COMPILED: mail requires the mail feature");
            std::process::exit(2);
        }
    }
    if group == Some("calendar") {
        std::process::exit(crate::cli::calendar::run_calendar_cli(&args));
    }
    if group == Some("secretary") {
        std::process::exit(crate::cli::calendar::run_secretary_cli(&args));
    }
    // `mcp status|register|unregister` registers BOTH `ferryx-browser` and `ferryx-vault`
    // through the shared registrar (works in headless builds without the `hub` feature).
    // Bare `ferryx-cli mcp [--bot <id>]` stays the supervisor's stdio MCP server, while
    // `ferryx mcp` is the app's own.
    if group == Some("mcp") {
        if let Some(code) = crate::cli::run_unified_mcp_admin_cli(&args) {
            std::process::exit(code);
        }
        std::process::exit(crate::hub_runtime::run_mcp(&args));
    }
    if group == Some("up") {
        std::process::exit(crate::cli::up_cli_main(&args));
    }
    if group == Some("service") {
        std::process::exit(crate::cli::service_cli_main(&args));
    }
    if group == Some("account") {
        let outcome = parse_account_cli(&args)
            .map_err(AccountCliError::usage)
            .and_then(run_account_cli);
        match outcome {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(error.exit_code);
            }
        }
    }
    if group == Some("exec") {
        std::process::exit(crate::cli::exec::run_exec_cli(&args));
    }
    if group == Some("ssh-proxy") {
        std::process::exit(crate::cli::ssh::run_ssh_proxy_cli(&args));
    }
    if group == Some("ssh") {
        std::process::exit(crate::cli::ssh::run_ssh_cli(&args));
    }
    if group == Some("ssh-config") {
        std::process::exit(crate::cli::ssh::run_ssh_config_cli(&args));
    }
    if group == Some("tunnel") {
        std::process::exit(crate::cli::tunnel::run_tunnel_cli(&args));
    }
    if group == Some("capabilities") {
        // `ferryx <host> capabilities` arrives with `--host <id>` right after the group.
        let mut caps_args = args.clone();
        let Some(host) = crate::cli::host_ref::take_host_flag(&mut caps_args) else {
            crate::cli::print_browser_cli_error(
                "CAPABILITIES_NEEDS_HOST",
                "name the host whose capabilities you want: `ferryx <host> capabilities`",
            );
            std::process::exit(crate::cli::host_ref::EXIT_REFUSED);
        };
        match crate::cli::run_capabilities_cli(&host) {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(refusal) => {
                let exit_code = crate::cli::host_ref::refusal_exit_code(refusal.code);
                crate::cli::print_browser_cli_error(refusal.code, refusal.message);
                std::process::exit(exit_code);
            }
        }
    }
    if group == Some("direct") {
        std::process::exit(crate::cli::direct::run_direct_cli(&args));
    }
    if group == Some("join") {
        let json = args.iter().any(|arg| arg == "--json");
        // Keep argv[0] and the group in place; only drop `--json` after them.
        let mut rest = args[..2.min(args.len())].to_vec();
        rest.extend(
            args[2.min(args.len())..]
                .iter()
                .filter(|arg| arg.as_str() != "--json")
                .cloned(),
        );
        let command = match parse_join_cli(rest) {
            Ok(command) => command,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(crate::cli::UP_EXIT_USAGE);
            }
        };
        match run_join_cli(command, json) {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{}", error.message);
                std::process::exit(error.exit_code);
            }
        }
    }
    if group == Some("session") {
        let (stripped, wait) = match crate::cli::extract_daemon_wait_args(&args) {
            Ok(parsed) => parsed,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(SESSION_EXIT_INVALID_OR_UNAVAILABLE);
            }
        };
        let command = match parse_session_cli(&stripped) {
            Ok(command) => command,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(SESSION_EXIT_INVALID_OR_UNAVAILABLE);
            }
        };
        match crate::cli::run_session_cli_with_wait(command, wait) {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{}", error.message);
                std::process::exit(error.exit_code);
            }
        }
    }
    if group == Some("file") {
        std::process::exit(crate::cli::file_cp::run_file_cli(&args));
    }
    if group == Some("notify") {
        std::process::exit(crate::cli::notify_diag::run_notify_cli(&args));
    }
    if let Some(code) = dispatch::run_launch_mode(&args) {
        std::process::exit(code);
    }
    eprintln!("Ferryx CLI is running in headless mode.\nUsage: {USAGE}");
    std::process::exit(1);
}
