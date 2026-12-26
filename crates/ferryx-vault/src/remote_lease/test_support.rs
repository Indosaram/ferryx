//! Shared test fixtures for remote sealed lease tests inside `ferryx-vault` and `ferryx`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use keyferryx_core::lease::Purpose;
use uuid::Uuid;

use super::{seal_lease_payload, PinnedExecInvocation, SealedLeasePayload, VaultLeaseGrantV1};

pub const CANARY: &str = "KFX-CANARY-7f3a9";

pub struct TestGrantSpec<'a> {
    pub pubkey: &'a str,
    pub machine_id: &'a str,
    pub purpose: Purpose,
    pub expires_at: i64,
    pub max_uses: u32,
}

pub fn allow_file_identity() {
    #[cfg(target_os = "linux")]
    unsafe {
        std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
    }
}

#[cfg(unix)]
pub fn find_printenv() -> PathBuf {
    for candidate in ["/usr/bin/printenv", "/bin/printenv"] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            return path;
        }
    }
    panic!("printenv binary not found at /usr/bin/printenv or /bin/printenv");
}

pub fn seal_test_grant(spec: TestGrantSpec<'_>) -> VaultLeaseGrantV1 {
    let lease_id = Uuid::new_v4();
    let payload = SealedLeasePayload {
        lease_id,
        item_id: Uuid::new_v4(),
        principal: format!("ferryx:remote:{}", spec.machine_id),
        remote_machine_id: spec.machine_id.to_owned(),
        secret_value: CANARY.to_owned(),
        item_title: "Test".to_owned(),
        purpose: spec.purpose,
        expires_at: spec.expires_at,
        max_uses: spec.max_uses,
    };
    VaultLeaseGrantV1 {
        lease_id,
        sealed_payload_b64: seal_lease_payload(spec.pubkey, spec.machine_id, &payload).unwrap(),
        expires_at: spec.expires_at,
    }
}

pub fn exec_invocation(cwd: &Path, timeout: Duration) -> PinnedExecInvocation {
    PinnedExecInvocation {
        params: HashMap::new(),
        cwd: cwd.to_path_buf(),
        timeout: Some(timeout),
    }
}
