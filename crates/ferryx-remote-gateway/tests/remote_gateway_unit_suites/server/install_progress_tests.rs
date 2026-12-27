use super::install_progress_tenth;

#[test]
fn a_download_reaches_the_machine_events_at_most_eleven_times() {
    let total = 1_000_000;
    let mut published = Vec::new();
    for received in (0..=total).step_by(997).chain([total]) {
        let tenth = install_progress_tenth(received, total);
        if published.last() != Some(&tenth) {
            published.push(tenth);
        }
    }
    assert_eq!(published, (0..=10).collect::<Vec<_>>());
    assert_eq!(install_progress_tenth(5, 0), 0);
    assert_eq!(install_progress_tenth(u64::MAX, u64::MAX), 10);
}
