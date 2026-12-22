use ferryx_lib::cli::{
    api_catalog::{run_api_cli, CLI_GROUPS},
    join_link::{parse_join_cli, run_join_cli},
    parse_account_cli, parse_browser_cli, parse_direct_trust_cli, parse_handover_from,
    parse_launch_mode, parse_open_cli, parse_pair_cli, parse_remote_cli, parse_session_cli,
    print_browser_cli_error, run_account_cli, run_browser_cli, run_daemon_headless,
    run_daemon_supervisor, run_direct_trust_cli, run_open_cli, run_pair_cli, run_remote_cli,
    run_session_cli, AccountCliError, LaunchMode, SESSION_EXIT_INVALID_OR_UNAVAILABLE,
};

const USAGE: &str = "ferryx-cli <up [--key-stdin|--key-env] [--email <hint>] [--origin <url>] [--name <name>] [--no-service] [--json]|service <install|status|restart|uninstall> [--json]|daemon crash-report [--ips <path>] [--dsym <dir>] [--out <dir>] [--json]|agents|supervisor goal <set|show|mode|approve|discard|accept-revision|reject-revision>|supervisor setup --owner <p> --project <name> --repo-identity <id> --host <id> --git-common-dir <dir>|supervisor bots <list|create <name>|rename <id> <name>|host <id>|unhost|move <id> --to <machine>|delete <id>|sync-group <id>|none>|mcp [--bot <id>]|hub migrate --from-omo <db>|account <enroll|login>|cloud <create|list|stop|resume|delete|socket|exec|reconcile>|vault <mcp|list|add|edit|rm|reveal|request|exec|http|leases|revoke|policy|audit|import|devices|status|whoami>|pair|remote|session <list|send --id <sessionId> <text>> [--json]|direct-trust|direct <status [--json]|probe --machine <id> --route <relay|direct> [--samples <n>]|nat [--json]>|browser|file cp <src> <dst> [--json]|exec --host <id> -- <cmd...>|tunnel --host <id> -L <local:remote_host:remote_port>|ssh [<user>@]<host> [-- <ssh args...>]|ssh-proxy --host <id>|ssh-config [--install] [--json]|theme <show|set|clear|guide>|mail <list|search <query>|read <email-id>|send --account <id> --to <addr> --subject <text> --body <text>|queue|cancel <id>|import-maho [--from <dir>]>|api <list|describe <command>>|ask \"<question>\" [--option <text>] [--no-wait] [--json]|ask --secret <name> [--reason <text>] [--raw]|why <sha> [--repo <path>] [--json]|run --window <heavy|quiet> [--timeout <secs>] -- <cmd...>|rd-host|--daemon>";

