//! Commands on a bare machine: `cloud run -- <cmd>`, `cloud exec` and `cloud proxy`.
//!
//! Every one of them goes through [`proxy_tunnel`], which streams output, returns the command's own
//! exit code and kills it when this side stops. Real credentials never leave this process.

use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::cloud_host::credential_proxy::{upstream_client, CredentialProxy};
use crate::cloud_host::credential_rules::{self, Credential, SecretSpec};
use crate::cloud_host::proxy_tunnel::{self, Outcome, RunSpec};

/// What `timeout(1)` and a shell report for the same endings.
const EXIT_TIMED_OUT: i32 = 124;
const EXIT_INTERRUPTED: i32 = 130;
/// Room for provisioning, sync and cleanup beside the command's own time limit.
const RUN_OVERHEAD_SECONDS: u64 = 600;
/// The box's edge needs a moment before a new port answers.
const CONNECT_BUDGET: Duration = Duration::from_secs(45);
const BOX_TUNNEL_SCRIPT: &str = ".ferryx-cloud/proxy-tunnel.py";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyOptions {
    pub secrets: Vec<SecretSpec>,
    pub base_urls: bool,
    pub cwd: Option<String>,
}

impl ProxyOptions {
    /// Consume the option at `index` when it is one of these.
    pub(super) fn take(&mut self, args: &[String], index: &mut usize) -> Result<bool, String> {
        let parse = match args[*index].as_str() {
            "--secret" => credential_rules::parse_secret,
            "--inject" => credential_rules::parse_inject,
            "--inject-cmd" => credential_rules::parse_inject_command,
            "--base-url" => {
                self.base_urls = true;
                *index += 1;
                return Ok(true);
            }
            "--cwd" if self.cwd.is_none() => {
                self.cwd = Some(value_after(args, *index, "--cwd")?);
                *index += 2;
                return Ok(true);
            }
            _ => return Ok(false),
        };
        let spec = parse(&value_after(args, *index, &args[*index])?)?;
        if self.secrets.iter().any(|other| other.env == spec.env) {
            return Err(format!("{} is given twice", spec.env));
        }
        self.secrets.push(spec);
        *index += 2;
        Ok(true)
    }

    /// Resolve every credential before anything is created, so a missing one costs no machine.
    async fn proxy(&self, lifetime: Duration) -> Result<Arc<CredentialProxy>, String> {
        let credentials: Vec<Arc<Credential>> = self
            .secrets
            .iter()
            .map(|spec| Credential::new(spec.clone(), lifetime))
            .collect();
        for credential in &credentials {
            credential.value(None).await?;
        }
        let client = upstream_client()
            .build()
            .map_err(|error| format!("cannot create the upstream client: {error}"))?;
        CredentialProxy::new(credentials, client)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCommand {
    provider: Option<String>,
    name: Option<String>,
    ttl: Option<u64>,
    timeout_secs: u64,
    sync: Option<String>,
    patch_out: Option<String>,
    keep: bool,
    json: bool,
    proxy: ProxyOptions,
    argv: Vec<String>,
}

pub(super) fn parse(rest: &[String]) -> Result<RunCommand, String> {
    let separator = rest
        .iter()
        .position(|arg| arg == "--")
        .ok_or_else(|| format!("missing `-- <cmd...>`\n{CLOUD_USAGE}"))?;
    let (head, argv) = (&rest[..separator], &rest[separator + 1..]);
    let mut command = RunCommand {
        provider: None,
        name: None,
        ttl: None,
        timeout_secs: EXEC_TIMEOUT_SECONDS,
        sync: None,
        patch_out: None,
        keep: false,
        json: false,
        proxy: ProxyOptions::default(),
        argv: argv.to_vec(),
    };
    if argv.is_empty() {
        return Err(format!(
            "`cloud run` needs a command after `--`\n{CLOUD_USAGE}"
        ));
    }
    let mut index = 0;
    while index < head.len() {
        if command.proxy.take(head, &mut index)? {
            continue;
        }
        let flag = head[index].as_str();
        match flag {
            "--keep" => command.keep = true,
            "--json" => command.json = true,
            "--prompt" | "--model" => {
                return Err(format!(
                    "`{flag}` starts an agent session and cannot be combined with `-- <cmd...>`\n{CLOUD_USAGE}"
                ))
            }
            "--provider" | "--name" | "--ttl" | "--timeout" | "--sync" | "--patch-out" => {
                let value = value_after(head, index, flag)?;
                match flag {
                    "--provider" => command.provider = (value != "auto").then_some(value),
                    "--name" => {
                        validate_name(&value)?;
                        command.name = Some(value);
                    }
                    "--ttl" => command.ttl = Some(parse_duration(flag, &value)?),
                    "--timeout" => command.timeout_secs = parse_duration(flag, &value)?,
                    "--sync" => command.sync = Some(value),
                    _ => command.patch_out = Some(value),
                }
                index += 1;
            }
            other => return Err(format!("unknown cloud run option `{other}`\n{CLOUD_USAGE}")),
        }
        index += 1;
    }
    if command.patch_out.is_some() && command.sync.is_none() {
        return Err(format!("--patch-out needs --sync <dir>\n{CLOUD_USAGE}"));
    }
    if command.sync.is_some() && command.proxy.cwd.is_some() {
        return Err(format!(
            "--sync already sets the working directory; drop --cwd\n{CLOUD_USAGE}"
        ));
    }
    Ok(command)
}

/// Cancelled by Ctrl-C, or by a request to end this process. Installed once, before the first
/// machine exists, so no signal can end the process with a machine left behind.
fn interrupt_token() -> CancellationToken {
    let token = CancellationToken::new();
    let cancelled = token.clone();
    ferryx_foundation::task::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let (Ok(mut term), Ok(mut hangup)) = (
                signal(SignalKind::terminate()),
                signal(SignalKind::hangup()),
            ) else {
                return;
            };
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                    _ = hangup.recv() => {}
                }
                cancelled.cancel();
            }
        }
        #[cfg(not(unix))]
        while tokio::signal::ctrl_c().await.is_ok() {
            cancelled.cancel();
        }
    });
    token
}

