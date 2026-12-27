//! The mux tunnel serving a real axum gateway to the paired-host HTTP client.

mod hermetic_home {
    use std::{ffi::OsString, path::PathBuf, sync::OnceLock};

    pub const ISOLATED_HOME_ENV: &str = "FERRYX_TEST_HOME";
    static HOME: OnceLock<PathBuf> = OnceLock::new();

    extern "C" fn isolate_home() {
        if std::env::var_os(ISOLATED_HOME_ENV).is_some() {
            return;
        }
        let started = std::time::UNIX_EPOCH
            .elapsed()
            .map_or(0, |elapsed| elapsed.as_nanos());
        let home = std::env::temp_dir().join(format!(
            "ferryx-paired-host-runtime-test-home-{}-{started}",
            std::process::id()
        ));
        let _ = std::fs::create_dir(&home);
        let real = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        for (key, dir) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
            if let (None, Some(real)) = (std::env::var_os(key), real.as_ref()) {
                std::env::set_var(key, PathBuf::from(real).join(dir));
            }
        }
        for key in [
            "FERRYX_DATA_DIR",
            "FERRYX_SESSION_DIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            std::env::remove_var(key);
        }
        let value = OsString::from(&home);
        std::env::set_var("HOME", &value);
        if cfg!(windows) {
            for key in ["USERPROFILE", "LOCALAPPDATA", "APPDATA"] {
                std::env::set_var(key, &value);
            }
            for dir in ["Roaming", "Local"] {
                let _ = std::fs::create_dir_all(home.join("AppData").join(dir));
            }
        }
        std::env::set_var(ISOLATED_HOME_ENV, &value);
        let _ = HOME.set(home);
        unsafe { libc::atexit(remove_home) };
    }

    extern "C" fn remove_home() {
        if let Some(home) = HOME.get() {
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[used]
    #[cfg_attr(target_os = "linux", link_section = ".init_array")]
    #[cfg_attr(
        target_os = "macos",
        link_section = "__DATA,__mod_init_func,mod_init_funcs"
    )]
    #[cfg_attr(windows, link_section = ".CRT$XCU")]
    static ISOLATE_HOME: extern "C" fn() = isolate_home;
}

#[cfg(target_os = "macos")]
mod test_descriptor_limit {
    extern "C" fn raise_on_start() {
        ferryx_foundation::fd_limit::raise_file_descriptor_limit();
    }

    #[used]
    #[link_section = "__DATA,__mod_init_func,mod_init_funcs"]
    static RAISE_ON_START: extern "C" fn() = raise_on_start;
}

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_remote_core::attach_crypto::{AttachError, AttachInitiator};
use ferryx_remote_core::attached_via::AttachPath;
use ferryx_remote_core::auth::{AuthManager, DeviceAccessScope, DevicePermission};
use ferryx_remote_core::relay_mux::{
    parse_resume_reply, resume_hello, RelayMuxClient, ResumeOp, ResumeReply, SecureAttachment,
};
use ferryx_remote_core::resume_pipe::{mint_resume_id, ResumeConfig, ResumeOwner, ResumePipe};
use ferryx_remote_core::session_transport::{
    connect_registered_gateway, establish_session, serve_resumable_gateway, serve_secure_gateway,
    AttachPeerRegistry, SessionTransport,
};
use ferryx_remote_core::test_support::{encrypted_pair, random_attach_identity};
use std::sync::Arc;
use std::time::Duration;

