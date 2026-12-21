// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub use ferryx_lib::cli::*;

fn main() {
    // Before any TLS: rustls cannot infer a provider from this build's feature set, and the
    // panic it raises on the first handshake killed the relay control socket on every retry.
    ferryx_lib::install_crypto_provider();
    #[cfg(unix)]
    if let Some(code) = ferryx_lib::ssh::transport_unix::run_supervisor_mode() {
        std::process::exit(code);
    }
    // Agent lifecycle hooks run this once per event, so it stays ahead of every other setup step
    // and never fails: the reporter always exits 0.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == ferryx_lib::cli::agent_hook::AGENT_HOOK_SUBCOMMAND)
    {
        std::process::exit(ferryx_lib::cli::agent_hook::run(
            std::env::args_os().skip(2),
        ));
    }
    // Internal, like `agent-hook`: the managed git hooks ask it for the commit owner on every
    // commit, so it runs before any other setup.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == ferryx_lib::cli::why::COMMIT_OWNER_SUBCOMMAND)
    {
        let args: Vec<String> = std::env::args().collect();
        std::process::exit(ferryx_lib::cli::why::run_commit_owner_cli(&args));
    }
    // Both launch modes need this before anything opens a file: launchd gives an app a soft
    // descriptor limit of 256, and a terminal daemon spends roughly three descriptors per live
    // session, so the inherited default is exhausted after a few dozen sessions and the next
    // spawn fails with EMFILE. Raising it here also propagates to the daemon the GUI spawns.
    let raised_limit = ferryx_lib::raise_file_descriptor_limit();
    if let Some(code) = ferryx_lib::ssh::password::run_askpass() {
        std::process::exit(code);
    }
    let args: Vec<String> = std::env::args().collect();
    // The pane commands answer exactly as `ferryx-cli` does: same parsers, same exit codes.
    match args.get(1).map(String::as_str) {
        Some("ask") => std::process::exit(ferryx_lib::cli::ask::run_ask_cli(&args)),
        Some(ferryx_lib::cli::why::WHY_SUBCOMMAND) => {
            std::process::exit(ferryx_lib::cli::why::run_why_cli(&args))
        }
        Some(ferryx_lib::cli::run_window::RUN_SUBCOMMAND) => {
            std::process::exit(ferryx_lib::cli::run_window::run_window_cli(&args))
        }
        Some(ferryx_lib::cli::MCP_SUBCOMMAND) => {
            std::process::exit(ferryx_lib::cli::run_mcp_cli(&args))
        }
        _ => {}
    }
    // The remote desktop host used to be its own binary, which meant its own
    // code signature and so its own Screen Recording grant on macOS. It runs
    // here instead, so exactly one signed image ever asks for capture.
    if args.get(1).is_some_and(|arg| arg == "rd-host") {
        #[cfg(feature = "remote-desktop")]
        {
            match ferryx_lib::rd_host::run(std::env::args_os().skip(2)) {
                Ok(()) => std::process::exit(0),
                Err(error) => {
                    eprintln!("ferryx rd-host: {error:#}");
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
    #[cfg(feature = "remote-desktop")]
    if args.get(1).is_some_and(|arg| arg == "rd-probe") {
        std::process::exit(ferryx_lib::ipc::remote_desktop::probe::run_cli(&args[2..]));
    }
    if args.get(1).is_some_and(|arg| arg == "qa-exact-pid-probe") {
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        if args.len() == 3 {
            if let Some(pid) = args[2]
                .parse::<u32>()
                .ok()
                .filter(|pid| *pid > 0 && *pid <= i32::MAX as u32)
            {
                std::process::exit(ferryx_lib::terminal::run_exact_pid_probe(pid));
            }
        }
        eprintln!("INVALID_QA_PID_PROBE: requires QA features and exactly one positive PID");
        std::process::exit(2);
    }
    // Task 3 (local-split-qa): private headless diagnostic-classifier
    // dispatch, BEFORE any GUI/daemon routing. Explicit argv only:
    // `ferryx diagnostic-classifier --headless`.
    // Invalid invocations MUST NOT fall through to GUI.
    if args
        .get(1)
        .is_some_and(|arg| arg == "diagnostic-classifier")
    {
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        {
            if args.len() == 3 && args.get(2).map(String::as_str) == Some("--headless") {
                std::process::exit(
                    ferryx_lib::ipc::qa_barrier::run_diagnostic_classifier_headless(),
                );
            } else {
                eprintln!(
                    "INVALID_QA_INVOCATION: expected exactly `ferryx diagnostic-classifier --headless`"
                );
                std::process::exit(2);
            }
        }
        #[cfg(not(all(feature = "local-split-qa", feature = "native-terminal")))]
        {
            eprintln!(
                "QA_FEATURE_NOT_COMPILED: diagnostic-classifier requires feature local-split-qa"
            );
            std::process::exit(2);
        }
    }
    // `ferryx daemon crash-report`: collects crash evidence only. It never starts, stops, or
    // signals a daemon, so it cannot disturb live PTY sessions. Dispatch is on the full
    // subcommand name, not the `daemon` group: an SSH helper re-execs this same executable with
    // `daemon --root <dir> --host-id <id>` and must keep reaching that handler.
    if args.get(1).is_some_and(|arg| arg == "daemon")
        && args.get(2).is_some_and(|arg| arg == "crash-report")
    {
        std::process::exit(ferryx_lib::cli::crash_report::run_daemon_cli(&args));
    }
    // `ferryx hub migrate|stop|start`, as documented in docs/hub-cutover.md. Without this the
    // GUI binary treats `hub` as a launch and opens a window instead of migrating.
    if args.get(1).is_some_and(|arg| arg == "hub") {
        std::process::exit(ferryx_lib::hub_runtime::run_hub_cli(&args));
    }
    if args.get(1).is_some_and(|arg| arg == "open") {
        let outcome = std::env::current_dir()
            .map_err(|e| format!("failed to determine current directory: {e}"))
            .and_then(|cwd| parse_open_cli(&args, &cwd))
            .and_then(run_open_cli);
        match outcome {
            Ok(()) => return,
            Err(error) => {
                print_browser_cli_error("OPEN_CLI_FAILED", error);
                std::process::exit(2);
            }
        }
    }
    if args.get(1).is_some_and(|arg| arg == "browser") {
        let outcome = if let Some(parsed) = ferryx_lib::cli::parse_browser_controllers_cli(&args) {
            parsed.and_then(ferryx_lib::cli::run_browser_controllers_cli)
        } else if let Some(parsed) = ferryx_lib::cli::parse_browser_adapter_cli(&args) {
            parsed.and_then(ferryx_lib::cli::run_browser_adapter_cli)
        } else {
            parse_browser_cli(&args).and_then(run_browser_cli)
        };
        match outcome {
            Ok(()) => return,
            Err(error) => {
                print_browser_cli_error("BROWSER_CLI_INVALID_OR_UNAVAILABLE", error);
                std::process::exit(2);
            }
        }
    }
    if args.get(1).is_some_and(|arg| arg == "pair") {
        match parse_pair_cli(&args).and_then(run_pair_cli) {
            Ok(PairCliOutcome::Done) => return,
            Ok(PairCliOutcome::AccountLoginRequired) => {
                eprintln!(
                    "ACCOUNT_LOGIN_REQUIRED: PIN issuance was retired. Sign in to the Ferryx account on the \
                     desktop, issue an enrollment code, and run `ferryx account enroll --code <code>` on \
                     the machine that should join."
                );
                std::process::exit(2);
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    if args.get(1).is_some_and(|arg| arg == "direct-trust") {
        match parse_direct_trust_cli(&args).and_then(run_direct_trust_cli) {
            Ok(()) => return,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    if args.get(1).is_some_and(|arg| arg == "remote") {
        match parse_remote_cli(&args).and_then(run_remote_cli) {
            Ok(()) => return,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    match parse_launch_mode(&args) {
        LaunchMode::Daemon => {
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
        }
        LaunchMode::Gui => {
            // The OS opens http(s) links with Ferryx once it is the default browser: a running
            // app takes the URL over the browser CLI endpoint (the app's single-instance
            // channel); otherwise this process starts the app with the URL queued for its UI.
            if let Some(url) = ferryx_lib::browser::default_browser::inbound_url_from_args(&args) {
                match forward_inbound_url(url.clone()) {
                    Ok(()) => return,
                    Err(error) => {
                        eprintln!("no running Ferryx took the link, starting one: {error}")
                    }
                }
                ferryx_lib::browser::default_browser::queue_inbound_url(url);
                let _ = raised_limit;
                ferryx_lib::run();
                return;
            }
            if is_demo_launch(&args) {
                let _ = raised_limit;
                ferryx_lib::run_with_options(ferryx_lib::GuiRunOptions { demo: true });
                return;
            }
            // The app binary only opens a window when launched bare. Anything else is a command
            // typed into a terminal: starting the whole app runtime there spawns SSH supervisors and
            // shells under that terminal and never returns it.
            if !is_bare_gui_launch(&args) {
                eprintln!(
                    "UNKNOWN_COMMAND: `{}` is not a Ferryx app command. Use `ferryx-cli` for \
                     command-line use (for example `ferryx-cli agents` or `ferryx-cli --version`).",
                    args[1..].join(" ")
                );
                std::process::exit(2);
            }
            let _ = raised_limit;
            ferryx_lib::run();
        }
        LaunchMode::DaemonSupervisor => std::process::exit(run_daemon_supervisor(&args)),
        LaunchMode::DaemonCrashSupervisor => {
            std::process::exit(ferryx_lib::cli::run_daemon_crash_supervisor(&args))
        }
    }
}
