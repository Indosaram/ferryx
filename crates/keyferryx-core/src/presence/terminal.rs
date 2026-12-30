//! Answers a broker's polkit prompt in the owner's terminal, for a machine without a desktop.

use std::fs::File;
use std::io::Read as _;
use std::process::{Child, Command, Stdio};

use nix::sys::termios::{tcgetattr, tcsetattr, SetArg, Termios};

/// A `pkttyagent` that asks for the login password in this terminal while the broker waits for
/// presence. polkit checks the password; neither the caller nor the broker sees it.
///
/// In a desktop session the desktop's own polkit agent keeps precedence. Dropping this ends the agent.
#[derive(Debug)]
pub struct TerminalPrompt {
    agent: Child,
    terminal: File,
    modes: Option<Termios>,
}

impl TerminalPrompt {
    /// Serves prompts raised for the broker process `pid`. Returns `None` when there is no terminal
    /// or no `pkttyagent`; the broker then reports presence as unavailable.
    ///
    /// Blocks until the agent is registered, so the owner request must follow this call.
    #[must_use]
    pub fn for_broker(pid: u32) -> Option<Self> {
        // pkttyagent talks to /dev/tty, so stdin may carry a secret and stdout can report the
        // registration.
        let terminal = File::options().read(true).write(true).open("/dev/tty");
        let terminal = terminal.ok()?;
        let modes = tcgetattr(&terminal).ok();
        let mut command = Command::new("pkttyagent");
        command.args(["--process", &pid.to_string(), "--notify-fd", "1"]);
        // polkit ignores a fallback agent for a broker outside any login session, as on a server.
        let desktop = ["WAYLAND_DISPLAY", "DISPLAY"];
        if desktop.iter().any(|name| std::env::var_os(name).is_some()) {
            command.arg("--fallback");
        }
        let mut agent = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        // The agent closes the descriptor once it is registered, or by exiting.
        if let Some(mut registered) = agent.stdout.take() {
            let _ = registered.read_to_end(&mut Vec::new());
        }
        Some(Self {
            agent,
            terminal,
            modes,
        })
    }
}

impl Drop for TerminalPrompt {
    fn drop(&mut self) {
        let _ = self.agent.kill();
        let _ = self.agent.wait();
        // An agent stopped during a password entry leaves echo off.
        if let Some(modes) = &self.modes {
            let _ = tcsetattr(&self.terminal, SetArg::TCSANOW, modes);
        }
    }
}
