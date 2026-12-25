use super::direct;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ferryx_foundation::ipc_error::IpcError;
use ferryx_foundation::ipc_error::IpcErrorCode;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemotePlatform {
    Posix,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteExecutor {
    Sh,
    Powershell,
    Pwsh,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEnvironment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<crate::remote::machine_protocol::Platform>,
    pub platform: RemotePlatform,
    pub executor: RemoteExecutor,
    pub version: String,
    pub home: String,
    pub temp: String,
    pub git: bool,
}

pub fn error(code: IpcErrorCode, stage: &str, message: &str) -> IpcError {
    IpcError::new(code, message).with_details(serde_json::json!({"stage": stage}))
}

impl RemoteExecutor {
    pub const fn program(self) -> &'static str {
        match self {
            Self::Sh => "sh",
            Self::Powershell => "powershell.exe",
            Self::Pwsh => "pwsh",
        }
    }

    pub fn command(self, script: &str) -> String {
        self.command_mode(script, false)
    }

    pub fn command_mode(self, script: &str, interactive: bool) -> String {
        match self {
            Self::Sh => format!("sh -c {}", direct::quote_posix(script)),
            Self::Powershell | Self::Pwsh => {
                let script = format!(
                    "$ProgressPreference='SilentlyContinue'; $ErrorActionPreference='Stop'; \
                     [Console]::OutputEncoding=New-Object Text.UTF8Encoding($false); \
                     try {{ {script} }} catch {{ [Console]::Error.Write($_.Exception.Message); exit 1 }}"
                );
                let script = if interactive {
                    format!("& {{ {script} }}")
                } else {
                    script
                };
                let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
                format!(
                    "{} -NoLogo {} -EncodedCommand {}",
                    self.program(),
                    if interactive {
                        "-NoExit"
                    } else {
                        "-NoProfile -NonInteractive"
                    },
                    STANDARD.encode(bytes)
                )
            }
        }
    }
}

impl RemotePlatform {
    pub fn validate_path(self, path: &str) -> Result<(), IpcError> {
        let absolute = match self {
            Self::Posix => path.starts_with('/'),
            Self::Windows => {
                let b = path.as_bytes();
                let drive = b.len() >= 3
                    && b[0].is_ascii_alphabetic()
                    && b[1] == b':'
                    && matches!(b[2], b'\\' | b'/');
                let unc = path.starts_with("\\\\")
                    && !path.starts_with("\\\\?\\")
                    && !path.starts_with("\\\\.\\")
                    && path[2..].split('\\').filter(|s| !s.is_empty()).count() >= 2;
                drive || unc
            }
        };
        if !absolute || path.len() > 4096 || path.chars().any(char::is_control) {
            return Err(error(
                IpcErrorCode::InvalidPath,
                "directory",
                "Remote path must be absolute in the detected remote filesystem",
            ));
        }
        Ok(())
    }
}