/// `cloud run -- <cmd>`: create, sync in, run, sync out, delete.
pub(super) async fn run_command(registry: &ProviderRegistry, command: RunCommand) -> i32 {
    let ttl = command
        .ttl
        .unwrap_or_else(|| command.timeout_secs.saturating_add(RUN_OVERHEAD_SECONDS));
    let candidates: Vec<String> = match &command.provider {
        Some(provider) => vec![provider.clone()],
        None => secrets::configured_providers_in_order()
            .into_iter()
            .filter(|name| {
                registry
                    .get(name)
                    .is_some_and(|found| found.supports_bare())
            })
            .map(str::to_string)
            .collect(),
    };
    if candidates.is_empty() {
        return fail(
            EXIT_USAGE,
            "no configured cloud provider supports bare machines: add an API key in Settings -> Remote or ~/.config/compute-secrets.env",
        );
    }
    let proxy = match command.proxy.proxy(Duration::from_secs(ttl)).await {
        Ok(proxy) => proxy,
        Err(error) => return fail(EXIT_FAILURE, &error),
    };
    let catalog = match catalog_store() {
        Ok(catalog) => catalog,
        Err(error) => return fail(EXIT_FAILURE, &error),
    };
    let slots = match SlotRegistry::default_location() {
        Ok(slots) => slots,
        Err(error) => return fail(EXIT_FAILURE, &error.to_string()),
    };
    let scheduler = match HostReaper::from_env() {
        Ok(scheduler) => scheduler,
        Err(error) => return fail(EXIT_FAILURE, &error.to_string()),
    };
    let context = CreateContext {
        registry,
        catalog: &catalog,
        slots: &slots,
        scheduler: &scheduler,
    };

    let interrupt = interrupt_token();
    let mut created = Err((EXIT_FAILURE, "no provider was tried".to_string()));
    for (attempt, provider) in candidates.iter().enumerate() {
        let name = command
            .name
            .clone()
            .unwrap_or_else(|| format!("fx-run-{}-{attempt}", unix_seconds()));
        // Never raced against an interrupt: a create that is cut off can leave a machine that no
        // catalog row names. An interrupt is honoured as soon as the machine can be deleted.
        created = provision_machine(&context, provider, &name, Some(ttl), Profile::Bare).await;
        match &created {
            Err((_, detail)) if !interrupt.is_cancelled() => {
                eprintln!("[cloud] {provider} failed: {detail}");
            }
            _ => break,
        }
    }
    let row = match created {
        Ok((row, _)) => row,
        Err((code, detail)) => return fail(code, &detail),
    };
    let Some(provider) = registry.get(&row.provider) else {
        return fail(EXIT_FAILURE, &format!("unknown provider: {}", row.provider));
    };

    let work = run_on(&row, provider, &command, proxy, &interrupt);
    let result = while_in_use(&catalog, &row.name, work).await;

    let mut deleted = false;
    if command.keep {
        eprintln!("[cloud] kept `{}` on {}", row.name, row.provider);
    } else {
        match lifecycle::delete_with_reaper(provider.as_ref(), &row.name, &catalog, &slots).await {
            Ok(_) => deleted = true,
            Err(error) => eprintln!(
                "CLEANUP FAILED for {}: {error} - delete it with `ferryx-cli cloud delete {}`",
                row.name, row.name
            ),
        }
    }
    sweep_after(registry, &catalog).await;

    let finished = match result {
        Ok(finished) => finished,
        Err(detail) => return fail(EXIT_FAILURE, &detail),
    };
    let mut code = exit_code(finished.outcome);
    if code == EXIT_OK && !deleted && !command.keep {
        code = EXIT_FAILURE;
    }
    if command.json {
        println!(
            "{}",
            json!({
                "machine": row.name,
                "provider": row.provider,
                "exitCode": code,
                "timedOut": finished.outcome == Outcome::TimedOut,
                "interrupted": finished.outcome == Outcome::Interrupted,
                "changedFiles": finished.changed_files,
                "patchPath": finished.patch_path,
                "deleted": deleted,
            })
        );
    }
    code
}

