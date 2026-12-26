//! Which host gets which credential, and in what shape.
//!
//! A binding names an environment variable, the hosts its value may be sent to, and how it is
//! injected. The box only ever sees the variable set to a placeholder; [`super::credential_proxy`]
//! puts the real value on a request that matched a binding here.

use std::sync::Arc;
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

/// Longest a `HostCommand` may take to print its credential.
const HOST_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// Below this, redacting the value from replies would damage unrelated text.
const MIN_SECRET_LEN: usize = 8;
/// Marks a binding whose upstream really speaks plain HTTP.
const CLEARTEXT: &str = "http://";
/// Re-resolve this long before a stated expiry, so a request never leaves with a dying token.
const EXPIRY_MARGIN: Duration = Duration::from_secs(30);

/// Where the real value comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A variable of this process, named by the operator.
    HostEnv(String),
    /// An argv run on this host without a shell.
    HostCommand(Vec<String>),
    /// A vault item, resolved by the daemon for this run.
    Vault(String),
}

/// How the value goes on the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Injection {
    Header { name: String, prefix: String },
    Basic { user: String },
    Query { name: String },
}

impl Injection {
    fn describe(&self) -> String {
        match self {
            Injection::Header { name, .. } => format!("header {name}"),
            Injection::Basic { .. } => "HTTP Basic".into(),
            Injection::Query { name } => format!("query {name}"),
        }
    }
}

/// `host`, `*.host`, or either with `:port`; without a port, 443. The upstream is called over HTTPS
/// on every port unless the operator wrote `http://` in front (then the default port is 80).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPattern {
    pub tls: bool,
    pub host: String,
    pub port: u16,
}

impl std::fmt::Display for HostPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = if self.tls { "https" } else { "http" };
        write!(f, "{scheme}://{}:{}", self.host, self.port)
    }
}

impl HostPattern {
    fn parse(text: &str) -> Result<Self, String> {
        let (tls, target) = match text.strip_prefix(CLEARTEXT) {
            Some(target) => (false, target),
            None => (true, text),
        };
        let (host, port) = match target.rsplit_once(':') {
            Some((host, port)) => (
                host,
                port.parse()
                    .map_err(|_| format!("invalid port in `{text}`"))?,
            ),
            None => (target, if tls { 443 } else { 80 }),
        };
        let name = host.strip_prefix("*.").unwrap_or(host);
        let valid = !name.is_empty()
            && port != 0
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
        if !valid {
            return Err(format!("invalid host `{text}`"));
        }
        Ok(Self {
            tls,
            host: host.to_ascii_lowercase(),
            port,
        })
    }

    /// The vault broker's rule: exact, or a `*.` suffix that needs at least one more label.
    pub fn matches(&self, host: &str, port: u16) -> bool {
        let host = host.to_ascii_lowercase();
        port == self.port
            && match self.host.strip_prefix("*.") {
                Some(suffix) => host
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.')),
                None => host == self.host,
            }
    }
}

/// One credential of a run, with every host it is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretSpec {
    pub env: String,
    pub source: Source,
    pub rules: Vec<(HostPattern, Injection)>,
    /// `(variable, host[:port]/path)` for clients that ignore proxy settings.
    pub base_url: Option<(String, String)>,
}

fn bearer() -> Injection {
    Injection::Header {
        name: "authorization".into(),
        prefix: "Bearer ".into(),
    }
}

