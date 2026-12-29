//! [`AgentHost`] as a caller of the reference FAP host, sisyphuslabs/fap-drivers (pinned 171784a).
//!
//! The hub drives it only through its own surfaces: every call runs the SDK's `call` in a fresh
//! bun process (through [`LAUNCHER`], because `bins` is not a command line option), and a turn's
//! progress is read from `cli.ts events`. Threads and turns are fap-drivers' records under its own
//! state directory; the hub keeps only thread ids. Which harnesses exist, and which binary each
//! runs, is configuration: nothing here names a product. Bun and fap-drivers are the bundled ones
//! ([`fap_assets`]); where there are none (Windows, a broken install) every harness is reported
//! unavailable with that reason.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use super::command_guard::{self, RunGuard, GUARD_RUN_ENV};
use super::fap_assets::{fap_assets, FapAssets, FapAssetsError};
use super::orchestration::{AgentAccounts, AgentHost, HarnessInfo, RunEnd, RunEvent, RunRequest};
use crate::error::{HubError, Result};
use crate::vault_pass::{RunPass, ThreadPasses};

/// The `hub_meta` key of the owner's binary per harness id.
pub const HARNESS_BINS_KEY: &str = "supervisor_harness_bins";

/// The error code of a thread refused because its agent takes no MCP server.
pub const MCP_UNSUPPORTED: &str = "HARNESS_MCP_UNSUPPORTED";
/// The error code of a run asking for a permission mode its harness does not offer.
pub const PERMISSION_UNSUPPORTED: &str = "HARNESS_PERMISSION_UNSUPPORTED";

/// The error code of a run asking for a reasoning effort its harness does not take.
pub const EFFORT_UNSUPPORTED: &str = "HARNESS_EFFORT_UNSUPPORTED";

/// One model a harness lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    pub label: String,
    /// The reasoning effort levels it takes, lowest first.
    pub efforts: Vec<String>,
}

/// The bun script every call goes through: `connect` with the configured binaries, one call.
const LAUNCHER: &str = r#"const [scripts] = process.argv.slice(2);
const { connect } = await import(`${scripts}/sdk.ts`);
const { op, params, bins, env } = JSON.parse(await Bun.stdin.text());
const options = { bins, ...(Object.keys(env).length ? { env: { ...process.env, ...env } } : {}) };
const answer = await connect(options).call(op, params);
process.stdout.write(JSON.stringify(answer) + "\n", () => process.exit(0));
"#;
const LAUNCHER_FILE: &str = "ferryx-fap-call.ts";
/// Agents fap has no built-in driver for, as fap spec files. A spec of the same id in the owner's
/// own drivers folder comes first.
const DRIVERS: &[(&str, &str)] = &[("cline.json", include_str!("drivers/cline.json"))];
/// The folder under the state directory [`DRIVERS`] are written to.
const DRIVERS_DIR: &str = "shipped-drivers";
/// The folder under the state directory holding each thread's last reported token total.
const TOTALS_DIR: &str = "usage-totals";
/// The shipped configuration data; its `harnesses` say what a driver's reports mean.
const SHIPPED: &str = include_str!("default_core.json");
/// A listing probes every harness; a create may start a shared server.
const CALL_TIMEOUT: Duration = Duration::from_secs(150);
/// A message longer than this goes in a file the agent is told to read (fap's limit is 32768).
const MAX_MESSAGE_BYTES: usize = 32_000;
const STDERR_TAIL_BYTES: usize = 2_000;

/// The owner's binary per harness id. This is how a harness compatible with a built-in driver is
/// registered.
pub async fn load_bins(pool: &SqlitePool) -> Result<BTreeMap<String, String>> {
    Ok(super::core_agent::read_meta(pool, HARNESS_BINS_KEY)
        .await?
        .unwrap_or_default())
}

pub async fn save_bins(pool: &SqlitePool, bins: &BTreeMap<String, String>) -> Result<()> {
    super::core_agent::write_meta(pool, HARNESS_BINS_KEY, bins).await
}

#[derive(Debug, Clone)]
pub struct FapHostConfig {
    /// The bundled runtime, or why there is none.
    pub assets: std::result::Result<FapAssets, FapAssetsError>,
    /// `FAP_DRIVERS_STATE`, under the hub data directory.
    pub state_dir: PathBuf,
    /// Where the owner's binary per harness id is read from at each call ([`load_bins`]), so a
    /// change needs no restart.
    pub pool: SqlitePool,
    /// `PATH` of every child process, behind the bundled bun's folder.
    pub search_path: OsString,
    /// Harness ids whose usage reports are the session's total rather than the turn's
    /// ([`session_total_harnesses`]).
    pub session_totals: HashSet<String>,
}

impl FapHostConfig {
    /// The running install's configuration.
    pub async fn bundled(pool: &SqlitePool, hub_data_dir: &Path) -> Result<Self> {
        // These check files or start a login shell.
        let (assets, search_path) =
            crate::running_bot::spawn_blocking(|| (fap_assets(), crate::child_env::init().clone()))
                .await
                .map_err(|error| failure("HARNESS_HOST_FAILED", error.to_string()))?;
        Ok(Self {
            assets,
            state_dir: hub_data_dir.join("fap-drivers"),
            pool: pool.clone(),
            search_path,
            session_totals: session_total_harnesses()?,
        })
    }
}

/// What the shipped data says about one harness.
#[derive(Debug, Deserialize)]
struct ShippedHarness {
    usage: String,
    /// The program looked for on this computer before the driver looks for its own.
    #[serde(default)]
    program: Option<String>,
}

fn shipped_harnesses() -> Result<BTreeMap<String, ShippedHarness>> {
    #[derive(Deserialize)]
    struct Shipped {
        harnesses: BTreeMap<String, ShippedHarness>,
    }
    serde_json::from_str::<Shipped>(SHIPPED)
        .map(|shipped| shipped.harnesses)
        .map_err(|error| failure("HARNESS_HOST_FAILED", format!("the shipped data: {error}")))
}

/// The harnesses the shipped data marks `usage: "session_total"`; the event protocol itself does
/// not say which kind of amount a driver reports.
fn session_total_harnesses() -> Result<HashSet<String>> {
    Ok(shipped_harnesses()?
        .into_iter()
        .filter(|(_, shipped)| shipped.usage == "session_total")
        .map(|(id, _)| id)
        .collect())
}