struct Finished {
    outcome: Outcome,
    changed_files: Vec<String>,
    patch_path: Option<String>,
}

fn exit_code(outcome: Outcome) -> i32 {
    match outcome {
        Outcome::Exited(code) => code,
        Outcome::TimedOut => EXIT_TIMED_OUT,
        Outcome::Interrupted => EXIT_INTERRUPTED,
    }
}

async fn run_on(
    row: &CatalogRow,
    provider: &Arc<dyn SandboxProvider>,
    command: &RunCommand,
    proxy: Arc<CredentialProxy>,
    interrupt: &CancellationToken,
) -> Result<Finished, String> {
    let mut finished = Finished {
        outcome: Outcome::Interrupted,
        changed_files: Vec::new(),
        patch_path: None,
    };
    let mut cwd = command.proxy.cwd.clone();
    let mut remote_home = None;
    let task_id = sync::sanitize_task_id(&row.name)?;
    if let Some(local) = &command.sync {
        eprintln!("[cloud] syncing {local} to `{}`...", row.name);
        let upload = async {
            let access = open_access(provider, row).await?;
            upload_workspace(&access, &task_id, local).await
        };
        let synced = tokio::select! {
            synced = upload => synced?,
            () = interrupt.cancelled() => return Ok(finished),
        };
        if synced.skipped_large > 0 {
            eprintln!(
                "[cloud] {} large files were not synced",
                synced.skipped_large
            );
        }
        cwd = Some(synced.remote_cwd);
        remote_home = Some(synced.remote_home);
    }
    if interrupt.is_cancelled() {
        return Ok(finished);
    }

    let spec = RunSpec {
        argv: remote_argv(&command.argv),
        cwd,
        base_urls: command.proxy.base_urls,
        timeout: Some(time_limit(row, command.timeout_secs)?),
    };
    let stop = interrupt.cancelled();
    finished.outcome = if command.json {
        // stdout carries the one JSON line, so the command's own output goes to stderr.
        let out = tokio::io::stderr();
        tunnelled(
            row,
            provider,
            proxy,
            spec,
            out,
            tokio::io::stderr(),
            || {},
            stop,
        )
        .await?
    } else {
        let out = tokio::io::stdout();
        tunnelled(
            row,
            provider,
            proxy,
            spec,
            out,
            tokio::io::stderr(),
            || {},
            stop,
        )
        .await?
    };

    // A command that failed or ran out of time may still have changed files worth keeping.
    let (Some(home), Some(patch_out)) = (remote_home, &command.patch_out) else {
        return Ok(finished);
    };
    if finished.outcome == Outcome::Interrupted {
        return Ok(finished);
    }
    // Over the tunnel as well: a provider's exec API cuts long output, and so would cut the patch.
    let script = sync::build_remote_diff_script(&home, &task_id, false);
    let spec = RunSpec {
        argv: vec!["sh".into(), "-c".into(), script],
        cwd: None,
        base_urls: false,
        timeout: Some(Duration::from_secs(EXEC_TIMEOUT_SECONDS)),
    };
    let no_credentials = ProxyOptions::default().proxy(Duration::ZERO).await?;
    let (mut captured, sink) = tokio::io::duplex(64 * 1024);
    let mut diff = Vec::new();
    let stderr = tokio::io::stderr();
    let stop = interrupt.cancelled();
    let (outcome, read) = tokio::join!(
        tunnelled(
            row,
            provider,
            no_credentials,
            spec,
            sink,
            stderr,
            || {},
            stop
        ),
        captured.read_to_end(&mut diff)
    );
    read.map_err(|error| format!("cannot read the patch: {error}"))?;
    match outcome? {
        Outcome::Exited(0) => {}
        other => {
            return Err(format!(
                "the patch could not be read from the box: {other:?}"
            ))
        }
    }
    // A binary patch is ASCII, but a text hunk keeps its file's own bytes.
    let diff = String::from_utf8(diff)
        .map_err(|_| "the patch holds text that is not UTF-8 and was not written")?;
    let (changed_files, patch) = sync::parse_remote_diff_output(&diff);
    finished.changed_files = changed_files;
    if !patch.is_empty() {
        let path = sync::write_patch_file(Path::new(patch_out), &patch)?;
        finished.patch_path = Some(path.to_string_lossy().into_owned());
    }
    Ok(finished)
}

