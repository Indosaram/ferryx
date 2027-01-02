use super::*;
use crate::inventory::PublishedOriginKind;
use ferryx_ssh::{SshAuthMethod, SshHostSource};
use std::sync::Mutex;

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

#[test]
fn matches_explicit_then_verified_then_published_ip_then_label_siblings() {
    let ts_pro = sample_host(
        "tailscale:nYr",
        "indoui-macbookpro-3.taila0cef2.ts.net",
        "100.110.225.110",
        None,
    );
    let manual_pro = sample_host(
        "ssh-macbook-pro",
        "macbook-pro",
        "100.110.225.110",
        Some("indo"),
    );
    let other = sample_host("ssh-omarchy", "omarchy", "100.91.254.71", Some("indo"));
    let hosts = vec![ts_pro, manual_pro, other];

    let matched = match_ssh_hosts(&hosts, None, None, "Indoui-MacBookPro-3.local", &[]);
    assert_eq!(matched.len(), 2);
    assert_eq!(matched[0].id, "ssh-macbook-pro");
    assert_eq!(matched[1].id, "tailscale:nYr");

    let explicit = match_ssh_hosts(
        &hosts,
        None,
        Some("ssh-omarchy"),
        "Indoui-MacBookPro-3",
        &[],
    );
    assert_eq!(explicit[0].id, "ssh-omarchy");

    let origins = vec![PublishedOrigin {
        kind: PublishedOriginKind::Tailscale,
        origin: "http://100.91.254.71:43821".into(),
        observed_at: 1,
    }];
    let by_origin = match_ssh_hosts(&hosts, None, None, "Unrelated Name", &origins);
    assert_eq!(by_origin.len(), 1);
    assert_eq!(by_origin[0].id, "ssh-omarchy");
}

#[test]
fn forward_args_include_stdio_target_and_hardening_options() {
    let mut host = sample_host("ssh-pro", "pro", "100.110.225.110", Some("indo"));
    host.port = Some(2222);
    host.identity_file = Some("/keys/id_ed25519".into());
    host.jump_host = Some("bastion".into());
    let args = forward_args(&host, 43821);
    assert_eq!(&args[..2], &["-W", "127.0.0.1:43821"]);
    assert!(args.windows(2).any(|w| w == ["-p", "2222"]));
    assert!(args.windows(2).any(|w| w == ["-i", "/keys/id_ed25519"]));
    assert!(args.windows(2).any(|w| w == ["-J", "bastion"]));
    assert_eq!(
        args.last().map(String::as_str),
        Some("indo@100.110.225.110")
    );
}

#[test]
fn forward_args_reuse_the_master_socket_instead_of_redialing() {
    let host = sample_host("ssh-pro", "pro", "100.110.225.110", Some("indo"));
    let socket = std::path::Path::new("/tmp/ferryx-ssh/0123456789abcdef.sock");
    let args = forward_args_reusing(&host, 43821, Some(socket));
    // Reuse options must lead: OpenSSH keeps the first -o it sees for a keyword, and the
    // hardening block below carries ControlPath-free defaults.
    assert_eq!(&args[..2], &["-o", "ControlMaster=no"]);
    assert_eq!(
        &args[2..4],
        &["-o", "ControlPath=/tmp/ferryx-ssh/0123456789abcdef.sock"]
    );
    assert!(args.iter().any(|arg| arg == "-W"));
    assert_eq!(
        args.last().map(String::as_str),
        Some("indo@100.110.225.110")
    );
    // The cold path must stay byte-identical to what the shipped code sends.
    assert_eq!(
        forward_args_reusing(&host, 43821, None),
        forward_args(&host, 43821)
    );
    assert!(!forward_args(&host, 43821)
        .iter()
        .any(|arg| arg.starts_with("ControlPath=")));
}

