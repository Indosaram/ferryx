//! The one-shot runner of a `custom` profile: an arbitrary command of the owner, which no
//! registered harness can stand in for.

mod stream_json;

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;

use super::{
    byok_secret, discovery, paragraph_gap, prompt_with_context, wait_generation_cancel,
    CliExecutionOutcome, HarnessProfile, HarnessStreamEvent, HarnessTurnRequest, PermissionMode,
};
use crate::error::{HubError, Result};
use crate::supervisor_chat::cancel::TurnCancelHandle;
use crate::supervisor_chat::ops::SupervisorToolCall;
use ferryx_hub_proto::harness::Format;

/// Stdout as it arrives, split only at UTF-8 boundaries and read as `format`.
struct Reply {
    stream: bool,
    on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
    carry: Vec<u8>,
    text: String,
    format: Option<Format>,
    lines: stream_json::Lines,
    tools: Mutex<Vec<SupervisorToolCall>>,
    /// What the run says it used; a plain text format says nothing.
    tokens: Option<u64>,
}

impl Reply {
    fn new(
        format: Option<Format>,
        stream: bool,
        on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
    ) -> Self {
        Self {
            stream,
            on_event,
            carry: Vec::new(),
            text: String::new(),
            format,
            lines: stream_json::Lines::default(),
            tools: Mutex::default(),
            tokens: None,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.carry.extend_from_slice(bytes);
        let mut text = String::new();
        loop {
            match std::str::from_utf8(&self.carry) {
                Ok(valid) => {
                    text.push_str(valid);
                    self.carry.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    text.push_str(&String::from_utf8_lossy(&self.carry[..valid]));
                    match error.error_len() {
                        Some(bad) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            self.carry.drain(..valid + bad);
                        }
                        None => {
                            self.carry.drain(..valid);
                            break;
                        }
                    }
                }
            }
        }
        self.read(&text);
    }

    fn finish(&mut self) {
        let rest = std::mem::take(&mut self.carry);
        self.read(&String::from_utf8_lossy(&rest));
        if self.format.is_some() {
            self.last_line();
        }
    }

    fn read(&mut self, text: &str) {
        match self.format {
            Some(Format::StreamJson) => self.stream_json(text),
            None => self.emit(text),
        }
    }

    fn emit(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let gap = if std::mem::take(&mut self.lines.block_ended) {
            paragraph_gap(&self.text)
        } else {
            ""
        };
        let text = format!("{gap}{text}");
        self.text.push_str(&text);
        if self.stream {
            (self.on_event)(HarnessStreamEvent::TextDelta(text));
        }
    }

    fn into_output(self) -> (String, Vec<SupervisorToolCall>) {
        let tools = self
            .tools
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        (self.text.trim().to_owned(), tools)
    }
}

/// Whether `prompt` is a CLI command such as `/review main`, which a CLI runs only when nothing
/// comes before it. A path (`/tmp/a.log is empty`) is not one.
fn is_slash_command(prompt: &str) -> bool {
    prompt
        .strip_prefix('/')
        .and_then(|rest| rest.split_whitespace().next())
        .is_some_and(|name| {
            name.starts_with(|first: char| first.is_ascii_alphabetic()) && !name.contains('/')
        })
}

/// The most bytes of context and prompt passed as one argument: below Windows' 32,767-character
/// command line and Linux's 128 KiB per argument, with room for the other arguments.
const ARG_PROMPT_MAX_BYTES: usize = if cfg!(windows) { 16 * 1024 } else { 96 * 1024 };