/// One argument is a shell line and several are an argv, as [`exec_command_line`] documents.
fn remote_argv(argv: &[String]) -> Vec<String> {
    match argv {
        [line] => vec!["sh".into(), "-c".into(), line.clone()],
        _ => argv.to_vec(),
    }
}

/// Refuse a limit the machine cannot live to see, before the command starts.
fn time_limit(row: &CatalogRow, timeout_secs: u64) -> Result<Duration, String> {
    let left =
        u64::try_from(row.hard_deadline.saturating_sub(now_ms())).unwrap_or_default() / 1_000;
    if timeout_secs > left {
        return Err(format!(
            "--timeout {timeout_secs}s is longer than the {left}s {} has left before it is deleted",
            row.name
        ));
    }
    Ok(Duration::from_secs(timeout_secs))
}

/// `cloud exec` on a bare machine.
pub(super) async fn exec_bare(
    catalog: &CatalogStore,
    row: &CatalogRow,
    provider: &Arc<dyn SandboxProvider>,
    argv: &[String],
    timeout_secs: u64,
    options: ProxyOptions,
) -> i32 {
    let limit = match time_limit(row, timeout_secs) {
        Ok(limit) => limit,
        Err(error) => return fail(EXIT_REFUSED, &error),
    };
    let proxy = match options.proxy(limit).await {
        Ok(proxy) => proxy,
        Err(error) => return fail(EXIT_FAILURE, &error),
    };
    let interrupt = interrupt_token();
    let spec = RunSpec {
        argv: remote_argv(argv),
        cwd: options.cwd,
        base_urls: options.base_urls,
        timeout: Some(limit),
    };
    let (out, err) = (tokio::io::stdout(), tokio::io::stderr());
    let stop = interrupt.cancelled();
    let work = tunnelled(row, provider, proxy, spec, out, err, || {}, stop);
    match while_in_use(catalog, &row.name, work).await {
        Ok(outcome) => exit_code(outcome),
        Err(error) => fail(EXIT_FAILURE, &error),
    }
}

