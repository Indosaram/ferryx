//! Integration test joining `crate::cli::ssh_grant_line` with `paired_host::ssh_forward`.
//! Pure unit tests live in `ferryx-paired-host-runtime`.

use super::client::ClientError;
use super::inventory::{HostAttach, HostView};
use super::secure_http::HttpResponse;
use super::service::{PairedHostService, ServiceError};
use super::ssh_forward::*;
use crate::ssh::runtime::RemoteExecutor;
use crate::ssh::{SshAuthMethod, SshHost, SshHostSource};
use std::sync::{Arc, Mutex};

const KEY_A: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

fn sample_host(id: &str, label: &str, hostname: &str, username: Option<&str>) -> SshHost {
    SshHost {
        os: None,
        id: id.to_owned(),
        label: label.to_owned(),
        hostname: hostname.to_owned(),
        username: username.map(str::to_owned),
        port: None,
        identity_file: None,
        jump_host: None,
        source: SshHostSource::Manual,
        auth_method: SshAuthMethod::Agent,
        disabled: None,
        shell: None,
    }
}

#[derive(Clone)]
struct FakeMachine {
    machine_id: String,
    key: String,
    accepted_tokens: Arc<Mutex<Vec<String>>>,
}

impl FakeMachine {
    fn new(machine_id: &str, key: &str) -> Self {
        Self {
            machine_id: machine_id.to_owned(),
            key: key.to_owned(),
            accepted_tokens: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

struct FakeTunnel {
    machine: FakeMachine,
    proven: bool,
}

fn json_response(status: u16, value: serde_json::Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(&value).unwrap(),
    }
}

impl AttachTunnel for FakeTunnel {
    async fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, ClientError> {
        if !self.proven {
            return Err(ClientError::local("PAIRED_HOST_WRONG_MACHINE"));
        }
        let machine = &self.machine;
        match (method, path) {
            ("POST", "/api/v1/pair/exchange") => {
                let body: serde_json::Value = serde_json::from_slice(body.unwrap()).unwrap();
                assert_eq!(body["code"], "grant-token");
                machine
                    .accepted_tokens
                    .lock()
                    .unwrap()
                    .push("issued-token".into());
                Ok(json_response(
                    200,
                    serde_json::json!({
                        "token": "issued-token",
                        "machineId": machine.machine_id,
                        "device": {
                            "id": "device-ssh",
                            "name": "Ferryx Desktop",
                            "permission": "control",
                            "accessScope": "machine",
                            "createdAt": 1,
                            "lastSeenAt": 1
                        }
                    }),
                ))
            }
            ("GET", "/api/v1/capabilities") => {
                let bearer = headers
                    .iter()
                    .find(|(name, _)| *name == "Authorization")
                    .and_then(|(_, value)| value.strip_prefix("Bearer "))
                    .unwrap_or_default();
                if !machine
                    .accepted_tokens
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|token| token == bearer)
                {
                    return Ok(json_response(
                        401,
                        serde_json::json!({"code": "UNAUTHORIZED", "message": "unknown device"}),
                    ));
                }
                Ok(json_response(
                    200,
                    serde_json::json!({
                        "apiVersion": 1,
                        "machineId": machine.machine_id,
                        "daemonEpoch": "1",
                        "platform": "linux",
                        "accessScope": "machine",
                        "permission": "control",
                        "capabilities": [],
                        "limits": {"directoryEntries": 10, "terminalSessions": 10}
                    }),
                ))
            }
            other => panic!("unexpected tunnel request {other:?}"),
        }
    }
}

async fn link_through(
    service: &PairedHostService,
    host: &SshHost,
    identity: &SshDaemonIdentity,
    machine: &FakeMachine,
    grant_line: String,
) -> Result<HostView, ServiceError> {
    link_unpaired_ssh_host_with(
        service,
        host,
        identity,
        RemoteExecutor::Sh,
        |_command, _input, _deadline| async move { Ok(grant_line.into_bytes()) },
        |_port| async { Some("http://127.0.0.1:9".to_owned()) },
        |_origin, machine_id, attach| FakeTunnel {
            machine: machine.clone(),
            proven: machine_id == machine.machine_id
                && attach.machine_attach_public_key == machine.key,
        },
    )
    .await
}

fn identity(machine_id: &str, key: &str) -> SshDaemonIdentity {
    SshDaemonIdentity {
        machine_id: machine_id.to_owned(),
        attach_public_key: key.to_owned(),
        gateway_port: 43821,
    }
}

/// The join between the two halves: the exact line `ferryx-cli remote ssh-grant` prints, from the
/// serializer it uses, parses into an attach this side accepts and pairs a row that reloads, for
/// a target enrolled with an account and for one that is not (empty epoch, as its attach router
/// binds into the prologue). Relay and account entry points stay strict about the epoch.
#[tokio::test]
async fn cli_ssh_grant_line_joins_the_desk_grant_parser_for_enrolled_and_empty_epochs() {
    for (n, epoch) in ["7", ""].into_iter().enumerate() {
        let machine_id = format!("machine-ssh-join-{n}");
        let line = crate::cli::ssh_grant_line(&crate::remote::auth::SshLoginGrant {
            pairing_token: "grant-token".into(),
            machine_id: machine_id.clone(),
            machine_attach_public_key: KEY_A.into(),
            enrollment_epoch: epoch.into(),
            gateway_port: 43821,
        })
        .unwrap();
        let stdout = format!("{line}\n");

        let grant = parse_ssh_grant(stdout.as_bytes()).expect("the CLI line parses");
        assert_eq!(grant.pairing_token.0, "grant-token");
        assert_eq!(grant.machine_id, machine_id);
        assert_eq!(grant.gateway_port, 43821);
        let attach = HostAttach {
            machine_attach_public_key: grant.machine_attach_public_key,
            enrollment_epoch: grant.enrollment_epoch,
        };
        assert_eq!(attach.enrollment_epoch, epoch);
        assert!(
            attach.is_valid_ssh_grant(),
            "epoch {epoch:?} is a valid SSH attach"
        );
        assert_eq!(
            attach.is_valid(),
            !epoch.is_empty(),
            "relay/account stay strict"
        );

        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let service = PairedHostService::open_test_loopback(data.clone());
        let host_id = format!("ssh-join-{n}");
        let host = sample_host(&host_id, "join", "100.110.225.111", Some("indo"));
        link_through(
            &service,
            &host,
            &identity(&machine_id, KEY_A),
            &FakeMachine::new(&machine_id, KEY_A),
            stdout,
        )
        .await
        .expect("the grant pairs the host");

        let reloaded = crate::paired_host::inventory::Inventory::open_test_loopback(&data)
            .expect("the paired row reloads");
        assert_eq!(
            reloaded
                .paired_machine_epochs()
                .get(&machine_id)
                .map(String::as_str),
            Some(epoch)
        );
        let rows = reloaded.list();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ssh_host_id.as_deref(), Some(host_id.as_str()));
    }
}
