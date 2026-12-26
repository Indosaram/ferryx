//! Non-Tauri SSH Ferryx node/daemon installer helpers, shared by `daemon_route` and the
//! desktop's `cmd_ssh_install_ferryx_node` command.

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_ssh::runtime::RemoteExecutor;
use ferryx_ssh::SshHost;
use serde::{Deserialize, Serialize};

/// Wire code for every failure after the SSH install of a Ferryx node has started.
pub const SSH_NODE_INSTALL_FAILED: &str = "SSH_NODE_INSTALL_FAILED";
pub const NODE_INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
const NODE_INSTALL_STDERR_TAIL_BYTES: usize = 2000;
/// Remote exit status the install command uses when install.sh could not be downloaded.
const NODE_INSTALL_DOWNLOAD_EXIT: i64 = 97;
/// ssh(1) exits 255 when the connection itself failed.
const SSH_TRANSPORT_EXIT: i64 = 255;
const NODE_INSTALL_KEY_REDACTION: &str = "[REDACTED]";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshNodeEnrollment {
    pub account_id: String,
    pub machine_record_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshNodeService {
    pub supervised: bool,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Summary install.sh prints as its last JSON line with `--json`. Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshNodeInstallReport {
    pub cli_path: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrolled: Option<SshNodeEnrollment>,
    pub service: SshNodeService,
}

fn node_install_error(stage: &str, exit_code: Option<i64>, stderr_tail: String) -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(SSH_NODE_INSTALL_FAILED.to_string()),
        format!("Installing Ferryx over SSH failed during {stage}"),
    )
    .with_details(serde_json::json!({
        "stage": stage,
        "exitCode": exit_code,
        "stderrTail": stderr_tail,
    }))
}

/// Accepts an https origin, or http only for a loopback host. Returns it without a trailing slash.
pub fn validate_install_origin(origin: &str) -> Result<String, IpcError> {
    let invalid = |reason: &str| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            "Account origin must be an https URL (http is allowed only for loopback)",
        )
        .with_details(serde_json::json!({"stage": "origin", "reason": reason}))
    };
    let parsed = url::Url::parse(origin.trim()).map_err(|_| invalid("unparseable"))?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(invalid("unexpectedComponent"));
    }
    let loopback = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(invalid("missingHost")),
    };
    match parsed.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => return Err(invalid("scheme")),
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// The ssh stdin payload: the install key followed by one newline. The key never enters argv.
pub fn node_install_stdin(install_key: &str) -> Result<Vec<u8>, IpcError> {
    if install_key.is_empty() || install_key.chars().any(char::is_control) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "Install key must be a single non-empty line",
        )
        .with_details(serde_json::json!({"stage": "key"})));
    }
    let mut bytes = Vec::with_capacity(install_key.len() + 1);
    bytes.extend_from_slice(install_key.as_bytes());
    bytes.push(b'\n');
    Ok(bytes)
}

/// What the downloaded installer does after placing `ferryx-cli`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeInstallMode<'a> {
    /// Run `ferryx-cli up` with the install key read from the ssh stdin (account enrollment).
    Account,
    /// Install exactly `version` into `~/.ferryx/bin` and stop: no account, no key. The SSH
    /// login is the credential, and the caller starts the daemon with `service install`.
    DaemonOnly { version: &'a str },
}