/// `cloud proxy`: no command, only the settings file and the open tunnel, until interrupted.
pub(super) async fn hold_proxy(
    registry: &ProviderRegistry,
    name: &str,
    options: ProxyOptions,
) -> i32 {
    let (catalog, _current, row, provider) = match load_row(registry, name).await {
        Ok(found) => found,
        Err(code) => return code,
    };
    if row.profile != Profile::Bare {
        return fail(
            EXIT_REFUSED,
            &format!("NOT_BARE: {name} was created with the omo profile"),
        );
    }
    let left = Duration::from_millis(
        u64::try_from(row.hard_deadline.saturating_sub(now_ms())).unwrap_or_default(),
    );
    let proxy = match options.proxy(left).await {
        Ok(proxy) => proxy,
        Err(error) => return fail(EXIT_FAILURE, &error),
    };
    let interrupt = interrupt_token();
    let spec = RunSpec {
        argv: Vec::new(),
        cwd: None,
        base_urls: options.base_urls,
        timeout: None,
    };
    let ready = || println!(". {}", proxy_tunnel::BOX_ENV_FILE);
    let (out, err) = (tokio::io::stdout(), tokio::io::stderr());
    let stop = interrupt.cancelled();
    let work = tunnelled(&row, &provider, proxy, spec, out, err, ready, stop);
    let code = match while_in_use(&catalog, name, work).await {
        Ok(Outcome::Interrupted) => EXIT_OK,
        Ok(outcome) => exit_code(outcome),
        Err(error) => fail(EXIT_FAILURE, &error),
    };
    sweep_after(registry, &catalog).await;
    code
}

/// Open this provider's channel and drive one session over it.
#[allow(clippy::too_many_arguments)]
async fn tunnelled<O, E>(
    row: &CatalogRow,
    provider: &Arc<dyn SandboxProvider>,
    proxy: Arc<CredentialProxy>,
    spec: RunSpec,
    stdout: O,
    stderr: E,
    ready: impl FnOnce(),
    interrupt: impl std::future::Future<Output = ()>,
) -> Result<Outcome, String>
where
    O: AsyncWrite + Unpin + Send + 'static,
    E: AsyncWrite + Unpin + Send + 'static,
{
    tokio::pin!(interrupt);
    let mut channel = tokio::select! {
        channel = open_channel(row, provider) => channel?,
        () = &mut interrupt => return Ok(Outcome::Interrupted),
    };
    let (reader, writer) = (channel.reader, channel.writer);
    let result = proxy_tunnel::run(
        reader, writer, proxy, spec, stdout, stderr, ready, interrupt,
    )
    .await;
    match (result, channel.ssh.as_mut()) {
        (Err(error), Some(ssh)) => {
            // ssh explains a refused or lost connection on its own stderr.
            let mut detail = String::new();
            if let Some(pipe) = ssh.stderr.as_mut() {
                let read = pipe.read_to_string(&mut detail);
                let _ = tokio::time::timeout(Duration::from_secs(5), read).await;
            }
            Err(format!("{error} {}", tail(&detail, 300)).trim().to_string())
        }
        (result, _) => result,
    }
}

struct Channel {
    reader: Box<dyn AsyncRead + Unpin + Send>,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
    /// Killed when dropped, which also ends the box half.
    ssh: Option<tokio::process::Child>,
}

async fn open_channel(
    row: &CatalogRow,
    provider: &Arc<dyn SandboxProvider>,
) -> Result<Channel, String> {
    let access = open_access(provider, row).await?;
    match &access.inner {
        #[cfg(unix)]
        AccessKind::Ssh { program, files } => {
            let mut ssh = tokio::process::Command::new(program)
                .arg("-T")
                .arg("-F")
                .arg(&files.conf)
                .arg(&files.alias)
                .arg(proxy_tunnel::stdin_loader())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                // Its own group: a terminal's Ctrl-C must reach the command through the tunnel,
                // not cut the tunnel first.
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| format!("cannot run ssh: {error}"))?;
            let mut writer = ssh.stdin.take().ok_or("ssh has no stdin")?;
            let reader = ssh.stdout.take().ok_or("ssh has no stdout")?;
            // A refused connection is reported by the session with ssh's own message.
            let _ = writer.write_all(proxy_tunnel::BOX_SCRIPT.as_bytes()).await;
            Ok(Channel {
                reader: Box::new(reader),
                writer: Box::new(writer),
                ssh: Some(ssh),
            })
        }
        AccessKind::Relay {
            provider,
            sandbox_id,
        } => {
            let stream = open_websocket(&access, provider, sandbox_id).await?;
            let (reader, writer) = tokio::io::split(stream);
            Ok(Channel {
                reader: Box::new(reader),
                writer: Box::new(writer),
                ssh: None,
            })
        }
    }
}