fn main() -> std::process::ExitCode {
    // The daemon, the hub runtime and every relay command run from this binary; install the
    // rustls provider before any of them opens a TLS connection.
    ferryx_lib::install_crypto_provider();
    #[cfg(unix)]
    if let Some(code) = ferryx_lib::ssh::transport_unix::run_supervisor_mode() {
        std::process::exit(code);
    }
    if let Some(code) = ferryx_lib::ssh::password::run_askpass() {
        std::process::exit(code);
    }
    let args: Vec<String> = std::env::args().collect();
    if args
        .get(1)
        .is_some_and(|arg| matches!(arg.as_str(), "--version" | "-V" | "version"))
    {
        println!("{}", ferryx_lib::cli::cli_version_line());
        return std::process::ExitCode::SUCCESS;
    }
    // An explicit help request is a success, not a usage error: installers and wrappers probe
    // `--help` to check that the binary runs at all.
    if args
        .get(1)
        .is_some_and(|arg| matches!(arg.as_str(), "--help" | "-h" | "help"))
    {
        println!("{}\nUsage: {USAGE}", ferryx_lib::cli::cli_version_line());
        return std::process::ExitCode::SUCCESS;
    }
    if args.get(1).is_some_and(|arg| arg == "rd-host") {
        #[cfg(feature = "remote-desktop")]
        {
            match ferryx_lib::rd_host::run(std::env::args_os().skip(2)) {
                Ok(()) => std::process::exit(0),
                Err(error) => {
                    eprintln!("ferryx-cli rd-host: {error:#}");
                    std::process::exit(1);
                }
            }
        }
        #[cfg(not(feature = "remote-desktop"))]
        {
            eprintln!("RD_HOST_FEATURE_NOT_COMPILED: rd-host requires the remote-desktop feature");
            std::process::exit(2);
        }
    }
    if args.get(1).is_some_and(|arg| arg == "rd-bridge") {
        std::process::exit(ferryx_lib::cli::run_rd_bridge_cli());
    }
    // Internal, like `agent-hook`: the managed git hooks call it and it is never a CLI group.
    if args
        .get(1)
        .is_some_and(|arg| arg == ferryx_lib::cli::why::COMMIT_OWNER_SUBCOMMAND)
    {
        std::process::exit(ferryx_lib::cli::why::run_commit_owner_cli(&args));
    }
    // `cloud` dispatches by name, before the host prefix: `cloud exec <name> -- ...` must not be
    // read as `<host=cloud> exec`. It is still a catalogued group, so `api describe cloud` and
    // the refusal of `ferryx <host> cloud` both know it.
    if args.get(1).map(String::as_str) == Some("cloud") {
        match ferryx_lib::cloud_host::cli::parse_cloud_cli(&args) {
            Ok(command) => std::process::exit(ferryx_lib::cloud_host::cli::run_cloud_cli(command)),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(ferryx_lib::cloud_host::cli::EXIT_USAGE);
            }
        }
    }
    // `vault` also dispatches by name and must run before the host prefix: `vault` is not a
    // group, so `vault mcp` / `vault exec` would otherwise read as `<host=vault> mcp|exec` and
    // print a TARGET_UNSUPPORTED refusal (or route to a paired host) instead of the vault verb.
    if args.get(1).map(String::as_str) == Some("vault") {
        return ferryx_lib::vault::cli::run_vault_cli(&args);
    }
    // `ferryx-cli <host> <group> ...`: the paired host may lead, and a group that cannot
    // reach one is refused here instead of running against this machine under a host name.
    let args = match ferryx_lib::cli::host_ref::apply_host_prefix(&args) {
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
            std::process::exit(ferryx_lib::cli::host_ref::EXIT_REFUSED);
        }
    };
    // Only the groups named in CLI_GROUPS dispatch here; everything else falls through to
    // the launch-mode handling below.
    let group = args
        .get(1)
        .map(String::as_str)
        .filter(|arg| CLI_GROUPS.contains(arg));
    if group == Some("api") {
        std::process::exit(run_api_cli(&args));
    }
    if group == Some("ask") {
        std::process::exit(ferryx_lib::cli::ask::run_ask_cli(&args));
    }
    if group == Some(ferryx_lib::cli::why::WHY_SUBCOMMAND) {
        std::process::exit(ferryx_lib::cli::why::run_why_cli(&args));
    }
    if group == Some(ferryx_lib::cli::run_window::RUN_SUBCOMMAND) {
        std::process::exit(ferryx_lib::cli::run_window::run_window_cli(&args));
    }
    if group == Some("theme") {
        std::process::exit(ferryx_lib::cli::theme::run_theme_cli(&args));
    }
    // Before the generic `supervisor` dispatch: `supervisor engine` has its own parser.
    if group == Some("supervisor") && args.get(2).is_some_and(|arg| arg == "engine") {
        std::process::exit(ferryx_lib::cli::supervisor_engine::run_supervisor_engine_cli(&args));
    }
    if group == Some("agents") {
        std::process::exit(ferryx_lib::agent_control::run_agents_cli(&args));
    }
    if group == Some("supervisor") {
        std::process::exit(ferryx_lib::cli::supervisor_goal::run_supervisor_cli(&args));
    }
    if group == Some("mail") {
        std::process::exit(ferryx_lib::cli::mail::run_mail_cli(&args));
    }
    if group == Some("calendar") {
        std::process::exit(ferryx_lib::cli::calendar::run_calendar_cli(&args));
    }
    if group == Some("secretary") {
        std::process::exit(ferryx_lib::cli::calendar::run_secretary_cli(&args));
    }
    if group == Some("hub") {
        std::process::exit(ferryx_lib::hub_runtime::run_hub_cli(&args));
    }
    if group == Some("mcp") {
        std::process::exit(ferryx_lib::hub_runtime::run_mcp(&args));
    }
    if group == Some("open") {
        let outcome = std::env::current_dir()
            .map_err(|e| format!("failed to determine current directory: {e}"))
            .and_then(|cwd| parse_open_cli(&args, &cwd))
            .and_then(run_open_cli);
        match outcome {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => {
                print_browser_cli_error("OPEN_CLI_FAILED", error);
                std::process::exit(2);
            }
        }
    }
    if group == Some("up") {
        std::process::exit(ferryx_lib::cli::up_cli_main(&args));
    }
    if group == Some("service") {
        std::process::exit(ferryx_lib::cli::service_cli_main(&args));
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
        std::process::exit(ferryx_lib::cli::exec::run_exec_cli(&args));
    }
    if group == Some("ssh-proxy") {
        std::process::exit(ferryx_lib::cli::ssh::run_ssh_proxy_cli(&args));
    }
    if group == Some("ssh") {
        std::process::exit(ferryx_lib::cli::ssh::run_ssh_cli(&args));
    }
    if group == Some("ssh-config") {
        std::process::exit(ferryx_lib::cli::ssh::run_ssh_config_cli(&args));
    }
    if group == Some("tunnel") {
        std::process::exit(ferryx_lib::cli::tunnel::run_tunnel_cli(&args));
    }
    if group == Some("capabilities") {
        // `ferryx <host> capabilities` arrives with `--host <id>` right after the group.
        let mut caps_args = args.clone();
        let Some(host) = ferryx_lib::cli::host_ref::take_host_flag(&mut caps_args) else {
            ferryx_lib::cli::print_browser_cli_error(
                "CAPABILITIES_NEEDS_HOST",
                "name the host whose capabilities you want: `ferryx <host> capabilities`",
            );
            std::process::exit(ferryx_lib::cli::host_ref::EXIT_REFUSED);
        };
        match ferryx_lib::cli::run_capabilities_cli(&host) {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(refusal) => {
                let exit_code = ferryx_lib::cli::host_ref::refusal_exit_code(refusal.code);
                ferryx_lib::cli::print_browser_cli_error(refusal.code, refusal.message);
                std::process::exit(exit_code);
            }
        }
    }
    if group == Some("browser") {
        // `ferryx <host> browser ...` arrives here with `--host <id>` right after `browser`.
        // A browser command on a host goes through the daemon, not the local browser socket.
        let mut browser_args = args.clone();
        if let Some(host) = ferryx_lib::cli::host_ref::take_host_flag(&mut browser_args) {
            let outcome = match ferryx_lib::cli::parse_browser_driver_cli(&browser_args) {
                Some(parsed) => parsed
                    .map_err(|message| ferryx_lib::cli::host_ref::HostRefusal {
                        code: "BROWSER_CLI_INVALID",
                        message,
                    })
                    .and_then(|driver| ferryx_lib::cli::run_browser_driver_on_host(&host, driver)),
                None => parse_browser_cli(&browser_args)
                    .map_err(|message| ferryx_lib::cli::host_ref::HostRefusal {
                        code: "BROWSER_CLI_INVALID",
                        message,
                    })
                    .and_then(|command| ferryx_lib::cli::run_browser_cli_on_host(&host, command)),
            };
            match outcome {
                Ok(()) => return std::process::ExitCode::SUCCESS,
                Err(refusal) => {
                    ferryx_lib::cli::print_browser_cli_error(refusal.code, refusal.message);
                    std::process::exit(ferryx_lib::cli::host_ref::EXIT_REFUSED);
                }
            }
        }
        let outcome = if let Some(parsed) = ferryx_lib::cli::parse_browser_controllers_cli(&args) {
            parsed.and_then(ferryx_lib::cli::run_browser_controllers_cli)
        } else if let Some(parsed) = ferryx_lib::cli::parse_browser_adapter_cli(&args) {
            parsed.and_then(ferryx_lib::cli::run_browser_adapter_cli)
        } else {
            match parse_browser_cli(&args) {
                // A daemon-owned headless tab is served by the daemon, not the desktop app's
                // browser socket, so it answers while no desktop app runs.
                Ok(command) if ferryx_lib::cli::is_headless_browser_command(&command) => {
                    match ferryx_lib::cli::run_browser_cli_on_daemon(command) {
                        Ok(()) => return std::process::ExitCode::SUCCESS,
                        Err(refusal) => {
                            ferryx_lib::cli::print_browser_cli_error(refusal.code, refusal.message);
                            std::process::exit(ferryx_lib::cli::host_ref::EXIT_REFUSED);
                        }
                    }
                }
                parsed => parsed.and_then(run_browser_cli),
            }
        };
        match outcome {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => {
                print_browser_cli_error("BROWSER_CLI_INVALID_OR_UNAVAILABLE", error);
                std::process::exit(2);
            }
        }
    }
    if group == Some("pair") {
        match parse_pair_cli(&args).and_then(run_pair_cli) {
            Ok(ferryx_lib::cli::PairCliOutcome::Done) => return std::process::ExitCode::SUCCESS,
            Ok(ferryx_lib::cli::PairCliOutcome::AccountLoginRequired) => {
                eprintln!(
                    "ACCOUNT_LOGIN_REQUIRED: PIN issuance was retired. Sign in to the Ferryx account on the \
                     desktop, issue an enrollment code, and run `ferryx-cli account enroll --code <code>` \
                     on this machine. The enrollment code expires 10 minutes after issue."
                );
                std::process::exit(2);
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    if group == Some("direct-trust") {
        match parse_direct_trust_cli(&args).and_then(run_direct_trust_cli) {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    if group == Some("direct") {
        std::process::exit(ferryx_lib::cli::direct::run_direct_cli(&args));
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
                std::process::exit(ferryx_lib::cli::UP_EXIT_USAGE);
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
    if group == Some("remote") {
        match parse_remote_cli(&args).and_then(run_remote_cli) {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    if group == Some("session") {
        let command = match parse_session_cli(&args) {
            Ok(command) => command,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(SESSION_EXIT_INVALID_OR_UNAVAILABLE);
            }
        };
        match run_session_cli(command) {
            Ok(()) => return std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{}", error.message);
                std::process::exit(error.exit_code);
            }
        }
    }
    if group == Some("file") {
        std::process::exit(ferryx_lib::cli::file_cp::run_file_cli(&args));
    }
    // `ferryx daemon crash-report`: collects crash evidence only. It never starts, stops, or
    // signals a daemon, so it cannot disturb live PTY sessions.
    if group == Some("daemon") && args.get(2).is_some_and(|arg| arg == "crash-report") {
        std::process::exit(ferryx_lib::cli::crash_report::run_daemon_cli(&args));
    }
    match parse_launch_mode(&args) {
        LaunchMode::Daemon => {
            if let Some(code) = ferryx_lib::daemon::pid1_init::run_if_pid1() {
                std::process::exit(code);
            }
            let handover_from = match parse_handover_from(&args) {
                Ok(value) => value,
                Err(e) => {
                    eprintln!("Ferryx daemon error: {e}");
                    std::process::exit(1);
                }
            };
            if let Err(e) = run_daemon_headless(handover_from) {
                eprintln!("Ferryx daemon error: {e}");
                std::process::exit(1);
            }
            std::process::ExitCode::SUCCESS
        }
        LaunchMode::Gui => {
            eprintln!("Ferryx CLI is running in headless mode.\nUsage: {USAGE}");
            std::process::exit(1);
        }
        LaunchMode::DaemonSupervisor => std::process::exit(run_daemon_supervisor(&args)),
        LaunchMode::DaemonCrashSupervisor => {
            std::process::exit(ferryx_lib::cli::run_daemon_crash_supervisor(&args))
        }
    }
}