/// Remote command that runs the public one-line installer (install.sh, or install.ps1 on a
/// PowerShell target) from a validated origin. The installer downloads and verifies the binary
/// against SHA256SUMS; this command only fetches the installer and passes its options.
///
/// On POSIX, install.sh is downloaded to a temp file (curl, else wget) rather than piped into
/// `sh -s`: a piped script would occupy sh's stdin, and `--key-stdin` must read the key line
/// from the ssh stdin instead. Output is redirected by the shell (`> "$1"`) rather than passed
/// via `curl -o` so snap-confined `curl` builds do not fail writing to `/tmp`; when the default
/// temp directory is full or unwritable (e.g. `ENOSPC` / `curl` exit 23), it falls back to a
/// private temp directory under `$HOME/.ferryx` and exports `TMPDIR` so `install.sh`'s own
/// download avoids the full `/tmp` as well. A failed installer download exits
/// [`NODE_INSTALL_DOWNLOAD_EXIT`].
pub fn node_install_command(
    executor: RemoteExecutor,
    origin: &str,
    mode: NodeInstallMode<'_>,
) -> String {
    let download = NODE_INSTALL_DOWNLOAD_EXIT;
    match executor {
        RemoteExecutor::Sh => {
            let quote = ferryx_ssh::direct::quote_posix;
            let script_url = quote(&format!("{origin}/install.sh"));
            let run = match mode {
                NodeInstallMode::Account => format!(
                    "FERRYX_ORIGIN={} sh \"$tmp\" --key-stdin --json",
                    quote(origin)
                ),
                NodeInstallMode::DaemonOnly { version } => format!(
                    "FERRYX_ORIGIN={} FERRYX_VERSION={} FERRYX_INSTALL_DIR=\"$HOME/.ferryx/bin\" \
                     sh \"$tmp\" --no-up </dev/null",
                    quote(origin),
                    quote(version)
                ),
            };
            format!(
                "dl() {{ \
                 if command -v curl >/dev/null 2>&1; then curl -fsSL {script_url} </dev/null > \"$1\"; \
                 elif command -v wget >/dev/null 2>&1; then wget -qO- {script_url} </dev/null > \"$1\"; \
                 else echo 'ferryx: curl or wget is required' >&2; exit {download}; fi; \
                 }}; \
                 tmp=$(mktemp 2>/dev/null || mktemp -t ferryx-install 2>/dev/null) || tmp=''; \
                 tmpd=''; \
                 trap 'if [ -n \"$tmp\" ]; then rm -f \"$tmp\"; fi; if [ -n \"$tmpd\" ]; then rm -rf \"$tmpd\"; fi' EXIT; \
                 rc=0; \
                 if [ -n \"$tmp\" ]; then dl \"$tmp\" || rc=$?; else rc=1; fi; \
                 if [ \"$rc\" -ne 0 ]; then \
                 case \"$rc\" in 1|2|3|23) \
                 [ -n \"$tmp\" ] && rm -f \"$tmp\"; tmp=''; \
                 if [ -n \"${{HOME:-}}\" ] && mkdir -p \"$HOME/.ferryx\" 2>/dev/null; then \
                 tmpd=$(mktemp -d \"$HOME/.ferryx/install.XXXXXX\" 2>/dev/null || TMPDIR=\"$HOME/.ferryx\" mktemp -d 2>/dev/null) || exit {download}; \
                 tmp=\"$tmpd/install.sh\"; \
                 TMPDIR=\"$tmpd\"; export TMPDIR; \
                 dl \"$tmp\" || exit {download}; \
                 else exit {download}; fi ;; \
                 *) exit {download} ;; \
                 esac; \
                 fi; \
                 {run}"
            )
        }
        RemoteExecutor::Powershell | RemoteExecutor::Pwsh => {
            let quote = |value: &str| format!("'{}'", value.replace('\'', "''"));
            let script_url = quote(&format!("{origin}/install.ps1"));
            let (env, args) = match mode {
                NodeInstallMode::Account => (String::new(), "-KeyStdin -Json"),
                NodeInstallMode::DaemonOnly { version } => (
                    format!(
                        "$env:FERRYX_VERSION={}; \
                         $env:FERRYX_INSTALL_DIR=(Join-Path $env:USERPROFILE '.ferryx\\bin'); ",
                        quote(version)
                    ),
                    "-NoUp",
                ),
            };
            // install.ps1 is run as a script block, its documented `irm | iex` form, so no
            // execution policy applies; `exit` in it ends this process with its exit code.
            executor.command(&format!(
                "try {{ [Net.ServicePointManager]::SecurityProtocol = \
                 [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12 }} catch {{ }}; \
                 try {{ $s=(Invoke-WebRequest -UseBasicParsing -Uri {script_url}).Content; \
                 if ($s -is [byte[]]) {{ $s=[Text.Encoding]::UTF8.GetString($s) }} }} \
                 catch {{ [Console]::Error.WriteLine('ferryx: could not download install.ps1: ' + $_.Exception.Message); exit {download} }}; \
                 $ErrorActionPreference='Continue'; $env:FERRYX_ORIGIN={origin}; {env}\
                 & ([scriptblock]::Create([string]$s)) {args}; exit $LASTEXITCODE",
                origin = quote(origin),
            ))
        }
    }
}