async fn open_websocket(
    access: &Access,
    provider: &Arc<dyn SandboxProvider>,
    sandbox_id: &str,
) -> Result<tokio::io::DuplexStream, String> {
    let home = access.home().await?;
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    // One port and token per session, so two commands on one box do not meet.
    let port = 20_000 + (uuid::Uuid::new_v4().as_u128() % 10_000) as u16;
    let token_file = format!(".ferryx-cloud/tunnel-{port}");
    let script = proxy_tunnel::BOX_SCRIPT.as_bytes().to_vec();
    access.push(&home, BOX_TUNNEL_SCRIPT, script, 0o600).await?;
    access
        .push(&home, &token_file, token.clone().into_bytes(), 0o600)
        .await?;
    let command = format!(
        "python3 {} --listen {port} {}",
        quote_posix(&format!("{home}/{BOX_TUNNEL_SCRIPT}")),
        quote_posix(&format!("{home}/{token_file}"))
    );
    let target = provider
        .open_tunnel(sandbox_id, port, &command)
        .await
        .map_err(|error| format!("cannot open the tunnel: {error}"))?;
    let deadline = Instant::now() + CONNECT_BUDGET;
    loop {
        let mut request = target
            .url
            .as_str()
            .into_client_request()
            .map_err(|error| format!("the provider returned an invalid tunnel URL: {error}"))?;
        for (name, value) in target
            .headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .chain([("x-ferryx-tunnel", token.as_str())])
        {
            let mut value = hyper::header::HeaderValue::from_str(value)
                .map_err(|_| format!("the value of {name} is not a header value"))?;
            value.set_sensitive(true);
            let name = hyper::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| error.to_string())?;
            request.headers_mut().insert(name, value);
        }
        match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => return Ok(proxy_tunnel::websocket_stream(socket)),
            Err(error) if Instant::now() >= deadline => {
                return Err(format!("cannot connect to the tunnel: {error}"))
            }
            Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn cli(words: &[&str]) -> Result<CloudCliCommand, String> {
        parse_cloud_cli(["ferryx-cli", "cloud"].iter().chain(words))
    }

    #[test]
    fn run_with_a_command_is_bare_and_run_with_a_prompt_is_not() {
        let parsed = cli(&[
            "run",
            "--provider",
            "auto",
            "--sync",
            ".",
            "--patch-out",
            "p.diff",
            "--timeout",
            "2m",
            "--secret",
            "openai",
            "--inject",
            "KEY@h.example:X-Key",
            "--",
            "make",
            "--json",
        ]);
        let Ok(CloudCliCommand::RunCommand(command)) = parsed else {
            panic!("{parsed:?}");
        };
        assert_eq!(command.provider, None);
        assert_eq!(command.timeout_secs, 120);
        assert_eq!(command.argv, ["make", "--json"]);
        assert!(!command.json);
        assert_eq!(command.proxy.secrets.len(), 2);

        assert!(matches!(
            cli(&["run", "--prompt", "hi"]),
            Ok(CloudCliCommand::Run { .. })
        ));
        for bad in [
            &["run", "--prompt", "hi", "--", "ls"][..],
            &["run", "--"],
            &["run", "--patch-out", "p", "--", "ls"],
            &["run", "--sync", ".", "--cwd", "/x", "--", "ls"],
            &[
                "run", "--secret", "openai", "--secret", "openai", "--", "ls",
            ],
        ] {
            assert!(cli(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn exec_and_proxy_take_credential_options() {
        let Ok(CloudCliCommand::Exec { proxy, argv, .. }) = cli(&[
            "exec", "b", "--secret", "github", "--cwd", "/w", "--", "git", "--cwd",
        ]) else {
            panic!("exec");
        };
        assert_eq!(proxy.secrets[0].env, "GITHUB_TOKEN");
        assert_eq!(proxy.cwd.as_deref(), Some("/w"));
        assert_eq!(argv, ["git", "--cwd"]);
        assert!(matches!(
            cli(&["proxy", "b", "--base-url"]),
            Ok(CloudCliCommand::Proxy { .. })
        ));
        assert!(cli(&["proxy", "b", "--nope"]).is_err());
    }

    #[test]
    fn every_provider_with_a_bare_channel_is_a_known_name() {
        let registry = registry_from_env();
        let bare: BTreeSet<&str> = registry
            .names()
            .into_iter()
            .filter(|name| {
                registry
                    .get(name)
                    .is_some_and(|found| found.supports_bare())
            })
            .collect();
        let expected = ["blaxel", "daytona", "daytona-alt", "e2b", "freestyle"];
        assert_eq!(bare, expected.into_iter().collect());
    }
}