/// What this turn used of a session total, remembering the total for the thread's next turn. A
/// total below the last one is a session that started over.
async fn turn_amount(totals: &Path, thread: &str, total: u64) -> std::io::Result<u64> {
    let path = totals.join(thread);
    let last = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text.trim().parse::<u64>().unwrap_or(0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    tokio::fs::create_dir_all(totals).await?;
    tokio::fs::write(&path, total.to_string()).await?;
    Ok(total.checked_sub(last).unwrap_or(total))
}

/// Adds the shipped program of every harness the owner set no binary for. One that is not
/// installed is left out, and the driver locates a binary itself.
fn with_shipped_programs(
    mut bins: BTreeMap<String, String>,
    shipped: BTreeMap<String, ShippedHarness>,
    installed: impl Fn(&str) -> Option<PathBuf>,
) -> BTreeMap<String, String> {
    for (harness, ShippedHarness { program, .. }) in shipped {
        if bins.contains_key(&harness) {
            continue;
        }
        if let Some(path) = program.and_then(|program| installed(&program)) {
            bins.insert(harness, path.to_string_lossy().into_owned());
        }
    }
    bins
}

fn installed_program(program: &str) -> Option<PathBuf> {
    match program {
        "mhc" => crate::meta::supervisor::installed_mhc(),
        other => crate::child_env::resolve_executable(other),
    }
}

/// The binaries as they are now, so one installed after the hub started is used.
async fn current_bins(pool: &SqlitePool) -> Result<BTreeMap<String, String>> {
    let bins = load_bins(pool).await?;
    let shipped = shipped_harnesses()?;
    crate::running_bot::spawn_blocking(move || {
        with_shipped_programs(bins, shipped, installed_program)
    })
    .await
    .map_err(|error| failure("HARNESS_HOST_FAILED", error.to_string()))
}

/// The model the owner configured in the agent settings, which the shipped program reads; a
/// binary the owner set has its own.
async fn shipped_default_model(pool: &SqlitePool, harness: &str) -> Option<String> {
    let (bins, shipped) = match (load_bins(pool).await, shipped_harnesses()) {
        (Ok(bins), Ok(shipped)) => (bins, shipped),
        (Err(error), _) | (_, Err(error)) => {
            tracing::warn!(harness, %error, "the harness binaries were not read");
            return None;
        }
    };
    if bins.contains_key(harness) {
        return None;
    }
    shipped.get(harness)?.program.as_ref()?;
    let settings = crate::meta::supervisor::agent_dir()?.join("settings.json");
    let (provider, model) = crate::model_policy::configured_default(&settings).await?;
    Some(format!("{provider}/{model}"))
}

/// [`AgentHost::account_env`] over the accounts the application stores.
async fn named_account_env(
    accounts: Option<Arc<dyn AgentAccounts>>,
    harness: &str,
    account: &str,
) -> Result<Vec<(String, String)>> {
    let Some(accounts) = accounts else {
        return Err(HubError::config("this hub has no agent accounts"));
    };
    let (harness, account) = (harness.to_owned(), account.to_owned());
    crate::running_bot::spawn_blocking(move || accounts.env(&harness, &account))
        .await
        .map_err(|error| failure("HARNESS_HOST_FAILED", error.to_string()))?
        .map_err(HubError::config)
}

/// Refuses `wanted` unless the harness offers it, naming what it offers after `refusal`.
fn require_offered<'a>(
    offered: impl Iterator<Item = &'a str>,
    wanted: &str,
    code: &'static str,
    refusal: &str,
) -> Result<()> {
    let offered: Vec<&str> = offered.collect();
    if offered.contains(&wanted) {
        return Ok(());
    }
    let offered = if offered.is_empty() {
        "none".to_owned()
    } else {
        offered.join(", ")
    };
    Err(failure(
        code,
        format!("{refusal} {wanted} (offered: {offered})"),
    ))
}

/// fap-drivers takes whatever `bun` it finds first on `PATH`, so the bundled one leads.
fn child_path(bun: &Path, search_path: &OsString) -> Result<OsString> {
    let folders = bun
        .parent()
        .map(Path::to_path_buf)
        .into_iter()
        .chain(std::env::split_paths(search_path));
    std::env::join_paths(folders)
        .map_err(|error| failure("HARNESS_HOST_UNAVAILABLE", format!("PATH: {error}")))
}

/// An MCP server a thread's agent connects to (stdio). `command` must be absolute.
#[derive(Clone, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Secrets of the server's process. fap keeps them off disk, so a continued thread is handed
    /// the same values again.
    pub env: Vec<(String, String)>,
}

/// An [`AgentHost`] that can also hand a new thread MCP servers, which only the core gets.
#[async_trait]
pub trait CoreHost: AgentHost {
    /// [`AgentHost::run`]; a created thread connects to `servers`. A continued thread keeps the
    /// servers it was created with, and `servers` re-hands their values.
    async fn run_with_mcp(
        &self,
        request: RunRequest,
        servers: &[McpServer],
    ) -> Result<mpsc::Receiver<RunEvent>>;

    /// [`AgentHost::run`] with `extra_args` added to a new thread's harness command line.
    async fn run_with_args(
        &self,
        request: RunRequest,
        extra_args: &[String],
    ) -> Result<mpsc::Receiver<RunEvent>> {
        if extra_args.is_empty() {
            return self.run_with_mcp(request, &[]).await;
        }
        Err(failure(
            "HARNESS_ARGS_UNSUPPORTED",
            "this host passes no arguments to a harness",
        ))
    }

    /// [`AgentHost::harnesses`] without the model lists, which cost a process per harness.
    async fn listing(&self) -> Result<Vec<HarnessInfo>> {
        self.harnesses().await
    }

    /// Why no harness can run on this machine at all.
    fn unsupported(&self) -> Option<String> {
        None
    }

    /// The models `harness` reports; a harness that takes any model name reports none.
    async fn models(&self, harness: &str) -> Vec<String> {
        match self.harnesses().await {
            Ok(listed) => listed
                .into_iter()
                .find(|info| info.id == harness)
                .map(|info| info.models)
                .unwrap_or_default(),
            Err(error) => {
                tracing::warn!(harness, %error, "the harness's models were not listed");
                Vec::new()
            }
        }
    }