#[test]
fn normalize_machine_token_strips_local_and_tailscale_suffixes() {
    assert_eq!(
        normalize_machine_token("Indoui-MacBookPro-3.local"),
        "indoui-macbookpro-3"
    );
    assert_eq!(
        normalize_machine_token("indoui-macbookpro-3.taila0cef2.ts.net"),
        "indoui-macbookpro-3"
    );
    assert_eq!(normalize_machine_token("omarchy"), "omarchy");
}

#[test]
fn match_ssh_hosts_matches_spaces_apostrophes_and_possessive_tailscale_names() {
    let ts_air = sample_host(
        "tailscale:air",
        "indos-macbook-air.taila0cef2.ts.net",
        "100.90.254.115",
        None,
    );
    let manual_air = sample_host("ssh-air", "air", "100.90.254.115", Some("indo"));
    let other = sample_host("ssh-omarchy", "omarchy", "100.91.254.71", Some("indo"));
    let hosts = vec![ts_air, manual_air, other];

    let matched = match_ssh_hosts(&hosts, None, None, "Indo MacBook Air", &[]);
    assert_eq!(matched.len(), 2);
    assert_eq!(matched[0].id, "ssh-air");
    assert_eq!(matched[1].id, "tailscale:air");
    assert!(machine_names_match(
        "Indo's MacBook Air",
        "indos-macbook-air.taila0cef2.ts.net"
    ));
    assert!(!machine_names_match("box", "boxs"));
}

#[tokio::test]
async fn test_forward_bridges_attach_and_beats_slow_relay_in_race() {
    use crate::path_select::{select_and_reuse_channel, AttachPath, CandidatePath};

    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = target.accept().await {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut b = [0u8; 4];
            if s.read_exact(&mut b).await.is_ok() {
                let _ = s.write_all(&b).await;
            }
        }
    });

    let (origin, abort) =
        spawn_test_forward(
            move || async move { tokio::net::TcpStream::connect(target_addr).await },
        )
        .await;

    let mut ssh_cand = CandidatePath::new(AttachPath::SshForward, origin.clone(), None);
    ssh_cand.probe_budget = Some(Duration::from_secs(2));
    let mut relay_cand = CandidatePath::new(AttachPath::Relay, "https://relay.invalid", None);
    relay_cand.probe_budget = Some(Duration::from_secs(5));

    let winner = select_and_reuse_channel(
        &[ssh_cand, relay_cand],
        Duration::from_secs(2),
        |cand| async move {
            let start = std::time::Instant::now();
            if cand.path == AttachPath::Relay {
                // The relay never answers, so only the SSH forward can win; the selector aborts
                // this candidate once the SSH candidate succeeds.
                std::future::pending::<()>().await;
                return Ok(("relay", start.elapsed()));
            }
            let addr = cand.base_origin.strip_prefix("http://").unwrap();
            let mut s = tokio::net::TcpStream::connect(addr).await.map_err(|_| ())?;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            s.write_all(b"ping").await.map_err(|_| ())?;
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.map_err(|_| ())?;
            if &buf == b"ping" {
                Ok(("ssh", start.elapsed()))
            } else {
                Err(())
            }
        },
    )
    .await
    .expect("fastest path wins");
    assert_eq!(winner.path, AttachPath::SshForward);
    assert_eq!(winner.channel, "ssh");
    abort.abort();
}

#[test]
fn a_linked_machine_forwards_to_the_port_its_probe_reported() {
    record_linked_gateway_port("machine-linked-port", 47123);
    assert_eq!(forward_gateway_port("machine-linked-port", &[]), 47123);
    assert_eq!(
        forward_gateway_port("machine-never-linked", &[]),
        ferryx_remote_core::state::REMOTE_GATEWAY_PORT
    );
}

