//! The stdio entry point of `ferryx browser repl`: builds the session from the real stdin and
//! stdout and a Ctrl-C interrupt, then runs the input loop to EOF.

use super::input::Input;
use super::Session;
use crate::browser::agent::pipe::SocketTransport;

/// `ferryx browser repl`: reads commands from stdin as the selected paired controller
/// (`--controller`/`FERRYX_BROWSER_CONTROLLER`, else the default selection).
pub async fn run_stdio(controller: Option<String>) -> Result<(), String> {
    run_stdio_with_host(controller, None).await
}

/// `ferryx browser repl --host <id>`: runs the REPL against a paired host when `host` is set.
pub async fn run_stdio_with_host(
    controller: Option<String>,
    host: Option<String>,
) -> Result<(), String> {
    use std::io::IsTerminal;
    let input = if std::io::stdin().is_terminal() {
        Input::Terminal
    } else {
        Input::Script
    };
    let transport = SocketTransport::with_host(controller, host);
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    Session::new(&transport, input)
        .run(stdin, tokio::io::stdout(), || async {
            // Without a SIGINT handler nothing can interrupt, rather than everything.
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        })
        .await
        .map_err(|error| format!("browser repl I/O failed: {error}"))
}
