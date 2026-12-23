use super::*;

/// Telegram starts only with a bot token and the owner's numeric id; without a token it is
/// off whatever else is set.
#[test]
fn the_telegram_connector_starts_only_with_a_token_and_an_owner() {
    assert_eq!(telegram_owner_to_serve(false, Some("42")), None);
    assert_eq!(telegram_owner_to_serve(false, None), None);
    assert_eq!(telegram_owner_to_serve(true, None), None);
    assert_eq!(telegram_owner_to_serve(true, Some("@owner")), None);
    assert_eq!(
        telegram_owner_to_serve(true, Some(" 42 ")).as_deref(),
        Some("42")
    );
}

/// `set-owner` writes the hub env file; the next generation reads it from disk, after the
/// daemon environment and before the config the daemon opened with.
#[test]
fn the_telegram_owner_is_read_fresh_in_the_hub_config_order() {
    let file = std::collections::BTreeMap::from([(TELEGRAM_OWNER_KEY.to_owned(), "7".to_owned())]);
    let empty = std::collections::BTreeMap::new();
    assert_eq!(
        telegram_owner_now(Some("5".into()), &file, Some("9")).as_deref(),
        Some("5")
    );
    assert_eq!(
        telegram_owner_now(None, &file, Some("9")).as_deref(),
        Some("7")
    );
    assert_eq!(
        telegram_owner_now(Some("@me".into()), &empty, Some("9")).as_deref(),
        Some("9")
    );
    assert_eq!(telegram_owner_now(None, &empty, None), None);
}

/// `hub status` reports Telegram as not configured without a token, and raises no Telegram
/// problem for it; a configured token is reported only by a build with the connector.
#[cfg(unix)]
#[tokio::test]
async fn hub_status_reports_telegram_unconfigured_without_a_token() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let config = HubConfig::default();
    let setup = TelegramSetup {
        token: false,
        owner: Some("42".into()),
    };
    let live = live_hub(
        true,
        &config,
        ferryx_hub::control::LiveLease::default(),
        &setup,
    );
    assert!(!live.telegram_configured);
    assert!(live.telegram_owner);
    let report = ferryx_hub::control::status_report(&pool, &live).await;
    assert_eq!(report["telegram"]["configured"], false, "{report}");
    assert_eq!(report["telegram"]["uncertain_outbox"], 0);
    assert!(
        !report["problems"]
            .to_string()
            .to_lowercase()
            .contains("telegram"),
        "{report}"
    );
    let with_token = live_hub(
        true,
        &HubConfig::default(),
        ferryx_hub::control::LiveLease::default(),
        &TelegramSetup {
            token: true,
            owner: None,
        },
    );
    assert_eq!(
        with_token.telegram_configured,
        cfg!(feature = "hub-telegram")
    );
    assert!(!with_token.telegram_owner);
    assert_eq!(
        with_token.telegram.is_some(),
        cfg!(feature = "hub-telegram")
    );
}

/// The app's snapshot carries no Telegram object without a token; with one it shows the
/// connector state and the held-row count (counted by the hub crate's tests).
#[tokio::test]
async fn the_snapshot_shows_telegram_only_when_a_token_is_set() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let off = TelegramSetup {
        token: false,
        owner: Some("42".into()),
    };
    assert!(snapshot_telegram(&pool, &off).await.is_null());
    let shown = snapshot_telegram(
        &pool,
        &TelegramSetup {
            token: true,
            owner: None,
        },
    )
    .await;
    assert_eq!(shown["configured"], true);
    assert_eq!(shown["owner"], false);
    assert_eq!(shown["uncertainOutbox"], 0);
    assert!(
        shown["running"].is_boolean() && shown["owner"].is_boolean(),
        "{shown}"
    );
    assert!(shown["conflict"].is_null() || shown["conflict"].is_string());
}

/// `ferryx hub telegram set-token` stores only a bot-token-shaped value, in the private hub
/// secret file, and never quotes it in an error; `set-owner` takes only a numeric id.
#[test]
fn telegram_setup_stores_the_token_as_a_hub_secret_and_the_owner_in_the_env_file() {
    let home = tempfile::tempdir().unwrap();
    let fake = "123456:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    for bad in ["", "   ", "4242", "123:short-secret-value!"] {
        let error = check_telegram_token(bad).unwrap_err();
        if !bad.trim().is_empty() {
            assert!(
                !error.contains(bad.trim()),
                "the error quotes the value: {error}"
            );
        }
    }
    assert!(!home
        .path()
        .join(".ferryx/hub/secrets/telegram-bot-token")
        .exists());
    let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
    let save = |raw: &str, bot: &ferryx_hub::supervisor_home::SupervisorId| {
        let token = check_telegram_token(raw).unwrap();
        let unanswered = |_| chat_tokens::Asked::Unanswered;
        match chat_tokens::save_telegram(token, home.path(), bot, false, unanswered).unwrap() {
            chat_tokens::Saved::Active(path) | chat_tokens::Saved::Inactive(path) => path,
        }
    };
    let work_path = save(fake, &work);
    assert_eq!(
        work_path,
        home.path()
            .join(".ferryx/hubs/work/secrets/telegram-bot-token")
    );
    assert!(!home
        .path()
        .join(".ferryx/hub/secrets/telegram-bot-token")
        .exists());
    let path = save(&format!(" {fake}\n"), &Default::default());
    assert_eq!(
        path,
        home.path().join(".ferryx/hub/secrets/telegram-bot-token")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), fake);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(telegram_owner_entries("@owner", false).is_err());
    assert_eq!(
        telegram_owner_entries(" 42 ", false).unwrap(),
        std::collections::BTreeMap::from([(
            "FERRYX_HUB_TELEGRAM_OWNER".to_owned(),
            "42".to_owned()
        )])
    );
    let home_entries = telegram_owner_entries("42", true).unwrap();
    assert_eq!(home_entries["OMON_HOME_PLATFORM"], "telegram");
}