/// Variable, hosts with their shapes, and base URL of one built-in name.
fn preset(name: &str) -> Option<SecretSpec> {
    let header = |name: &str| Injection::Header {
        name: name.into(),
        prefix: String::new(),
    };
    let basic = |user: &str| Injection::Basic { user: user.into() };
    let (env, rules, base_url) = match name {
        "anthropic" => (
            "ANTHROPIC_API_KEY",
            vec![("api.anthropic.com", header("x-api-key"))],
            Some(("ANTHROPIC_BASE_URL", "api.anthropic.com")),
        ),
        "openai" => (
            "OPENAI_API_KEY",
            vec![("api.openai.com", bearer())],
            Some(("OPENAI_BASE_URL", "api.openai.com/v1")),
        ),
        "google" => (
            "GEMINI_API_KEY",
            vec![(
                "generativelanguage.googleapis.com",
                header("x-goog-api-key"),
            )],
            Some((
                "GOOGLE_GEMINI_BASE_URL",
                "generativelanguage.googleapis.com",
            )),
        ),
        "github" => (
            "GITHUB_TOKEN",
            vec![
                ("github.com", basic("x-access-token")),
                ("api.github.com", bearer()),
            ],
            None,
        ),
        "npm" => ("NPM_TOKEN", vec![("registry.npmjs.org", bearer())], None),
        "pypi" => (
            "TWINE_PASSWORD",
            vec![("upload.pypi.org", basic("__token__"))],
            None,
        ),
        _ => return None,
    };
    Some(SecretSpec {
        env: env.into(),
        source: Source::HostEnv(env.into()),
        rules: rules
            .into_iter()
            .map(|(host, injection)| {
                let pattern = HostPattern {
                    tls: true,
                    host: host.into(),
                    port: 443,
                };
                (pattern, injection)
            })
            .collect(),
        base_url: base_url.map(|(name, target)| (name.into(), target.into())),
    })
}

/// `--secret <preset>[=vault:<item>]` or `--secret ENV@host...=vault:<item>`.
pub fn parse_secret(text: &str) -> Result<SecretSpec, String> {
    let (target, source) = match text.split_once('=') {
        Some((target, source)) => {
            let item = source
                .strip_prefix("vault:")
                .filter(|item| !item.is_empty())
                .ok_or_else(|| format!("--secret `{target}`: the source must be `vault:<item>`"))?;
            (target, Some(Source::Vault(item.into())))
        }
        None => (text, None),
    };
    if target.contains('@') {
        let source =
            source.ok_or_else(|| format!("--secret `{target}` needs a source: `=vault:<item>`"))?;
        return parse_target(target, source);
    }
    let mut spec = preset(target).ok_or_else(|| {
        format!("unknown --secret `{target}`: use anthropic, openai, google, github, npm, pypi or ENV@host=vault:<item>")
    })?;
    if let Some(source) = source {
        spec.source = source;
    }
    Ok(spec)
}

/// `--inject ENV@[http://]host[:port][,host...][:<shape>]`: the value of this process's own `ENV`.
pub fn parse_inject(text: &str) -> Result<SecretSpec, String> {
    let env = text.split('@').next().unwrap_or_default().to_string();
    parse_target(text, Source::HostEnv(env))
}

/// `--inject-cmd ENV@host...=<command>`: a JSON array, or words split on spaces. Never a shell.
pub fn parse_inject_command(text: &str) -> Result<SecretSpec, String> {
    let (target, command) = text
        .split_once('=')
        .ok_or("--inject-cmd needs `ENV@host=<command>`")?;
    let argv: Vec<String> = if command.trim_start().starts_with('[') {
        serde_json::from_str(command)
            .map_err(|_| "--inject-cmd: the command is not a JSON array of strings")?
    } else {
        command.split_whitespace().map(str::to_string).collect()
    };
    if argv.is_empty() {
        return Err("--inject-cmd: the command is empty".into());
    }
    parse_target(target, Source::HostCommand(argv))
}

