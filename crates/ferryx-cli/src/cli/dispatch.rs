//! Command dispatch shared by the two executables, `ferryx` (`main.rs`) and `ferryx-cli`
//! (`bin/cli.rs`). A command both offer is handled here only; each entry point keeps what it
//! alone offers. `mcp` stays in the entry points because the name means a different server in
//! each.
//!
//! Every function returns the exit code for the caller to exit with, or `None` when the
//! arguments are not its own.

use super::{
    host_ref, parse_browser_adapter_cli_with_host, parse_browser_cli,
    parse_browser_controllers_cli, parse_browser_driver_cli, parse_browser_exec_cli,
    parse_browser_history_cli, parse_browser_login_cli, parse_browser_memory_cli,
    parse_browser_session_cli, parse_browser_skills_cli, parse_browser_sync_cli,
    parse_direct_trust_cli, parse_handover_from, parse_launch_mode, parse_open_cli, parse_pair_cli,
    parse_remote_cli, print_browser_cli_error, run_browser_adapter_cli_with_host, run_browser_cli,
    run_browser_cli_headless_local, run_browser_cli_on_host, run_browser_controllers_cli,
    run_browser_driver_on_host, run_browser_exec_cli_with_exit, run_browser_history_cli,
    run_browser_login_cli, run_browser_memory_cli, run_browser_session_cli_with_exit,
    run_browser_skills_cli, run_browser_sync_cli, run_daemon_crash_supervisor, run_daemon_headless,
    run_daemon_supervisor, run_direct_trust_cli, run_open_cli, run_pair_list_cli,
    run_rd_bridge_cli, LaunchMode,
};

/// Which executable is running. Used only where a message names the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    App,
    Cli,
}

/// Process setup and the modes other programs invoke. Call it before anything else in `main`.
pub fn run_internal_mode(program: Program) -> Option<i32> {
    // Before any TLS: rustls cannot infer a provider from this build's feature set, and the
    // panic it raises on the first handshake killed the relay control socket on every retry.
    crate::install_crypto_provider();
    #[cfg(feature = "hub")]
    ferryx_hub::install();
    #[cfg(unix)]
    if let Some(code) = crate::ssh::transport_unix::run_supervisor_mode() {
        return Some(code);
    }
    // Compared as OS strings: a hook argument that is not UTF-8 must not panic here.
    let mode = std::env::args_os().nth(1);
    let is_mode = |name: &str| mode.as_deref().is_some_and(|arg| arg == name);
    // Agent lifecycle hooks run this once per event, so it stays ahead of every other setup step
    // and never fails: the reporter always exits 0.
    if is_mode(super::agent_hook::AGENT_HOOK_SUBCOMMAND) {
        return Some(super::agent_hook::run(std::env::args_os().skip(2)));
    }
    // The hub's command shims stand in for `git`, `rm` and others in an agent's shell. Before
    // any setup, so the real program inherits this process as it was started.
    #[cfg(all(unix, feature = "hub"))]
    if is_mode(ferryx_hub::supervisor::command_guard::GUARD_SUBCOMMAND) {
        return Some(ferryx_hub::supervisor::command_guard::run(
            std::env::args_os().skip(2),
        ));
    }
    // On Windows a shim is a copy of this executable under the guarded program's name.
    #[cfg(all(windows, feature = "hub"))]
    if let Some(code) = ferryx_hub::supervisor::command_guard::windows::wrapper_exit_code() {
        return Some(code);
    }
    // Internal, like `agent-hook`: the managed git hooks ask it for the commit owner on every
    // commit, so it runs before any other setup.
    if is_mode(super::why::COMMIT_OWNER_SUBCOMMAND) {
        let args: Vec<String> = std::env::args().collect();
        return Some(super::why::run_commit_owner_cli(&args));
    }
    // Before anything opens many files: launchd gives a process a soft descriptor limit of 256,
    // and a terminal daemon spends roughly three descriptors per live session, so the inherited
    // default is exhausted after a few dozen sessions and the next spawn fails with EMFILE.
    // Raising it here also propagates to the daemon the GUI spawns.
    crate::raise_file_descriptor_limit();
    if let Some(code) = crate::ssh::password::run_askpass() {
        return Some(code);
    }
    // The remote desktop host used to be its own binary, which meant its own code signature and
    // so its own Screen Recording grant on macOS. It runs here instead, so exactly one signed
    // image ever asks for capture.
    if is_mode("rd-host") {
        return Some(run_rd_host(program));
    }
    if is_mode("rd-bridge") {
        return Some(run_rd_bridge_cli());
    }
    None
}

