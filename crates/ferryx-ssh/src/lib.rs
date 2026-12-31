pub mod bridge;
pub mod browse;
pub mod config;
pub mod daemon_probe;
pub mod direct;
pub mod exec;
pub use ferryx_scope::ssh as helper_runtime;
/// Persisted helper descriptors and the helper drain. Remove in the release after
/// `remove-ssh-remote-helper`.
pub mod helper_setup;
pub mod ipc_ssh;
pub mod ipc_tunnel;
pub mod manual;
pub mod master;
pub mod mux_client;
pub mod operations;
pub mod password;
pub mod project_remote;
pub mod projects;
pub mod remote_drop;
pub mod remote_file;
pub mod remote_hooks;
pub mod resources;
pub mod runtime;
pub mod sftp_stream;
#[cfg(unix)]
pub mod socket_forward;
pub mod state_bridge;
#[cfg(unix)]
pub mod transport_unix;
#[cfg(windows)]
pub mod transport_windows;
pub mod tunnel;
pub mod tunnel_store;
pub mod worktree;

pub use ferryx_daemon_client::ssh::{SshAuthMethod, SshHost, SshHostSource};

#[cfg(test)]
mod tests {
    use super::*;

    fn host(username: Option<&str>, hostname: &str, port: Option<u16>) -> SshHost {
        SshHost {
            os: None,
            id: "h1".into(),
            label: "l".into(),
            hostname: hostname.into(),
            username: username.map(Into::into),
            port,
            identity_file: None,
            jump_host: None,
            source: SshHostSource::Manual,
            auth_method: SshAuthMethod::Agent,
            disabled: None,
            shell: None,
        }
    }

    #[test]
    fn target_with_and_without_user() {
        assert_eq!(
            host(Some("sook"), "maho-win", None).target(),
            "sook@maho-win"
        );
        assert_eq!(host(None, "maho-win", None).target(), "maho-win");
    }

    #[test]
    fn key_includes_user_and_default_port() {
        assert_eq!(
            host(Some("sook"), "maho-win", None).key(),
            "sook@maho-win:22"
        );
        assert_eq!(host(None, "h", Some(2200)).key(), "h:2200");
    }

    #[test]
    fn serde_camel_case_round_trip() {
        let json = serde_json::json!({
            "id": "h1", "label": "box", "hostname": "h", "username": "u",
            "port": 22, "source": "config", "authMethod": "agent"
        });
        let host: SshHost = serde_json::from_value(json).expect("deserialize");
        assert_eq!(host.username.as_deref(), Some("u"));
        assert_eq!(host.source, SshHostSource::Config);
        assert!(host.identity_file.is_none());
        assert_eq!(host.os, None);
        assert!(serde_json::to_value(host).unwrap().get("os").is_none());
    }

    #[test]
    fn serde_round_trips_discovered_os_and_rejects_invalid_os() {
        let original = SshHost {
            os: Some(ferryx_daemon_client::remote::machine_protocol::Platform::Macos),
            ..host(Some("user"), "mac", None)
        };
        let json = serde_json::to_value(&original).unwrap();
        assert_eq!(json["os"], "macos");
        assert_eq!(serde_json::from_value::<SshHost>(json).unwrap(), original);
        for invalid in [serde_json::json!("unknown"), serde_json::json!(42)] {
            assert!(serde_json::from_value::<SshHost>(serde_json::json!({
                "id": "box", "hostname": "box", "os": invalid,
            }))
            .is_err());
        }
    }

    #[test]
    fn serde_resilient_omaki_payload_with_name_host_user() {
        let json = serde_json::json!({
            "id": "omaki-100-91-254-71",
            "name": "omaki",
            "host": "100.91.254.71",
            "port": 22,
            "user": "indo",
            "authMethod": "agent",
            "source": "manual",
            "remoteContinuity": "on"
        });
        let host: SshHost = serde_json::from_value(json).expect("deserialize omaki payload");
        assert_eq!(host.id, "omaki-100-91-254-71");
        assert_eq!(host.label, "omaki");
        assert_eq!(host.hostname, "100.91.254.71");
        assert_eq!(host.username.as_deref(), Some("indo"));
        assert_eq!(host.port, Some(22));
        assert_eq!(host.source, SshHostSource::Manual);
        assert_eq!(host.auth_method, SshAuthMethod::Agent);
    }