/// `ENV@host[:port][,host[:port]...][:shape]`, where any host may start with `http://` and shape is
/// `Header[:Prefix]`, `basic[:user]` or `query:<name>`. The default is
/// `Authorization: Bearer <value>`.
fn parse_target(text: &str, source: Source) -> Result<SecretSpec, String> {
    let (env, rest) = text
        .split_once('@')
        .ok_or_else(|| format!("`{text}`: expected ENV@host"))?;
    let valid_env = !env.starts_with(|c: char| c.is_ascii_digit())
        && !env.is_empty()
        && env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid_env {
        return Err(format!("invalid variable name `{env}`"));
    }
    let (first_hosts, last) = match rest.rsplit_once(',') {
        // A comma can only separate hosts, so the shape is looked for after the last one.
        Some((hosts, last)) => (hosts.split(',').collect(), last),
        None => (Vec::new(), rest),
    };
    // The marker's own colon does not separate a port or a shape.
    let (marker, last) = match last.strip_prefix(CLEARTEXT) {
        Some(last) => (CLEARTEXT, last),
        None => ("", last),
    };
    let mut parts = last.splitn(2, ':');
    let mut last_host = format!("{marker}{}", parts.next().unwrap_or_default());
    let mut shape = parts.next();
    if let Some(text) = shape {
        let (head, tail) = match text.split_once(':') {
            Some((head, tail)) => (head, Some(tail)),
            None => (text, None),
        };
        if !head.is_empty() && head.bytes().all(|byte| byte.is_ascii_digit()) {
            last_host = format!("{last_host}:{head}");
            shape = tail;
        }
    }
    let injection = match shape {
        None => bearer(),
        Some(shape) => {
            let (kind, argument) = match shape.split_once(':') {
                Some((kind, argument)) => (kind, Some(argument)),
                None => (shape, None),
            };
            match (kind, argument) {
                ("basic", user) => Injection::Basic {
                    user: user.unwrap_or("x-access-token").into(),
                },
                ("query", Some(name)) if !name.is_empty() => Injection::Query { name: name.into() },
                ("query", _) => return Err("`query` needs a name: query:<name>".into()),
                (name, prefix) => {
                    hyper::header::HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| format!("invalid header name `{name}`"))?;
                    Injection::Header {
                        name: name.to_ascii_lowercase(),
                        prefix: prefix.unwrap_or_default().into(),
                    }
                }
            }
        }
    };
    let rules = first_hosts
        .into_iter()
        .chain([last_host.as_str()])
        .map(|host| Ok((HostPattern::parse(host)?, injection.clone())))
        .collect::<Result<Vec<_>, String>>()?;
    Ok(SecretSpec {
        env: env.into(),
        source,
        rules,
        base_url: None,
    })
}

/// A resolved value and when it stops being usable.
struct Resolved {
    value: Zeroizing<String>,
    expires_at: Option<Instant>,
    generation: u64,
}

/// One credential of a live run: its rules, its placeholder and its current value.
pub struct Credential {
    pub spec: SecretSpec,
    pub placeholder: String,
    ttl: Duration,
    /// Held across a refresh, so concurrent requests share one run of the source.
    current: tokio::sync::Mutex<Option<Resolved>>,
    /// Every value this run has used: a reply to an old token may still echo it.
    seen: std::sync::Mutex<Vec<Zeroizing<String>>>,
}