/// A paired HTTP request over a mux channel must reach a real gateway and get its answer.
/// The gateway is the daemon's axum server, whose hyper HTTP/1 connection treats a read EOF
/// before the response as an aborted request: a client that half-closed the channel after
/// writing the request never received a response, and every paired request fell back to a
/// new legacy relay session.
#[tokio::test]
async fn a_paired_http_request_over_mux_is_answered_by_an_axum_gateway() {
    let app = axum::Router::new().route(
        "/api/v1/health",
        axum::routing::get(|| async {
            // A handler still running when the request's channel would have been half-closed,
            // as any real paired route is. The fixed code passes whatever this latency is.
            tokio::time::sleep(Duration::from_millis(20)).await;
            axum::Json(serde_json::json!({ "ok": true }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (client_secure, server_secure) = encrypted_pair().await;
    let server_task = tokio::spawn(async move {
        serve_secure_gateway(server_secure, move || async move {
            tokio::net::TcpStream::connect(addr).await
        })
        .await
    });
    let mux = RelayMuxClient::handshake(
        client_secure,
        Duration::from_secs(30),
        Duration::from_secs(90),
    )
    .await
    .expect("mux handshake");

    for _ in 0..3 {
        let mut stream = mux.open_stream().unwrap();
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            ferryx_paired_host_runtime::secure_http::mux_http_request(
                &mut stream,
                "GET",
                "/api/v1/health",
                &[],
                None,
                64 * 1024,
            ),
        )
        .await
        .expect("the gateway answers")
        .map_err(|(error, _)| error.code)
        .expect("a response, not a dropped connection");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, br#"{"ok":true}"#);
    }
    assert!(mux.is_live());
    mux.mark_dead();
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

#[tokio::test]
async fn a_device_revoked_while_detached_is_refused_and_its_gateway_socket_released() {
    let auth = Arc::new(AuthManager::new());
    let machine = random_attach_identity();
    let device_secret = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
    let device_key = x25519_dalek::PublicKey::from(&device_secret).to_bytes();
    auth.register_scoped_pairing_capability_with_attach(
        "resume-revocation",
        DevicePermission::Control,
        DeviceAccessScope::Machine,
        Some(STANDARD.encode(device_key)),
    )
    .expect("capability");
    let (_token, device) = auth
        .exchange_pairing_code("resume-revocation", "Laptop")
        .expect("pair");

    // The gateway drops the device's connections on revocation, as its socket handlers do.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut revoked = auth.device_revocation(&device.id).expect("live device");
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        revoked.wait_for(|revoked| *revoked).await.expect("signal");
        drop(socket);
    });

    let attach = |session: &'static str| {
        let auth = Arc::clone(&auth);
        let machine = machine.clone();
        let device_private = device_secret.to_bytes();
        async move {
            let (client_io, server_io) = tokio::io::duplex(256 * 1024);
            let server = tokio::spawn({
                let machine = machine.clone();
                async move {
                    establish_session(
                        server_io,
                        true,
                        Some(&machine),
                        "m1",
                        session,
                        "1",
                        move |key: &[u8; 32]| auth.authorizes_attach_key_bytes(key),
                    )
                    .await
                }
            });
            let initiator =
                AttachInitiator::new(&device_private, &machine.public_key, "m1", session, "1")
                    .unwrap();
            let client = initiator.connect(client_io).await;
            (client, server.await.expect("server join"))
        }
    };

    let (client, server) = attach("s1").await;
    let (mut client, _) = client.expect("paired device attaches");
    let SessionTransport::Attached { secure, .. } = server.expect("accepted") else {
        panic!("expected attached");
    };
    let peers = Arc::new(AttachPeerRegistry::default());
    let mut open_connections = peers.subscribe_len();
    let stream_owner = ResumeOwner {
        device_key,
        enrollment_epoch: "1".to_owned(),
    };
    tokio::spawn({
        let peers = Arc::clone(&peers);
        async move {
            serve_resumable_gateway(secure, stream_owner, move || {
                let peers = Arc::clone(&peers);
                async move { connect_registered_gateway(addr, device_key, &peers).await }
            })
            .await
        }
    });
    client
        .send_frame(&resume_hello(ResumeOp::Open, &mint_resume_id()))
        .await
        .expect("send hello");
    assert_eq!(
        parse_resume_reply(&client.recv_frame().await.expect("hello answer")),
        ResumeReply::Accepted
    );
    let (pipe, io) = ResumePipe::new(ResumeConfig::client());
    let attachment = SecureAttachment::attach(client, &pipe)
        .await
        .expect("attach");
    let attached = tokio::spawn(attachment.run());
    let mux = RelayMuxClient::over_stream(pipe, io, AttachPath::Relay.into());
    let _channel = mux.open_stream().expect("channel");
    tokio::time::timeout(
        Duration::from_secs(5),
        open_connections.wait_for(|open| *open == 1),
    )
    .await
    .expect("registered in time")
    .expect("registry");
    attached.abort();

    assert!(auth.revoke_device(&device.id).expect("revoke"));
    tokio::time::timeout(
        Duration::from_secs(5),
        open_connections.wait_for(|open| *open == 0),
    )
    .await
    .expect("released in time")
    .expect("registry");
    let (client, server) = attach("s2").await;
    assert!(matches!(client, Err(AttachError::KeyNotBound)));
    assert!(matches!(server, Err(AttachError::KeyNotBound)));
}