    #[test]
    fn serde_mixed_canonical_and_legacy_keys_prefers_canonical_without_duplicate_field_error() {
        let json = serde_json::json!({
            "id": "h-mixed",
            "label": "CanonicalLabel",
            "name": "LegacyName",
            "alias": "LegacyAlias",
            "title": "LegacyTitle",
            "hostname": "canonical.example.com",
            "host": "legacy.example.com",
            "username": "c_user",
            "user": "l_user",
            "identityFile": "~/.ssh/canonical_key",
            "key": "~/.ssh/legacy_key",
            "jumpHost": "canonical-jump",
            "proxyJump": "legacy-jump"
        });
        let host: SshHost = serde_json::from_value(json).expect("deserialize mixed keys");
        assert_eq!(host.label, "CanonicalLabel");
        assert_eq!(host.hostname, "canonical.example.com");
        assert_eq!(host.username.as_deref(), Some("c_user"));
        assert_eq!(host.identity_file.as_deref(), Some("~/.ssh/canonical_key"));
        assert_eq!(host.jump_host.as_deref(), Some("canonical-jump"));

        // Matching canonical and legacy values also succeed
        let json_equal = serde_json::json!({
            "id": "h-equal",
            "label": "SameBox",
            "name": "SameBox",
            "hostname": "box.example.com",
            "host": "box.example.com"
        });
        let host_equal: SshHost =
            serde_json::from_value(json_equal).expect("deserialize matching keys");
        assert_eq!(host_equal.label, "SameBox");
        assert_eq!(host_equal.hostname, "box.example.com");
    }

    #[test]
    fn serde_preserves_id_byte_for_byte_and_requires_nonempty_id() {
        let json_spaced = serde_json::json!({
            "id": "  durable-id-with-spaces  ",
            "label": "Box",
            "hostname": "box.example.com"
        });
        let host: SshHost = serde_json::from_value(json_spaced).expect("preserve id");
        assert_eq!(host.id, "  durable-id-with-spaces  ");

        let json_missing_id = serde_json::json!({
            "label": "Box",
            "hostname": "box.example.com"
        });
        assert!(serde_json::from_value::<SshHost>(json_missing_id).is_err());

        let json_empty_id = serde_json::json!({
            "id": "",
            "label": "Box",
            "hostname": "box.example.com"
        });
        assert!(serde_json::from_value::<SshHost>(json_empty_id).is_err());
    }

    #[test]
    fn serde_resilient_missing_label_falls_back_to_hostname_or_id() {
        let json = serde_json::json!({
            "id": "custom-box",
            "hostname": "192.168.1.100"
        });
        let host: SshHost = serde_json::from_value(json).expect("deserialize missing label");
        assert_eq!(host.id, "custom-box");
        assert_eq!(host.label, "192.168.1.100");
        assert_eq!(host.hostname, "192.168.1.100");
        assert_eq!(host.source, SshHostSource::Manual);
        assert_eq!(host.auth_method, SshAuthMethod::Agent);

        let json_id_only = serde_json::json!({
            "id": "only-id"
        });
        let host_id: SshHost = serde_json::from_value(json_id_only).expect("deserialize id only");
        assert_eq!(host_id.label, "only-id");
    }

