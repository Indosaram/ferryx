//! The stdio entry point of `ferryx browser repl`: builds the session from the real stdin and
//! stdout and a Ctrl-C interrupt, then runs the input loop to EOF.

use super::input::Input;
use crate::browser::agent::pipe::{SocketTransport, Transport};
use super::Session;

/// `ferryx browser repl`: reads commands from stdin as the selected paired controller
/// (`--controller`/`FERRYX_BROWSER_CONTROLLER`, else the default selection).
pub async fn run_stdio(controller: Option<String>) -> Result<(), String> {
    use std::io::IsTerminal;
    let input = if std::io::stdin().is_terminal() {
        Input::Terminal
    } else {
        Input::Script
    };
    let transport = SocketTransport::new(controller);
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
