use ferryx_hub_core::running_bot::BotScope;
use ferryx_hub_core::supervisor_home::SupervisorId;
use ferryx_hub_engine::chat::turns::*;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn a_turn_registers_reports_ids_and_can_be_stopped() {
    let guard = begin("k-test-1", "C-test-1");
    assert!(is_active("k-test-1"));
    assert_eq!(active_in_channel("C-test-1"), vec!["k-test-1".to_owned()]);
    assert_eq!(thread("k-test-1"), None);
    started("k-test-1", "th", false);
    assert_eq!(thread("k-test-1"), Some(("th".to_owned(), false)));
    let mut rx = cancelled("k-test-1").unwrap();
    assert!(stop("k-test-1"));
    rx.changed().await.unwrap();
    assert!(*rx.borrow());
    drop(guard);
    assert!(!is_active("k-test-1"));
    assert!(!stop("k-test-1"));
    let seen = scope("k-test-2".into(), async { current_key() }).await;
    assert_eq!(seen.as_deref(), Some("k-test-2"));
    assert_eq!(current_key(), None);
}

#[tokio::test]
async fn a_stop_waits_for_the_turns_it_ended_and_names_the_ones_that_go_on() {
    let ending = begin("k-test-4", "C");
    let _going_on = begin("k-test-5", "C");
    let kept = begin("k-test-6", "C");
    let stopped = stop_all(Some("k-test-6"));
    assert_eq!(stopped.len(), 2);
    assert!(stop_waits());
    assert!(!*kept.stop().borrow());
    assert!(*ending.stop().borrow());
    drop(ending);
    assert_eq!(settled(stopped, Duration::ZERO).await, 1);
    assert!(!stop_waits(), "it gave up on the turn that goes on");
}

#[test]
fn a_reply_to_a_command_counts_until_the_last_one_is_stored() {
    let first = CommandReply::begin();
    let second = CommandReply::begin();
    drop(first);
    assert!(stop_waits());
    drop(second);
    assert!(!stop_waits());
}

/// Two hubs in one process get the same request id from their clients.
#[test]
fn a_hub_neither_finds_nor_stops_a_turn_of_another() {
    let other = BotScope::open(SupervisorId::parse("work").unwrap(), Some(Arc::default()));
    let mine = begin("app:req", "app");
    let theirs = other.scope_sync(|| begin("app:req", "app"));
    drop(other.scope_sync(|| begin("app:req-2", "app")));
    assert!(!other.scope_sync(|| is_active("app:req-2")));

    let stopped = stop_all(None);
    let reply = CommandReply::begin();
    assert_eq!(stopped.len(), 1);
    assert!(*mine.stop().borrow());
    assert!(!*theirs.stop().borrow());
    assert!(stop_waits());
    assert!(!other.scope_sync(stop_waits));
    drop((stopped, reply));

    // Its registration ends where it began, whoever drops it.
    drop(theirs);
    assert!(is_active("app:req"));
    assert!(!other.scope_sync(|| is_active("app:req")));
}

#[test]
fn a_newer_turn_is_not_removed_by_an_older_guard() {
    let old = begin("k-test-3", "C");
    let new = begin("k-test-3", "C");
    drop(old);
    assert!(is_active("k-test-3"));
    drop(new);
    assert!(!is_active("k-test-3"));
}
