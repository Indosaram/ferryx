//! The installed harness's own one-shot mode with every tool off, for the supervisor's one-line
//! judgments (mail class, notice filters, judge purposes that are a pure label).
//!
//! Only a harness whose documented flags turn every tool off runs one ([`ToolsOff`]):
//! - `mhc` (the `maho` pane agent): `--print --mode json --no-tools` ("disable all tools by
//!   default, built-in and extension"), `--no-mcp` ("run without MCP servers, including the
//!   built-in ones"), no extensions, skills, prompt templates, context files, memory or session.
//! - `claude`: `--print --output-format json --tools ""` (no built-in tool), `--safe-mode`
//!   (no user hooks, plugins, MCP servers or CLAUDE.md), `--strict-mcp-config` with no `--mcp-config` (no configured MCP server),
//!   `--permission-prompts none` (whatever would ask is denied), no slash commands or skills and
//!   no saved session.
//!
//! Every other harness (codex, opencode and the rest) documents no such mode, so a judgment on it
//! is [`ONE_SHOT_UNAVAILABLE`] with the reason, never run with its tools on. The prompt goes in
//! on stdin, never on the command line; the run gets no vault access and is killed when its
//! deadline passes or its caller goes away.
use std::path::PathBuf;
use std::process::Stdio;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::usage::TokenUsage;

/// The code of a judgment no configured harness can run with its tools off.
pub const ONE_SHOT_UNAVAILABLE: &str = "ONE_SHOT_UNAVAILABLE";

/// How much of a failed run's error output is kept for its reason.
const ERROR_TAIL: usize = 600;

/// A harness's documented one-shot mode with every tool off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolsOff {
    Mhc,
    Claude,
}

impl ToolsOff {
    /// The mode of `harness` (a host harness id or pane agent id); `Err` says why it has none.
    pub fn of(harness: &str) -> std::result::Result<Self, String> {
        match ferryx_hub_proto::harness::pane_agent(harness).as_str() {
            "maho" => Ok(Self::Mhc),
            "claude" => Ok(Self::Claude),
            agent => Err(format!(
                "{agent} documents no one-shot mode with every tool off, so it runs no one-line judgment; choose mhc or claude as the supervisor or its fallback for those"
            )),
        }
    }

    /// The command line of one judgment, the prompt read from stdin.
    pub fn args(self, model: Option<&str>) -> Vec<String> {
        let fixed: &[&str] = match self {
            Self::Mhc => &[
                "--print",
                "--mode",
                "json",
                "--no-session",
                "--no-tools",
                "--no-mcp",
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-context-files",
                "--no-memory",
            ],
            Self::Claude => &[
                "--print",
                "--output-format",
                "json",
                "--tools",
                "",
                "--safe-mode",
                "--strict-mcp-config",
                "--permission-prompts",
                "none",
                "--disable-slash-commands",
                "--no-session-persistence",
            ],
        };
        let mut args: Vec<String> = fixed.iter().map(|arg| (*arg).to_owned()).collect();
        if let Some(model) = model {
            args.extend(["--model".to_owned(), model.to_owned()]);
        }
        // mhc reads the prompt from stdin only when told to; claude reads it without a prompt
        // argument.
        if self == Self::Mhc {
            args.push("-".to_owned());
        }
        args
    }

    /// The answer and usage in a finished run's standard output.
    pub fn read(self, stdout: &str) -> std::result::Result<Answer, String> {
        match self {
            Self::Mhc => read_mhc(stdout),
            Self::Claude => read_claude(stdout),
        }
    }
}

/// What a one-shot run answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    pub text: String,
    pub usage: TokenUsage,
}

/// Why a one-shot run gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunFailure {
    /// The harness runs no judgment with its tools off; the reason says why.
    Unavailable(String),
    /// Its deadline passed and it was stopped.
    TimedOut,
    /// It ran and failed. `note` is a short safe text for the call log; `message` may carry the
    /// harness's own error text (redacted) for the spend guard and the owner.
    Failed {
        note: String,
        message: String,
        usage: TokenUsage,
    },
}

/// One judgment for [`OneShot::run`].
#[derive(Debug, Clone, Copy)]
pub struct Judgment<'a> {
    pub harness: &'a str,
    pub model: Option<&'a str>,
    pub prompt: &'a str,
    /// The folder the run starts in.
    pub cwd: &'a str,
    pub deadline: tokio::time::Instant,
}

