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
        // Run in an isolated process group / hidden window so timeout or cancellation kills
        // the entire child tree (including npm `.cmd` -> `node.exe` grandchildren on Windows).
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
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
            // Declared after `child` so dropping `run` on timeout or cancellation terminates
            // the whole process tree before `child`'s own `kill_on_drop` runs.
            let mut tree_guard = OneShotProcessGuard::attach(&child);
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
            tree_guard.finish();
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

/// Owns process-tree cleanup for one tools-off judgment subprocess.
///
/// On Unix, wraps [`crate::child_env::ProcessTree`] (`killpg` on the child's process group).
/// On Windows, assigns the child to an anonymous Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so `TerminateJobObject` + handle close kills `cmd.exe`
/// and every grandchild (`node.exe`, etc.) synchronously, falling back to `ProcessTree`'s
/// `taskkill /T /F` if job creation or assignment fails.
struct OneShotProcessGuard {
    tree: crate::child_env::ProcessTree,
    #[cfg(windows)]
    job: Option<OneShotJobObject>,
}

impl OneShotProcessGuard {
    fn attach(child: &tokio::process::Child) -> Self {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut tree = crate::child_env::ProcessTree::arm(child);
        #[cfg(windows)]
        let job = {
            let assigned = OneShotJobObject::create_kill_on_close().and_then(|job| {
                let raw = child.raw_handle()?;
                job.assign_process(raw as windows_sys::Win32::Foundation::HANDLE)
                    .then_some(job)
            });
            if assigned.is_some() {
                // Job Object handles tree teardown synchronously; no `taskkill` fallback needed.
                tree.disarm();
            }
            assigned
        };
        Self {
            tree,
            #[cfg(windows)]
            job,
        }
    }

    fn finish(&mut self) {
        self.tree.disarm();
        #[cfg(windows)]
        {
            let _ = self.job.take();
        }
    }
}

impl Drop for OneShotProcessGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            job.terminate();
            drop(job);
        }
    }
}