/// The version a target installs when it is published: the desktop's own.
pub fn node_install_version() -> &'static str {
    env!("FERRYX_APP_VERSION")
}

const RELEASES_API: &str = "https://api.github.com/repos/Indosaram/ferryx/releases?per_page=30";
const RELEASE_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Deserialize)]
struct PublishedRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

/// `own` when it is among `releases`, else the highest stable product version (`v<digits.dots>`).
/// GitHub's own "latest" is no substitute: an SDK or browser-engine release can hold it.
fn published_install_version(releases: &[PublishedRelease], own: &str) -> Option<String> {
    let stable = releases
        .iter()
        .filter(|release| !release.draft && !release.prerelease)
        .filter_map(|release| {
            let version = release.tag_name.strip_prefix('v')?;
            let parts = version
                .split('.')
                .map(|part| part.parse::<u32>().ok())
                .collect::<Option<Vec<_>>>()?;
            Some((parts, version))
        });
    let mut newest = None;
    for candidate in stable {
        if candidate.1 == own {
            return Some(own.to_string());
        }
        newest = newest.max(Some(candidate));
    }
    newest.map(|(_, version)| version.to_string())
}

/// The version to install on a target. A desktop build that was never released (a local or
/// ad-hoc build) has nothing to download under its own version, so its targets get the newest
/// stable release; the probe after the install still decides whether that CLI is usable. Only a
/// definite 404 leaves the desktop's version: when the origin cannot be asked from here, the
/// target may still reach it.
async fn resolve_install_version(origin: &str, releases_api: &str) -> Result<String, IpcError> {
    let own = node_install_version();
    let unresolved = |reason: String| node_install_error("release", None, reason);
    let client = reqwest::Client::builder()
        .user_agent(concat!("Ferryx/", env!("FERRYX_APP_VERSION")))
        .timeout(RELEASE_LOOKUP_TIMEOUT)
        .build()
        .map_err(|error| unresolved(error.to_string()))?;
    let checksums = client
        .get(format!("{origin}/download/SHA256SUMS?version={own}"))
        .send()
        .await;
    if !matches!(&checksums, Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND) {
        return Ok(own.to_string());
    }
    let releases = async {
        client
            .get(releases_api)
            .send()
            .await?
            .error_for_status()?
            .json::<Vec<PublishedRelease>>()
            .await
    }
    .await
    .map_err(|error| unresolved(error.to_string()))?;
    let version = published_install_version(&releases, own)
        .ok_or_else(|| unresolved("no stable release is published".to_string()))?;
    if version != own {
        tracing::info!(own, %version, "This build is not published; installing the newest release");
    }
    Ok(version)
}

/// Release origin for the no-account install: `FERRYX_ORIGIN` in the daemon's environment
/// (validated like the account origin), else the public relay.
pub fn daemon_install_origin() -> Result<String, IpcError> {
    match std::env::var("FERRYX_ORIGIN") {
        Ok(origin) if !origin.trim().is_empty() => validate_install_origin(&origin),
        _ => Ok(ferryx_remote_core::relay_url::DEFAULT_RELAY_URL.to_string()),
    }
}

