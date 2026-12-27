pub mod bridge;
pub mod direct;
pub mod helper_setup;
pub mod password;
pub mod runtime;

pub use ferryx_daemon_protocol::{tunnel, RemotePid};
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshHost {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<crate::remote::machine_protocol::Platform>,
    pub id: String,
    pub label: String,
    pub hostname: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jump_host: Option<String>,
    pub source: SshHostSource,
    pub auth_method: SshAuthMethod,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    /// Program a remote pane starts instead of the helper's own default login shell.
    ///
    /// Without it a remote pane is at the mercy of the remote machine's environment (on
    /// Windows that is COMSPEC, i.e. cmd.exe), while a local pane on the same host follows
    /// the user's own preference. Keeping the choice on the host record means the daemon
    /// reads it from validated inventory instead of trusting a client-supplied argv.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
}

pub fn deserialize_optional_string_lenient<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    match val {
        Some(serde_json::Value::String(s)) => Ok(Some(s)),
        _ => Ok(None),
    }
}

impl<'de> Deserialize<'de> for SshHost {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawSshHost {
            #[serde(default)]
            os: Option<crate::remote::machine_protocol::Platform>,
            id: Option<String>,

            label: Option<String>,
            #[serde(default, deserialize_with = "deserialize_optional_string_lenient")]
            name: Option<String>,
            #[serde(default, deserialize_with = "deserialize_optional_string_lenient")]
            alias: Option<String>,
            #[serde(default, deserialize_with = "deserialize_optional_string_lenient")]
            title: Option<String>,

            hostname: Option<String>,
            #[serde(default, deserialize_with = "deserialize_optional_string_lenient")]
            host: Option<String>,

            username: Option<String>,
            #[serde(default, deserialize_with = "deserialize_optional_string_lenient")]
            user: Option<String>,

            port: Option<u16>,