    /// [`CoreHost::models`] with each model's label and effort levels.
    async fn catalog(&self, harness: &str) -> Vec<ListedModel> {
        self.models(harness)
            .await
            .into_iter()
            .map(|id| ListedModel {
                label: id.clone(),
                id,
                efforts: Vec::new(),
            })
            .collect()
    }

    /// The program that runs `harness` on this machine.
    async fn program(&self, _harness: &str) -> Option<String> {
        None
    }

    /// The model this machine's own configuration names for `harness`.
    async fn default_model(&self, _harness: &str) -> Option<String> {
        None
    }
}

pub struct FapHost {
    config: FapHostConfig,
    passes: ThreadPasses,
    accounts: Option<Arc<dyn AgentAccounts>>,
}

impl FapHost {
    pub fn new(config: FapHostConfig) -> Self {
        Self {
            passes: ThreadPasses::new(&config.state_dir),
            config,
            accounts: None,
        }
    }

    /// The accounts a run may name.
    pub fn with_accounts(mut self, accounts: Option<Arc<dyn AgentAccounts>>) -> Self {
        self.accounts = accounts;
        self
    }

    fn assets(&self) -> Result<&FapAssets> {
        self.config.assets.as_ref().map_err(|error| {
            let code = match error {
                FapAssetsError::UnsupportedPlatform => "HARNESS_UNSUPPORTED_PLATFORM",
                FapAssetsError::NotInstalled { .. } => "HARNESS_HOST_UNAVAILABLE",
            };
            failure(code, error.to_string())
        })
    }