#[tokio::test]
async fn verified_link_is_adopted_only_when_none_is_stored() {
    record_verified_link("ssh-adopt-box", "machine-adopt");
    assert_eq!(
        verified_link_to_adopt("machine-adopt", None)
            .await
            .as_deref(),
        Some("ssh-adopt-box")
    );
    assert_eq!(
        verified_link_to_adopt("machine-adopt", Some("ssh-adopt-box")).await,
        None
    );
    assert_eq!(
        verified_link_to_adopt("machine-never-verified", None).await,
        None
    );
}

const KEY_A: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const KEY_B: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

/// The daemon on the far side of the SSH forward. Like the real Noise IK responder it answers only
/// an attach opened for its own machine id and static key, and its gateway accepts only the device
/// tokens it issued.
#[derive(Clone)]
struct FakeMachine {
    machine_id: String,
    key: String,
    accepted_tokens: Arc<Mutex<Vec<String>>>,
    exchanges: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeMachine {
    fn new(machine_id: &str, key: &str) -> Self {
        Self {
            machine_id: machine_id.to_owned(),
            key: key.to_owned(),
            accepted_tokens: Arc::default(),
            exchanges: Arc::default(),
        }
    }
}

struct FakeTunnel {
    machine: FakeMachine,
    proven: bool,
}

fn json_response(status: u16, body: serde_json::Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(&body).unwrap(),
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
            return Err(ClientError::local("HOST_UNAVAILABLE"));
        }
        let machine = &self.machine;
        match (method, path) {
            ("POST", "/api/v1/pair/exchange") => {
                let body: serde_json::Value = serde_json::from_slice(body.unwrap()).unwrap();
                assert_eq!(body["code"], "grant-token");
                machine
                    .exchanges
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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

/// Everything the SSH side of one link attempt observed.
#[derive(Default)]
struct SshSide {
    grant_runs: Mutex<Vec<(String, Vec<u8>)>>,
    forwards: Mutex<Vec<u16>>,
}

async fn link_through(
    service: &PairedHostService,
    host: &SshHost,
    identity: &SshDaemonIdentity,
    machine: &FakeMachine,
    grant_line: String,
    side: &SshSide,
) -> Result<HostView, ServiceError> {
    link_unpaired_ssh_host_with(
        service,
        host,
        identity,
        RemoteExecutor::Sh,
        |command, input, _deadline| {
            side.grant_runs.lock().unwrap().push((command, input));
            async move { Ok(grant_line.into_bytes()) }
        },
        |port| {
            side.forwards.lock().unwrap().push(port);
            async { Some("http://127.0.0.1:9".to_owned()) }
        },
        |_origin, machine_id, attach| FakeTunnel {
            machine: machine.clone(),
            proven: machine_id == machine.machine_id
                && attach.machine_attach_public_key == machine.key,
        },
    )
    .await
}

fn grant_line(machine_id: &str, key: &str, port: u16) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "pairingToken": "grant-token",
            "machineId": machine_id,
            "machineAttachPublicKey": key,
            "enrollmentEpoch": "epoch-ssh",
            "gatewayPort": port
        })
    )
}

fn identity(machine_id: &str, key: &str) -> SshDaemonIdentity {
    SshDaemonIdentity {
        machine_id: machine_id.to_owned(),
        attach_public_key: key.to_owned(),
        gateway_port: 43821,
    }
}