impl Credential {
    pub fn new(spec: SecretSpec, ttl: Duration) -> Arc<Self> {
        let placeholder = format!(
            "fxph_{}_{}",
            spec.env.to_ascii_lowercase(),
            uuid::Uuid::new_v4().simple()
        );
        Arc::new(Self {
            spec,
            placeholder,
            ttl,
            current: tokio::sync::Mutex::new(None),
            seen: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub fn rule_for(&self, host: &str, port: u16) -> Option<&(HostPattern, Injection)> {
        self.spec
            .rules
            .iter()
            .find(|(pattern, _)| pattern.matches(host, port))
    }

    /// Whether a rejected value can be replaced without asking the owner again.
    pub fn refreshable(&self) -> bool {
        matches!(self.spec.source, Source::HostCommand(_))
    }

    /// The current value and its generation. `rejected` names a generation an upstream refused:
    /// it is replaced once, and callers that failed on the same one share the replacement.
    pub async fn value(&self, rejected: Option<u64>) -> Result<(Zeroizing<String>, u64), String> {
        let mut current = self.current.lock().await;
        if let Some(found) = current.as_ref() {
            let fresh = found.expires_at.is_none_or(|at| Instant::now() < at);
            if fresh && rejected != Some(found.generation) {
                return Ok((found.value.clone(), found.generation));
            }
        }
        let generation = current.as_ref().map_or(1, |found| found.generation + 1);
        let (value, lifetime) = resolve(&self.spec, self.ttl)
            .await
            .map_err(|error| format!("cannot resolve {}: {error}", self.spec.env))?;
        if value.len() < MIN_SECRET_LEN || value.bytes().any(|byte| !(0x20..=0x7e).contains(&byte))
        {
            return Err(format!(
                "{} is not usable: a value needs at least {MIN_SECRET_LEN} printable ASCII characters",
                self.spec.env
            ));
        }
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(value.clone());
        *current = Some(Resolved {
            value: value.clone(),
            expires_at: lifetime
                .map(|lifetime| Instant::now() + lifetime.saturating_sub(EXPIRY_MARGIN)),
            generation,
        });
        Ok((value, generation))
    }

    pub fn seen(&self) -> Vec<Zeroizing<String>> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

async fn resolve(
    spec: &SecretSpec,
    ttl: Duration,
) -> Result<(Zeroizing<String>, Option<Duration>), String> {
    match &spec.source {
        Source::HostEnv(name) => std::env::var(name)
            .map(|value| (Zeroizing::new(value), None))
            .map_err(|_| format!("{name} is not set on this host")),
        Source::HostCommand(argv) => host_command(argv).await,
        Source::Vault(item) => vault_item(spec, item, ttl).await,
    }
}

/// Run the operator's command. Its output is the credential, so no error quotes any of it.
async fn host_command(argv: &[String]) -> Result<(Zeroizing<String>, Option<Duration>), String> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply {
        value: String,
        expires_at: Option<String>,
    }
    let run = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(HOST_COMMAND_TIMEOUT, run)
        .await
        .map_err(|_| format!("`{}` did not finish in time", argv[0]))?
        .map_err(|error| format!("cannot run `{}`: {error}", argv[0]))?;
    if !output.status.success() {
        return Err(format!("`{}` exited with {}", argv[0], output.status));
    }
    let text = Zeroizing::new(
        String::from_utf8(output.stdout)
            .map_err(|_| format!("`{}` did not print text", argv[0]))?,
    );
    if !text.trim_start().starts_with('{') {
        return Ok((Zeroizing::new(text.trim().to_string()), None));
    }
    let reply: Reply = serde_json::from_str(&text)
        .map_err(|_| format!("`{}` printed JSON without a string `value`", argv[0]))?;
    let lifetime = reply
        .expires_at
        .map(|at| {
            let at =
                time::OffsetDateTime::parse(&at, &time::format_description::well_known::Rfc3339)
                    .map_err(|_| format!("`{}`: expiresAt is not RFC 3339", argv[0]))?;
            Ok::<_, String>(
                Duration::try_from(at - time::OffsetDateTime::now_utc()).unwrap_or_default(),
            )
        })
        .transpose()?;
    Ok((Zeroizing::new(reply.value), lifetime))
}

async fn vault_item(
    spec: &SecretSpec,
    item: &str,
    ttl: Duration,
) -> Result<(Zeroizing<String>, Option<Duration>), String> {
    use ferryx_daemon_client::daemon::protocol::{DaemonRequest, DaemonResponse};
    let shapes: Vec<String> = spec.rules.iter().map(|(_, how)| how.describe()).collect();
    let hosts: Vec<&str> = spec.rules.iter().map(|(at, _)| at.host.as_str()).collect();
    let targets: Vec<String> = spec.rules.iter().map(|(at, _)| at.to_string()).collect();
    let op = serde_json::json!({
        "method": "cloud.run_secret",
        "params": {
            "item": item,
            // A daemon older than `targets` reads only `hosts`.
            "hosts": hosts,
            "targets": targets,
            "injection": shapes.join(", "),
            "ttl_seconds": ttl.as_secs(),
        },
    });
    let reply = ferryx_daemon_client::daemon::client::DaemonClient::<
        ferryx_daemon_client::daemon::client::RegisteredLifecycle,
    >::new()
        .send_request_one_shot(DaemonRequest::VaultOwnerV1 { op })
        .await
        .map_err(|error| error.message)?;
    match reply {
        DaemonResponse::VaultOwnerV1Ok { result } => {
            let value = result["value"]
                .as_str()
                .ok_or("the vault returned no value")?;
            let lifetime = result["ttlSeconds"].as_u64().map(Duration::from_secs);
            Ok((Zeroizing::new(value.to_string()), lifetime))
        }
        DaemonResponse::Error { message, .. } => Err(message),
        // The unexpected reply is not quoted: it may hold a value.
        _ => Err("the daemon does not answer vault run requests; update it".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_reads_hosts_ports_and_every_shape() {
        let spec = parse_inject("TOKEN@a.example.com,*.b.example.com:8443:X-Key:Token ").unwrap();
        assert_eq!(spec.source, Source::HostEnv("TOKEN".into()));
        assert_eq!(spec.rules.len(), 2);
        assert_eq!(spec.rules[0].0.port, 443);
        assert_eq!(spec.rules[1].0.port, 8443);
        let header = Injection::Header {
            name: "x-key".into(),
            prefix: "Token ".into(),
        };
        assert_eq!(spec.rules[1].1, header);
        let mixed = parse_inject("T@http://a.example,*.b.example:8443,http://c.example:81:X-Key");
        let targets: Vec<String> = mixed
            .unwrap()
            .rules
            .iter()
            .map(|(at, _)| at.to_string())
            .collect();
        assert_eq!(
            targets,
            [
                "http://a.example:80",
                "https://*.b.example:8443",
                "http://c.example:81"
            ]
        );
        let shape = |text: &str| parse_inject(text).unwrap().rules[0].1.clone();
        assert_eq!(shape("T@h.example"), bearer());
        assert_eq!(shape("T@h.example:80"), bearer());
        assert_eq!(shape("T@http://h.example"), bearer());
        assert_eq!(
            shape("T@http://h.example:basic:me"),
            Injection::Basic { user: "me".into() }
        );
        assert_eq!(
            shape("T@h.example:basic:me"),
            Injection::Basic { user: "me".into() }
        );
        assert_eq!(
            shape("T@h.example:query:key"),
            Injection::Query { name: "key".into() }
        );
        for bad in [
            "T",
            "@h",
            "1T@h",
            "T@",
            "T@h/x",
            "T@http://",
            "T@https://h",
            "T@*.",
            "T@h:query",
            "T@h:bad name",
        ] {
            assert!(parse_inject(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_wildcard_needs_a_label_and_the_exact_port() {
        let pattern = HostPattern::parse("*.example.com").unwrap();
        assert!(pattern.matches("API.example.com", 443));
        assert!(!pattern.matches("example.com", 443));
        assert!(!pattern.matches("evilexample.com", 443));
        assert!(!pattern.matches("api.example.com", 8443));
    }

    #[test]
    fn a_secret_is_a_preset_or_a_vault_target() {
        let spec = parse_secret("github=vault:GitHub token").unwrap();
        assert_eq!(spec.source, Source::Vault("GitHub token".into()));
        assert_eq!(spec.rules.len(), 2);
        assert!(parse_secret("nope").is_err());
        assert!(parse_secret("T@h.example").is_err());
        // A mistyped source may be the secret itself, so it is not echoed.
        assert!(!parse_secret("openai=sk-live-1")
            .unwrap_err()
            .contains("sk-live-1"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_refreshes_run_the_command_once_and_errors_hide_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runs");
        let command = |script: String| {
            let argv = serde_json::to_string(&["sh", "-c", &script]).unwrap();
            let spec = parse_inject_command(&format!("T@h.example={argv}")).unwrap();
            Credential::new(spec, Duration::from_secs(60))
        };
        let credential = command(format!(
            "echo x >> {0}; printf 'secret-value-%s' $(wc -l < {0} | tr -d ' ')",
            log.display()
        ));
        let (first, generation) = credential.value(None).await.unwrap();
        assert_eq!(first.as_str(), "secret-value-1");
        let (a, b) = tokio::join!(
            credential.value(Some(generation)),
            credential.value(Some(generation))
        );
        assert_eq!(a.unwrap().0.as_str(), "secret-value-2");
        assert_eq!(b.unwrap().0.as_str(), "secret-value-2");
        assert_eq!(credential.seen().len(), 2);

        let failing = command("echo leaked-secret; echo leaked-secret >&2; exit 3".into());
        let error = failing.value(None).await.unwrap_err();
        assert!(!error.contains("leaked-secret"), "{error}");

        // Already expired, so every use asks again.
        let expired = command(format!(
            "echo x >> {}; echo '{{\"value\":\"expiring-value\",\"expiresAt\":\"2020-01-01T00:00:00Z\"}}'",
            log.display()
        ));
        expired.value(None).await.unwrap();
        expired.value(None).await.unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 4);
    }
}