/// The production Slack and Discord spawns wait out the lease's takeover wait before their
/// task runs.
#[tokio::test(start_paused = true)]
async fn the_slack_spawn_waits_out_the_takeover_before_connecting() {
    struct Takeover;
    #[async_trait]
    impl LeaseGate for Takeover {
        fn allows_hub(&self) -> bool {
            true
        }
        fn current_role(&self) -> Role {
            Role::Holder { fence: 8 }
        }
        async fn try_acquire(&self) -> Option<Role> {
            Some(self.current_role())
        }
        fn takeover_wait(&self) -> std::time::Duration {
            std::time::Duration::from_secs(95)
        }
    }
    set_lease_gate(Some(Arc::new(Takeover) as Arc<dyn LeaseGate>));
    let started = tokio::time::Instant::now();
    let slack = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let discord = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (slack_flag, discord_flag) = (Arc::clone(&slack), Arc::clone(&discord));
    let slack_task = spawn_after_takeover(async move {
        slack_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::Instant::now()
    });
    let discord_task = spawn_discord_gateway(async move {
        discord_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::Instant::now()
    });
    let telegram = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let telegram_flag = Arc::clone(&telegram);
    let telegram_task = spawn_telegram_poller(async move {
        telegram_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::Instant::now()
    });
    set_lease_gate(None);
    tokio::time::sleep(std::time::Duration::from_secs(94)).await;
    assert!(
        !slack.load(std::sync::atomic::Ordering::SeqCst),
        "slack connected before the old deadline"
    );
    assert!(
        !discord.load(std::sync::atomic::Ordering::SeqCst),
        "discord connected before the old deadline"
    );
    assert!(
        !telegram.load(std::sync::atomic::Ordering::SeqCst),
        "telegram polled before the old deadline"
    );
    for (name, task) in [
        ("slack", slack_task),
        ("discord", discord_task),
        ("telegram", telegram_task),
    ] {
        let at = task.await.unwrap();
        assert!(
            at - started >= std::time::Duration::from_secs(95),
            "{name} connected after {:?}",
            at - started
        );
    }
}

/// A hub generation polls Telegram with one connector only when a token and the owner are
/// set; its end stops that poller before the next generation starts the next one. The Bot
/// API stand-in holds every `getUpdates` open, so each live poller has exactly one call in
/// flight and a second poller would show as a second call.
#[cfg(feature = "hub-telegram")]
#[tokio::test]
async fn one_telegram_poller_runs_per_generation_and_none_without_a_token() {
    const TOKEN: &str = "123456:stub-token";
    let (polls, mut polled) = tokio::sync::mpsc::unbounded_channel::<String>();
    let app = axum::Router::new().route(
        "/{bot}/{method}",
        axum::routing::post(
            move |axum::extract::Path((bot, method)): axum::extract::Path<(String, String)>| {
                let polls = polls.clone();
                async move {
                    if method == "getUpdates" {
                        let _ = polls.send(bot);
                        std::future::pending::<()>().await;
                    }
                    axum::Json(json!({ "ok": true, "result": true }))
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // A file database, opened as the hub opens it. Ending a generation drops its queries in
    // flight, and the pool may replace the connection they ran on; an in-memory database
    // lives only in that one connection, so its replacement would be empty and the next
    // generation's poll would fail on missing tables instead of polling.
    let dir = tempfile::tempdir().unwrap();
    let pool = ferryx_hub::storage::connect(&dir.path().join("hub.db"))
        .await
        .unwrap();
    let (launch, _) = test_launch(pool, HubConfig::default(), &CountingEffects::new());
    let no_token = TelegramSetup {
        token: false,
        owner: Some("4242".into()),
    };
    assert!(
        telegram_connector(&launch, &no_token).is_none(),
        "no token, no poller"
    );
    let no_owner = TelegramSetup {
        token: true,
        owner: None,
    };
    assert!(
        telegram_connector(&launch, &no_owner).is_none(),
        "no owner, no poller"
    );

    let setup = TelegramSetup {
        token: true,
        owner: Some("4242".into()),
    };
    for generation in 1..=2 {
        let telegram =
            telegram_connector(&launch, &setup).expect("a token and an owner start Telegram");
        let poller = spawn_telegram_poller(ferryx_hub::chat::telegram::with_test_api(
            base.clone(),
            TOKEN.to_owned(),
            telegram.serve(),
        ));
        let running = Generation {
            tasks: vec![poller],
            mhc_supervisor: None,
            supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
            installed: Default::default(),
        };
        let bot = tokio::time::timeout(std::time::Duration::from_secs(30), polled.recv())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "generation {generation} never polled: {:?}",
                    ferryx_hub::chat::telegram::connector_status()
                )
            })
            .expect("the stand-in is serving");
        assert_eq!(bot, format!("bot{TOKEN}"));
        assert!(
            polled.try_recv().is_err(),
            "generation {generation} polls with more than one poller"
        );
        assert!(ferryx_hub::chat::telegram::connector_status().running);
        running.end().await;
        assert!(
            !ferryx_hub::chat::telegram::connector_status().running,
            "generation {generation}'s end left its poller running"
        );
    }
    assert!(
        polled.try_recv().is_err(),
        "a poller outlived its generation"
    );
}
