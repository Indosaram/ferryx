use super::*;

#[test]
fn ssh_projection_accepts_every_live_transport_state() {
    use crate::terminal::remote::RemoteConnectionState as S;
    for state in [S::Connected, S::Reconnecting] {
        assert!(
            ssh_projection_running(state),
            "{state:?} still owns a live target and must project as running"
        );
    }
    for state in [S::Disconnected, S::Expired] {
        assert!(
            !ssh_projection_running(state),
            "{state:?} has no live target and must not project as running"
        );
    }
}

/// A restored descriptor parks in `Reconnecting` until a redial lands. Nothing dials here:
/// the connector never answers and its retry delay never elapses, so the state is stable.
#[cfg(unix)]
#[tokio::test]
async fn restored_reconnecting_ssh_session_describes_as_running() {
    struct NeverAnswers;
    impl crate::terminal::remote::Connector for NeverAnswers {
        fn connect<'a>(
            &'a self,
            _: &'a crate::terminal::remote::RemoteSessionDescriptor,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Arc<dyn crate::terminal::remote::Transport>,
                            crate::ssh::bridge::BridgeError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::pending::<
                Result<
                    Arc<dyn crate::terminal::remote::Transport>,
                    crate::ssh::bridge::BridgeError,
                >,
            >())
        }
        fn delay(&self, _: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            Box::pin(std::future::pending())
        }
    }

    let terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        NeverAnswers,
    )));
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
            serde_json::from_value(serde_json::json!({
                "backendSessionId":"reconnecting-ssh",
                "target":{"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"remote-target"},
                "config":{
                    "host":{"id":"host","label":"host","hostname":"example.invalid","source":"manual","authMethod":"agent"},
                    "environment":{"platform":"posix","executor":"sh","version":"test","home":"/home","temp":"/tmp","git":true},
                    "helper":{"executable":"/helper","root":"/root"},
                    "projectId":"project","projectPath":"/project","worktree":null,"agentIdentity":null
                },
                "clientRequestId":"req","remoteCursor":"1","cols":80,"rows":24
            }))
            .unwrap();
    terminals.remote().restore(descriptor).unwrap();
    // `restore` publishes `Reconnecting` synchronously, and the unanswered dial can only
    // leave it there.
    assert_eq!(
        terminals
            .remote()
            .details("reconnecting-ssh")
            .unwrap()
            .state,
        crate::terminal::remote::RemoteConnectionState::Reconnecting
    );

    let router = SessionRouter::new(terminals);
    let details = router.describe_session("reconnecting-ssh").await.unwrap();
    assert!(
        details.running,
        "a restored Reconnecting SSH session must project as running"
    );
    assert_eq!(details.workspace_id.as_deref(), Some("project"));
    assert_eq!((details.cols, details.rows), (80, 24));
}

/// Regression: `SessionRouter::describe_session` reports `hub_owned: true` for SSH
/// controller sessions in `TerminalService::remote()`, so `ReferenceScreenCache` must serve
/// them from the shared hub mirror (`screen_hub`) without falling back to `ScreenPeerReplay`
/// / `ScreenFull`, while `grid_hub` stays `None` for WebSocket grid streams.
#[cfg(unix)]
#[tokio::test]
async fn ssh_controller_session_serves_reference_screen_from_shared_mirror() {
    use crate::daemon::perf_counters::Counter;
    use crate::remote::reference_chat::screen_cache::ReferenceScreenCache;

    struct NeverAnswers;
    impl crate::terminal::remote::Connector for NeverAnswers {
        fn connect<'a>(
            &'a self,
            _: &'a crate::terminal::remote::RemoteSessionDescriptor,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Arc<dyn crate::terminal::remote::Transport>,
                            crate::ssh::bridge::BridgeError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::pending())
        }
        fn delay(&self, _: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            Box::pin(std::future::pending())
        }
    }

    let terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        NeverAnswers,
    )));
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
            serde_json::from_value(serde_json::json!({
                "backendSessionId":"ssh-mirror-read",
                "target":{"hostId":"host","ownerId":"owner","epoch":"1","backendSessionId":"remote-target"},
                "config":{
                    "host":{"id":"host","label":"host","hostname":"example.invalid","source":"manual","authMethod":"agent"},
                    "environment":{"platform":"posix","executor":"sh","version":"test","home":"/home","temp":"/tmp","git":true},
                    "helper":{"executable":"/helper","root":"/root"},
                    "projectId":"project","projectPath":"/project","worktree":null,"agentIdentity":null
                },
                "clientRequestId":"req","remoteCursor":"1","cols":80,"rows":24
            }))
            .unwrap();
    terminals.remote().restore(descriptor).unwrap();

    let router = SessionRouter::new(Arc::clone(&terminals));
    let details = router.describe_session("ssh-mirror-read").await.unwrap();
    assert!(
        details.hub_owned,
        "SSH controller session must be hub_owned"
    );
    assert!(
        router.grid_hub("ssh-mirror-read").is_none(),
        "WebSocket grid_hub keeps SSH sessions on private parsers"
    );
    assert!(
        router.screen_hub("ssh-mirror-read").is_some(),
        "read-only screen_hub must expose the SSH controller's shared output hub"
    );

    let cache = ReferenceScreenCache::new();
    // Repeated reads while empty (Reconnecting, 0 output) must hit ScreenMirror directly.
    for _ in 0..3 {
        let empty = cache
            .read_passive(&router, "ssh-mirror-read")
            .await
            .unwrap();
        assert!(empty.text.is_empty());
        assert_eq!((empty.cols, empty.rows), (80, 24));
    }

    terminals
        .output_hub()
        .publish("ssh-mirror-read", b"omarchy prompt $ \r\n".to_vec())
        .expect("published to shared hub");
    let after = cache.read(&router, "ssh-mirror-read").await.unwrap();
    assert!(
        after.text.contains("omarchy prompt $"),
        "expected hub mirror text, got {:?}",
        after.text
    );
    assert_eq!(cache.counted(Counter::ScreenMirror), 4);
    assert_eq!(cache.counted(Counter::ScreenPeerReplay), 0);
    assert_eq!(cache.counted(Counter::ScreenFull), 0);
    assert_eq!(cache.mirrors_built(), 0);
}

