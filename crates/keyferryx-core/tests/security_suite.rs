//! Adversarial security test suite for keyferryx-core (Wave 5, todo 23).

mod security_suite {
    pub(crate) mod canary;
    #[cfg(unix)]
    pub(crate) mod fixture;
    pub(crate) mod harness;

    mod audit_integrity;
    mod exec_boundary;
    mod exec_pinning;
    mod http_headers_body;
    mod http_targets;
    mod lease_invariants;
    mod policy_integrity;
    mod presence_fail_closed;
    mod surface_isolation;
    mod tamper_boundaries;
}
