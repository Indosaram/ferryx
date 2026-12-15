use ferryx_ptykeeper::rawlog::{heap_capacity_for_payload, RawLog, RecordMeta};

const HUBS: usize = 64;
const BUDGET: usize = 3 * 1024 * 1024;

fn resident_bytes() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("Linux /proc/self/status");
    let line = status
        .lines()
        .find(|line| line.starts_with("VmRSS:"))
        .expect("VmRSS");
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<usize>()
        .unwrap()
        * 1024
}

#[test]
#[ignore = "manual Linux RSS probe; run with --ignored --nocapture"]
fn rawlog_memory_probe() {
    let idle_before = resident_bytes();
    let idle: Vec<_> = (0..HUBS)
        .map(|_| RawLog::heap(heap_capacity_for_payload(BUDGET)))
        .collect();
    let idle_delta = resident_bytes().saturating_sub(idle_before);
    println!(
        "idle hubs={HUBS} rss_delta_kib={} per_hub_kib={:.1}",
        idle_delta / 1024,
        idle_delta as f64 / HUBS as f64 / 1024.0
    );
    drop(idle);

    for chunk in [4096usize, 256, 16] {
        let before = resident_bytes();
        let mut logs: Vec<_> = (0..HUBS)
            .map(|_| RawLog::heap(heap_capacity_for_payload(BUDGET)))
            .collect();
        let payload = vec![0x5a; chunk];
        let meta = RecordMeta::default();
        for log in &mut logs {
            for _ in 0..(BUDGET / chunk) {
                log.append(&meta, &payload).expect("append probe record");
            }
        }
        let delta = resident_bytes().saturating_sub(before);
        println!(
            "chunk={chunk} hubs={HUBS} payload_mib_each=3 rss_delta_kib={} per_hub_kib={:.1}",
            delta / 1024,
            delta as f64 / HUBS as f64 / 1024.0
        );
        drop(logs);
    }
}