    fn command(&self, script: PathBuf) -> Result<Command> {
        let bun = &self.assets()?.bun;
        let mut command = Command::new(bun);
        crate::vault_pass::withhold(command.as_std_mut());
        command
            .arg(script)
            .env("PATH", child_path(bun, &self.config.search_path)?)
            .env("FAP_DRIVERS_PATH", drivers_path(&self.config.state_dir)?)
            .env("FAP_DRIVERS_STATE", &self.config.state_dir)
            // One fixed workspace: fap shows a caller only its own workspace's threads.
            .env("FAP_DRIVERS_WORKSPACE", &self.config.state_dir)
            .current_dir(&self.config.state_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Ok(command)
    }

    /// One fap call; a refusal is the typed error of its code.
    async fn call(&self, op: &str, params: Value, env: &[(String, String)]) -> Result<Value> {
        let scripts_dir = self.assets()?.scripts_dir.clone();
        let drivers = self.config.state_dir.join(DRIVERS_DIR);
        tokio::fs::create_dir_all(&drivers).await?;
        let launcher = self.config.state_dir.join(LAUNCHER_FILE);
        install(&launcher, LAUNCHER).await?;
        for (name, spec) in DRIVERS {
            install(&drivers.join(name), spec).await?;
        }
        let guarded = env.iter().any(|(name, _)| name == GUARD_RUN_ENV);
        let env: Map<String, Value> = env
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect();
        // On stdin, so handed environment values never appear in the process list.
        let input = json!({"op": op, "params": params, "bins": current_bins(&self.config.pool).await?, "env": env});
        let mut command = self.command(launcher)?;
        command.arg(scripts_dir);
        // Only a run that holds a token meets the guard: what else runs keeps a plain PATH.
        if guarded {
            let bun = &self.assets()?.bun;
            let path = child_path(bun, &self.config.search_path)?;
            let path = command_guard::guarded_path(&self.config.state_dir, &path)
                .map_err(|error| failure("HARNESS_HOST_UNAVAILABLE", format!("PATH: {error}")))?;
            command.env("PATH", path);
        }
        let mut child = command.spawn().map_err(|error| {
            failure(
                "HARNESS_HOST_UNAVAILABLE",
                format!("bun did not start: {error}"),
            )
        })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| failure("HARNESS_HOST_FAILED", "the fap call has no stdin"))?;
        let body = input.to_string();
        let output = tokio::time::timeout(CALL_TIMEOUT, async move {
            stdin.write_all(body.as_bytes()).await?;
            drop(stdin);
            let output = child.wait_with_output().await?;
            Ok::<_, std::io::Error>(output)
        })
        .await
        .map_err(|_| failure("HARNESS_TIMEOUT", format!("{op} did not answer in time")))??;
        let answer = String::from_utf8_lossy(&output.stdout)
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<Value>(line).ok())
            .ok_or_else(|| {
                failure(
                    "HARNESS_HOST_FAILED",
                    format!(
                        "{op} gave no answer ({}): {}",
                        output.status,
                        tail(&output.stderr)
                    ),
                )
            })?;
        parse_answer(op, answer)
    }

    /// The call that starts a turn, with the run's token and vault pass. A harness that takes no
    /// environment from the hub runs without them, and the gap is recorded.
    async fn call_turn(
        &self,
        op: &str,
        mut params: Map<String, Value>,
        request: &RunRequest,
        guard: &mut Option<RunGuard>,
        pass: &mut Option<RunPass>,
    ) -> Result<Value> {
        let added: Vec<_> = guard
            .as_ref()
            .map(RunGuard::env)
            .into_iter()
            .chain(pass.as_ref().map(RunPass::env))
            .collect();
        if !added.is_empty() {
            let mut env = request.env.clone();
            env.extend(added.iter().cloned());
            match self.call(op, Value::Object(params.clone()), &env).await {
                Err(error)
                    if error.code() == Some("HARNESS_UNSUPPORTED")
                        && added
                            .iter()
                            .any(|(name, _)| error.to_string().contains(name.as_str())) =>
                {
                    // A runner still working the thread was guarded with an earlier token.
                    if !error.to_string().contains("started with other values") {
                        command_guard::record_gap(format!(
                            "harness {} takes no environment from the hub: {error}",
                            request.harness_id
                        ));
                        if let Some(pass) = pass.take() {
                            self.passes.discard(pass);
                        }
                    }
                    *guard = None;
                    params.insert(
                        "idempotency_key".into(),
                        json!(super::sha256_hex(&format!("{}:unguarded", request.run_id))),
                    );
                }
                answer => return answer,
            }
        }
        self.call(op, Value::Object(params), &request.env).await
    }

    /// Starts the run with its token and the agent's vault pass, if it gets one, and returns
    /// `(thread, turn)` with the token.
    async fn start(
        &self,
        request: &RunRequest,
        servers: &[McpServer],
        extra_args: &[String],
    ) -> Result<(String, String, Option<RunGuard>)> {
        let mut pass = if request.vault_access {
            self.passes
                .take(request.thread.as_deref(), &request.run_id)
                .await
        } else {
            None
        };
        let started = self.send(request, &mut pass, servers, extra_args).await;
        match (&started, pass) {
            (Ok((thread, ..)), Some(pass)) => self.passes.keep(thread, pass).await,
            // A thread that goes on keeps its pass for the next try.
            (Err(_), Some(pass)) if request.thread.is_none() => self.passes.discard(pass),
            _ => {}
        }
        started
    }

    async fn send(
        &self,
        request: &RunRequest,
        pass: &mut Option<RunPass>,
        servers: &[McpServer],
        extra_args: &[String],
    ) -> Result<(String, String, Option<RunGuard>)> {
        if let Some(mode) = &request.permission {
            self.check_permission(request, mode).await?;
        }
        if let Some(level) = &request.effort {
            self.check_effort(&request.harness_id, level).await?;
        }
        let message = self.message(&request.prompt).await?;
        let mut guard = command_guard::arm(
            &self.config.pool,
            &self.config.state_dir,
            &self.config.search_path,
            &request.run_id,
            &request.cwd,
        )
        .await;
        let mut params = Map::new();
        // Hashed: a worker's environment carries the run id, and fap refuses a request whose
        // arguments show a handed value.
        params.insert(
            "idempotency_key".into(),
            json!(super::sha256_hex(&request.run_id)),
        );
        if !request.image_paths.is_empty() {
            params.insert("attachments".into(), json!(request.image_paths));
        }
        let receipt = match &request.thread {
            Some(thread) => {
                if let Some(model) = &request.model {
                    self.call(
                        "thread_set_model",
                        json!({"thread": thread, "model": model}),
                        &[],
                    )
                    .await?;
                }
                if let Some(level) = &request.effort {
                    self.call(
                        "thread_set_reasoning",
                        json!({"thread": thread, "level": level}),
                        &[],
                    )
                    .await?;
                }
                params.insert("thread".into(), json!(thread));
                params.insert("message".into(), json!(message));
                params.insert("delivery".into(), json!("follow_up"));
                let values: Vec<Value> = servers
                    .iter()
                    .flat_map(|server| {
                        server.env.iter().map(|(name, value)| {
                            json!({"server": server.name, "name": name, "value": value})
                        })
                    })
                    .collect();
                if !values.is_empty() {
                    params.insert("mcp_values".into(), Value::Array(values));
                }
                self.call_turn("thread_send", params, request, &mut guard, pass)
                    .await?
            }
            None => {
                params.insert("harness".into(), json!(request.harness_id));
                params.insert("cwd".into(), json!(request.cwd));
                params.insert("prompt".into(), json!(message));
                params.insert("parent".into(), json!("none"));
                // A question waits for [`AgentHost::answer`] instead of being declined.
                params.insert("requests".into(), json!("wait"));
                if let Some(model) = &request.model {
                    params.insert("model".into(), json!(model));
                } else if ferryx_hub_proto::harness::runs_configured_model(&request.harness_id) {
                    params.insert("model".into(), json!(""));
                }
                if let Some(level) = &request.effort {
                    params.insert("reasoning".into(), json!(level));
                }
                if let Some(mode) = &request.permission {
                    params.insert("permission_preset".into(), json!(mode));
                }
                if !extra_args.is_empty() {
                    params.insert("extra_args".into(), json!(extra_args));
                }
                if !servers.is_empty() {
                    let servers: Vec<Value> = servers
                        .iter()
                        .map(|server| {
                            let env: Vec<Value> = server
                                .env
                                .iter()
                                .map(|(name, value)| json!({"name": name, "value": value}))
                                .collect();
                            json!({"type": "stdio", "name": server.name,
                                   "command": server.command, "args": server.args, "env": env})
                        })
                        .collect();
                    params.insert("mcp_servers".into(), Value::Array(servers));
                }
                let mut made = self
                    .call_turn("thread_create", params, request, &mut guard, pass)
                    .await?;
                made["prompt"].take()
            }
        };
        match (receipt["thread"].as_str(), receipt["turn_id"].as_str()) {
            (Some(thread), Some(turn)) => Ok((thread.to_owned(), turn.to_owned(), guard)),
            _ => Err(failure(
                "HARNESS_HOST_FAILED",
                "the turn receipt names no thread and turn",
            )),
        }
    }

    /// Refuses a permission mode the run cannot be given, with the reason.
    async fn check_permission(&self, request: &RunRequest, mode: &str) -> Result<()> {
        if request.thread.is_some() {
            return Err(failure(
                PERMISSION_UNSUPPORTED,
                "a thread keeps the permission mode it was created with",
            ));
        }
        let offered = self
            .listing()
            .await?
            .into_iter()
            .find(|info| info.id == request.harness_id)
            .map(|info| info.permissions)
            .unwrap_or_default();
        require_offered(
            offered.iter().map(String::as_str),
            mode,
            PERMISSION_UNSUPPORTED,
            &format!(
                "harness {} does not offer the permission mode",
                request.harness_id
            ),
        )
    }

    /// Refuses a reasoning effort the harness does not take, with the reason.
    async fn check_effort(&self, harness: &str, level: &str) -> Result<()> {
        let offered = self
            .listing()
            .await?
            .into_iter()
            .find(|info| info.id == harness)
            .map(|info| info.efforts)
            .unwrap_or_default();
        require_offered(
            offered.iter().map(String::as_str),
            level,
            EFFORT_UNSUPPORTED,
            &format!("harness {harness} does not take the reasoning effort"),
        )
    }

    async fn message(&self, prompt: &str) -> Result<String> {
        if prompt.len() <= MAX_MESSAGE_BYTES {
            return Ok(prompt.to_owned());
        }
        let folder = self.config.state_dir.join("prompts");
        tokio::fs::create_dir_all(&folder).await?;
        let path = folder.join(format!("{}.md", uuid::Uuid::new_v4()));
        tokio::fs::write(&path, prompt).await?;
        Ok(format!(
            "Your instructions are in the file {}. Read the whole file and follow it.",
            path.display()
        ))
    }

    /// Streams the events of `turn` and later until this turn ends.
    fn follow(
        &self,
        harness: &str,
        thread: String,
        turn: String,
        guard: Option<RunGuard>,
    ) -> Result<mpsc::Receiver<RunEvent>> {
        let totals = self
            .config
            .session_totals
            .contains(harness)
            .then(|| self.config.state_dir.join(TOTALS_DIR));
        let usage_thread = thread.clone();
        let mut command = self.command(self.assets()?.scripts_dir.join("cli.ts"))?;
        command
            .args([
                "events",
                &thread,
                "--from-turn",
                &turn,
                "--until-idle",
                "--vocabulary",
                "2",
            ])
            .stdin(Stdio::null());
        let mut child = command.spawn().map_err(|error| {
            failure(
                "HARNESS_HOST_UNAVAILABLE",
                format!("the event stream did not start: {error}"),
            )
        })?;
        let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(failure(
                "HARNESS_HOST_FAILED",
                "the event stream has no pipes",
            ));
        };
        let (events, receiver) = mpsc::channel(64);
        crate::running_bot::spawn(async move {
            // `child` is killed when this task ends; the turn itself goes on in its runner.
            let _child = child;
            // The run's token lives as long as the hub follows it.
            let _guard = guard;
            if events.send(RunEvent::Started { thread }).await.is_err() {
                return;
            }
            let mut lines = BufReader::new(stdout).lines();
            let mut reader = EventReader::new(turn);
            let broken = loop {
                let line = tokio::select! {
                    line = lines.next_line() => line,
                    () = events.closed() => return,
                };
                match line {
                    Ok(Some(line)) => {
                        for mut event in reader.read(&line) {
                            if let (Some(totals), RunEvent::Usage { tokens }) =
                                (&totals, &mut event)
                            {
                                match turn_amount(totals, &usage_thread, *tokens).await {
                                    Ok(amount) => *tokens = amount,
                                    Err(error) => {
                                        // An unknown share is left out rather than counted twice.
                                        tracing::warn!(%error, "a turn's usage was not counted");
                                        continue;
                                    }
                                }
                            }
                            let ended = matches!(event, RunEvent::Ended(_));
                            if events.send(event).await.is_err() || ended {
                                return;
                            }
                        }
                    }
                    Ok(None) => {
                        let mut tail_bytes = Vec::new();
                        match stderr.read_to_end(&mut tail_bytes).await {
                            Ok(_) => break tail(&tail_bytes),
                            Err(error) => break error.to_string(),
                        }
                    }
                    Err(error) => break error.to_string(),
                }
            };
            let end = RunEnd::Failed {
                code: "HARNESS_STREAM_ENDED".into(),
                message: format!("the event stream ended before the turn did: {broken}"),
            };
            if events.send(RunEvent::Ended(end)).await.is_err() {
                tracing::debug!("the run's receiver was dropped before its end");
            }
        });
        Ok(receiver)
    }
}