#[cfg(windows)]
struct OneShotJobObject(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: A Windows Job Object kernel handle is process-wide and safe to transfer/close across threads.
#[cfg(windows)]
unsafe impl Send for OneShotJobObject {}
#[cfg(windows)]
unsafe impl Sync for OneShotJobObject {}

#[cfg(windows)]
impl OneShotJobObject {
    fn create_kill_on_close() -> Option<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        // SAFETY: Null security attributes and null name create a private anonymous job object.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: Plain C struct; all-zero is valid before setting LimitFlags.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `handle` is valid and `info` lives across the call with matching byte length.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            // SAFETY: `handle` was created above and is not owned elsewhere.
            unsafe {
                CloseHandle(handle);
            }
            return None;
        }
        Some(Self(handle))
    }

    fn assign_process(&self, process: windows_sys::Win32::Foundation::HANDLE) -> bool {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        if process.is_null() {
            return false;
        }
        // SAFETY: Both handles are valid kernel handles owned by this process.
        unsafe { AssignProcessToJobObject(self.0, process) != 0 }
    }

    fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.0` is a valid job handle; exit code 1 terminates every process in the job.
        unsafe {
            TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for OneShotJobObject {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.0.is_null() {
            // SAFETY: `self.0` is owned exclusively by this struct and closed once here.
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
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

    #[cfg(unix)]
    #[tokio::test]
    async fn installed_harnesses_delivers_prompt_on_stdin_not_argv_and_parses_answer() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("one-shot-stdin-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let argv_file = dir.join("argv.txt");
        let stub = dir.join("fake-claude");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprompt=$(cat)\nprintf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"%s\",\"usage\":{{\"input_tokens\":3,\"output_tokens\":2}}}}\\n' \"$prompt\"\n",
            argv_file.display()
        );
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let pool = crate::storage::memory().await.unwrap();
        super::super::core_agent::set_owner_bin(
            &pool,
            "claude",
            Some(stub.to_string_lossy().into_owned()),
        )
        .await
        .unwrap();

        let secret_prompt = "prompt-must-stay-on-stdin-only";
        let answer = InstalledHarnesses::new(pool)
            .run(Judgment {
                harness: "claude",
                model: None,
                prompt: secret_prompt,
                cwd: dir.to_str().unwrap(),
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            })
            .await
            .unwrap();

        assert_eq!(answer.text, secret_prompt);
        assert_eq!(answer.usage.total, Some(5));
        let argv_seen = std::fs::read_to_string(&argv_file).unwrap();
        assert!(
            !argv_seen.contains(secret_prompt),
            "prompt leaked into CLI args: {argv_seen}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_or_timing_out_a_one_shot_run_kills_its_whole_process_tree() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("one-shot-tree-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");
        let stub = dir.join("hanging-mhc");
        let script = format!(
            "#!/bin/sh\nsleep 60 &\necho $! > '{0}.tmp'\nmv '{0}.tmp' '{0}'\nwait\n",
            pid_file.display()
        );
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let pool = crate::storage::memory().await.unwrap();
        super::super::core_agent::set_owner_bin(
            &pool,
            "mhc",
            Some(stub.to_string_lossy().into_owned()),
        )
        .await
        .unwrap();

        let cwd = dir.to_string_lossy().into_owned();
        let handle = crate::running_bot::spawn({
            let pool = pool.clone();
            let cwd = cwd.clone();
            async move {
                InstalledHarnesses::new(pool)
                    .run(Judgment {
                        harness: "mhc",
                        model: None,
                        prompt: "hang",
                        cwd: &cwd,
                        deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(30),
                    })
                    .await
            }
        });

        let wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let grandchild_pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(
                tokio::time::Instant::now() < wait_deadline,
                "stub did not record grandchild pid"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert!(crate::process::process_alive(grandchild_pid));

        // Dropping/aborting the task must drop OneShotProcessGuard and kill the entire group.
        handle.abort();
        let _ = handle.await;

        let kill_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while crate::process::process_alive(grandchild_pid) {
            assert!(
                tokio::time::Instant::now() < kill_deadline,
                "grandchild process {grandchild_pid} survived one-shot cancellation"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // Also verify deadline timeout returns RunFailure::TimedOut.
        let timed_out = InstalledHarnesses::new(pool)
            .run(Judgment {
                harness: "mhc",
                model: None,
                prompt: "hang",
                cwd: &cwd,
                deadline: tokio::time::Instant::now() + std::time::Duration::from_millis(250),
            })
            .await;
        assert_eq!(timed_out, Err(RunFailure::TimedOut));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_cmd_shim_receives_prompt_via_stdin_without_cmd_metachar_expansion() {
        let dir = std::env::temp_dir().join(format!(
            "one-shot-win-stdin-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("fake-claude.cmd");
        let script = "@echo off\r\npowershell -NoProfile -NonInteractive -Command \"$p = [Console]::In.ReadToEnd(); $o = @{ type='result'; subtype='success'; is_error=$false; result=$p; usage=@{ input_tokens=3; output_tokens=2 } } | ConvertTo-Json -Compress; Write-Output $o\"\r\n";
        std::fs::write(&stub, script).unwrap();

        let pool = crate::storage::memory().await.unwrap();
        super::super::core_agent::set_owner_bin(
            &pool,
            "claude",
            Some(stub.to_string_lossy().into_owned()),
        )
        .await
        .unwrap();

        let prompt = "keep & | %PATH% ^ literal on stdin";
        let answer = InstalledHarnesses::new(pool)
            .run(Judgment {
                harness: "claude",
                model: None,
                prompt,
                cwd: dir.to_str().unwrap(),
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(15),
            })
            .await
            .unwrap();
        assert_eq!(answer.text, prompt);
        assert_eq!(answer.usage.total, Some(5));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_cancelling_one_shot_cmd_shim_terminates_grandchild_via_job_object() {
        let dir = std::env::temp_dir().join(format!(
            "one-shot-win-tree-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");
        let tmp_file = dir.join("grandchild.pid.tmp");
        let stub = dir.join("hanging-mhc.cmd");
        let script = format!(
            "@echo off\r\npowershell -NoProfile -NonInteractive -Command \"$p = Start-Process -FilePath powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 60' -PassThru -WindowStyle Hidden; Set-Content -Path '{}' -Value $p.Id; Move-Item -Force '{}' '{}'; Start-Sleep -Seconds 60\"\r\n",
            tmp_file.display(),
            tmp_file.display(),
            pid_file.display(),
        );
        std::fs::write(&stub, script).unwrap();

        let pool = crate::storage::memory().await.unwrap();
        super::super::core_agent::set_owner_bin(
            &pool,
            "mhc",
            Some(stub.to_string_lossy().into_owned()),
        )
        .await
        .unwrap();

        let cwd = dir.to_string_lossy().into_owned();
        let handle = crate::running_bot::spawn({
            let pool = pool.clone();
            let cwd = cwd.clone();
            async move {
                InstalledHarnesses::new(pool)
                    .run(Judgment {
                        harness: "mhc",
                        model: None,
                        prompt: "hang",
                        cwd: &cwd,
                        deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(30),
                    })
                    .await
            }
        });

        let wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        let grandchild_pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(
                tokio::time::Instant::now() < wait_deadline,
                "stub did not record grandchild pid"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        assert!(crate::process::process_alive(grandchild_pid));

        handle.abort();
        let _ = handle.await;

        let kill_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while crate::process::process_alive(grandchild_pid) {
            assert!(
                tokio::time::Instant::now() < kill_deadline,
                "grandchild process {grandchild_pid} survived Windows one-shot cancellation"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
