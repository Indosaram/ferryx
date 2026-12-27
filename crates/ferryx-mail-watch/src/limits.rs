//! Sliding-window limits on registrations and failed logins, so the service cannot be used to
//! guess passwords or scan networks. Failures are counted per device, per client address and per
//! account on a host, never per provider, so one abuser cannot block a whole provider.

use std::collections::HashMap;

use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};

const HOUR: u64 = 60 * 60;
const MAX_TRACKED_KEYS: usize = 100_000;

#[derive(Debug, Clone, Copy)]
pub struct Limit {
    pub max: usize,
    pub window_secs: u64,
}

pub const REGISTRATIONS_PER_DEVICE: Limit = Limit {
    max: 30,
    window_secs: HOUR,
};
pub const REGISTRATIONS_PER_IP: Limit = Limit {
    max: 100,
    window_secs: HOUR,
};
pub const REGISTRATIONS_PER_ACCOUNT: Limit = Limit {
    max: 10,
    window_secs: HOUR,
};
pub const FAILURES_PER_DEVICE: Limit = Limit {
    max: 5,
    window_secs: HOUR,
};
pub const FAILURES_PER_IP: Limit = Limit {
    max: 20,
    window_secs: HOUR,
};
pub const FAILURES_PER_ACCOUNT: Limit = Limit {
    max: 3,
    window_secs: HOUR,
};

#[derive(Default)]
pub struct Limits(Mutex<HashMap<String, Vec<u64>>>);

/// The key of one account on one host, without keeping the user name.
pub fn account_key(host: &str, username: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(host.trim_end_matches('.').to_ascii_lowercase());
    digest.update([0]);
    digest.update(username.to_ascii_lowercase());
    format!("account:{:x}", digest.finalize())
}

impl Limits {
    pub fn allows(&self, key: &str, limit: Limit, now: u64) -> bool {
        let mut map = self.0.lock();
        if map.len() >= MAX_TRACKED_KEYS && !map.contains_key(key) {
            forget_expired(&mut map, now);
        }
        let full = map.len() >= MAX_TRACKED_KEYS;
        match map.get_mut(key) {
            Some(hits) => {
                hits.retain(|at| now.saturating_sub(*at) < limit.window_secs);
                hits.len() < limit.max
            }
            // A full table refuses newcomers instead of forgetting offenders.
            None => !full,
        }
    }

    pub fn record(&self, key: &str, now: u64) {
        let mut map = self.0.lock();
        if map.len() >= MAX_TRACKED_KEYS && !map.contains_key(key) {
            forget_expired(&mut map, now);
        }
        map.entry(key.to_string()).or_default().push(now);
    }
}

fn forget_expired(map: &mut HashMap<String, Vec<u64>>, now: u64) {
    map.retain(|_, hits| hits.iter().any(|at| now.saturating_sub(*at) < HOUR));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_table_frees_itself_once_its_window_has_passed() {
        let limits = Limits::default();
        for n in 0..MAX_TRACKED_KEYS {
            limits.record(&n.to_string(), 0);
        }
        assert!(!limits.allows("new", FAILURES_PER_IP, 1));
        assert!(limits.allows("new", FAILURES_PER_IP, HOUR));
    }
}
