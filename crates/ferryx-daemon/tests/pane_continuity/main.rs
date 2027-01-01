#![recursion_limit = "512"]
//! Pane continuity across real daemon processes. Every daemon is this test binary re-run as a
//! child in its own directories; the owner's daemon, runtime directory and accounts are never
//! touched.

mod batched_close_tests;
mod harness;
mod scenarios;
mod shared_content;

use std::io::{BufRead as _, Write as _};
use std::sync::Arc;

/// One daemon process: the real boot path plus the machine gateway on a loopback port.
#[test]
fn daemon_child() {
    if std::env::var_os(harness::CHILD_ENV).is_none() {
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use ferryx_remote_core::auth::{DeviceAccessScope, DevicePermission};
            let data = std::path::PathBuf::from(std::env::var_os("FERRYX_DATA_DIR").unwrap());
            let mut server = ferryx_daemon::daemon::server::DaemonServer::new_for_daemon_boot();
            // The pairing relay of these tests is plain loopback.
            server.set_paired_hosts_for_test(
                ferryx_paired_host_runtime::service::PairedHostService::open_test_loopback(data),
            );
            let server = Arc::new(server);
            let state = server.remote_state().clone();
            let pin = state
                .auth_manager
                .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
                .unwrap();
            let (token, _) = state
                .auth_manager
                .exchange_pairing_code(&pin, "continuity-harness")
                .unwrap();
            let pin = state
                .auth_manager
                .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Mirror)
                .unwrap();
            let (phone, _) = state
                .auth_manager
                .exchange_pairing_code(&pin, "continuity-phone")
                .unwrap();
            let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = gateway.local_addr().unwrap().port();
            let router = ferryx_daemon::remote::server::create_remote_router(state.clone());
            tokio::spawn(async move {
                axum::serve(
                    gateway,
                    router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .await
                .unwrap();
            });
            // A second single-use grant, which the second machine redeems as a real pairing
            // does, and the machine id the gateway will prove it with.
            let pairing = state
                .auth_manager
                .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
                .unwrap();
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let handover = std::env::var_os(harness::HANDOVER_ENV).map(std::path::PathBuf::from);
            let serving = tokio::spawn(
                Arc::clone(&server)
                    .run_server_with_handover_and_readiness(handover, Some(ready_tx)),
            );
            if ready_rx.await.is_err() {
                // The daemon gave up before readiness; its own answer says why.
                panic!("daemon ended before readiness: {:?}", serving.await);
            }
            let capabilities: serde_json::Value = reqwest::Client::new()
                .get(format!("http://127.0.0.1:{port}/api/v1/capabilities"))
                .bearer_auth(&token)
                .timeout(harness::WAIT)
                .send()
                .await
                .expect("own capabilities")
                .json()
                .await
                .expect("capabilities JSON");
            let machine_id = capabilities["machineId"]
                .as_str()
                .unwrap_or_else(|| panic!("no machine id: {capabilities}"));
            let line = serde_json::json!({
                "port": port,
                "token": token,
                "phone": phone,
                "pairing": pairing,
                "machineId": machine_id,
                "socket": ferryx_foundation::runtime_paths::get_socket_path(),
            });
            println!("\n{}{line}", harness::READY_PREFIX);
            std::io::stdout().flush().unwrap();
            serving.await.unwrap().unwrap();
        });
}

/// The stub agent and stub shell: it reports its start to the test, then does what the test
/// says. Its connection closing is how the test learns that the process ended.
#[test]
fn stub_process() {
    let Some(address) = std::env::var_os(harness::STUB_ADDR_ENV) else {
        return;
    };
    // The daemon child carries the address too, to hand it on; it is not a stub.
    if std::env::var_os(harness::STUB_ROLE_ENV).is_none() {
        return;
    }
    #[cfg(unix)]
    if std::env::var_os(harness::STUB_IGNORE_HUP_ENV).is_some() {
        // SAFETY: setting a signal disposition to ignore installs no handler code.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    }
    let mut stream =
        std::net::TcpStream::connect(address.to_str().unwrap()).expect("test is listening");
    let hello = serde_json::json!({
        "pid": std::process::id(),
        "role": std::env::var(harness::STUB_ROLE_ENV).unwrap_or_default(),
        "args": std::env::var(harness::STUB_ARGS_ENV).unwrap_or_default(),
        "cwd": std::env::current_dir().unwrap(),
    });
    // One write, so that a killed stub is either seen or never sent anything.
    stream.write_all(format!("{hello}\n").as_bytes()).unwrap();
    // Answers a probe typed into the pane, so that a test sees input arrive and output return.
    std::thread::spawn(|| {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if line.starts_with("probe ") {
                println!("got {line}");
            }
        }
    });
    for line in std::io::BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        match line.split_once(' ') {
            Some(("exit", code)) => std::process::exit(code.parse().unwrap()),
            Some((command @ ("lines" | "coloured"), range)) => {
                let text = match command {
                    "lines" => shared_content::numbered,
                    _ => shared_content::coloured,
                };
                let (from, to) = range.split_once(' ').unwrap();
                let mut out = std::io::BufWriter::new(std::io::stdout().lock());
                // The test runner's own output stands on this row.
                writeln!(out).unwrap();
                for line in from.parse().unwrap()..=to.parse().unwrap() {
                    writeln!(out, "{}", text(line)).unwrap();
                }
                out.flush().unwrap();
            }
            Some(("osc", state)) => {
                print!("\x1b]7501;state={state}\x1b\\");
                std::io::stdout().flush().unwrap();
            }
            _ => {}
        }
    }
}
