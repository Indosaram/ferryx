//! The REPL's input loop: bounded line reading, the prompt or transcript echo, Ctrl-C, and the
//! release of a held lease when input ends.

use std::future::Future;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use super::command::{self, Command};
use super::{error, CallError, Session, Transport};

/// Longest accepted input line; a longer one is refused and the next line is still read.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Where commands come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Input {
    /// A person at a terminal: print the prompt before each line.
    Terminal,
    /// Piped commands: echo each line after the prompt, so the output reads as a transcript.
    Script,
}

/// One input line without its terminator, or the refusal for a line that is too long or not
/// UTF-8.
fn line_text(raw: &[u8]) -> Result<&str, CallError> {
    let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    if raw.len() > MAX_LINE_BYTES {
        return Err(error(
            "REPL_LINE_TOO_LONG",
            format!("input line exceeds {MAX_LINE_BYTES} bytes"),
        ));
    }
    std::str::from_utf8(raw)
        .map_err(|_| error("REPL_INPUT_INVALID", "input line is not UTF-8"))
}

fn refusal_line(refusal: &CallError) -> String {
    format!("error {}: {}\n", refusal.code, refusal.message)
}

impl<T: Transport> Session<'_, T> {
    /// Runs one parsed command; `interrupt` (Ctrl-C) cancels it while it waits on the app.
    async fn dispatch<I, F>(&mut self, command: Command, interrupt: &mut I) -> String
    where
        I: FnMut() -> F,
        F: Future<Output = ()>,
    {
        let outcome = tokio::select! {
            biased;
            outcome = self.run_command(command) => outcome,
            () = interrupt() => Err(error(
                "REPL_CANCELLED",
                "cancelled; the app may still finish the command, and the lease is unchanged",
            )),
        };
        match outcome {
            Ok(text) => format!("{text}\n"),
            Err(refusal) => refusal_line(&refusal),
        }
    }

    /// Reads commands until EOF or `quit`, then releases a held lease. `interrupt` resolves on
    /// Ctrl-C: it cancels the command in flight or, at the prompt, only says how to leave. A
    /// refused or malformed line never ends the session.
    pub(crate) async fn run<Rd, Wr, I, F>(
        &mut self,
        mut reader: Rd,
        mut writer: Wr,
        mut interrupt: I,
    ) -> std::io::Result<()>
    where
        Rd: AsyncBufRead + Unpin,
        Wr: AsyncWrite + Unpin,
        I: FnMut() -> F,
        F: Future<Output = ()>,
    {
        // Persistent across an interrupted read: `read_until` appends partial bytes here.
        let mut buffer = Vec::new();
        loop {
            if self.input == Input::Terminal {
                writer.write_all(self.prompt().as_bytes()).await?;
                writer.flush().await?;
            }
            let read = tokio::select! {
                biased;
                read = reader.read_until(b'\n', &mut buffer) => Some(read?),
                () = interrupt() => None,
            };
            let text = match read {
                None => "\n(interrupted; type `quit` or press Ctrl-D to leave)\n".to_string(),
                Some(0) if buffer.is_empty() => break,
                Some(_) => {
                    let raw = std::mem::take(&mut buffer);
                    match line_text(&raw) {
                        Err(refusal) => refusal_line(&refusal),
                        Ok(line) => {
                            if self.input == Input::Script {
                                let echo = format!("{}{line}\n", self.prompt());
                                writer.write_all(echo.as_bytes()).await?;
                            }
                            match command::parse(line) {
                                Ok(None) => continue,
                                Ok(Some(Command::Quit)) => break,
                                Ok(Some(command)) => self.dispatch(command, &mut interrupt).await,
                                Err(usage) => format!("error REPL_COMMAND_INVALID: {usage}\n"),
                            }
                        }
                    }
                }
            };
            writer.write_all(text.as_bytes()).await?;
            writer.flush().await?;
        }
        if self.holds_lease() {
            let text = self.dispatch(Command::Quit, &mut interrupt).await;
            writer.write_all(text.as_bytes()).await?;
        }
        writer.flush().await
    }
}