            identity_file: Option<String>,
            #[serde(
                default,
                rename = "identity_file",
                deserialize_with = "deserialize_optional_string_lenient"
            )]
            identity_file_snake: Option<String>,
            #[serde(default, deserialize_with = "deserialize_optional_string_lenient")]
            key: Option<String>,
            #[serde(default, deserialize_with = "deserialize_optional_string_lenient")]
            key_path: Option<String>,

            jump_host: Option<String>,
            #[serde(
                default,
                rename = "jump_host",
                deserialize_with = "deserialize_optional_string_lenient"
            )]
            jump_host_snake: Option<String>,
            #[serde(default, deserialize_with = "deserialize_optional_string_lenient")]
            proxy_jump: Option<String>,

            source: Option<SshHostSource>,
            auth_method: Option<SshAuthMethod>,
            disabled: Option<bool>,
            #[serde(default, deserialize_with = "deserialize_optional_string_lenient")]
            shell: Option<String>,
        }

        let raw = RawSshHost::deserialize(deserializer)?;
        let id = raw
            .id
            .filter(|s| !s.is_empty())
            .ok_or_else(|| serde::de::Error::missing_field("id"))?;

        let hostname = raw
            .hostname
            .or(raw.host)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_default();

        let label = raw
            .label
            .or(raw.name)
            .or(raw.alias)
            .or(raw.title)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if !hostname.is_empty() {
                    Some(hostname.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| id.clone());

        let username = raw
            .username
            .or(raw.user)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let identity_file = raw
            .identity_file
            .or(raw.identity_file_snake)
            .or(raw.key)
            .or(raw.key_path)
            .filter(|p| !p.trim().is_empty());

        let jump_host = raw
            .jump_host
            .or(raw.jump_host_snake)
            .or(raw.proxy_jump)
            .filter(|j| !j.trim().is_empty());

        let auth_method = raw.auth_method.unwrap_or_else(|| {
            if identity_file.is_some() {
                SshAuthMethod::Key
            } else {
                SshAuthMethod::Agent
            }
        });

        let source = raw.source.unwrap_or(SshHostSource::Manual);
        let shell = raw.shell.filter(|s| !s.trim().is_empty());

        Ok(SshHost {
            os: raw.os,
            id,
            label,
            hostname,
            username,
            port: raw.port,
            identity_file,
            jump_host,
            source,
            auth_method,
            disabled: raw.disabled,
            shell,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum SshHostSource {
    #[serde(alias = "CONFIG", alias = "Config")]
    Config,
    #[default]
    #[serde(alias = "MANUAL", alias = "Manual")]
    Manual,
    #[serde(alias = "TAILSCALE", alias = "Tailscale")]
    Tailscale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum SshAuthMethod {
    #[default]
    #[serde(alias = "AGENT", alias = "Agent")]
    Agent,
    #[serde(alias = "KEY", alias = "Key")]
    Key,
    Password,
}

impl SshHost {
    /// Target part of an ssh command line: `[user@]hostname`.
    pub fn target(&self) -> String {
        match &self.username {
            Some(user) if !user.is_empty() => format!("{user}@{}", self.hostname),
            _ => self.hostname.clone(),
        }
    }

    /// Tombstone/dedupe key: `user@hostname:port` or `hostname:port`.
    pub fn key(&self) -> String {
        let port = self.port.unwrap_or(22);
        match &self.username {
            Some(user) if !user.is_empty() => format!("{user}@{}:{port}", self.hostname),
            _ => format!("{}:{port}", self.hostname),
        }
    }

    /// Program a remote pane starts on this host, if the user pinned one.
    ///
    /// Presets (`pwsh`, `cmd`, `wsl`, `zsh`, ...) mean whatever the remote platform says
    /// they mean; anything else is passed through as a path. `None` leaves the helper's own
    /// login-shell resolution in charge, which is the historical behaviour.
    pub fn shell_program(
        &self,
        platform: Option<crate::ssh::runtime::RemotePlatform>,
    ) -> Option<String> {
        let preference = self
            .shell
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let target = match platform {
            Some(crate::ssh::runtime::RemotePlatform::Windows) => {
                crate::terminal::shell::TargetPlatform::Windows
            }
            Some(crate::ssh::runtime::RemotePlatform::Posix) => {
                crate::terminal::shell::TargetPlatform::Linux
            }
            None => crate::terminal::shell::TargetPlatform::Linux,
        };
        Some(
            crate::terminal::shell::resolve_shell_command_pure(
                Some(preference),
                target,
                |_| false,
                |_| None,
            )
            .program,
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SshHostStore {
    #[serde(default, deserialize_with = "deserialize_resilient_hosts")]
    pub hosts: Vec<SshHost>,
    #[serde(default)]
    pub tombstones: Vec<String>,
}

pub fn deserialize_resilient_hosts<'de, D>(deserializer: D) -> Result<Vec<SshHost>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt: Option<Vec<serde_json::Value>> = Option::deserialize(deserializer)?;
    let Some(values) = opt else {
        return Ok(Vec::new());
    };
    let mut hosts: Vec<SshHost> = Vec::with_capacity(values.len());
    for (index, value) in values.into_iter().enumerate() {
        let id_hint = value
            .get("id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        match serde_json::from_value::<SshHost>(value) {
            Ok(host) => {
                if let Some(position) = hosts.iter().position(|existing| existing.id == host.id) {
                    tracing::warn!(
                        "Replacing duplicate SSH host id '{}' at index {index}; keeping the latest configuration",
                        host.id
                    );
                    hosts[position] = host;
                } else {
                    hosts.push(host);
                }
            }
            Err(e) => {
                let id_display = id_hint.as_deref().unwrap_or("<unknown>");
                tracing::warn!(
                    "Skipping unparseable SSH host at index {index} (id: {id_display}): {e}"
                );
            }
        }
    }
    Ok(hosts)
}
