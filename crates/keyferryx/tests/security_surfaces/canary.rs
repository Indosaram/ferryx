//! Shared multi-encoding canary assertions and live broker harness for CLI/MCP tests.

#[cfg(unix)]
use std::path::Path;
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;

pub(crate) const CANARY: &str = "KFX-CANARY-7f3a9";
pub(crate) const STEP: Duration = Duration::from_secs(10);

fn canary_needles() -> Vec<String> {
    let bytes = CANARY.as_bytes();
    let mut lower_hex = String::with_capacity(bytes.len() * 2);
    let mut pct_upper = String::with_capacity(bytes.len() * 3);
    let mut pct_minimal = String::with_capacity(bytes.len() * 3);
    for b in bytes {
        lower_hex.push_str(&format!("{b:02x}"));
        pct_upper.push_str(&format!("%{b:02X}"));
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            pct_minimal.push(char::from(*b));
        } else {
            pct_minimal.push_str(&format!("%{b:02X}"));
        }
    }
    let upper_hex = lower_hex.to_ascii_uppercase();
    let pct_lower = pct_upper.to_ascii_lowercase();
    vec![
        CANARY.to_owned(),
        STANDARD.encode(bytes),
        URL_SAFE.encode(bytes),
        URL_SAFE_NO_PAD.encode(bytes),
        lower_hex,
        upper_hex,
        pct_upper,
        pct_lower,
        pct_minimal,
    ]
}

pub(crate) fn assert_no_canary(label: &str, haystack: &[u8]) {
    let text = String::from_utf8_lossy(haystack);
    for needle in canary_needles() {
        assert!(
            !text.contains(&needle),
            "canary form `{needle}` leaked into {label}"
        );
        assert!(
            !haystack
                .windows(needle.len())
                .any(|window| window == needle.as_bytes()),
            "raw byte canary form `{needle}` leaked into {label}"
        );
    }
}

#[cfg(unix)]
pub(crate) fn assert_home_clean(home: &Path) {
    let Ok(entries) = std::fs::read_dir(home) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let bytes = std::fs::read(&path).expect("read broker home file");
            assert_no_canary(&format!("home file {}", path.display()), &bytes);
        }
    }
}

#[cfg(unix)]
pub(crate) struct LiveBroker {
    pub(crate) temp: tempfile::TempDir,
    pub(crate) broker: std::sync::Arc<keyferryx_core::service::Broker>,
    tasks: tokio::task::JoinSet<()>,
}

#[cfg(unix)]
impl LiveBroker {
    pub(crate) async fn start(
        outcomes: Vec<
            Result<
                keyferryx_core::presence::PresenceMethod,
                keyferryx_core::presence::PresenceError,
            >,
        >,
    ) -> Self {
        use keyferryx_core::identity::{DeviceId, MemoryStore};
        use keyferryx_core::presence::ScriptedPresence;
        use keyferryx_core::service::{Broker, BrokerConfig};
        use std::sync::Arc;

        let temp = tempfile::TempDir::new().expect("tempdir");
        let home = temp.path().to_path_buf();
        let store = Arc::new(MemoryStore::default());
        let config = BrokerConfig::new(home.clone(), DeviceId::new(), store)
            .approval_timeout(Duration::from_millis(300))
            .presence_timeout(Duration::from_millis(300))
            .machine_id("sec-surface-machine".to_owned());
        let broker =
            Broker::start(config, Arc::new(ScriptedPresence::new(outcomes))).expect("broker start");
        let endpoints = keyferryx_core::service::default_endpoints(&home).expect("endpoints");
        let tasks = keyferryx_core::service::start_all(Arc::clone(&broker), endpoints)
            .await
            .expect("start listeners");
        Self {
            temp,
            broker,
            tasks,
        }
    }

    pub(crate) async fn stop(self) {
        self.broker.shutdown().await.expect("broker shutdown");
        keyferryx_core::service::stop_all(self.tasks).await;
        assert_home_clean(self.temp.path());
    }
}