#[cfg(feature = "remote-desktop")]
fn run_rd_host(program: Program) -> i32 {
    let name = match program {
        Program::App => "ferryx",
        Program::Cli => "ferryx-cli",
    };
    match crate::rd_host::run(std::env::args_os().skip(2)) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{name} rd-host: {error:#}");
            1
        }
    }
}

#[cfg(not(feature = "remote-desktop"))]
fn run_rd_host(_program: Program) -> i32 {
    eprintln!("RD_HOST_FEATURE_NOT_COMPILED: rd-host requires the remote-desktop feature");
    2
}

/// The commands both executables offer, with the same parsers, output and exit codes.
pub fn run_shared_command(args: &[String]) -> Option<i32> {
    let code = match args.get(1)?.as_str() {
        "ask" => super::ask::run_ask_cli(args),
        super::why::WHY_SUBCOMMAND => super::why::run_why_cli(args),
        "worktree" => super::worktree::run_worktree_cli(args),
        super::run_window::RUN_SUBCOMMAND => super::run_window::run_window_cli(args),
        "hub" => crate::hub_runtime::run_hub_cli(args),
        #[cfg(feature = "hub")]
        ferryx_hub::supervisor::core_tools::SUBCOMMAND => {
            super::core_tools::run_core_tools_cli(args)
        }
        #[cfg(not(feature = "hub"))]
        "core-tools" => {
            eprintln!(
                "{}: core-tools requires the hub feature",
                crate::hub_runtime::HUB_FEATURE_NOT_COMPILED
            );
            2
        }
        "open" => run_open(args),
        "browser" => run_browser(args),
        "rd" => super::rd::run_rd_cli(args),
        "pair" => run_pair(args),
        "direct-trust" => {
            exit_code_or_one(parse_direct_trust_cli(args).and_then(run_direct_trust_cli))
        }
        "remote" => exit_code_or_one(
            crate::cli::extract_daemon_wait_args(args)
                .and_then(|(stripped, wait)| {
                    parse_remote_cli(stripped).map(|command| (command, wait))
                })
                .and_then(|(command, wait)| crate::cli::run_remote_cli_with_wait(command, wait)),
        ),
        // Collects crash evidence only: it never starts, stops or signals a daemon, so it cannot
        // disturb live PTY sessions.
        "daemon" if args.get(2).is_some_and(|arg| arg == "crash-report") => {
            super::crash_report::run_daemon_cli(args)
        }
        _ => return None,
    };
    Some(code)
}

fn exit_code_or_one<E: std::fmt::Display>(outcome: Result<(), E>) -> i32 {
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn run_open(args: &[String]) -> i32 {
    let outcome = std::env::current_dir()
        .map_err(|e| format!("failed to determine current directory: {e}"))
        .and_then(|cwd| parse_open_cli(args, &cwd))
        .and_then(run_open_cli);
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            print_browser_cli_error("OPEN_CLI_FAILED", error);
            2
        }
    }
}

