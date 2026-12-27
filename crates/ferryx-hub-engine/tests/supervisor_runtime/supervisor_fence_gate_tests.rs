    use ferryx_hub_engine::supervisor::fence_gate::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;
    use async_trait::async_trait;

    /// Answers pushes from a script keyed by host; counts them.
    struct Scripted {
        answers: Mutex<BTreeMap<Option<String>, Result<(), String>>>,
        pushes: Mutex<Vec<Option<String>>>,
        stood_down: AtomicBool,
    }

    impl Scripted {
        fn new(answers: &[(Option<&str>, Result<(), &str>)]) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(
                    answers
                        .iter()
                        .map(|(host, answer)| {
                            (host.map(str::to_owned), answer.map_err(str::to_owned))
                        })
                        .collect(),
                ),
                pushes: Mutex::new(Vec::new()),
                stood_down: AtomicBool::new(false),
            })
        }
    }

    #[async_trait]
    impl FencePush for Scripted {
        async fn push_fence(&self, host_id: Option<&str>) -> Result<(), String> {
            let key = host_id.map(str::to_owned);
            self.pushes.lock().unwrap().push(key.clone());
            self.answers
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or(Ok(()))
        }

        fn stand_down(&self) {
            self.stood_down.store(true, Ordering::SeqCst);
        }
    }

    /// A host too old for another bot's fence holds that host's dispatches (listed once a
    /// dispatch waits) and is pushed again before each, but never stands the hub down.
    #[tokio::test]
    async fn a_peer_too_old_for_the_bot_holds_its_host_without_standing_down() {
        let push = Scripted::new(&[(
            Some("old-mac"),
            Err("SUPERVISOR_PEER_TOO_OLD the host does not tell supervisor bots apart"),
        )]);
        let gate = FenceGate::new(push.clone());
        gate.push_all(&["old-mac".to_owned(), "new-mac".to_owned()])
            .await;
        assert!(gate.unreachable_hosts().is_empty(), "nothing waits yet");
        assert!(gate.ensure(Some("new-mac")).await.is_ok());
        let refused = gate.ensure(Some("old-mac")).await.unwrap_err();
        assert!(refused.starts_with("SUPERVISOR_PEER_TOO_OLD"), "{refused}");
        assert_eq!(
            gate.unreachable_hosts(),
            vec![(Some("old-mac".to_owned()), refused)]
        );
        assert!(!gate.stood_down());
        assert!(!push.stood_down.load(Ordering::SeqCst));
        let old_pushes = push
            .pushes
            .lock()
            .unwrap()
            .iter()
            .filter(|host| host.as_deref() == Some("old-mac"))
            .count();
        assert_eq!(
            old_pushes, 2,
            "pushed at the term start and before the dispatch"
        );
    }

    /// Only a daemon's stale refusal of this bot's fence stands the hub down, once.
    #[tokio::test]
    async fn a_stale_fence_refusal_stands_down_once() {
        let push = Scripted::new(&[(
            None,
            Err("STALE_SUPERVISOR_FENCE supervisor fence 3 is older than 5"),
        )]);
        let gate = FenceGate::new(push.clone());
        assert!(gate.ensure(None).await.is_err());
        assert!(gate.stood_down());
        assert!(push.stood_down.load(Ordering::SeqCst));
        let pushes = push.pushes.lock().unwrap().len();
        assert!(gate.ensure(Some("any")).await.is_err());
        assert_eq!(
            push.pushes.lock().unwrap().len(),
            pushes,
            "a stood-down term pushes nothing more"
        );
    }