#[async_trait]
impl AgentHost for FapHost {
    async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
        let mut listed = self.listing().await?;
        for info in listed.iter_mut().filter(|info| info.available) {
            info.models = CoreHost::models(self, &info.id).await;
        }
        Ok(listed)
    }

    async fn run(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
        self.run_with_mcp(request, &[]).await
    }

    async fn steer(&self, thread: &str, text: &str) -> Result<()> {
        let receipt = self
            .call(
                "thread_send",
                json!({"thread": thread, "message": text, "delivery": "steer"}),
                &[],
            )
            .await?;
        if receipt["status"] == "failed" {
            let reason = receipt["reason"]
                .as_str()
                .unwrap_or("the runner could not steer");
            return Err(failure("HARNESS_STEER_FAILED", reason));
        }
        Ok(())
    }

    /// `answer` is `{"optionId": ..}` for a request with options, else any JSON.
    async fn answer(&self, thread: &str, request_id: &str, answer: Value) -> Result<()> {
        let mut params = json!({"thread": thread, "request_id": request_id});
        match answer["optionId"].as_str() {
            Some(option) => params["option_id"] = json!(option),
            None => params["answer"] = answer,
        }
        self.call("request_answer", params, &[]).await.map(drop)
    }

    async fn stop(&self, thread: &str) -> Result<()> {
        self.call("thread_interrupt", json!({"thread": thread}), &[])
            .await
            .map(drop)
    }

    async fn close(&self, thread: &str) -> Result<()> {
        self.call(
            "thread_close",
            json!({"thread": thread, "force": true}),
            &[],
        )
        .await?;
        self.passes.close(thread).await;
        Ok(())
    }

    async fn account_env(&self, harness: &str, account: &str) -> Result<Vec<(String, String)>> {
        named_account_env(self.accounts.clone(), harness, account).await
    }
}

#[async_trait]
impl CoreHost for FapHost {
    async fn run_with_mcp(
        &self,
        request: RunRequest,
        servers: &[McpServer],
    ) -> Result<mpsc::Receiver<RunEvent>> {
        let (thread, turn, guard) = self.start(&request, servers, &[]).await?;
        self.follow(&request.harness_id, thread, turn, guard)
    }

    async fn run_with_args(
        &self,
        request: RunRequest,
        extra_args: &[String],
    ) -> Result<mpsc::Receiver<RunEvent>> {
        let (thread, turn, guard) = self.start(&request, &[], extra_args).await?;
        self.follow(&request.harness_id, thread, turn, guard)
    }

    fn unsupported(&self) -> Option<String> {
        match &self.config.assets {
            Err(error @ FapAssetsError::UnsupportedPlatform) => Some(error.to_string()),
            _ => None,
        }
    }

    async fn models(&self, harness: &str) -> Vec<String> {
        self.catalog(harness)
            .await
            .into_iter()
            .map(|model| model.id)
            .collect()
    }