fn run_pair(args: &[String]) -> i32 {
    match parse_pair_cli(args).and_then(|()| run_pair_list_cli()) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn run_browser(args: &[String]) -> i32 {
    // `browser pipe|repl|mcp [--host <id>]` and `<host> browser pipe|repl|mcp` (already rewritten
    // to `browser --host <id> pipe|repl|mcp`) both route through the stdio adapter with host.
    if let Some(parsed) = parse_browser_adapter_cli_with_host(args) {
        return match parsed.and_then(run_browser_adapter_cli_with_host) {
            Ok(()) => 0,
            Err(error) => {
                print_browser_cli_error("BROWSER_CLI_INVALID_OR_UNAVAILABLE", error);
                2
            }
        };
    }
    // `browser exec` and `browser session` handle `--host <id>` directly (both leading and trailing).
    if parse_browser_exec_cli(args).is_some() {
        return run_browser_exec_cli_with_exit(args);
    }
    if parse_browser_session_cli(args).is_some() {
        return run_browser_session_cli_with_exit(args);
    }
    // `ferryx-cli <host> browser ...` arrives here with `--host <id>` right after `browser`.
    // A browser command on a host goes through the daemon, not the local browser socket.
    let mut browser_args = args.to_vec();
    if let Some(host) = host_ref::take_host_flag(&mut browser_args) {
        let invalid = |message| host_ref::HostRefusal {
            code: "BROWSER_CLI_INVALID",
            message,
        };
        if let Some(sub) = browser_args.get(2).map(String::as_str) {
            if is_local_only_browser_subcommand(sub) {
                return refusal_exit(Err(invalid(format!(
                    "`browser {sub}` runs locally and does not accept --host"
                ))));
            }
        }
        return refusal_exit(match parse_browser_driver_cli(&browser_args) {
            Some(parsed) => parsed
                .map_err(invalid)
                .and_then(|driver| run_browser_driver_on_host(&host, driver)),
            None => parse_browser_cli(&browser_args)
                .map_err(invalid)
                .and_then(|command| run_browser_cli_on_host(&host, command)),
        });
    }
    let outcome = if let Some(parsed) = parse_browser_login_cli(args) {
        parsed.and_then(run_browser_login_cli)
    } else if let Some(parsed) = parse_browser_sync_cli(args) {
        parsed.and_then(run_browser_sync_cli)
    } else if let Some(parsed) = parse_browser_skills_cli(args) {
        parsed.and_then(run_browser_skills_cli)
    } else if let Some(parsed) = parse_browser_history_cli(args) {
        parsed.and_then(run_browser_history_cli)
    } else if let Some(parsed) = parse_browser_memory_cli(args) {
        parsed.and_then(run_browser_memory_cli)
    } else if let Some(parsed) = parse_browser_controllers_cli(args) {
        parsed.and_then(run_browser_controllers_cli)
    } else {
        match parse_browser_cli(args) {
            // A daemon-owned headless tab is served by the daemon's local browser agent endpoint
            // (`browser.sock.daemon`) with full verb support and controller pairing, falling back
            // to legacy `DaemonRequest::Browser` only against an older daemon.
            Ok(command) if super::is_headless_browser_command(&command) => {
                return refusal_exit(run_browser_cli_headless_local(command));
            }
            parsed => parsed.and_then(run_browser_cli),
        }
    };
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            print_browser_cli_error("BROWSER_CLI_INVALID_OR_UNAVAILABLE", error);
            2
        }
    }
}

fn is_local_only_browser_subcommand(sub: &str) -> bool {
    matches!(
        sub,
        "skills" | "history" | "memory" | "login" | "sync" | "controllers"
    )
}

fn refusal_exit(outcome: Result<(), host_ref::HostRefusal>) -> i32 {
    match outcome {
        Ok(()) => 0,
        Err(refusal) => {
            print_browser_cli_error(refusal.code, refusal.message);
            host_ref::EXIT_REFUSED
        }
    }
}

/// The daemon and its supervisors. `None` means [`LaunchMode::Gui`]: the app opens its window
/// and the CLI prints its usage.
pub fn run_launch_mode(args: &[String]) -> Option<i32> {
    match parse_launch_mode(args) {
        LaunchMode::Gui => None,
        LaunchMode::Daemon => {
            if let Some(code) = crate::daemon::pid1_init::run_if_pid1() {
                return Some(code);
            }
            let outcome = parse_handover_from(args)
                .and_then(|from| run_daemon_headless(from).map_err(|e| e.to_string()));
            Some(match outcome {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("Ferryx daemon error: {error}");
                    1
                }
            })
        }
        LaunchMode::DaemonSupervisor => Some(run_daemon_supervisor(args)),
        LaunchMode::DaemonCrashSupervisor => Some(run_daemon_crash_supervisor(args)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_only_browser_subcommands_are_rejected_with_host_without_leaking_route_sentinels() {
        for sub in ["skills", "history", "memory", "login", "sync", "controllers"] {
            assert!(
                is_local_only_browser_subcommand(sub),
                "`{sub}` must be treated as local-only"
            );
        }
        for remote_ok in ["list", "open", "navigate", "snapshot", "exec", "session"] {
            assert!(
                !is_local_only_browser_subcommand(remote_ok),
                "`{remote_ok}` must remain allowed with --host"
            );
        }
    }
}