#[test]
fn paired_session_stays_excluded_from_screen_hub() {
    let terminals = Arc::new(TerminalService::default());
    let paired_id = "daemon-session:deadbeef";
    drop(terminals.output_hub().register_session(paired_id));
    let router = SessionRouter::new(terminals);
    assert!(router.grid_hub(paired_id).is_none());
    assert!(router.screen_hub(paired_id).is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn ended_session_without_output_hub_never_inflates_peer_replay_or_full() {
    use crate::daemon::perf_counters::Counter;
    use crate::remote::reference_chat::screen_cache::{
        ReferenceScreenCache, ReferenceScreenReadError,
    };

    struct NeverAnswers;
    impl crate::terminal::remote::Connector for NeverAnswers {
        fn connect<'a>(
            &'a self,
            _: &'a crate::terminal::remote::RemoteSessionDescriptor,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Arc<dyn crate::terminal::remote::Transport>,
                            crate::ssh::bridge::BridgeError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::pending())
        }
        fn delay(&self, _: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            Box::pin(std::future::pending())
        }
    }

    let terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        NeverAnswers,
    )));
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
            serde_json::from_value(serde_json::json!({
                "backendSessionId":"ssh-ended-no-hub",
                "target":{"hostId":"h","ownerId":"o","epoch":"1","backendSessionId":"r-ended"},
                "config":{
                    "host":{"id":"h","label":"h","hostname":"example.invalid","source":"manual","authMethod":"agent"},
                    "environment":{"platform":"posix","executor":"sh","version":"t","home":"/tmp","temp":"/tmp","git":true},
                    "helper":{"executable":"/h","root":"/r"},
                    "projectId":"local","projectPath":"/p","worktree":null,"agentIdentity":null
                },
                "clientRequestId":"req-ended","remoteCursor":"1","cols":80,"rows":24
            }))
            .unwrap();
    terminals.remote().restore(descriptor).unwrap();
    // Simulate EOF teardown having already removed the session from output_hub while the
    // session registry still lists it.
    terminals.output_hub().remove_session("ssh-ended-no-hub");

    let router = SessionRouter::new(Arc::clone(&terminals));
    let details = router.describe_session("ssh-ended-no-hub").await.unwrap();
    assert!(
        !details.hub_owned,
        "a session whose output_hub entry is gone must not claim hub_owned"
    );
    let cache = ReferenceScreenCache::new();
    for _ in 0..3 {
        let err = cache
            .read_passive(&router, "ssh-ended-no-hub")
            .await
            .unwrap_err();
        assert!(matches!(err, ReferenceScreenReadError::Attach(_)));
    }
    assert_eq!(cache.counted(Counter::ScreenMirror), 0);
    assert_eq!(cache.counted(Counter::ScreenPeerReplay), 0);
    assert_eq!(cache.counted(Counter::ScreenFull), 0);
    assert_eq!(cache.mirrors_built(), 0);
}
