// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub use ferryx_lib::cli::*;

fn main() {
    if let Some(code) = dispatch::run_internal_mode(dispatch::Program::App) {
        std::process::exit(code);
    }
    let args: Vec<String> = std::env::args().collect();
    // Not in the shared dispatcher: here `mcp` is the app's own MCP server, while `ferryx-cli mcp`
    // is the supervisor's.
    if args.get(1).is_some_and(|arg| arg == MCP_SUBCOMMAND) {
        std::process::exit(run_mcp_cli(&args));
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
    if let Some(code) =
        dispatch::run_shared_command(&args).or_else(|| dispatch::run_launch_mode(&args))
    {
        std::process::exit(code);
    }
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
        ferryx_lib::run();
        return;
    }
    if is_demo_launch(&args) {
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
    ferryx_lib::run();
}
