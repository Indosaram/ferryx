//! Core of keyferryx: encrypted store, leases, policy, audit, presence.

pub mod audit;
pub mod crypto;
pub mod identity;
pub mod import;
pub mod store;

#[cfg(test)]
mod tests {
    #[test]
    fn workspace_tests_run() {
        assert_eq!(1 + 1, 2);
    }
}

pub mod presence;

pub mod lease;

pub mod policy;

pub mod provider;

pub mod service;