/// Runs the owner's command once: the prompt fills `{prompt}` or goes to stdin, and stdout is
/// the reply.
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute(
    pool: &SqlitePool,
    profile: &HarnessProfile,
    req: &HarnessTurnRequest,
    model: Option<&str>,
    permission: PermissionMode,
    byok_env_var: Option<&str>,
    cancel: TurnCancelHandle,
    mut generation_cancel: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
) -> Result<CliExecutionOutcome> {
    // A bare name is spawned as the file discovery found (`claude.cmd` on Windows): `Command`
    // alone looks only for `.exe`, so an npm shim shown as installed would fail to start.
    // The PATH/PATHEXT search and the workspace check touch the filesystem: off the async workers.
    let command = profile.command.clone();
    let workspace = req.workspace_path.clone();
    let (program, workspace_dir) = crate::running_bot::spawn_blocking(move || {
        let workspace_dir = workspace.filter(|ws| Path::new(ws).is_dir());
        (discovery::spawn_program(&command), workspace_dir)
    })
    .await
    .map_err(|error| HubError::message(format!("resolve harness program: {error}")))?;
    let effort = req.effort_override.as_deref();
    let stream_turns = crate::hub_env::var("FERRYX_HUB_STREAM_TURNS")
        .ok()
        .as_deref()
        != Some("0");
    let line = profile.kind.one_shot();
    let mut args = match line {
        Some(line) if profile.args.is_empty() => line.args.clone(),
        _ => profile.args.clone(),
    };
    let batch_script = discovery::is_batch_script(&program);
    // A CLI Ferryx knows starts a new session each turn and reads only its prompt; the owner's own
    // command reads the context from the environment instead.
    let context_in_env = line.is_none_or(|line| line.args.is_empty());
    let context = req.system_context.as_deref();
    let prompt = if context_in_env || is_slash_command(&req.prompt) {
        req.prompt.clone()
    } else if !batch_script && args.iter().any(|arg| arg.contains("{prompt}")) {
        let room = ARG_PROMPT_MAX_BYTES.saturating_sub(req.prompt.len());
        let bounded = context.map(|text| crate::supervisor_chat::bounded_turn_context(text, room));
        prompt_with_context(bounded.as_deref(), &req.prompt)
    } else {
        prompt_with_context(context, &req.prompt)
    };
    let output = line.and_then(|line| line.output.as_ref());
    if let Some(output) = output.filter(|_| stream_turns) {
        args = output.request(&args);
    }
    // Arguments that ask for the format are parsed even with streaming off.
    let format = output
        .filter(|output| output.requested(&args))
        .map(|output| output.format);
    let (resolved_args, prompt_on_stdin) = render_args(
        &args,
        &prompt,
        model,
        effort,
        req.workspace_path.as_deref(),
        batch_script,
    );

    let mut cmd = Command::new(&program);
    crate::child_env::bot_env(cmd.as_std_mut());
    // A turn abandoned by its task (timeout, generation end) never leaves the CLI running: the
    // `ProcessTree` guard below kills its whole tree, `kill_on_drop` the direct child.
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.args(&resolved_args)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("FERRYX_SUPERVISOR_THREAD_ID", &req.thread_id)
        .env("FERRYX_SUPERVISOR_TURN_ID", &req.turn_id)
        .env("FERRYX_SUPERVISOR_PERMISSION_MODE", permission.as_str());
    if let Some(m) = model {
        cmd.env("FERRYX_SUPERVISOR_MODEL", m);
    }
    if let Some(e) = effort {
        cmd.env("FERRYX_SUPERVISOR_EFFORT", e);
    }
    if let Some(ctx) = context.filter(|_| context_in_env) {
        cmd.env("FERRYX_SUPERVISOR_SYSTEM_CONTEXT", ctx);
    }
    if let Some(ws) = workspace_dir {
        cmd.current_dir(ws);
    }
    // Local-only BYOK pass-through: reads on the executing host and never persists/echoes. A key
    // the bot does not have is not inherited from the daemon either.
    if let Some(env_name) = byok_env_var {
        match byok_secret(env_name) {
            Some(secret) => cmd.env(env_name, secret),
            None => cmd.env_remove(env_name),
        };
    }

    // Ends with this function, so work the CLI leaves in the background loses it.
    let vault_pass = if req.tainted {
        None
    } else {
        crate::vault_pass::Pass::issue(&req.turn_id).await
    };
    if let Some(pass) = &vault_pass {
        let (name, value) = pass.env();
        cmd.env(name, value);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| HubError::message(format!("spawn harness '{}': {e}", profile.command)))?;

    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Declared after `child`, so it drops first: on a timeout or a dropped caller the tree is
    // killed while its root is still alive.
    let mut tree = crate::child_env::ProcessTree::arm(&child);

    let feed_task = prompt_on_stdin.then(|| {
        let prompt_bytes = prompt.into_bytes();
        crate::running_bot::spawn(async move {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(&prompt_bytes).await;
                let _ = stdin.shutdown().await;
            }
        })
    });
    let stderr_task =
        crate::running_bot::spawn(async move { read_pipe(stderr).await.unwrap_or_default() });

    let deadline = tokio::time::Instant::now() + req.timeout;
    let mut reply = Reply::new(format, stream_turns, on_event);
    let mut buf = [0_u8; 4096];
    let mut cancelled = false;
    let mut timed_out = false;

    if let Some(ref mut out) = stdout {
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                () = wait_generation_cancel(&mut generation_cancel) => {
                    cancelled = true;
                    break;
                }
                () = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    break;
                }
                read_res = out.read(&mut buf) => {
                    match read_res {
                        Ok(0) => break,
                        Ok(n) => reply.push(&buf[..n]),
                        Err(e) => {
                            if let Some(task) = feed_task {
                                task.abort();
                            }
                            stderr_task.abort();
                            tree.terminate_gracefully(&mut child, Duration::from_secs(3)).await;
                            return Err(HubError::message(format!(
                                "read harness '{}' stdout: {e}",
                                profile.id
                            )));
                        }
                    }
                }
            }
        }
    }
    reply.finish();
    if let Some(tokens) = reply.tokens {
        let recorded = crate::supervisor::usage_limits::record_usage(pool, &req.turn_id, tokens);
        if let Err(error) = recorded.await {
            tracing::warn!(%error, "the command's usage was not recorded");
        }
    }

    if cancelled {
        if let Some(task) = feed_task {
            task.abort();
        }
        stderr_task.abort();
        tree.terminate_gracefully(&mut child, Duration::from_secs(3))
            .await;
        let (partial_reply, tool_calls) = reply.into_output();
        return Ok(CliExecutionOutcome::Cancelled {
            partial_reply,
            tool_calls,
        });
    }

    if timed_out {
        if let Some(task) = feed_task {
            task.abort();
        }
        stderr_task.abort();
        tree.terminate_gracefully(&mut child, Duration::from_secs(1))
            .await;
        return Err(HubError::message(format!(
            "harness '{}' timed out after {}s",
            profile.id,
            req.timeout.as_secs()
        )));
    }

    let status = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            if let Some(task) = feed_task {
                task.abort();
            }
            stderr_task.abort();
            tree.terminate_gracefully(&mut child, Duration::from_secs(3)).await;
            let (partial_reply, tool_calls) = reply.into_output();
            return Ok(CliExecutionOutcome::Cancelled {
                partial_reply,
                tool_calls,
            });
        }
        () = wait_generation_cancel(&mut generation_cancel) => {
            if let Some(task) = feed_task {
                task.abort();
            }
            stderr_task.abort();
            tree.terminate_gracefully(&mut child, Duration::from_secs(3)).await;
            let (partial_reply, tool_calls) = reply.into_output();
            return Ok(CliExecutionOutcome::Cancelled {
                partial_reply,
                tool_calls,
            });
        }
        () = tokio::time::sleep_until(deadline) => {
            if let Some(task) = feed_task {
                task.abort();
            }
            stderr_task.abort();
            tree.terminate_gracefully(&mut child, Duration::from_secs(1)).await;
            return Err(HubError::message(format!(
                "harness '{}' timed out after {}s",
                profile.id,
                req.timeout.as_secs()
            )));
        }
        res = child.wait() => {
            res.map_err(|e| HubError::message(format!("wait harness '{}': {e}", profile.id)))?
        }
    };
    if let Some(task) = feed_task {
        task.abort();
    }
    // The CLI finished on its own terms; work it deliberately backgrounded keeps running.
    tree.disarm();

    let stderr_bytes = tokio::time::timeout(Duration::from_secs(1), stderr_task)
        .await
        .ok()
        .and_then(|res| res.ok())
        .unwrap_or_default();
    let code = status.code().unwrap_or(-1);
    let (reply, tool_calls) = reply.into_output();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
    if !status.success() {
        return Err(HubError::message(format!(
            "harness '{}' exited with {code}: {}",
            profile.id,
            if stderr.is_empty() { reply } else { stderr }
        )));
    }
    Ok(CliExecutionOutcome::Completed {
        reply,
        exit_code: code,
        tool_calls,
    })
}

