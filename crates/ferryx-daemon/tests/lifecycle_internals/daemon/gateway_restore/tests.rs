use super::*;

#[test]
fn the_delay_doubles_up_to_the_cap_and_never_runs_out() {
    let mut backoff = RestoreBackoff::new(FIRST_DELAY);
    let start = Instant::now();
    let delays: Vec<u64> = (0..1000)
        .map(|_| backoff.on_failure("in use", start).0.as_secs())
        .collect();
    assert_eq!(delays[..8], [1, 2, 4, 8, 16, 30, 30, 30]);
    // Far past the old 60 s budget the schedule still answers with a retry.
    assert!(delays[8..].iter().all(|&delay| delay == 30));
    assert!(delays.iter().sum::<u64>() > 8 * 3600);
    assert_eq!(backoff.failures(), 1000);
}

#[test]
fn a_repeated_error_is_logged_once_per_interval_and_a_new_one_at_once() {
    let mut backoff = RestoreBackoff::new(FIRST_DELAY);
    let start = Instant::now();
    assert!(backoff.on_failure("in use", start).1, "first failure");
    assert!(
        !backoff
            .on_failure("in use", start + Duration::from_secs(30))
            .1
    );
    assert!(
        !backoff
            .on_failure("in use", start + LOG_EVERY - Duration::from_secs(1))
            .1
    );
    assert!(
        backoff.on_failure("in use", start + LOG_EVERY).1,
        "interval passed"
    );
    assert!(
        !backoff
            .on_failure("in use", start + LOG_EVERY + Duration::from_secs(30))
            .1
    );
    let later = start + LOG_EVERY + Duration::from_secs(60);
    assert!(backoff.on_failure("denied", later).1, "a different error");
}