    async fn catalog(&self, harness: &str) -> Vec<ListedModel> {
        match self.call("models", json!({"harness": harness}), &[]).await {
            Ok(answer) => answer["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|model| {
                    let id = model["id"].as_str()?.to_owned();
                    Some(ListedModel {
                        label: model["label"].as_str().unwrap_or(&id).to_owned(),
                        efforts: strings(&model["reasoning"]),
                        id,
                    })
                })
                .collect(),
            Err(error) => {
                // A harness that takes any model name lists none; that is not unavailability.
                tracing::debug!(harness, %error, "harness lists no models");
                Vec::new()
            }
        }
    }

    async fn default_model(&self, harness: &str) -> Option<String> {
        shipped_default_model(&self.config.pool, harness).await
    }

    async fn program(&self, harness: &str) -> Option<String> {
        match current_bins(&self.config.pool).await {
            Ok(mut bins) => bins.remove(harness).or_else(|| {
                let found = crate::child_env::which(harness)?;
                Some(found.to_string_lossy().into_owned())
            }),
            Err(error) => {
                tracing::warn!(harness, %error, "the harness's program was not found");
                None
            }
        }
    }

    async fn listing(&self) -> Result<Vec<HarnessInfo>> {
        if let Err(error) = self.assets() {
            // Nothing can be listed without the host, so its absence is the one row.
            return Ok(vec![HarnessInfo {
                id: "fap".into(),
                label: "FAP harnesses".into(),
                unavailable_reason: Some(error.to_string()),
                ..HarnessInfo::default()
            }]);
        }
        Ok(parse_harnesses(
            &self.call("harnesses", json!({}), &[]).await?,
        ))
    }
}

fn failure(code: &'static str, message: impl Into<String>) -> HubError {
    HubError::Agent {
        code,
        message: message.into(),
    }
}

fn tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(STDERR_TAIL_BYTES);
    crate::supervisor::fault::redact(String::from_utf8_lossy(&bytes[start..]).trim())
}

/// The hub's code for a fap error code.
fn error_code(code: &str) -> &'static str {
    match code {
        "invalid_arguments" => "HARNESS_INVALID_ARGUMENTS",
        "not_found" | "ambiguous_target" => "HARNESS_THREAD_NOT_FOUND",
        "scope_denied" => "HARNESS_SCOPE_DENIED",
        "model_not_found" | "model_ambiguous" | "thinking_level_unsupported" => "HARNESS_MODEL",
        "unsupported" => "HARNESS_UNSUPPORTED",
        "closed" => "HARNESS_THREAD_CLOSED",
        "harness_unavailable" => "HARNESS_UNAVAILABLE",
        "writes_held" => "HARNESS_WRITES_HELD",
        "already_answered" => "HARNESS_ALREADY_ANSWERED",
        "approval_unavailable" => "HARNESS_APPROVAL_UNAVAILABLE",
        "idempotency_conflict" => "HARNESS_IDEMPOTENCY_CONFLICT",
        _ => "HARNESS_HOST_FAILED",
    }
}

fn parse_answer(op: &str, answer: Value) -> Result<Value> {
    match answer["kind"].as_str() {
        Some("ok") => Ok(answer),
        Some("error") => {
            let error = &answer["error"];
            let code = error["code"].as_str().unwrap_or("unknown");
            let mut message = format!("{op}: {code}: {}", error["message"].as_str().unwrap_or(""));
            if let Some(next) = error["next_action"].as_str() {
                message.push(' ');
                message.push_str(next);
            }
            let code = match error["details"]["reason"].as_str() {
                Some("mcp_unsupported") => MCP_UNSUPPORTED,
                _ => error_code(code),
            };
            Err(failure(code, crate::supervisor::fault::redact(&message)))
        }
        _ => Err(failure(
            "HARNESS_HOST_FAILED",
            format!("{op} answered without a kind"),
        )),
    }
}

/// Makes `path` hold `text`.
async fn install(path: &Path, text: &str) -> Result<()> {
    if tokio::fs::read_to_string(path).await.ok().as_deref() != Some(text) {
        // Written beside and renamed, so a concurrent call never reads a half-written file.
        let staged = path.with_extension(uuid::Uuid::new_v4().to_string());
        tokio::fs::write(&staged, text).await?;
        tokio::fs::rename(&staged, path).await?;
    }
    Ok(())
}

/// The driver folders fap reads: the owner's, then the one [`DRIVERS`] are in.
fn drivers_path(state_dir: &Path) -> Result<OsString> {
    let set = std::env::var_os("FAP_DRIVERS_PATH").unwrap_or_default();
    std::env::join_paths(
        std::env::split_paths(&set)
            .filter(|dir| !dir.as_os_str().is_empty())
            .chain([state_dir.join(DRIVERS_DIR)]),
    )
    .map_err(|error| failure("HARNESS_HOST_FAILED", error.to_string()))
}

fn parse_harnesses(answer: &Value) -> Vec<HarnessInfo> {
    answer["harnesses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row["id"].as_str()?.to_owned();
            let capabilities = &row["capabilities"];
            let listed = |key: &str| capabilities[key].as_array().cloned().unwrap_or_default();
            let available = row["available"].as_bool().unwrap_or(false);
            Some(HarnessInfo {
                label: row["label"].as_str().unwrap_or(&id).to_owned(),
                available,
                unavailable_reason: (!available).then(|| unavailable_reason(row)),
                steer: capabilities["steer"].as_bool().unwrap_or(false),
                resume: capabilities["resume"].as_bool().unwrap_or(false),
                images: listed("content").iter().any(|kind| kind == "image"),
                mcp: listed("mcp").iter().any(|transport| transport == "stdio"),
                models: Vec::new(),
                permissions: strings(&capabilities["presets"]),
                efforts: strings(&capabilities["reasoning"]),
                id,
            })
        })
        .collect()
}