/// Everything a child's output pipe carries until it closes; an absent pipe is empty.
async fn read_pipe(pipe: Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

/// The harness arguments with `{prompt}`, `{model}`, `{effort}` and `{workspace}` filled in, and
/// whether the prompt goes to stdin (no `{prompt}` placeholder). An argument holding `{effort}` is
/// left out when the turn names no effort, so a template writes it as one token
/// (`--effort={effort}`). cmd.exe re-parses a batch script's arguments, so for a `.cmd`/`.bat`
/// program the placeholder is dropped and the prompt goes to stdin: a prompt is never passed to
/// cmd.exe as an argument.
fn render_args(
    args: &[String],
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    workspace: Option<&str>,
    batch_script: bool,
) -> (Vec<String>, bool) {
    let mut prompt_in_args = false;
    let rendered = args
        .iter()
        .filter_map(|arg| {
            let mut out = arg.clone();
            if out.contains("{effort}") {
                out = out.replace("{effort}", effort?);
            }
            if out.contains("{model}") {
                out = out.replace("{model}", model.unwrap_or("default"));
            }
            if out.contains("{workspace}") {
                out = out.replace("{workspace}", workspace.unwrap_or("."));
            }
            // Last, so a placeholder the prompt itself holds stays as written.
            if out.contains("{prompt}") {
                if batch_script {
                    out = out.replace("{prompt}", "");
                    if out.is_empty() {
                        return None;
                    }
                } else {
                    prompt_in_args = true;
                    out = out.replace("{prompt}", prompt);
                }
            }
            Some(out)
        })
        .collect();
    (rendered, !prompt_in_args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_shim_gets_its_prompt_on_stdin_never_as_an_argument() {
        let args = vec!["-p".to_owned(), "{prompt}".to_owned()];
        let (rendered, on_stdin) = render_args(&args, "a & b", None, None, None, true);
        assert_eq!(rendered, ["-p"]);
        assert!(on_stdin);
    }

    #[test]
    fn a_placeholder_in_the_prompt_stays_as_written() {
        let args = vec!["{prompt}".to_owned()];
        let (rendered, _) = render_args(&args, "{model}", Some("m1"), None, None, false);
        assert_eq!(rendered, ["{model}"]);
    }

    #[test]
    fn only_a_command_at_the_start_is_a_slash_command() {
        assert!(is_slash_command("/review main"));
        assert!(!is_slash_command("/tmp/a.log is empty"));
        assert!(!is_slash_command("run /review"));
    }

    #[test]
    fn an_effort_template_renders_the_effort_or_drops_its_argument() {
        let args = vec!["--effort={effort}".to_owned()];
        let named = render_args(&args, "p", None, Some("high"), None, false);
        assert_eq!(named.0, ["--effort=high"]);
        assert!(render_args(&args, "p", None, None, None, false)
            .0
            .is_empty());
    }
}