/// Installs `ferryx-cli` ([`resolve_install_version`]) on `host` with no account, then registers
/// its user service. Failures are `SSH_NODE_INSTALL_FAILED` with stage `release`, `transport`,
/// `download`, `install` or `service`. `progress` is told each phase as it starts.
pub async fn install_ferryx_daemon(
    host: &SshHost,
    progress: impl Fn(&'static str),
) -> Result<(), IpcError> {
    let origin = daemon_install_origin()?;
    let executor = ferryx_ssh::runtime::detect(host)
        .await
        .map_err(|error| node_install_failure(error, ""))?
        .executor;
    progress("installing");
    let version = resolve_install_version(&origin, RELEASES_API).await?;
    let command = node_install_command(
        executor,
        &origin,
        NodeInstallMode::DaemonOnly { version: &version },
    );
    let plan = ferryx_ssh::direct::ssh_plan(host, command, false)
        .map_err(|error| node_install_failure(error, ""))?;
    ferryx_ssh::direct::bounded_output(&plan, NODE_INSTALL_TIMEOUT)
        .await
        .map_err(|error| node_install_failure(error, ""))?;
    progress("starting");
    crate::daemon_route::start_daemon(host)
        .await
        .map_err(|error| node_install_failure_at(error, "", "service"))
}

/// Redacts the key, then keeps the last [`NODE_INSTALL_STDERR_TAIL_BYTES`] bytes on a char boundary.
pub fn node_install_stderr_tail(stderr: &str, install_key: &str) -> String {
    let redacted = if install_key.is_empty() {
        stderr.to_string()
    } else {
        stderr.replace(install_key, NODE_INSTALL_KEY_REDACTION)
    };
    let mut start = redacted
        .len()
        .saturating_sub(NODE_INSTALL_STDERR_TAIL_BYTES);
    while !redacted.is_char_boundary(start) {
        start += 1;
    }
    redacted[start..].to_string()
}

/// Maps a structured `bounded_output_with_stdin` error to `SSH_NODE_INSTALL_FAILED`.
pub fn node_install_failure(error: IpcError, install_key: &str) -> IpcError {
    node_install_failure_at(error, install_key, "install")
}

/// [`node_install_failure`] for a remote command whose own failure is `command_stage`.
fn node_install_failure_at(error: IpcError, install_key: &str, command_stage: &str) -> IpcError {
    let details = error.details.as_ref();
    let exit_code = details
        .and_then(|details| details.get("exitCode"))
        .and_then(serde_json::Value::as_i64);
    let source_stage = details
        .and_then(|details| details.get("stage"))
        .and_then(serde_json::Value::as_str);
    let stderr = details
        .and_then(|details| details.get("stderr"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let stage = match (source_stage, exit_code) {
        (Some("execution"), Some(SSH_TRANSPORT_EXIT)) => "transport",
        (Some("execution"), Some(NODE_INSTALL_DOWNLOAD_EXIT)) => "download",
        (Some("execution"), _) => command_stage,
        _ => "transport",
    };
    node_install_error(
        stage,
        exit_code,
        node_install_stderr_tail(stderr, install_key),
    )
}

/// Parses the last stdout line that is a JSON object into the report.
pub fn parse_node_install_report(stdout: &[u8]) -> Result<SshNodeInstallReport, IpcError> {
    let text = std::str::from_utf8(stdout)
        .map_err(|_| node_install_error("parse", Some(0), String::new()))?;
    let last = text
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find_map(
            |line| match serde_json::from_str::<serde_json::Value>(line) {
                Ok(value @ serde_json::Value::Object(_)) => Some(value),
                _ => None,
            },
        )
        .ok_or_else(|| node_install_error("parse", Some(0), String::new()))?;
    serde_json::from_value(last).map_err(|_| node_install_error("parse", Some(0), String::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KEY: &str = "fxk_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn node_install_code(error: &IpcError) -> Option<&str> {
        match &error.code {
            IpcErrorCode::Custom(code) => Some(code.as_str()),
            _ => None,
        }
    }

    fn detail<'a>(error: &'a IpcError, key: &str) -> Option<&'a serde_json::Value> {
        error.details.as_ref().and_then(|details| details.get(key))
    }

    fn account_install_command(origin: &str) -> String {
        node_install_command(RemoteExecutor::Sh, origin, NodeInstallMode::Account)
    }

    #[test]
    fn node_install_command_never_contains_the_key() {
        let origin = validate_install_origin("https://ferryx.dev/").expect("https origin");
        let command = account_install_command(&origin);
        assert!(!command.contains(TEST_KEY));
        assert!(!command.contains("fxk_"));
        assert!(command.contains("--key-stdin --json"));
        assert!(command.contains("command -v curl >/dev/null 2>&1"));
        assert!(command.contains("wget -qO"));
        let input = node_install_stdin(TEST_KEY).expect("key stdin");
        assert_eq!(input, format!("{TEST_KEY}\n").into_bytes());
    }

    #[test]
    fn node_install_command_quotes_the_origin() {
        let origin = validate_install_origin("https://ferryx.dev").expect("https origin");
        let command = account_install_command(&origin);
        assert!(command.contains("FERRYX_ORIGIN='https://ferryx.dev' sh"));
        assert!(command.contains("curl -fsSL 'https://ferryx.dev/install.sh'"));
        let tricky = "https://ex.test/a'b";
        let quoted = account_install_command(tricky);
        assert!(quoted.contains("FERRYX_ORIGIN='https://ex.test/a'\\''b' sh"));
    }

    fn decode_powershell(command: &str) -> String {
        use base64::Engine as _;
        let encoded = command.rsplit(' ').next().expect("encoded command");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("base64");
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16(&units).expect("utf-16")
    }

    #[test]
    fn daemon_install_command_sh_pins_the_version_without_an_account() {
        let command = node_install_command(
            RemoteExecutor::Sh,
            "https://relay.ferryx.dev",
            NodeInstallMode::DaemonOnly {
                version: "2026.1216.1",
            },
        );
        assert!(command.contains("curl -fsSL 'https://relay.ferryx.dev/install.sh'"));
        assert!(command.contains("wget -qO"));
        assert!(command.contains(
            "FERRYX_ORIGIN='https://relay.ferryx.dev' FERRYX_VERSION='2026.1216.1' \
             FERRYX_INSTALL_DIR=\"$HOME/.ferryx/bin\" sh \"$tmp\" --no-up </dev/null"
        ));
        // No curl and no wget is the download stage, like a failed fetch.
        assert!(command.contains("else echo 'ferryx: curl or wget is required' >&2; exit 97; fi"));
        for absent in ["--key", "--json", "FERRYX_INSTALL_KEY", " up", "fxk_"] {
            assert!(!command.contains(absent), "{absent}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn node_install_command_sh_falls_back_to_home_when_primary_tmp_fails_with_curl_23() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::{Command, Stdio};

        let root = tempfile::tempdir().expect("tempdir");
        let bin = root.path().join("bin");
        let primary_tmp = root.path().join("full-tmp");
        let home = root.path().join("home");
        let marker = root.path().join("observed.txt");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&primary_tmp).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        // Fake curl: simulate ENOSPC / snap confinement (exit 23) when TMPDIR points at the
        // full primary temp mount, and serve an installer script once TMPDIR falls back to $HOME.
        let curl_path = bin.join("curl");
        let curl_script = format!(
            "#!/bin/sh\n\
             case \"${{TMPDIR:-}}\" in\n\
               \"{home}\"/.ferryx/*)\n\
                 cat <<'EOF'\n\
#!/bin/sh\n\
IFS= read -r key\n\
printf 'TMPDIR=%s\\nKEY=%s\\nARGS=%s\\n' \"$TMPDIR\" \"$key\" \"$*\" > \"{marker}\"\n\
EOF\n\
                 exit 0 ;;\n\
               *)\n\
                 echo 'curl: (23) Failure writing output to destination, passed 15910 returned 0' >&2\n\
                 exit 23 ;;\n\
             esac\n",
            home = home.display(),
            marker = marker.display(),
        );
        std::fs::write(&curl_path, curl_script).unwrap();
        let mut perms = std::fs::metadata(&curl_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&curl_path, perms).unwrap();

        let command = account_install_command("https://relay.ferryx.dev");
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("TMPDIR", &primary_tmp)
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&node_install_stdin(TEST_KEY).unwrap())
            .unwrap();
        let output = child.wait_with_output().expect("wait sh");
        assert!(
            output.status.success(),
            "expected fallback install to succeed, status={:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );

        let observed = std::fs::read_to_string(&marker).expect("installer ran");
        let expected_prefix = format!("TMPDIR={}/.ferryx/install.", home.display());
        assert!(
            observed.contains(&expected_prefix),
            "installer must inherit fallback TMPDIR: {observed}"
        );
        assert!(
            observed.contains(&format!("KEY={TEST_KEY}")),
            "curl fallback must preserve stdin for --key-stdin: {observed}"
        );
        assert!(observed.contains("ARGS=--key-stdin --json"), "{observed}");

        // EXIT trap must remove both the failed primary temp file and the fallback temp directory.
        let primary_leftovers: Vec<_> = std::fs::read_dir(&primary_tmp)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            primary_leftovers.is_empty(),
            "primary temp file leaked: {primary_leftovers:?}"
        );
        let fallback_leftovers: Vec<_> = std::fs::read_dir(home.join(".ferryx"))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            fallback_leftovers.is_empty(),
            "fallback temp dir leaked: {fallback_leftovers:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn node_install_command_sh_does_not_retry_http_errors_and_exits_download_code() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::Command;

        let root = tempfile::tempdir().expect("tempdir");
        let bin = root.path().join("bin");
        let primary_tmp = root.path().join("tmp");
        let home = root.path().join("home");
        let calls = root.path().join("calls");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&primary_tmp).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let curl_path = bin.join("curl");
        std::fs::write(
            &curl_path,
            format!(
                "#!/bin/sh\necho call >> \"{}\"\necho 'curl: (22) 404' >&2\nexit 22\n",
                calls.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&curl_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&curl_path, perms).unwrap();

        let command = node_install_command(
            RemoteExecutor::Sh,
            "https://relay.ferryx.dev",
            NodeInstallMode::DaemonOnly {
                version: "2026.1216.1",
            },
        );
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(&command)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("TMPDIR", &primary_tmp)
            .env("HOME", &home)
            .output()
            .expect("run sh");
        assert_eq!(
            output.status.code(),
            Some(NODE_INSTALL_DOWNLOAD_EXIT as i32)
        );
        let count = std::fs::read_to_string(&calls)
            .expect("curl called")
            .lines()
            .count();
        assert_eq!(
            count, 1,
            "HTTP 404 (exit 22) must not trigger temp-dir retry"
        );
    }

    #[test]
    fn daemon_install_command_powershell_runs_install_ps1_without_an_account() {
        for executor in [RemoteExecutor::Powershell, RemoteExecutor::Pwsh] {
            let command = node_install_command(
                executor,
                "https://ex.test/a'b",
                NodeInstallMode::DaemonOnly {
                    version: "2026.1216.1",
                },
            );
            assert!(command.contains(" -EncodedCommand "));
            let script = decode_powershell(&command);
            assert!(script.contains("-Uri 'https://ex.test/a''b/install.ps1'"));
            assert!(script.contains("exit 97"));
            assert!(script.contains("$env:FERRYX_ORIGIN='https://ex.test/a''b';"));
            assert!(script.contains("$env:FERRYX_VERSION='2026.1216.1';"));
            assert!(script
                .contains("$env:FERRYX_INSTALL_DIR=(Join-Path $env:USERPROFILE '.ferryx\\bin');"));
            assert!(
                script.contains("& ([scriptblock]::Create([string]$s)) -NoUp; exit $LASTEXITCODE")
            );
            assert!(!script.contains("-KeyStdin") && !script.contains("FERRYX_INSTALL_KEY"));
        }
        let account = decode_powershell(&node_install_command(
            RemoteExecutor::Pwsh,
            "https://relay.ferryx.dev",
            NodeInstallMode::Account,
        ));
        assert!(account.contains("-KeyStdin -Json"));
        assert!(!account.contains("FERRYX_VERSION"));
    }

    #[test]
    fn daemon_install_pins_the_desktop_version_in_the_installer_grammar() {
        let version = node_install_version();
        assert_eq!(version, env!("FERRYX_APP_VERSION"));
        assert!(version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())));
    }

    fn release(tag: &str, draft: bool, prerelease: bool) -> serde_json::Value {
        serde_json::json!({ "tag_name": tag, "draft": draft, "prerelease": prerelease })
    }

    /// Serves the checksum endpoint with `checksums` and the release list, as origin and API.
    async fn release_server(
        checksums: axum::http::StatusCode,
        releases: serde_json::Value,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::routing::get;
        let app = axum::Router::new()
            .route(
                "/download/SHA256SUMS",
                get(move || async move { checksums }),
            )
            .route(
                "/releases",
                get(move || async move { axum::Json(releases) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, server)
    }

    #[tokio::test]
    async fn unpublished_build_installs_the_newest_stable_release() {
        let (origin, server) = release_server(
            axum::http::StatusCode::NOT_FOUND,
            serde_json::json!([
                release("browser-engine-156.2.0", false, false),
                release("v2099.1301.1", true, false),
                release("v2099.1300.1", false, true),
                release("v2099.900.2", false, false),
                release("v2099.1216.2", false, false),
                release("v2099.1216.1", false, false),
            ]),
        )
        .await;
        let version = resolve_install_version(&origin, &format!("{origin}/releases")).await;
        server.abort();
        assert_eq!(version.unwrap(), "2099.1216.2");
    }

    #[tokio::test]
    async fn install_keeps_the_desktop_version_unless_it_is_definitely_unpublished() {
        let own_tag = format!("v{}", node_install_version());
        for (status, releases) in [
            (axum::http::StatusCode::OK, serde_json::json!([])),
            (axum::http::StatusCode::BAD_GATEWAY, serde_json::json!([])),
            // A mirror without this version while GitHub has it: install.sh falls back there.
            (
                axum::http::StatusCode::NOT_FOUND,
                serde_json::json!([
                    release("v2099.1216.2", false, false),
                    release(&own_tag, false, false)
                ]),
            ),
        ] {
            let (origin, server) = release_server(status, releases).await;
            let version = resolve_install_version(&origin, &format!("{origin}/releases")).await;
            server.abort();
            assert_eq!(version.unwrap(), node_install_version(), "{status}");
        }
    }

    #[tokio::test]
    async fn unpublished_build_without_any_stable_release_fails_at_the_release_stage() {
        let (origin, server) =
            release_server(axum::http::StatusCode::NOT_FOUND, serde_json::json!([])).await;
        let error = resolve_install_version(&origin, &format!("{origin}/releases"))
            .await
            .unwrap_err();
        server.abort();
        assert_eq!(node_install_code(&error), Some(SSH_NODE_INSTALL_FAILED));
        assert_eq!(
            detail(&error, "stage").and_then(|v| v.as_str()),
            Some("release")
        );
    }

    #[test]
    fn service_failure_after_install_is_the_service_stage() {
        let error = node_install_failure_at(
            IpcError::new(IpcErrorCode::IoError, "failed").with_details(serde_json::json!({
                "stage": "execution",
                "exitCode": 1,
                "stderr": "service install failed",
            })),
            "",
            "service",
        );
        assert_eq!(node_install_code(&error), Some(SSH_NODE_INSTALL_FAILED));
        assert_eq!(
            detail(&error, "stage").and_then(|v| v.as_str()),
            Some("service")
        );
    }

    #[test]
    fn node_install_origin_rejects_non_https() {
        for origin in [
            "http://ferryx.dev",
            "ftp://ferryx.dev",
            "ferryx.dev",
            "https://user@ferryx.dev",
            "https://ferryx.dev/?x=1",
            "file:///etc/passwd",
        ] {
            let error = validate_install_origin(origin).expect_err(origin);
            assert_eq!(error.code, IpcErrorCode::InvalidArgument, "{origin}");
        }
        assert_eq!(
            validate_install_origin("http://127.0.0.1:8787/").unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            validate_install_origin("http://localhost:3000").unwrap(),
            "http://localhost:3000"
        );
    }

    #[test]
    fn node_install_stdin_rejects_empty_or_multiline_keys() {
        assert!(node_install_stdin("").is_err());
        assert!(node_install_stdin("fxk_a\nrm -rf /").is_err());
    }

    #[test]
    fn node_install_report_uses_last_json_line_after_noise() {
        let stdout = b"Downloading ferryx-cli...\n{\"progress\":1}\nnot json {\n\
{\"cliPath\":\"/home/u/.local/bin/ferryx-cli\",\"version\":\"2026.1023.1\",\
\"enrolled\":{\"accountId\":\"acc_1\",\"machineRecordId\":\"m_1\",\"extra\":true},\
\"service\":{\"supervised\":false,\"backend\":\"detached\",\"reason\":\"no systemd\",\"pid\":42},\
\"relayOrigin\":\"https://relay.ferryx.dev\"}\n\n";
        let report = parse_node_install_report(stdout).expect("report");
        assert_eq!(report.cli_path, "/home/u/.local/bin/ferryx-cli");
        assert_eq!(report.version, "2026.1023.1");
        assert_eq!(
            report.enrolled,
            Some(SshNodeEnrollment {
                account_id: "acc_1".into(),
                machine_record_id: "m_1".into(),
            })
        );
        assert!(!report.service.supervised);
        assert_eq!(report.service.backend, "detached");
        assert_eq!(report.service.reason.as_deref(), Some("no systemd"));
    }

    #[test]
    fn node_install_report_without_json_is_a_typed_parse_error() {
        let error = parse_node_install_report(b"installed\nall good\n").expect_err("no json");
        assert_eq!(node_install_code(&error), Some(SSH_NODE_INSTALL_FAILED));
        assert_eq!(
            detail(&error, "stage").and_then(|v| v.as_str()),
            Some("parse")
        );
        let wrong_shape = parse_node_install_report(b"{\"version\":\"1\"}\n").expect_err("shape");
        assert_eq!(
            node_install_code(&wrong_shape),
            Some(SSH_NODE_INSTALL_FAILED)
        );
    }

    #[test]
    fn node_install_failure_redacts_key_and_bounds_stderr_tail() {
        let stderr = format!("{}error: key {TEST_KEY} was rejected", "x".repeat(5000));
        let source = IpcError::new(IpcErrorCode::IoError, "SSH command failed (exit 3)")
            .with_details(serde_json::json!({
                "stage": "execution",
                "exitCode": 3,
                "stderr": stderr,
            }));
        let error = node_install_failure(source, TEST_KEY);
        assert_eq!(node_install_code(&error), Some(SSH_NODE_INSTALL_FAILED));
        assert_eq!(
            detail(&error, "stage").and_then(|v| v.as_str()),
            Some("install")
        );
        assert_eq!(detail(&error, "exitCode").and_then(|v| v.as_i64()), Some(3));
        let tail = detail(&error, "stderrTail")
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(tail.len() <= 2000);
        assert!(!tail.contains(TEST_KEY));
        assert!(tail.ends_with("error: key [REDACTED] was rejected"));
        assert!(!serde_json::to_string(&error).unwrap().contains(TEST_KEY));
    }

    #[test]
    fn node_install_failure_classifies_transport_and_download() {
        let transport = node_install_failure(
            ferryx_ssh::runtime::error(
                IpcErrorCode::IoError,
                "transport",
                "SSH operation timed out",
            ),
            TEST_KEY,
        );
        assert_eq!(
            detail(&transport, "stage").and_then(|v| v.as_str()),
            Some("transport")
        );
        let download = node_install_failure(
            IpcError::new(IpcErrorCode::IoError, "failed").with_details(serde_json::json!({
                "stage": "execution",
                "exitCode": 97,
                "stderr": "curl: (22) 404",
            })),
            TEST_KEY,
        );
        assert_eq!(
            detail(&download, "stage").and_then(|v| v.as_str()),
            Some("download")
        );
    }
}