async fn seed_paired_row(service: &PairedHostService, machine_id: &str, token: &str) -> HostView {
    service
        .test_pair_attached(
            Pairing {
                relay_origin: "https://relay.example".into(),
                machine_id: machine_id.to_owned(),
                display_label: "seeded".into(),
                grant_scope: crate::inventory::GrantScope::Machine,
                device_token: token.to_owned(),
            },
            HostAttach {
                machine_attach_public_key: KEY_A.into(),
                enrollment_epoch: "epoch-relay".into(),
            },
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn verified_grant_pairs_and_links_one_record() {
    let root = tempfile::tempdir().unwrap();
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = sample_host("ssh-unpaired-win", "pro", "100.110.225.110", Some("indo"));
    let machine = FakeMachine::new("machine-ssh-win", KEY_A);
    let side = SshSide::default();

    let view = link_through(
        &service,
        &host,
        &identity("machine-ssh-win", KEY_A),
        &machine,
        grant_line("machine-ssh-win", KEY_A, 43821),
        &side,
    )
    .await
    .expect("a verified grant pairs the host");

    let rows = service.list().await.unwrap();
    assert_eq!(rows.len(), 1, "one inventory record");
    assert_eq!(rows[0].host_id, view.host_id);
    assert_eq!(rows[0].machine_id, "machine-ssh-win");
    assert_eq!(rows[0].ssh_host_id.as_deref(), Some("ssh-unpaired-win"));
    assert_eq!(rows[0].auth_status, AuthStatus::Paired);
    assert_eq!(
        rows[0].host_id,
        crate::inventory::host_key(&rows[0].relay_origin, "machine-ssh-win").unwrap()
    );
    assert!(rows[0]
        .relay_origin
        .starts_with(ferryx_remote_core::relay_url::DEFAULT_RELAY_URL));
    assert_eq!(
        verified_ssh_host_id("machine-ssh-win").as_deref(),
        Some("ssh-unpaired-win")
    );
    assert_eq!(*side.forwards.lock().unwrap(), vec![43821]);

    let runs = side.grant_runs.lock().unwrap();
    assert_eq!(runs.len(), 1);
    let (command, input) = &runs[0];
    let key = std::str::from_utf8(input).unwrap().trim();
    assert!(!key.is_empty(), "the client attach key goes on stdin");
    assert!(command.contains("remote ssh-grant"));
    assert!(!command.contains(key), "the attach key never reaches argv");
}

/// A first link holds between its generation read and its save while a second one starts.
async fn overlap_first_links(machine_id: &str, cancel_first: bool) {
    let root = tempfile::tempdir().unwrap();
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = sample_host("ssh-first", "pro", "100.110.225.110", Some("indo"));
    let identity = identity(machine_id, KEY_A);
    let machine = FakeMachine::new(machine_id, KEY_A);
    let (reached, release) = (tokio::sync::Notify::new(), tokio::sync::Notify::new());
    let mut first = Box::pin(link_unpaired_ssh_host_with(
        &service,
        &host,
        &identity,
        RemoteExecutor::Sh,
        |_command, _input, _deadline| async {
            Ok(grant_line(machine_id, KEY_A, 43821).into_bytes())
        },
        |_port| async {
            reached.notify_one();
            release.notified().await;
            Some("http://127.0.0.1:9".to_owned())
        },
        |_origin, _machine_id, _attach| FakeTunnel {
            machine: machine.clone(),
            proven: true,
        },
    ));
    tokio::select! {
        _ = &mut first => panic!("the first link must wait for its forward"),
        () = reached.notified() => {}
    }

    // A machine nobody is linking is not held up.
    let other_id = format!("{machine_id}-other");
    let other = FakeMachine::new(&other_id, KEY_B);
    link_through(
        &service,
        &sample_host("ssh-other", "other", "100.110.225.111", None),
        &self::identity(&other_id, KEY_B),
        &other,
        grant_line(&other_id, KEY_B, 43821),
        &SshSide::default(),
    )
    .await
    .expect("another machine links meanwhile");

    let side = SshSide::default();
    let mut second = Box::pin(link_through(
        &service,
        &host,
        &identity,
        &machine,
        grant_line(machine_id, KEY_A, 43821),
        &side,
    ));
    // The paused clock moves only when nothing is left to run, so this ends once the second waits.
    let early = tokio::time::timeout(Duration::from_secs(1), &mut second).await;
    if cancel_first {
        assert!(early.is_err(), "the second link waits for the first");
        drop(first);
        second.await.expect("a cancelled link frees the machine");
        assert_eq!(side.grant_runs.lock().unwrap().len(), 1);
        return;
    }
    release.notify_one();
    let first = first.await.expect("the first link is not refused");
    let second = match early {
        Ok(view) => view,
        Err(_) => second.await,
    }
    .expect("the second link finds the pairing");
    assert_eq!(
        (&second.host_id, second.generation),
        (&first.host_id, first.generation)
    );
    assert!(side.grant_runs.lock().unwrap().is_empty());
    assert_eq!(
        machine.exchanges.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn overlapping_first_links_share_one_pairing() {
    overlap_first_links("machine-ssh-overlap", false).await;
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_first_link_lets_the_next_one_pair() {
    overlap_first_links("machine-ssh-cancelled", true).await;
}

#[tokio::test]
async fn grant_or_forward_answering_as_another_machine_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = sample_host("ssh-mismatch", "pro", "100.110.225.111", Some("indo"));
    let machine = FakeMachine::new("machine-probe", KEY_A);

    // The grant names another machine than the probe did.
    let side = SshSide::default();
    let error = link_through(
        &service,
        &host,
        &identity("machine-probe", KEY_A),
        &machine,
        grant_line("machine-other", KEY_A, 43821),
        &side,
    )
    .await
    .expect_err("a grant from another machine is refused");
    assert_eq!(error.code, "SSH_IDENTITY_MISMATCH");
    assert!(
        side.forwards.lock().unwrap().is_empty(),
        "no forward opened"
    );

    // Grant and probe agree, but the daemon behind the forward is a different machine: the
    // attach never proves the expected key, so nothing is exchanged or stored.
    let impostor = FakeMachine::new("machine-impostor", KEY_B);
    let side = SshSide::default();
    let error = link_through(
        &service,
        &host,
        &identity("machine-probe", KEY_A),
        &impostor,
        grant_line("machine-probe", KEY_A, 43821),
        &side,
    )
    .await
    .expect_err("an unproven forward is refused");
    assert_eq!(error.code, "HOST_UNAVAILABLE");
    assert_eq!(
        impostor.exchanges.load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    assert!(
        service.list().await.unwrap().is_empty(),
        "no record created"
    );
    assert_eq!(verified_ssh_host_id("machine-probe"), None);
}

#[tokio::test]
async fn existing_paired_row_is_proven_with_its_lease_and_reused() {
    let root = tempfile::tempdir().unwrap();
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let seeded = seed_paired_row(&service, "machine-lease", "seed-token").await;
    let host = sample_host("ssh-lease", "pro", "100.110.225.112", Some("indo"));
    let machine = FakeMachine::new("machine-lease", KEY_A);
    machine
        .accepted_tokens
        .lock()
        .unwrap()
        .push("seed-token".into());
    let side = SshSide::default();

    let view = link_through(
        &service,
        &host,
        &identity("machine-lease", KEY_A),
        &machine,
        grant_line("machine-lease", KEY_A, 43821),
        &side,
    )
    .await
    .expect("the stored lease proves the machine");

    assert!(
        side.grant_runs.lock().unwrap().is_empty(),
        "no grant needed"
    );
    let rows = service.list().await.unwrap();
    assert_eq!(rows.len(), 1, "no duplicate record");
    assert_eq!(rows[0].host_id, seeded.host_id);
    assert_eq!(rows[0].generation, seeded.generation, "not re-paired");
    assert_eq!(rows[0].ssh_host_id.as_deref(), Some("ssh-lease"));
    assert_eq!(view.ssh_host_id.as_deref(), Some("ssh-lease"));
}

/// One machine saved as two SSH hosts: linking either leaves the other linked, and the SSH host
/// the row already stores, still saved, is not replaced.
#[tokio::test]
async fn two_saved_ssh_hosts_stay_linked_to_one_machine() {
    let root = tempfile::tempdir().unwrap();
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    seed_paired_row(&service, "machine-twice", "seed-token").await;
    let lan = sample_host("ssh-twice-lan", "twice-lan", "lan.twice.invalid", None);
    let vpn = sample_host("ssh-twice-vpn", "twice-vpn", "vpn.twice.invalid", None);
    STATE.lock().unwrap_or_else(|p| p.into_inner()).cached_hosts = Some(HostsCache {
        modified: std::fs::metadata(ferryx_foundation::runtime_paths::daemon_ssh_store_path())
            .and_then(|metadata| metadata.modified())
            .ok(),
        hosts: vec![lan.clone(), vpn.clone()],
    });
    let machine = FakeMachine::new("machine-twice", KEY_A);
    machine
        .accepted_tokens
        .lock()
        .unwrap()
        .push("seed-token".into());

    for host in [&lan, &vpn, &lan] {
        link_through(
            &service,
            host,
            &identity("machine-twice", KEY_A),
            &machine,
            grant_line("machine-twice", KEY_A, 43821),
            &SshSide::default(),
        )
        .await
        .expect("the stored lease proves the machine");
        assert_eq!(
            service.list().await.unwrap()[0].ssh_host_id.as_deref(),
            Some("ssh-twice-lan")
        );
    }

    let row = &service.list().await.unwrap()[0];
    let aliases = service.ssh_aliases().await.unwrap();
    for id in [&lan.id, &vpn.id] {
        assert!(crate::inventory::reaches_by_ssh(row, &aliases, id));
    }
}

#[tokio::test]
async fn rejected_lease_falls_back_to_a_grant_on_the_same_row() {
    let root = tempfile::tempdir().unwrap();
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let seeded = seed_paired_row(&service, "machine-stale", "revoked-token").await;
    let host = sample_host("ssh-stale", "pro", "100.110.225.113", Some("indo"));
    let machine = FakeMachine::new("machine-stale", KEY_A);
    let side = SshSide::default();

    link_through(
        &service,
        &host,
        &identity("machine-stale", KEY_A),
        &machine,
        grant_line("machine-stale", KEY_A, 43821),
        &side,
    )
    .await
    .expect("a fresh grant re-pairs the machine");

    assert_eq!(side.grant_runs.lock().unwrap().len(), 1);
    let rows = service.list().await.unwrap();
    assert_eq!(rows.len(), 1, "the relay row is re-paired, not duplicated");
    assert_eq!(rows[0].host_id, seeded.host_id);
    assert!(rows[0].generation.0 > seeded.generation.0);
    assert_eq!(rows[0].ssh_host_id.as_deref(), Some("ssh-stale"));
}

/// `remote ssh-grant` exiting `SSH_GRANT_EXIT_NO_DAEMON` is the absent-daemon signal; any other
/// exit, or the same text with another exit code, is a plain grant failure. Details survive.
#[test]
fn ssh_grant_exit_code_alone_names_an_absent_daemon() {
    let failed = |exit: i32| {
        IpcError::new(
            ferryx_foundation::ipc_error::IpcErrorCode::IoError,
            "SSH command failed: HOST_UNAVAILABLE: No daemon is running on this machine",
        )
        .with_details(serde_json::json!({ "stage": "execution", "exitCode": exit }))
    };
    let absent = ssh_grant_error(failed(
        ferryx_foundation::constants::SSH_GRANT_EXIT_NO_DAEMON,
    ));
    assert_eq!(absent.code, SSH_DAEMON_NOT_RUNNING);
    assert_eq!(
        absent.details.as_deref().unwrap()["exitCode"],
        ferryx_foundation::constants::SSH_GRANT_EXIT_NO_DAEMON
    );
    assert_eq!(ssh_grant_error(failed(1)).code, "SSH_GRANT_FAILED");
    let transport = IpcError::new(
        ferryx_foundation::ipc_error::IpcErrorCode::Timeout,
        "timed out",
    );
    assert_eq!(ssh_grant_error(transport).code, "SSH_GRANT_FAILED");
}

/// A grant refused by a daemon older than the installed CLI is SSH_DAEMON_UPGRADE_REQUIRED with
/// both versions; the same exit without the version line stays a plain grant failure.
#[test]
fn ssh_grant_outdated_daemon_exit_names_both_versions() {
    let failed = |stderr: &str| {
        IpcError::new(
            ferryx_foundation::ipc_error::IpcErrorCode::IoError,
            "SSH command failed (exit 4)",
        )
        .with_details(serde_json::json!({
            "stage": "execution",
            "exitCode": ferryx_foundation::constants::SSH_GRANT_EXIT_DAEMON_OUTDATED,
            "stderr": stderr,
        }))
    };
    let outdated = ssh_grant_error(failed(
        "warning\n{\"runningVersion\":\"2026.1216.1\",\"installedVersion\":\"2026.1217.1\"}\n",
    ));
    assert_eq!(
        outdated.code,
        crate::daemon_route::SSH_DAEMON_UPGRADE_REQUIRED
    );
    let details = outdated.details.as_deref().unwrap();
    assert_eq!(details["runningVersion"], "2026.1216.1");
    assert_eq!(details["installedVersion"], "2026.1217.1");
    assert_eq!(ssh_grant_error(failed("garbled")).code, "SSH_GRANT_FAILED");
}

fn parked_forward(origin: &str) -> (ForwardHandle, tokio::task::JoinHandle<()>) {
    let task = tokio::spawn(std::future::pending::<()>());
    let handle = ForwardHandle {
        origin: origin.to_owned(),
        accept_task: task.abort_handle(),
    };
    (handle, task)
}

#[test]
fn relinking_drops_the_superseded_pair_in_both_directions() {
    let mut state = SshLinkState::default();
    state.link("ssh-a", "machine-1");
    // The machine is now proven through another SSH host.
    state.link("ssh-b", "machine-1");
    assert_eq!(
        state.machine_to_ssh.get("machine-1").map(String::as_str),
        Some("ssh-b")
    );
    assert!(!state.ssh_to_machine.contains_key("ssh-a"));
    // The SSH host now reaches another machine.
    state.link("ssh-b", "machine-2");
    assert!(!state.machine_to_ssh.contains_key("machine-1"));
    assert_eq!(
        state.ssh_to_machine.get("ssh-b").map(String::as_str),
        Some("machine-2")
    );
    assert_eq!(state.machine_to_ssh.len(), 1);
    assert_eq!(state.ssh_to_machine.len(), 1);
}

#[tokio::test]
async fn an_edited_or_removed_ssh_host_stops_its_forward() {
    let kept = sample_host("ssh-kept", "kept", "10.0.0.1", Some("indo"));
    let edited = sample_host("ssh-edited", "edited", "10.0.0.2", Some("indo"));
    let removed = sample_host("ssh-removed", "removed", "10.0.0.3", Some("indo"));
    let probed = sample_host("ssh-probed", "probed", "10.0.0.4", Some("indo"));
    let mut state = SshLinkState::default();
    let mut tasks = Vec::new();
    for (n, host) in [&kept, &edited, &removed, &probed].into_iter().enumerate() {
        let origin = format!("http://127.0.0.1:{}", n + 1);
        let (handle, task) = parked_forward(&origin);
        state.origin_to_ssh.insert(origin, host.id.clone());
        state.forwards.insert(ForwardKey::of(host, 43821), handle);
        tasks.push(task);
    }
    let previous = vec![kept.clone(), edited.clone(), removed.clone()];
    let mut moved = edited.clone();
    moved.port = Some(2222);

    state.retain_current_forwards(Some(previous.as_slice()), &[kept.clone(), moved]);

    let left: HashSet<&str> = state.forwards.keys().map(|k| k.host_id.as_str()).collect();
    assert_eq!(left, HashSet::from(["ssh-kept", "ssh-probed"]));
    assert!(!state.origin_to_ssh.contains_key("http://127.0.0.1:2"));
    assert!(!state.origin_to_ssh.contains_key("http://127.0.0.1:3"));
    let mut tasks = tasks.into_iter();
    let kept_task = tasks.next().unwrap();
    for stale in tasks.by_ref().take(2) {
        let ended = tokio::time::timeout(Duration::from_secs(5), stale)
            .await
            .expect("a dropped forward stops listening");
        assert!(ended.unwrap_err().is_cancelled());
    }
    let probed_task = tasks.next().unwrap();
    assert!(
        !kept_task.is_finished(),
        "an unchanged host keeps its forward"
    );
    assert!(
        !probed_task.is_finished(),
        "a probed host no list named keeps its forward"
    );
}

#[tokio::test]
async fn an_ended_forward_is_forgotten_only_while_it_is_still_recorded() {
    let host = sample_host("ssh-ended", "ended", "10.0.0.5", Some("indo"));
    let key = ForwardKey::of(&host, 43821);
    let mut state = SshLinkState::default();
    let (handle, _task) = parked_forward("http://127.0.0.1:5");
    state.forwards.insert(key.clone(), handle);
    state
        .origin_to_ssh
        .insert("http://127.0.0.1:5".into(), host.id.clone());

    // An older forward under the same key ends after a newer one replaced it.
    state.forget_forward(&key, "http://127.0.0.1:6");
    assert!(state.forwards.contains_key(&key));

    state.forget_forward(&key, "http://127.0.0.1:5");
    assert!(
        state.forwards.is_empty(),
        "no dead candidate stays recorded"
    );
    assert!(state.origin_to_ssh.is_empty());
}

#[tokio::test]
async fn forward_permit_cap_rejects_excess_streams_and_recovers_on_drop() {
    let permits = Arc::new(tokio::sync::Semaphore::new(
        MAX_CONCURRENT_SSH_FORWARDS_PER_HOST,
    ));
    let mut held = Vec::new();
    for _ in 0..MAX_CONCURRENT_SSH_FORWARDS_PER_HOST {
        held.push(
            acquire_forward_permit(&permits, Duration::from_millis(50))
                .await
                .expect("permits up to cap succeed immediately"),
        );
    }
    assert!(
        acquire_forward_permit(&permits, Duration::from_millis(40))
            .await
            .is_none(),
        "stream past per-host cap must time out instead of spawning unbounded ssh -W"
    );
    held.pop();
    assert!(
        acquire_forward_permit(&permits, Duration::from_millis(50))
            .await
            .is_some(),
        "dropping one active forward frees a permit immediately"
    );
}

#[test]
fn match_ssh_hosts_skips_password_auth_and_matches_bracketed_ipv6_origins() {
    let mut pw_host = sample_host("ssh-pw", "omarchy", "100.91.254.71", Some("indo"));
    pw_host.auth_method = SshAuthMethod::Password;
    let key_host = sample_host("ssh-key", "omarchy", "100.91.254.71", Some("indo"));
    let ipv6_host = sample_host(
        "ssh-v6",
        "v6-box",
        "[FD7A:115C:A1E0:0:0:0:0:1]",
        Some("indo"),
    );

    let hosts = vec![pw_host, key_host, ipv6_host];

    // Password-auth hosts cannot succeed under `BatchMode=yes` and must be skipped even when
    // explicitly referenced.
    let matched = match_ssh_hosts(&hosts, None, Some("ssh-pw"), "omarchy", &[]);
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].id, "ssh-key");

    // Bracketed and non-compressed IPv6 SSH hostnames match canonical IPv6 published origins.
    let origins = vec![PublishedOrigin {
        kind: PublishedOriginKind::Tailscale,
        origin: "http://[fd7a:115c:a1e0::1]:43821".into(),
        observed_at: 1,
    }];
    let by_v6 = match_ssh_hosts(&hosts, None, None, "Unrelated Name", &origins);
    assert_eq!(by_v6.len(), 1);
    assert_eq!(by_v6[0].id, "ssh-v6");
}
