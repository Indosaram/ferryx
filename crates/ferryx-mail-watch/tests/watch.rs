//! The watcher against fake mail servers and a fake relay, on paused Tokio time.

mod support;

use std::time::Duration;

use ferryx_mail_seal::Protocol;
use ferryx_mail_watch::engine::Reject;
use ferryx_mail_watch::relay::{Checkin, Deletion, SignalOutcome};
use support::*;

#[tokio::test(start_paused = true)]
async fn idle_coalesces_arrivals_into_one_signal() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    h.server.deliver();
    h.server.deliver();
    assert_eq!(h.signal().await, "m1");
    assert!(h.quiet(Duration::from_secs(600)).await);
    let commands = h.server.commands();
    assert!(commands.iter().any(|c| c == "EXAMINE"));
    assert!(!commands.iter().any(|c| c == "SELECT" || c == "FETCH"));
}

#[tokio::test(start_paused = true)]
async fn a_server_without_idle_is_polled_every_sixty_to_ninety_seconds() {
    let mut h = Harness::new().await;
    h.server.set_idle(false);
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    let first = h.server.checked().await;
    let second = h.server.checked().await;
    assert!((60..=91).contains(&(second - first).as_secs()));
    h.server.deliver();
    assert_eq!(h.signal().await, "m1");
}

#[tokio::test(start_paused = true)]
async fn naver_is_checked_every_five_minutes_and_never_idles() {
    let mut h = Harness::new().await;
    h.register("m1", imap("imap.naver.com"), 1).await.unwrap();
    let first = h.server.checked().await;
    let second = h.server.checked().await;
    assert!((300..=331).contains(&(second - first).as_secs()));
    assert!(!h.server.commands().iter().any(|c| c == "IDLE"));
}

#[tokio::test(start_paused = true)]
async fn naver_backs_off_recovers_and_stops_after_a_day() {
    let mut h = Harness::new().await;
    h.register("m1", imap("imap.naver.com"), 1).await.unwrap();
    h.server.checked().await;
    h.server.forget_connections().await;
    h.server.refuse(true);
    h.server.drop_connections();
    let mut attempts = vec![h.server.connected().await];
    for _ in 0..4 {
        attempts.push(h.server.connected().await);
    }
    let gaps: Vec<u64> = attempts
        .windows(2)
        .map(|w| (w[1] - w[0]).as_secs())
        .collect();
    // The kept connection failed first, ten minutes before the first new one.
    assert_eq!(gaps, [1200, 1800, 1800, 1800]);
    h.server.refuse(false);
    let recovered = h.server.checked().await;
    let next = h.server.checked().await;
    assert!((300..=331).contains(&(next - recovered).as_secs()));

    h.server.refuse(true);
    h.server.drop_connections();
    assert_eq!(h.report_until("provider-refused").await, "m1");
    let after = h.server.connections();
    tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
    assert_eq!(h.server.connections(), after);
}

#[tokio::test(start_paused = true)]
async fn a_new_uidvalidity_gives_one_signal() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    h.server.renumber();
    assert_eq!(h.signal().await, "m1");
    assert!(h.quiet(Duration::from_secs(900)).await);
}

#[tokio::test(start_paused = true)]
async fn mail_that_arrives_while_disconnected_is_signalled_after_reconnecting() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    h.server.refuse(true);
    h.server.drop_connections();
    h.server.deliver();
    h.server.refuse(false);
    assert_eq!(h.signal().await, "m1");
}

#[tokio::test(start_paused = true)]
async fn an_unaccepted_signal_is_retried_and_survives_a_watcher_restart() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    // The relay is down, restarting, or APNs or FCM did not accept.
    h.relay.answer_signals(SignalOutcome::Retry);
    h.server.deliver();
    assert_eq!(h.signal().await, "m1");
    assert_eq!(h.signal().await, "m1");
    h.restart().await;
    assert_eq!(h.signal().await, "m1");
    h.relay.answer_signals(SignalOutcome::Accepted);
    assert_eq!(h.signal().await, "m1");
    h.server.wait_idle().await;
    h.restart().await;
    assert!(h.quiet(Duration::from_secs(900)).await);
}

