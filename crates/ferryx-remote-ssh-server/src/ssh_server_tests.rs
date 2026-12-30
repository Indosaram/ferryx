use super::*;

#[test]
fn reserved_user_and_own_account_are_allowed_case_insensitively() {
    assert!(ssh_user_allowed("ferryx", Some("i552267")));
    assert!(ssh_user_allowed("FERRYX", None));
    assert!(ssh_user_allowed("I552267", Some("i552267")));
    assert!(ssh_user_allowed("sook", Some(r"MAHO-WIN\sook")));
    assert!(!ssh_user_allowed("root", Some("i552267")));
    assert!(!ssh_user_allowed("", Some("i552267")));
    assert!(!ssh_user_allowed("someone", None));
}

#[test]
fn host_key_is_created_once_with_owner_only_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote").join(SSH_HOST_KEY_FILE);
    let first = load_or_create_host_key(&path).unwrap();
    let second = load_or_create_host_key(&path).unwrap();
    assert_eq!(first.public_key(), second.public_key());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[cfg(unix)]
#[test]
fn sftp_paths_resolve_against_home() {
    let home = Path::new("/home/me");
    assert_eq!(sftp_local_path(home, ""), PathBuf::from("/home/me"));
    assert_eq!(sftp_local_path(home, "~"), PathBuf::from("/home/me"));
    assert_eq!(
        sftp_local_path(home, "~/a/./b/../c"),
        PathBuf::from("/home/me/a/c")
    );
    assert_eq!(
        sftp_local_path(home, "docs"),
        PathBuf::from("/home/me/docs")
    );
    assert_eq!(sftp_local_path(home, "/tmp/x"), PathBuf::from("/tmp/x"));
    assert_eq!(sftp_wire_path(Path::new("/tmp/x")), "/tmp/x");
}

#[tokio::test]
async fn the_ssh_route_is_never_proxied_in_plaintext_by_the_relay() {
    ferryx_remote_core::install_crypto_provider();
    let state = ferryx_relay::relay_server::RelayState::new(vec![]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, ferryx_relay::relay_server::relay_router(state)).await;
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{addr}/host/m1/api/v1/tunnel/ssh"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UPGRADE_REQUIRED);
    server.abort();
}

struct AcceptAnyKey;

impl russh::client::Handler for AcceptAnyKey {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

const DEADLINE: Duration = Duration::from_secs(20);

async fn connect() -> russh::client::Handle<AcceptAnyKey> {
    let dir = tempfile::tempdir().unwrap();
    let key = load_or_create_host_key(&dir.path().join(SSH_HOST_KEY_FILE)).unwrap();
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let config = Arc::new(build_config(key));
    // start_stream reads the client's version line before it returns, so it runs beside the client.
    tokio::spawn(async move {
        let (_handle, session) = russh::server::start_stream(config, server_io, SshSession::new())
            .await
            .unwrap();
        let _ = session.await;
    });
    russh::client::connect_stream(
        Arc::new(russh::client::Config::default()),
        client_io,
        AcceptAnyKey,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn another_account_is_refused() {
    let mut client = tokio::time::timeout(DEADLINE, connect()).await.unwrap();
    // Any account but the one the server runs as (which may itself be root in a container).
    let other = if Account::current().name.as_deref() == Some("root") {
        "nobody"
    } else {
        "root"
    };
    let result = client.authenticate_none(other).await.unwrap();
    assert!(!result.success());
}

#[cfg(unix)]
#[tokio::test]
async fn exec_streams_stdin_to_stdout_and_returns_the_exit_code() {
    tokio::time::timeout(DEADLINE, async {
        let mut client = connect().await;
        assert!(client
            .authenticate_none(RESERVED_SSH_USER)
            .await
            .unwrap()
            .success());
        let mut channel = client.channel_open_session().await.unwrap();
        channel.exec(true, "cat; exit 42").await.unwrap();
        channel.data_bytes(&b"hello over ssh_v1"[..]).await.unwrap();
        channel.eof().await.unwrap();
        let mut stdout = Vec::new();
        let mut status = None;
        while let Some(message) = channel.wait().await {
            match message {
                russh::ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
        assert_eq!(stdout, b"hello over ssh_v1");
        assert_eq!(status, Some(42));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_sftp_subsystem_ends_with_exit_status_zero() {
    tokio::time::timeout(DEADLINE, async {
        let mut client = connect().await;
        assert!(client
            .authenticate_none(RESERVED_SSH_USER)
            .await
            .unwrap()
            .success());
        let mut channel = client.channel_open_session().await.unwrap();
        channel.request_subsystem(true, "sftp").await.unwrap();
        channel.eof().await.unwrap();
        let mut status = None;
        while let Some(message) = channel.wait().await {
            match message {
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
        assert_eq!(status, Some(0));
    })
    .await
    .unwrap();
}

#[test]
fn read_dir_entries_matches_all_files_and_includes_dots() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("alpha.txt"), b"a").unwrap();
    std::fs::write(dir.path().join("beta.txt"), b"bb").unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let entries = read_dir_entries(dir.path()).unwrap();
    let names: std::collections::BTreeSet<String> =
        entries.into_iter().map(|f| f.filename).collect();
    assert!(names.contains("."));
    assert!(names.contains(".."));
    assert!(names.contains("alpha.txt"));
    assert!(names.contains("beta.txt"));
    assert!(names.contains("sub"));
    assert_eq!(names.len(), 5);
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_opendir_5000_files() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..5000 {
        std::fs::write(dir.path().join(format!("f-{i:04}.txt")), b"x").unwrap();
    }
    let start = std::time::Instant::now();
    let entries = read_dir_entries(dir.path()).unwrap();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(entries.len(), 5002);
    println!("10WH_BENCH sftp_opendir_5000_files ms={elapsed_ms:.3}");
}