fn strings(list: &Value) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn unavailable_reason(row: &Value) -> String {
    let surfaces: Vec<String> = row["surfaces"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(std::iter::once(row))
        .filter_map(|entry| {
            let reason = entry["reason"].as_str()?;
            Some(match entry["next_action"].as_str() {
                // Readers split the joined surfaces on `; `, so an action must not hold one.
                Some(next) => format!("{reason}: {}", next.replace("; ", ", ")),
                None => reason.to_owned(),
            })
        })
        .collect();
    if surfaces.is_empty() {
        "the harness is not available on this machine".into()
    } else {
        surfaces.join("; ")
    }
}

/// Turns the lines of an entity-vocabulary event stream into the run events of one turn.
struct EventReader {
    turn: String,
    response: String,
    tools: HashMap<String, String>,
    finished_tools: HashSet<String>,
}

#[derive(Deserialize)]
struct Line {
    kind: String,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

impl EventReader {
    fn new(turn: String) -> Self {
        Self {
            turn,
            response: String::new(),
            tools: HashMap::new(),
            finished_tools: HashSet::new(),
        }
    }

    fn read(&mut self, line: &str) -> Vec<RunEvent> {
        let line: Line = match serde_json::from_str(line) {
            Ok(line) => line,
            Err(error) => {
                tracing::warn!(%error, "an unreadable harness event line was skipped");
                return Vec::new();
            }
        };
        if line.turn_id.as_deref() != Some(self.turn.as_str()) {
            return Vec::new();
        }
        let fields = Value::Object(line.fields);
        let text = |key: &str| fields[key].as_str().unwrap_or("").to_owned();
        match line.kind.as_str() {
            "message_chunk" if fields["role"] == "assistant" => {
                match fields["content"]["text"].as_str() {
                    Some(chunk) if !chunk.is_empty() => {
                        self.response.push_str(chunk);
                        vec![RunEvent::Text(chunk.to_owned())]
                    }
                    _ => Vec::new(),
                }
            }
            "tool_call" => {
                let id = text("tool_call_id");
                let done = matches!(
                    fields["status"].as_str(),
                    Some("completed" | "failed" | "cancelled")
                );
                let named = fields["name"].as_str().or(fields["title"].as_str());
                let mut events = Vec::new();
                if !self.tools.contains_key(&id) {
                    let name = named.unwrap_or("tool").to_owned();
                    events.push(RunEvent::Tool {
                        id: id.clone(),
                        name: name.clone(),
                        done: false,
                        failed: false,
                    });
                    self.tools.insert(id.clone(), name);
                }
                if done && self.finished_tools.insert(id.clone()) {
                    let name = self.tools[&id].clone();
                    let failed = fields["status"] != "completed";
                    events.push(RunEvent::Tool {
                        id,
                        name,
                        done: true,
                        failed,
                    });
                }
                events
            }
            "request" => vec![RunEvent::NeedsAnswer {
                request_id: text("request_id"),
                prompt: fields.clone(),
            }],
            "usage" => {
                let tokens = fields["total_tokens"].as_u64().unwrap_or_else(|| {
                    fields["input_tokens"].as_u64().unwrap_or(0)
                        + fields["output_tokens"].as_u64().unwrap_or(0)
                });
                vec![RunEvent::Usage { tokens }]
            }
            "turn_ended" => {
                let end = match fields["status"].as_str() {
                    Some("success") => RunEnd::Succeeded {
                        response: fields["response"]
                            .as_str()
                            .map_or_else(|| self.response.clone(), str::to_owned),
                    },
                    Some("canceled" | "interrupted") => RunEnd::Stopped,
                    status => RunEnd::Failed {
                        code: fields["error_kind"]
                            .as_str()
                            .unwrap_or(status.unwrap_or("error"))
                            .to_owned(),
                        message: crate::supervisor::fault::redact(
                            fields["error"].as_str().unwrap_or("the turn failed"),
                        ),
                    },
                };
                vec![RunEvent::Ended(end)]
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod bin_tests {
    use super::*;

    #[test]
    fn the_shipped_program_is_used_once_installed_and_never_over_the_owner_s() {
        let resolve = |bins: BTreeMap<String, String>, installed: Option<&str>| {
            with_shipped_programs(bins, shipped_harnesses().unwrap(), |program| {
                assert_eq!(program, "mhc");
                installed.map(PathBuf::from)
            })
        };
        assert!(resolve(BTreeMap::new(), None).is_empty());
        let installed = resolve(BTreeMap::new(), Some("/opt/mhc"));
        assert_eq!(
            installed,
            BTreeMap::from([("omo-compatible".to_owned(), "/opt/mhc".to_owned())])
        );
        let owner = BTreeMap::from([("omo-compatible".to_owned(), "/opt/omo".to_owned())]);
        assert_eq!(resolve(owner.clone(), Some("/opt/mhc")), owner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(result: Result<Value>) -> Option<&'static str> {
        result.err().and_then(|error| error.code())
    }

    #[test]
    fn a_refusal_becomes_its_typed_code() {
        let refused = json!({"kind": "error", "error": {"code": "writes_held", "message": "held"}});
        assert_eq!(
            code(parse_answer("thread_create", refused)),
            Some("HARNESS_WRITES_HELD")
        );
        assert_eq!(
            code(parse_answer("x", json!({}))),
            Some("HARNESS_HOST_FAILED")
        );
    }

    #[test]
    fn a_harness_row_reports_only_what_it_lists() {
        let listed = parse_harnesses(&json!({"harnesses": [
            {"id": "a", "label": "A", "available": true,
             "capabilities": {"steer": true, "resume": true, "mcp": ["stdio"], "content": ["image"],
                              "presets": ["read-only"], "reasoning": ["high"]}},
            {"id": "b", "available": false, "capabilities": {},
             "surfaces": [{"id": "s", "reason": "not_located"}]},
        ]}));
        assert!(listed[0].steer && listed[0].mcp && listed[0].images);
        assert_eq!(listed[0].permissions, ["read-only"]);
        assert!(listed[1].permissions.is_empty());
        assert_eq!(listed[0].efforts, ["high"]);
        assert!(listed[1].efforts.is_empty());
        assert_eq!(listed[0].unavailable_reason, None);
        assert!(!listed[1].mcp);
        assert_eq!(listed[1].unavailable_reason.as_deref(), Some("not_located"));
    }

    #[test]
    fn a_turn_stream_maps_to_run_events_and_ignores_other_turns() {
        let mut reader = EventReader::new("t2".into());
        assert!(reader
            .read(r#"{"kind":"turn_ended","turn_id":"t1","status":"success"}"#)
            .is_empty());
        let chunk = r#"{"kind":"message_chunk","turn_id":"t2","role":"assistant","content":{"type":"text","text":"done"}}"#;
        assert_eq!(reader.read(chunk), vec![RunEvent::Text("done".into())]);
        let tool = r#"{"kind":"tool_call","turn_id":"t2","tool_call_id":"c","name":"Edit","status":"completed"}"#;
        assert_eq!(reader.read(tool).len(), 2);
        assert!(reader.read(tool).is_empty());
        let broken = r#"{"kind":"tool_call","turn_id":"t2","tool_call_id":"d","name":"Run","status":"failed"}"#;
        assert_eq!(
            reader.read(broken)[1],
            RunEvent::Tool {
                id: "d".into(),
                name: "Run".into(),
                done: true,
                failed: true,
            }
        );
        assert_eq!(
            reader.read(r#"{"kind":"turn_ended","turn_id":"t2","status":"success"}"#),
            vec![RunEvent::Ended(RunEnd::Succeeded {
                response: "done".into()
            })]
        );
    }

    /// A shell script stands in for bun: it answers the launcher call and prints the stream.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_creates_a_thread_and_streams_to_its_end() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fap-host-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let bun = dir.join("bun");
        std::fs::write(
            &bun,
            "#!/bin/sh\ncase \"$2\" in\n\
             events) echo '{\"kind\":\"turn_ended\",\"turn_id\":\"t1\",\"status\":\"success\",\"response\":\"ok\"}' ;;\n\
             *) echo \"$FAP_DRIVERS_PATH\" >\"${0%/*}/drivers\"; cat >\"${0%/*}/input\"; echo '{\"kind\":\"ok\",\"prompt\":{\"thread\":\"th\",\"turn_id\":\"t1\"}}' ;;\nesac\n",
        )
        .expect("script");
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let host = FapHost::new(FapHostConfig {
            assets: Ok(FapAssets {
                bun,
                scripts_dir: dir.join("scripts"),
            }),
            state_dir: dir.join("state"),
            pool: crate::storage::memory().await.expect("pool"),
            search_path: std::env::var_os("PATH").unwrap_or_default(),
            session_totals: HashSet::new(),
        });
        let mut events = host
            .run(RunRequest {
                run_id: "run-1234".into(),
                harness_id: "h".into(),
                model: None,
                cwd: dir.display().to_string(),
                prompt: "p".into(),
                thread: None,
                image_paths: Vec::new(),
                env: vec![("FERRYX_SESSION_ID".into(), "run-1234".into())],
                permission: None,
                effort: None,
                vault_access: false,
            })
            .await
            .expect("run");
        assert_eq!(
            events.recv().await,
            Some(RunEvent::Started {
                thread: "th".into()
            })
        );
        assert_eq!(
            events.recv().await,
            Some(RunEvent::Ended(RunEnd::Succeeded {
                response: "ok".into()
            }))
        );
        // fap refuses a call whose arguments show a handed value.
        let input = std::fs::read_to_string(dir.join("input")).expect("input");
        assert_eq!(input.matches("run-1234").count(), 1, "{input}");
        // The shipped agents are registered from a folder fap is told to read.
        let folders = std::fs::read_to_string(dir.join("drivers")).expect("drivers");
        let shipped = std::env::split_paths(folders.trim())
            .last()
            .expect("folder");
        for (name, spec) in DRIVERS {
            let spec: Value = serde_json::from_str(spec).expect("spec");
            assert_eq!(*name, format!("{}.json", spec["id"].as_str().expect("id")));
            let written = std::fs::read_to_string(shipped.join(name)).expect("written");
            assert_eq!(serde_json::from_str::<Value>(&written).expect("json"), spec);
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// The tokens reported for a new thread's turn and for the turn that resumes it, when the
    /// stream says 100 and then 150.
    #[cfg(unix)]
    async fn reported(session_total: bool) -> Vec<u64> {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fap-usage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let bun = dir.join("bun");
        let script = format!(
            "#!/bin/sh\ncase \"$2\" in\n\
             events) echo \"{{\\\"kind\\\":\\\"usage\\\",\\\"turn_id\\\":\\\"t1\\\",\\\"total_tokens\\\":$(cat '{0}/total')}}\"\n\
             echo '{{\"kind\":\"turn_ended\",\"turn_id\":\"t1\",\"status\":\"success\"}}' ;;\n\
             *) cat >/dev/null; echo '{{\"kind\":\"ok\",\"thread\":\"th\",\"turn_id\":\"t1\",\"prompt\":{{\"thread\":\"th\",\"turn_id\":\"t1\"}}}}' ;;\nesac\n",
            dir.display()
        );
        std::fs::write(&bun, script).expect("script");
        std::fs::set_permissions(&bun, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let host = FapHost::new(FapHostConfig {
            assets: Ok(FapAssets {
                bun,
                scripts_dir: dir.join("scripts"),
            }),
            state_dir: dir.join("state"),
            pool: crate::storage::memory().await.expect("pool"),
            search_path: std::env::var_os("PATH").unwrap_or_default(),
            session_totals: session_total.then(|| "h".to_owned()).into_iter().collect(),
        });
        let mut reported = Vec::new();
        for (thread, total) in [(None, "100"), (Some("th".to_owned()), "150")] {
            std::fs::write(dir.join("total"), total).expect("total");
            let mut events = host
                .run(RunRequest {
                    run_id: uuid::Uuid::new_v4().to_string(),
                    harness_id: "h".into(),
                    model: None,
                    cwd: dir.display().to_string(),
                    prompt: "p".into(),
                    thread,
                    image_paths: Vec::new(),
                    env: Vec::new(),
                    permission: None,
                    effort: None,
                    vault_access: false,
                })
                .await
                .expect("run");
            while let Some(event) = events.recv().await {
                if let RunEvent::Usage { tokens } = event {
                    reported.push(tokens);
                }
            }
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
        reported
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_resumed_thread_counts_only_its_own_turn() {
        assert_eq!(reported(true).await, [100, 50]);
        assert_eq!(reported(false).await, [100, 150]);
        assert!(session_total_harnesses().expect("shipped data").len() > 1);
    }
}
