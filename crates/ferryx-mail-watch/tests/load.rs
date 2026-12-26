//! Watcher load: 10,000 mailboxes, half IMAP with IDLE and half POP3, against the fake servers,
//! through two rounds of new mail and one watcher restart.
//!
//! Ignored by default. Run it on a build host:
//! `cargo test --release --manifest-path crates/ferryx-mail-watch/Cargo.toml --test load -- --ignored --nocapture`
//!
//! Tokio time is paused, so the delays reported are the watcher's schedule (IDLE, coalescing,
//! polling), not network or provider time. The wall time of each step is printed beside them.

mod support;

use std::collections::HashSet;
use std::time::Duration;

use support::*;
use tokio::time::Instant;

const MAILBOXES: usize = 10_000;
const IMAP_P95_LIMIT: Duration = Duration::from_secs(3 * 60);
const POP3_P95_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Longer than any poll interval.
const SILENCE: Duration = Duration::from_secs(20 * 60);
/// Ceiling for this whole process, which also holds the fake servers.
const PEAK_MEMORY_LIMIT_KIB: u64 = 2 * 1024 * 1024;

fn handle(n: usize) -> String {
    format!("load-{n}")
}

fn is_imap(handle: &str) -> bool {
    handle
        .trim_start_matches("load-")
        .parse::<usize>()
        .is_ok_and(|n| n % 2 == 0)
}

/// A Linux `/proc/self/status` value in KiB. `None` elsewhere.
fn memory_kib(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with(field))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn p95(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    // No sample at all is the worst delay, not a panic that hides the lost count.
    let index = (samples.len() * 95).div_ceil(100).saturating_sub(1);
    samples.get(index).copied().unwrap_or(Duration::MAX)
}

/// Reads signals until the watcher has been silent for [`SILENCE`]. Returns how many mailboxes
/// never signalled and the p95 delay since `since` of IMAP and of POP3.
async fn collect(h: &mut Harness, since: Instant, label: &str) -> (usize, Duration, Duration) {
    let wall = std::time::Instant::now();
    let mut seen = HashSet::new();
    let mut repeated = 0usize;
    let (mut imap, mut pop3) = (Vec::new(), Vec::new());
    while let Some(mailbox) = h.signal_within(SILENCE).await {
        let delay = since.elapsed();
        if !seen.insert(mailbox.clone()) {
            repeated += 1;
        } else if is_imap(&mailbox) {
            imap.push(delay);
        } else {
            pop3.push(delay);
        }
    }
    let lost = MAILBOXES - seen.len();
    let (imap, pop3) = (p95(imap), p95(pop3));
    println!(
        "{label}: lost={lost} repeated={repeated} imap_p95={imap:?} pop3_p95={pop3:?} \
         wall={:?} rss_kib={:?}",
        wall.elapsed(),
        memory_kib("VmRSS:"),
    );
    (lost, imap, pop3)
}

#[tokio::test(start_paused = true)]
#[ignore = "load test: run explicitly on a build host"]
async fn ten_thousand_mailboxes_lose_no_arrival() {
    let mut h = Harness::with_capacity(MAILBOXES as u64).await;
    let wall = std::time::Instant::now();
    for n in 0..MAILBOXES {
        let mut credentials = if n % 2 == 0 {
            imap("mail.example.com")
        } else {
            pop3("pop.example.com")
        };
        // One account each, so the guessing limits do not apply between them.
        credentials.username = format!("user-{n}@example.com");
        let upload = h.upload_from(
            &format!("device-{n}"),
            &format!("client-{n}"),
            &handle(n),
            credentials,
            1,
            "k1",
        );
        h.engine.register(upload).await.unwrap();
    }
    // Every mailbox has its starting position before new mail arrives. Paused time only advances
    // once every watch task is waiting, so this returns after their first checks.
    tokio::time::sleep(SILENCE).await;
    println!(
        "registered={MAILBOXES} wall={:?} rss_kib={:?}",
        wall.elapsed(),
        memory_kib("VmRSS:")
    );

    let since = Instant::now();
    h.server.deliver();
    let first = collect(&mut h, since, "first arrival").await;
    let memory_after_first = memory_kib("VmRSS:");

    let since = Instant::now();
    h.server.deliver();
    let second = collect(&mut h, since, "second arrival").await;

    // Mail that arrives while the watcher is down still gives a signal.
    h.halt();
    h.server.deliver();
    let since = Instant::now();
    h.restart().await;
    let restarted = collect(&mut h, since, "after restart").await;

    for (lost, imap_p95, pop3_p95) in [first, second, restarted] {
        assert_eq!(lost, 0, "a mailbox never signalled");
        assert!(imap_p95 <= IMAP_P95_LIMIT, "{imap_p95:?}");
        assert!(pop3_p95 <= POP3_P95_LIMIT, "{pop3_p95:?}");
    }
    // Bounded: further rounds and a restart do not keep adding memory.
    if let (Some(first), Some(last)) = (memory_after_first, memory_kib("VmRSS:")) {
        assert!(last <= first + first / 2, "{first} KiB grew to {last} KiB");
    }
    if let Some(peak) = memory_kib("VmHWM:") {
        println!("peak_rss_kib={peak}");
        assert!(peak < PEAK_MEMORY_LIMIT_KIB, "{peak} KiB");
    }
}