/// Runs one judgment on a harness with every tool off.
#[async_trait]
pub trait OneShot: Send + Sync {
    async fn run(&self, judgment: Judgment<'_>) -> std::result::Result<Answer, RunFailure>;
}

/// [`OneShot`] on the harness programs installed on this computer.
pub struct InstalledHarnesses {
    pool: SqlitePool,
}

impl InstalledHarnesses {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl OneShot for InstalledHarnesses {
    async fn run(&self, judgment: Judgment<'_>) -> std::result::Result<Answer, RunFailure> {
        let mode = ToolsOff::of(judgment.harness).map_err(RunFailure::Unavailable)?;
        let program = super::core_agent::owner_program(&self.pool, judgment.harness)
            .await
            .map_err(|error| failed("the harness program was not looked up", error))?
            .ok_or_else(|| {
                RunFailure::Unavailable(format!(
                    "{} is not installed on this computer",
                    judgment.harness
                ))
            })?;
        let mut command = crate::child_env::command(&program);
        command
            .args(mode.args(judgment.model))
            .current_dir(judgment.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // A judgment never reaches the vault.
        crate::child_env::withhold(command.as_std_mut());
        let run = async {
            let mut child = command
                .spawn()
                .map_err(|error| failed("the harness did not start", error))?;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| failed("the harness did not start", "no stdin"))?;
            let (mut stdout, mut stderr) = match (child.stdout.take(), child.stderr.take()) {
                (Some(stdout), Some(stderr)) => (stdout, stderr),
                _ => return Err(failed("the harness did not start", "no output pipes")),
            };
            let prompt = judgment.prompt.as_bytes().to_vec();
            let feed = async move {
                stdin.write_all(&prompt).await?;
                stdin.shutdown().await
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let (fed, read_out, read_err) = tokio::join!(
                feed,
                stdout.read_to_end(&mut out),
                stderr.read_to_end(&mut err)
            );
            let status = child
                .wait()
                .await
                .map_err(|error| failed("the harness run was lost", error))?;
            read_out.map_err(|error| failed("the harness answer was not read", error))?;
            // Error output is only a reason; a run whose stdin closed early is read as it ended.
            if let Err(error) = read_err {
                tracing::debug!(%error, "a one-shot run's error output was not read");
            }
            Ok((status, fed, out, err))
        };
        let (status, fed, out, err) = tokio::time::timeout_at(judgment.deadline, run)
            .await
            .map_err(|_| RunFailure::TimedOut)??;
        let stdout = String::from_utf8_lossy(&out);
        let stderr = String::from_utf8_lossy(&err);
        match mode.read(&stdout) {
            Ok(answer) if status.success() => Ok(answer),
            Ok(answer) => Err(RunFailure::Failed {
                note: format!("the run exited with {status}"),
                message: tail(&stderr),
                usage: answer.usage,
            }),
            Err(why) => {
                let fed = fed.err().map(|error| format!(" (stdin: {error})"));
                Err(RunFailure::Failed {
                    note: if status.success() {
                        "the run gave no answer".to_owned()
                    } else {
                        format!("the run exited with {status}")
                    },
                    message: format!("{why}{}; {}", fed.unwrap_or_default(), tail(&stderr)),
                    usage: TokenUsage::default(),
                })
            }
        }
    }
}

fn failed(note: &str, error: impl std::fmt::Display) -> RunFailure {
    RunFailure::Failed {
        note: note.to_owned(),
        message: format!("{note}: {error}"),
        usage: TokenUsage::default(),
    }
}

/// The end of `text`, redacted: where a harness says why it failed.
fn tail(text: &str) -> String {
    let text = text.trim();
    let start = text
        .char_indices()
        .rev()
        .nth(ERROR_TAIL)
        .map_or(0, |(index, _)| index);
    crate::outbound_redact::redact(&text[start..])
}

fn tokens(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

/// mhc `--mode json` writes one event per line; the answer is the last assistant message that
/// ended (`message_end`), its text parts joined. A message that ended on an error is the run's
/// failure.
fn read_mhc(stdout: &str) -> std::result::Result<Answer, String> {
    let last = stdout
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .find(|event| event["type"] == "message_end" && event["message"]["role"] == "assistant")
        .ok_or_else(|| "mhc ended without an answer".to_owned())?;
    let message = &last["message"];
    let usage = &message["usage"];
    let usage = TokenUsage {
        input: tokens(usage, "input"),
        output: tokens(usage, "output"),
        cache_read: tokens(usage, "cacheRead"),
        cache_write: tokens(usage, "cacheWrite"),
        total: tokens(usage, "totalTokens"),
    };
    if matches!(message["stopReason"].as_str(), Some("error" | "aborted")) {
        return Err(format!(
            "mhc failed: {}",
            message["errorMessage"]
                .as_str()
                .unwrap_or("no reason given")
        ));
    }
    let text = match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    };
    Ok(Answer { text, usage })
}

/// claude `--output-format json` writes one result object.
fn read_claude(stdout: &str) -> std::result::Result<Answer, String> {
    let result: Value = serde_json::from_str(stdout.trim())
        .map_err(|error| format!("claude gave no result object: {error}"))?;
    let usage = &result["usage"];
    let (input, output) = (
        tokens(usage, "input_tokens"),
        tokens(usage, "output_tokens"),
    );
    let (cache_read, cache_write) = (
        tokens(usage, "cache_read_input_tokens"),
        tokens(usage, "cache_creation_input_tokens"),
    );
    let total = [input, output, cache_read, cache_write]
        .into_iter()
        .flatten()
        .reduce(|sum, part| sum.saturating_add(part));
    let usage = TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
        total,
    };
    let text = result["result"].as_str().unwrap_or_default().to_owned();
    if result["is_error"] == true
        || result["subtype"]
            .as_str()
            .is_some_and(|kind| kind != "success")
    {
        return Err(format!("claude failed: {text}"));
    }
    Ok(Answer { text, usage })
}

/// The program of `harness` installed on this computer.
pub(super) fn installed_program(harness: &str) -> Option<PathBuf> {
    match ToolsOff::of(harness) {
        Ok(ToolsOff::Mhc) => crate::meta::supervisor::installed_mhc(),
        _ => {
            let agent = ferryx_hub_proto::harness::pane_agent(harness);
            let program = [harness, agent.as_str()]
                .into_iter()
                .find_map(crate::child_env::resolve_executable);
            program
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_harnesses_with_a_documented_tools_off_mode_run_judgments() {
        for harness in ["mhc", "omo-compatible", "maho"] {
            assert_eq!(ToolsOff::of(harness), Ok(ToolsOff::Mhc), "{harness}");
        }
        for harness in ["claude", "claude-code", "claude-acp"] {
            assert_eq!(ToolsOff::of(harness), Ok(ToolsOff::Claude), "{harness}");
        }
        for harness in ["codex", "opencode", "omp", "cursor", "agy"] {
            assert!(ToolsOff::of(harness).is_err(), "{harness}");
        }
    }

    #[test]
    fn every_tool_is_off_on_the_command_line() {
        let mhc = ToolsOff::Mhc.args(Some("p/m"));
        for flag in [
            "--no-tools",
            "--no-mcp",
            "--no-extensions",
            "--no-skills",
            "--print",
        ] {
            assert!(mhc.iter().any(|arg| arg == flag), "{flag} in {mhc:?}");
        }
        assert_eq!(mhc.last().map(String::as_str), Some("-"));
        assert!(mhc.windows(2).any(|pair| pair == ["--model", "p/m"]));
        let claude = ToolsOff::Claude.args(None);
        assert!(claude.windows(2).any(|pair| pair == ["--tools", ""]));
        assert!(claude
            .windows(2)
            .any(|pair| pair == ["--permission-prompts", "none"]));
        assert!(claude.iter().any(|arg| arg == "--strict-mcp-config"));
        assert!(claude.iter().any(|arg| arg == "--safe-mode"));
        assert!(!claude.iter().any(|arg| arg == "--mcp-config"));
        assert!(!claude.iter().any(|arg| arg == "--model"));
    }

    #[test]
    fn the_answer_and_its_usage_are_read_from_each_harness() {
        let mhc = [
            r#"{"type":"agent_start"}"#,
            r#"{"type":"message_end","message":{"role":"user","content":"q"}}"#,
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"x"},{"type":"text","text":"spam"}],"usage":{"input":10,"output":2,"cacheRead":5,"cacheWrite":0,"totalTokens":17},"stopReason":"stop"}}"#,
        ]
        .join("\n");
        let answer = ToolsOff::Mhc.read(&mhc).unwrap();
        assert_eq!(answer.text, "spam");
        assert_eq!(answer.usage.total, Some(17));
        assert_eq!(answer.usage.cache_read, Some(5));
        let failed = r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"429 quota exceeded"}}"#;
        assert!(ToolsOff::Mhc.read(failed).unwrap_err().contains("429"));
        assert!(ToolsOff::Mhc.read("not json").is_err());

        let claude = r#"{"type":"result","subtype":"success","is_error":false,"result":"wake","usage":{"input_tokens":7,"output_tokens":1,"cache_read_input_tokens":2}}"#;
        let answer = ToolsOff::Claude.read(claude).unwrap();
        assert_eq!(answer.text, "wake");
        assert_eq!(
            (answer.usage.input, answer.usage.total),
            (Some(7), Some(10))
        );
        let refused = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"Credit balance is too low"}"#;
        assert!(ToolsOff::Claude
            .read(refused)
            .unwrap_err()
            .contains("Credit"));
    }

    #[tokio::test]
    async fn a_harness_without_a_tools_off_mode_is_unavailable_without_running() {
        let pool = crate::storage::memory().await.unwrap();
        let ran = InstalledHarnesses::new(pool)
            .run(Judgment {
                harness: "codex",
                model: None,
                prompt: "classify",
                cwd: ".",
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            })
            .await;
        assert!(matches!(ran, Err(RunFailure::Unavailable(_))), "{ran:?}");
    }
}