#[tokio::test(start_paused = true)]
async fn pop3_signals_new_uidls_without_reading_or_deleting() {
    let mut h = Harness::new().await;
    h.register("m1", pop3("pop.example.com"), 1).await.unwrap();
    let first = h.server.checked().await;
    let second = h.server.checked().await;
    assert!((300..=301).contains(&(second - first).as_secs()));
    h.server.deliver();
    assert_eq!(h.signal().await, "m1");
    assert!(!h
        .server
        .commands()
        .iter()
        .any(|c| matches!(c.as_str(), "RETR" | "TOP" | "DELE")));
}

#[tokio::test(start_paused = true)]
async fn an_in_use_maildrop_is_retried_and_not_a_rejected_password() {
    let mut h = Harness::new().await;
    h.server.set_in_use(true);
    h.register("m1", pop3("pop.example.com"), 1).await.unwrap();
    assert_eq!(h.report_until("unreachable").await, "m1");
    h.server.set_in_use(false);
    assert_eq!(h.report_until("active").await, "m1");
}

#[tokio::test(start_paused = true)]
async fn a_login_answered_by_a_disconnect_is_retried_once_and_then_rejected() {
    for host in [imap("mail.example.com"), pop3("pop.example.com")] {
        let mut h = Harness::new().await;
        h.server.cut_logins(usize::MAX);
        h.register("m1", host, 1).await.unwrap();
        let first = h.server.connected().await;
        let second = h.server.connected().await;
        assert!((second - first).as_secs() >= 600);
        assert_eq!(h.report_until("login-rejected").await, "m1");
        h.restart().await;
        tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
        assert_eq!(h.server.logins(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_login_that_succeeds_on_the_retry_earns_the_next_failure_a_retry_again() {
    let h = Harness::new().await;
    h.server.cut_logins(1);
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.checked().await;
    h.server.cut_logins(1);
    h.server.drop_connections();
    h.server.checked().await;
    assert_eq!(h.server.logins(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_rejected_password_is_tried_exactly_once() {
    for (protocol, host) in [
        (Protocol::Imap, "mail.example.com"),
        (Protocol::Pop3, "pop.example.com"),
    ] {
        let mut h = Harness::new().await;
        h.server.set_password("changed");
        let credentials = match protocol {
            Protocol::Imap => imap(host),
            Protocol::Pop3 => pop3(host),
        };
        h.register("m1", credentials, 1).await.unwrap();
        assert_eq!(h.report_until("login-rejected").await, "m1");
        h.restart().await;
        tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
        assert_eq!(h.server.logins(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn only_public_addresses_and_mail_ports_are_reached() {
    let h = Harness::new().await;
    for (version, addresses) in [
        vec!["127.0.0.1"],
        vec!["10.0.0.5"],
        vec!["93.184.216.34", "169.254.169.254"],
    ]
    .into_iter()
    .enumerate()
    {
        h.net.answer("mail.example.com", &addresses);
        assert_eq!(
            h.register("m1", imap("mail.example.com"), version as u64 + 1)
                .await,
            Err(Reject::Address)
        );
    }
    let mut wrong_port = imap("mail.example.com");
    wrong_port.port = 22;
    assert_eq!(h.register("m2", wrong_port, 1).await, Err(Reject::Port));
    assert_eq!(h.server.connections(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_name_rebound_to_a_private_address_is_not_followed() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    h.net.answer("mail.example.com", &["127.0.0.1"]);
    h.server.drop_connections();
    assert_eq!(h.report_until("unreachable").await, "m1");
    assert!(h
        .net
        .connected_addresses()
        .iter()
        .all(|a| a.ip().to_string() == "93.184.216.34"));
}

#[tokio::test(start_paused = true)]
async fn providers_are_recognised_however_they_are_named() {
    let h = Harness::new().await;
    h.net.alias("imap.corp.test", "imap.gmail.com");
    h.net.mail_exchange("mail.other.test", "aspmx.l.google.com");
    for (version, host) in ["imap.gmail.com", "imap.corp.test", "mail.other.test"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            h.register("m1", imap(host), version as u64 + 1).await,
            Err(Reject::ProviderUnconfirmed),
            "{host}"
        );
    }
    assert_eq!(h.register("m2", imap("mail.custom.test"), 1).await, Ok(()));

    let h = Harness::new().await;
    h.net.alias("imap.mine.test", "imap.naver.com");
    h.register("m1", imap("imap.mine.test"), 1).await.unwrap();
    let first = h.server.checked().await;
    assert!((300..=331).contains(&(h.server.checked().await - first).as_secs()));
}

#[tokio::test(start_paused = true)]
async fn wrong_binding_rotation_and_replay() {
    let h = Harness::new().await;
    let creds = || imap("mail.example.com");
    let mut moved = h.upload("m1", creds(), 1, "k1");
    moved.mailbox_handle = "m2".into();
    assert_eq!(h.engine.register(moved).await, Err(Reject::BadEnvelope));
    let mut stolen = h.upload("m1", creds(), 1, "k1");
    stolen.device_id = "other".into();
    assert_eq!(h.engine.register(stolen).await, Err(Reject::BadEnvelope));
    assert_eq!(
        h.engine
            .register(h.upload("m1", creds(), 1, "retired"))
            .await,
        Err(Reject::UnknownKey)
    );
    // Old and new transport keys both work during a rotation.
    assert_eq!(
        h.engine.register(h.upload("m1", creds(), 1, "k1")).await,
        Ok(())
    );
    assert_eq!(
        h.engine.register(h.upload("m1", creds(), 2, "k2")).await,
        Ok(())
    );
    h.relay.delete(Deletion {
        deletion_id: "d1".into(),
        mailbox_handle: "m1".into(),
    });
    h.engine.sync_once().await.unwrap();
    assert_eq!(
        h.engine.register(h.upload("m1", creds(), 2, "k2")).await,
        Err(Reject::StaleVersion)
    );
}

#[tokio::test(start_paused = true)]
async fn deletions_are_applied_and_acknowledged_again_after_a_lost_acknowledgement() {
    let h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.relay.lose_acks(true);
    h.relay.delete(Deletion {
        deletion_id: "d1".into(),
        mailbox_handle: "m1".into(),
    });
    h.engine.sync_once().await.unwrap();
    assert!(!h.has_record("m1"));
    assert_eq!(h.relay.pending(), 1);
    h.relay.lose_acks(false);
    h.engine.sync_once().await.unwrap();
    assert_eq!(h.relay.pending(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_long_list_of_deletions_is_acknowledged_in_calls_the_relay_accepts() {
    let h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    // One call with every ID would be over the relay's body limit.
    for n in 0..2_500 {
        h.relay.delete(Deletion {
            deletion_id: format!("{n:032x}"),
            mailbox_handle: format!("m{n}"),
        });
    }
    h.engine.sync_once().await.unwrap();
    assert!(!h.has_record("m1"));
    assert_eq!(h.relay.pending(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_replacement_that_was_not_stored_leaves_the_running_watch() {
    let mut h = Harness::new().await;
    let creds = || imap("mail.example.com");
    h.register("m1", creds(), 1).await.unwrap();
    h.server.wait_idle().await;
    h.key_service.fail(true);
    assert_eq!(h.register("m1", creds(), 2).await, Err(Reject::Internal));
    h.key_service.fail(false);
    rusqlite::Connection::open(h.data_dir().join("mail-watch.sqlite3"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER broken BEFORE UPDATE OF sealed ON watches
             BEGIN SELECT RAISE(ABORT, 'broken'); END;",
        )
        .unwrap();
    assert_eq!(h.register("m1", creds(), 3).await, Err(Reject::Internal));
    h.server.deliver();
    assert_eq!(h.signal().await, "m1");
}

#[tokio::test(start_paused = true)]
async fn a_hung_key_service_holds_up_neither_deletions_nor_a_newer_upload() {
    let h = Harness::new().await;
    let creds = || imap("mail.example.com");
    h.register("m1", creds(), 1).await.unwrap();
    let (mut started, release) = h.key_service.hold();
    let engine = h.engine.clone();
    let older = h.upload("m2", creds(), 1, "k1");
    let older = tokio::spawn(async move { engine.register(older).await });
    started.recv().await.unwrap();
    h.relay.delete(Deletion {
        deletion_id: "d1".into(),
        mailbox_handle: "m1".into(),
    });
    h.engine.sync_once().await.unwrap();
    assert!(!h.has_record("m1"));
    assert_eq!(h.register("m2", creds(), 2).await, Ok(()));
    // Sealed first, stored last: the version decides.
    release.send(()).unwrap();
    assert_eq!(older.await.unwrap(), Err(Reject::StaleVersion));
}

#[tokio::test(start_paused = true)]
async fn a_record_expires_without_a_forwarded_check_in() {
    let h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.halt();
    tokio::time::advance(Duration::from_secs(29 * 24 * 3600)).await;
    h.engine.expire().await.unwrap();
    assert!(h.has_record("m1"));
    tokio::time::advance(Duration::from_secs(2 * 24 * 3600)).await;
    h.engine.expire().await.unwrap();
    assert!(!h.has_record("m1"));
}

#[tokio::test(start_paused = true)]
async fn a_lost_record_is_missing_and_a_relay_side_state_is_corrected() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    // The relay saw no heartbeat and marked the mailbox unreachable; "gone" it believes watched.
    h.relay.set_checkins(vec![
        Checkin {
            mailbox_handle: "m1".into(),
            last_checkin_at: 0,
            watch_state: "unreachable".into(),
        },
        Checkin {
            mailbox_handle: "gone".into(),
            last_checkin_at: 0,
            watch_state: "active".into(),
        },
    ]);
    let mut reports = vec![h.report().await, h.report().await];
    reports.sort();
    assert_eq!(
        reports,
        [
            ("gone".to_string(), "missing".to_string()),
            ("m1".to_string(), "active".to_string())
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn the_global_switch_stops_and_resumes_everything() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    h.switch(false);
    assert_eq!(h.report_until("disabled").await, "m1");
    assert_eq!(
        h.register("m2", imap("mail.example.com"), 1).await,
        Err(Reject::Disabled)
    );
    let connections = h.server.connections();
    h.server.deliver();
    assert!(h.quiet(Duration::from_secs(3600)).await);
    assert_eq!(h.server.connections(), connections);
    h.switch(true);
    assert_eq!(h.report_until("active").await, "m1");
    assert_eq!(h.signal().await, "m1");
}

#[tokio::test(start_paused = true)]
async fn the_database_holds_no_credential_in_clear() {
    let h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    for entry in std::fs::read_dir(h.data_dir()).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        for secret in [PASSWORD, USERNAME, "mail.example.com"] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_mailbox_the_relay_no_longer_has_is_forgotten() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    h.relay.answer_signals(SignalOutcome::Gone);
    h.server.deliver();
    assert_eq!(h.signal().await, "m1");
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(!h.has_record("m1"));
}

#[tokio::test(start_paused = true)]
async fn a_switch_removed_while_the_watcher_was_down_resumes_on_start() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    h.switch(false);
    assert_eq!(h.report_until("disabled").await, "m1");
    h.halt();
    h.switch(true);
    h.restart().await;
    assert_eq!(h.report_until("active").await, "m1");
}

#[tokio::test(start_paused = true)]
async fn uploads_for_one_account_are_capped_before_any_login_is_judged() {
    let h = Harness::new().await;
    h.halt();
    for n in 0..10 {
        h.register(&format!("m{n}"), imap("mail.example.com"), 1)
            .await
            .unwrap();
    }
    assert_eq!(
        h.register("m10", imap("mail.example.com."), 1).await,
        Err(Reject::RateLimited)
    );
}

#[tokio::test(start_paused = true)]
async fn metrics_count_mailboxes_by_state_and_name_none() {
    let mut h = Harness::new().await;
    h.register("m1", imap("mail.example.com"), 1).await.unwrap();
    h.server.wait_idle().await;
    let metrics = h.engine.metrics_text().await.unwrap();
    for line in [
        "ferryx_mail_watch_mailboxes{state=\"active\"} 1",
        "ferryx_mail_watch_disabled 0",
    ] {
        assert!(metrics.lines().any(|l| l == line), "{line}\n{metrics}");
    }
    for identifier in ["m1", "device-1", "example.com", USERNAME] {
        assert!(!metrics.contains(identifier), "{identifier}");
    }
}
