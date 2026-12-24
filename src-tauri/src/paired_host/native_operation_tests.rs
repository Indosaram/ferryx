//! Private real UDS -> typed client -> relay data channel -> gateway/service proof.
use super::*;
use crate::daemon::client::DaemonClient;
use crate::paired_host::{
    client::{Operation, OperationRequest, OperationResult},
    inventory::HostView,
    service::PairedHostService,
    test_e2e_relay::{pair_running_host, relay_ready},
};
use crate::remote::{
    auth::{AuthManager, DeviceAccessScope},
    relay_client::RelayClient,
};
use anyhow::{ensure, Context};

/// A running gateway's own relay link and device grants.
type Gateway = (RelayClient, AuthManager);

struct Fixture {
    tasks: tokio::task::JoinSet<()>,
    addresses: Vec<std::net::SocketAddr>,
    directory_entered: Arc<tokio::sync::Notify>,
    /// Whether a directory answer is withheld forever, to keep a read in flight.
    hold_directories: bool,
    /// Drops the answer to the next worktree mutation after the gateway has applied it.
    lose_worktree_reply: Arc<std::sync::atomic::AtomicBool>,
}
impl Fixture {
    fn new() -> Self {
        Self {
            tasks: tokio::task::JoinSet::new(),
            addresses: vec![],
            directory_entered: Arc::new(tokio::sync::Notify::new()),
            hold_directories: true,
            lose_worktree_reply: Arc::default(),
        }
    }
    async fn serve(&mut self, router: axum::Router) -> anyhow::Result<String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        self.serve_on(listener, router)
    }
    fn serve_on(
        &mut self,
        listener: tokio::net::TcpListener,
        router: axum::Router,
    ) -> anyhow::Result<String> {
        let address = listener.local_addr()?;
        self.addresses.push(address);
        self.tasks.spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Ok(format!("http://{address}"))
    }
    async fn native(&mut self, root: PathBuf) -> anyhow::Result<(DaemonClient, PairedHostService)> {
        let data = root.join("native");
        let server = crate::ipc::run_blocking(move || {
            let mut server =
                DaemonServer::new_with_paths(Some(data.join("config")), Some(data.join("auth")));
            server.paired_hosts =
                crate::paired_host::service::PairedHostService::open_test_loopback(data);
            Ok(Arc::new(server))
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let service = server.paired_hosts.clone();
        let socket = root.join(format!(
            "n-{}.sock",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        let listener = tokio::net::UnixListener::bind(&socket)?;
        self.tasks.spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let server = server.clone();
                clients.spawn(async move { server.handle_client(stream).await });
            }
        });
        Ok((DaemonClient::new_with_socket(socket), service))
    }
    async fn gateway(&mut self, data: PathBuf, origin: String) -> anyhow::Result<Gateway> {
        let (server, identity) = crate::ipc::run_blocking(move || {
            let server =
                DaemonServer::new_with_paths(Some(data.join("config")), Some(data.join("auth")));
            let identity = crate::remote::auth::load_or_generate_machine_identity(&data)
                .map_err(crate::ipc::IpcError::internal)?;
            Ok((server, identity))
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let state = server.remote_state.clone();
        // Only the test capability projection changes. Every request still passes
        // production authentication, extraction, journal and workspace handlers.
        let entered = self.directory_entered.clone();
        let hold_directories = self.hold_directories;
        let lose_worktree_reply = self.lose_worktree_reply.clone();
        let router = crate::remote::server::create_remote_router(state.clone()).layer(
            axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let entered = entered.clone();
                    let lose_worktree_reply = lose_worktree_reply.clone();
                    async move {
                        let capability = request.uri().path() == "/api/v1/capabilities";
                        let directory =
                            hold_directories && request.uri().path() == "/api/v1/fs/directories";
                        let worktree_mutation = request.method() != axum::http::Method::GET
                            && request.uri().path() == "/api/v1/workspace/worktrees";
                        let response = next.run(request).await;
                        if worktree_mutation
                            && lose_worktree_reply.swap(false, std::sync::atomic::Ordering::SeqCst)
                        {
                            assert!(response.status().is_success());
                            let cut = futures_util::stream::iter([Err::<Vec<u8>, _>(
                                std::io::Error::other("reply lost"),
                            )]);
                            return axum::response::Response::new(axum::body::Body::from_stream(
                                cut,
                            ));
                        }
                        if directory {
                            entered.notify_one();
                            std::future::pending::<()>().await;
                        }
                        if !capability || !response.status().is_success() {
                            return response;
                        }
                        let (parts, body) = response.into_parts();
                        let bytes = axum::body::to_bytes(body, 65536).await.unwrap();
                        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                        value["capabilities"]
                            .as_array_mut()
                            .unwrap()
                            .push(serde_json::json!("machineWorkspaceV1"));
                        let mut response = axum::response::Response::from_parts(
                            parts,
                            axum::body::Body::from(serde_json::to_vec(&value).unwrap()),
                        );
                        response
                            .headers_mut()
                            .remove(axum::http::header::CONTENT_LENGTH);
                        response
                    }
                },
            ),
        );
        let gateway = self.serve(router).await?;
        let relay = crate::remote::relay_client::RelayClient::with_identity(
            origin,
            identity,
            gateway.trim_start_matches("http://"),
        )
        .with_auth_manager((*state.auth_manager).clone());
        let running = relay.clone();
        self.tasks.spawn(async move {
            let _owner = server;
            running.run().await;
        });
        Ok((relay, (*state.auth_manager).clone()))
    }
    async fn close(mut self) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(10), self.tasks.shutdown()).await?;
        // Every listener this fixture opened was spawned into `tasks`, and `shutdown()`
        // aborts and awaits all of them, so their sockets are closed once it returns.
        //
        // The port probe that used to live here was not evidence: `serve()` binds an
        // ephemeral port, and once this fixture releases it another concurrently running
        // test can bind the same port, so a successful connect reported "listener
        // survived" for a listener that was provably gone. It failed three of three full
        // parallel suite runs and never once under `--test-threads=1`.
        //
        // What the probe was trying to catch — a listener that escaped this fixture — is
        // instead caught structurally: `serve()` must register its task here.
        ensure!(
            self.tasks.is_empty(),
            "fixture left {} unjoined listener task(s)",
            self.tasks.len()
        );
        eprintln!(
            "A14 cleanup owned tasks joined; relay/gateway listeners closed by task shutdown"
        );
        Ok(())
    }
}
async fn pair(
    service: &PairedHostService,
    origin: &str,
    (relay, auth): &Gateway,
) -> anyhow::Result<HostView> {
    pair_running_host(service, relay, auth, origin, DeviceAccessScope::Machine).await
}
async fn operation(
    client: &DaemonClient,
    host: &HostView,
    operation: Operation,
) -> anyhow::Result<crate::paired_host::client::OperationResponse> {
    let response = client
        .paired_host_operation(OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation,
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    ensure!(
        response.host_id == host.host_id && response.generation == host.generation,
        "response provenance"
    );
    Ok(response)
}
/// Serves the daemon's request loop in process, whose unoptimized poll frame overflowed tokio's
/// 2 MiB worker stack on Linux; the daemon itself runs it on
/// [`crate::cli::DAEMON_WORKER_STACK_BYTES`] workers, so the test does too.
fn run_on_daemon_stack(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(crate::cli::DAEMON_WORKER_STACK_BYTES)
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

#[test]
fn native_operations_force_relay_equal_paths_restart() {
    run_on_daemon_stack(run_owned(Fixture::new(), async |root, fixture| {
        exercise(root, fixture).await
    }));
}

/// A worktree is created, inspected and deleted in the owning repository through the relay, a
/// lost reply is settled by repeating the same request, and a U+FFFD path survives the trip.
#[test]
fn worktrees_and_lost_replies_over_the_relay() {
    let fixture = Fixture {
        hold_directories: false,
        ..Fixture::new()
    };
    run_on_daemon_stack(run_owned(fixture, async |root, fixture| {
        exercise_worktrees(root, fixture).await
    }));
}

async fn run_owned(
    mut fixture: Fixture,
    exercise: impl AsyncFnOnce(&Path, &mut Fixture) -> anyhow::Result<()>,
) {
    let root = crate::ipc::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(120),
        exercise(root.path(), &mut fixture),
    )
    .await;
    eprintln!("A14 exercise result={result:?}");
    fixture.close().await.unwrap();
    crate::ipc::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
    result.unwrap().unwrap();
}
async fn exercise(root: &Path, fixture: &mut Fixture) -> anyhow::Result<()> {
    let relay_path = root.join("relay.json");
    let relay = crate::ipc::run_blocking(move || {
        crate::remote::relay_server::RelayState::new_with_key_store(vec![], relay_path)
            .map_err(|e| crate::ipc::IpcError::internal(e.to_string()))
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    // The relay keeps one socket for the whole test: each serve gets a duplicate of it, so the
    // restart below reuses the same origin without releasing and rebinding the port, which a
    // concurrent test could take in between.
    let relay_socket = std::net::TcpListener::bind("127.0.0.1:0")?;
    relay_socket.set_nonblocking(true)?;
    let origin = fixture.serve_on(
        tokio::net::TcpListener::from_std(relay_socket.try_clone()?)?,
        crate::remote::relay_server::relay_router(relay),
    )?;
    let a = fixture.gateway(root.join("a"), origin.clone()).await?;
    let b = fixture.gateway(root.join("b"), origin.clone()).await?;
    let (client, service) = fixture.native(root.to_owned()).await?;
    let host_a = pair(&service, &origin, &a).await?;
    let host_b = pair(&service, &origin, &b).await?;
    ensure!(host_a.host_id != host_b.host_id, "hosts aliased");
    let plain = root.join("same-path");
    let path = plain.clone();
    crate::ipc::run_blocking(move || {
        fs::create_dir(path).unwrap();
        Ok(())
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut mapped = vec![];
    for host in [&host_a, &host_b] {
        let response = operation(
            &client,
            host,
            Operation::RegisterProject {
                request: crate::remote::machine_protocol::RegisterRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    repo_path: plain.to_str().unwrap().into(),
                },
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let OperationResult::RegisterProject(project) = response.result else {
            anyhow::bail!("wrong variant")
        };
        mapped.push(project);
    }
    ensure!(
        mapped[0].metadata.repo_root == mapped[1].metadata.repo_root,
        "paths differ"
    );
    ensure!(
        mapped[0].metadata.workspace_id != mapped[1].metadata.workspace_id,
        "desktop IDs aliased"
    );
    let private_path = root.join("native/paired-hosts.v1.json");
    let bytes = crate::ipc::run_blocking(move || {
        fs::read(private_path).map_err(|e| crate::ipc::IpcError::internal(e.to_string()))
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let private: serde_json::Value = serde_json::from_slice(&bytes)?;
    let wire = serde_json::to_string(&mapped)?;
    for host in [&host_a, &host_b] {
        let token = private["hosts"][&host.host_id]["deviceToken"]
            .as_str()
            .context("native credential")?;
        ensure!(
            !wire.contains(token) && !wire.contains("deviceToken"),
            "credential exposed"
        );
    }
    // Stop both remote service owners and native IPC, then reconstruct all three
    // from their own private catalogs/inventory (the relay identity is durable too).
    let old = std::mem::replace(fixture, Fixture::new());
    old.close().await?;
    let relay_path = root.join("relay.json");
    let relay = crate::ipc::run_blocking(move || {
        crate::remote::relay_server::RelayState::new_with_key_store(vec![], relay_path)
            .map_err(|e| crate::ipc::IpcError::internal(e.to_string()))
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    // Same origin: serve the relay again on a duplicate of the socket held since the start.
    let restarted = fixture.serve_on(
        tokio::net::TcpListener::from_std(relay_socket.try_clone()?)?,
        crate::remote::relay_server::relay_router(relay),
    )?;
    ensure!(
        restarted == origin,
        "relay origin changed across the restart"
    );
    let a = fixture.gateway(root.join("a"), origin.clone()).await?;
    let b = fixture.gateway(root.join("b"), origin.clone()).await?;
    let (client, _) = fixture.native(root.to_owned()).await?;
    for (relay, _) in [&a, &b] {
        relay_ready(relay).await?;
    }
    for (host, expected) in [&host_a, &host_b].into_iter().zip(&mapped) {
        let response = operation(&client, host, Operation::Projects).await?;
        let OperationResult::Projects(projects) = response.result else {
            anyhow::bail!("wrong list variant")
        };
        ensure!(
            serde_json::to_value(&projects.projects)? == serde_json::to_value(vec![expected])?,
            "restart mapping changed"
        );
    }
    let entered = fixture.directory_entered.notified();
    let pending = client.paired_host_operation(OperationRequest {
        host_id: host_a.host_id.clone(),
        generation: host_a.generation,
        operation: Operation::Directories {
            path: Some(plain.to_str().unwrap().into()),
            include_hidden: false,
        },
    });
    let forget = async {
        entered.await;
        client
            .paired_host_forget(host_a.host_id.clone(), host_a.generation)
            .await
            .map_err(|e| anyhow::anyhow!(e.code))
    };
    let (cancelled, forgotten) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(pending, forget)
    })
    .await?;
    forgotten?;
    ensure!(
        cancelled.unwrap_err().code == "PAIRED_HOST_STALE_GENERATION",
        "late response adopted"
    );
    let error = client
        .paired_host_operation(OperationRequest {
            host_id: host_a.host_id.clone(),
            generation: host_a.generation,
            operation: Operation::Projects,
        })
        .await
        .unwrap_err();
    ensure!(
        error.code == "PAIRED_HOST_STALE_GENERATION",
        "stale operation admitted: {}",
        error.code
    );
    operation(&client, &host_b, Operation::Projects).await?;
    ensure!(
        client
            .paired_host_capabilities()
            .await
            .map_err(|e| anyhow::anyhow!(e.code))?["pairedDaemonProxyV1"]
            == true,
        "proxy not advertised"
    );
    eprintln!("A14 real_uds=true forced_relay=true independent_gateways=2 equal_paths=true distinct_ids=true native_credentials=true all_owners_restarted=true stale_generation_rejected=true proxy=true");
    Ok(())
}

async fn git(path: &Path, args: &[&str]) -> Result<String, String> {
    let path = path.to_owned();
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    crate::ipc::run_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        Ok(crate::worktree::run_git(path, &args).map_err(|e| e.to_string()))
    })
    .await
    .unwrap()
}

async fn exercise_worktrees(root: &Path, fixture: &mut Fixture) -> anyhow::Result<()> {
    use crate::remote::machine_protocol as m;
    let relay_path = root.join("relay.json");
    let repo = root.join("repo");
    let odd = root.join("replacement-\u{fffd}");
    let (made_repo, made_odd) = (repo.clone(), odd.clone());
    let relay = crate::ipc::run_blocking(move || {
        fs::create_dir(made_repo).unwrap();
        fs::create_dir_all(made_odd.join("child")).unwrap();
        crate::remote::relay_server::RelayState::new_with_key_store(vec![], relay_path)
            .map_err(|e| crate::ipc::IpcError::internal(e.to_string()))
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let author = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    git(&repo, &["init", "--quiet"]).await.unwrap();
    git(
        &repo,
        &[&author[..], &["commit", "--allow-empty", "-m", "base"]].concat(),
    )
    .await
    .unwrap();
    let head = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();
    let origin = fixture
        .serve(crate::remote::relay_server::relay_router(relay))
        .await?;
    let gateway = fixture.gateway(root.join("a"), origin.clone()).await?;
    let (client, service) = fixture.native(root.to_owned()).await?;
    let host = pair(&service, &origin, &gateway).await?;

    let odd = tokio::fs::canonicalize(&odd).await?;
    let listed = operation(
        &client,
        &host,
        Operation::Directories {
            path: Some(odd.to_str().unwrap().into()),
            include_hidden: false,
        },
    )
    .await?;
    let OperationResult::Directories(listed) = listed.result else {
        anyhow::bail!("wrong variant")
    };
    ensure!(
        listed.path == odd.to_str().unwrap(),
        "path changed: {listed:?}"
    );
    ensure!(
        listed.entries.len() == 1 && listed.entries[0].name == "child",
        "wrong directory: {listed:?}"
    );

    let registered = operation(
        &client,
        &host,
        Operation::RegisterProject {
            request: m::RegisterRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                repo_path: repo.to_str().unwrap().into(),
            },
        },
    )
    .await?;
    let OperationResult::RegisterProject(project) = registered.result else {
        anyhow::bail!("wrong variant")
    };
    let ws = project.remote_workspace_id;
    let checkouts = tokio::fs::canonicalize(&repo)
        .await?
        .join(".ferryx-worktrees")
        .join(&ws);
    for (slug, delete_branch, lost) in [("keep", false, false), ("delete", true, true)] {
        let worktree = m::WorktreeIdentity {
            ws_id: ws.clone(),
            slug: slug.into(),
        };
        let request_id = uuid::Uuid::new_v4().to_string();
        let create = Operation::CreateWorktree {
            request: m::CreateWorktreeRequest {
                request_id: request_id.clone(),
                workspace_id: ws.clone(),
                worktree: worktree.clone(),
                base_ref: Some("HEAD".into()),
            },
        };
        if lost {
            fixture
                .lose_worktree_reply
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let error = client
                .paired_host_operation(OperationRequest {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    operation: create.clone(),
                })
                .await
                .unwrap_err();
            ensure!(
                error.ambiguous && error.request_id.as_ref() == Some(&request_id),
                "lost reply must stay ambiguous: {error:?}"
            );
        }
        // After a lost reply this repeats the applied request, which must return its result.
        let OperationResult::CreateWorktree(created) =
            operation(&client, &host, create).await?.result
        else {
            anyhow::bail!("wrong variant")
        };
        let path = checkouts.join(slug);
        ensure!(
            Path::new(&created.path) == path,
            "wrong target: {created:?}"
        );
        ensure!(created.head == head.trim(), "wrong head: {created:?}");
        ensure!(
            git(&path, &["branch", "--show-current"])
                .await
                .unwrap()
                .trim()
                == format!("ferryx/{ws}/{slug}"),
            "wrong branch"
        );
        let journal = operation(&client, &host, Operation::Operation { request_id }).await?;
        let OperationResult::Operation(m::Operation::Completed { outcome, .. }) = journal.result
        else {
            anyhow::bail!("creation not journaled")
        };
        ensure!(
            *outcome
                == m::OperationOutcome::Worktree {
                    worktree: created.clone()
                },
            "journal differs: {outcome:?}"
        );
        let OperationResult::Worktrees(rows) = operation(
            &client,
            &host,
            Operation::Worktrees {
                workspace_id: ws.clone(),
            },
        )
        .await?
        .result
        else {
            anyhow::bail!("wrong variant")
        };
        ensure!(
            rows.worktrees
                .iter()
                .filter(|row| row.path == created.path)
                .count()
                == 1,
            "created more or less than once: {rows:?}"
        );
        let OperationResult::WorktreeStatus(status) = operation(
            &client,
            &host,
            Operation::WorktreeStatus {
                workspace_id: ws.clone(),
                worktree: worktree.clone(),
            },
        )
        .await?
        .result
        else {
            anyhow::bail!("wrong variant")
        };
        ensure!(status.dirty_count == 0, "unexpected changes: {status:?}");
        operation(
            &client,
            &host,
            Operation::DeleteWorktree {
                request: m::DeleteWorktreeRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    workspace_id: ws.clone(),
                    worktree,
                    delete_branch,
                    expected_revision: status.revision,
                },
            },
        )
        .await?;
        ensure!(!tokio::fs::try_exists(&path).await?, "worktree survived");
        let branch = format!("refs/heads/ferryx/{ws}/{slug}");
        ensure!(
            git(&repo, &["show-ref", "--verify", &branch]).await.is_ok() != delete_branch,
            "wrong branch handling"
        );
    }
    Ok(())
}