    #[test]
    fn serde_identity_file_empty_whitespace_normalizes_to_agent_auth() {
        // Whitespace identity file should normalize to None and infer Agent auth
        let json_ws = serde_json::json!({
            "id": "h-ws",
            "hostname": "example.com",
            "identityFile": "   "
        });
        let host: SshHost = serde_json::from_value(json_ws).expect("deserialize ws key");
        assert_eq!(host.identity_file, None);
        assert_eq!(host.auth_method, SshAuthMethod::Agent);

        // Valid identity file infers Key auth
        let json_valid = serde_json::json!({
            "id": "h-key",
            "hostname": "key.example.com",
            "identityFile": "~/.ssh/id_ed25519"
        });
        let host_key: SshHost = serde_json::from_value(json_valid).expect("deserialize valid key");
        assert_eq!(host_key.identity_file.as_deref(), Some("~/.ssh/id_ed25519"));
        assert_eq!(host_key.auth_method, SshAuthMethod::Key);

        // Explicit authMethod is preserved regardless of key presence
        let json_explicit = serde_json::json!({
            "id": "h-agent",
            "hostname": "example.com",
            "identityFile": "~/.ssh/id_ed25519",
            "authMethod": "agent"
        });
        let host_explicit: SshHost =
            serde_json::from_value(json_explicit).expect("deserialize explicit auth");
        assert_eq!(host_explicit.auth_method, SshAuthMethod::Agent);
    }

    #[test]
    fn serde_aliases_path_and_jump_host() {
        let json = serde_json::json!({
            "id": "h-aliases",
            "name": "JumpBox",
            "host": "internal.box",
            "user": "root",
            "keyPath": "/keys/admin",
            "proxyJump": "bastion.example.com",
            "source": "CONFIG",
            "authMethod": "KEY"
        });
        let host: SshHost = serde_json::from_value(json).expect("deserialize aliases");
        assert_eq!(host.label, "JumpBox");
        assert_eq!(host.hostname, "internal.box");
        assert_eq!(host.username.as_deref(), Some("root"));
        assert_eq!(host.identity_file.as_deref(), Some("/keys/admin"));
        assert_eq!(host.jump_host.as_deref(), Some("bastion.example.com"));
        assert_eq!(host.source, SshHostSource::Config);
        assert_eq!(host.auth_method, SshAuthMethod::Key);
    }

    #[test]
    fn serde_resilient_canonical_host_with_non_string_legacy_fields() {
        // A valid canonical host must never fail because legacy/extension keys contain non-string values
        let json = serde_json::json!({
            "id": "stable",
            "label": "Box",
            "hostname": "example.com",
            "source": "manual",
            "authMethod": "agent",
            "name": { "display": "old metadata" },
            "host": ["old", "hosts"],
            "user": 12345,
            "identity_file": { "path": "/legacy/key" },
            "key": false,
            "jump_host": 99,
            "proxyJump": null
        });
        let host: SshHost = serde_json::from_value(json)
            .expect("deserialize canonical host with non-string legacy fields");
        assert_eq!(host.id, "stable");
        assert_eq!(host.label, "Box");
        assert_eq!(host.hostname, "example.com");
        assert_eq!(host.source, SshHostSource::Manual);
        assert_eq!(host.auth_method, SshAuthMethod::Agent);
    }

    #[test]
    fn shell_program_maps_presets_per_remote_platform() {
        use crate::runtime::RemotePlatform;

        let mut probe = host(None, "maho-win", None);
        assert_eq!(probe.shell_program(Some(RemotePlatform::Windows)), None);

        // Presets mean what the *remote* platform says they mean: one record must open
        // PowerShell on Windows and pwsh on POSIX instead of leaking one OS's names.
        probe.shell = Some("pwsh".into());
        assert_eq!(
            probe
                .shell_program(Some(RemotePlatform::Windows))
                .as_deref(),
            Some("pwsh.exe")
        );
        assert_eq!(
            probe.shell_program(Some(RemotePlatform::Posix)).as_deref(),
            Some("pwsh")
        );

        // An explicit path is never rewritten, and blank means "remote default".
        probe.shell = Some(r"C:\Windows\System32\cmd.exe".into());
        assert_eq!(
            probe
                .shell_program(Some(RemotePlatform::Windows))
                .as_deref(),
            Some(r"C:\Windows\System32\cmd.exe")
        );
        probe.shell = Some("   ".into());
        assert_eq!(probe.shell_program(Some(RemotePlatform::Windows)), None);
    }
}
