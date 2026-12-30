//! Broker lifecycle and local-socket wire harness for security tests.

#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::identity::{DeviceId, MemoryStore};
use keyferryx_core::presence::{PresenceError, PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{Broker, BrokerConfig, Envelope, Reply};
use keyferryx_core::store::{ItemId, ItemKind};
use serde_json::Value;
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
#[cfg(unix)]
use tokio::time::timeout;
use uuid::Uuid;

#[cfg(unix)]
use super::canary::assert_no_canary;
use super::canary::{assert_home_clean, CANARY, TITLE};

pub(crate) const STEP: Duration = Duration::from_secs(10);

pub(crate) fn accepting() -> Arc<ScriptedPresence> {
    Arc::new(ScriptedPresence::new(
        std::iter::repeat_with(|| Ok(PresenceMethod::Scripted)).take(128),
    ))
}

pub(crate) fn scripted(
    outcomes: impl IntoIterator<Item = Result<PresenceMethod, PresenceError>>,
) -> Arc<ScriptedPresence> {
    Arc::new(ScriptedPresence::new(outcomes))
}

pub(crate) struct SecurityHarness {
    pub(crate) home: PathBuf,
    pub(crate) broker: Arc<Broker>,
    pub(crate) item: ItemId,
    #[cfg(unix)]
    tasks: Option<tokio::task::JoinSet<()>>,
}

impl SecurityHarness {
    pub(crate) async fn start(presence: Arc<ScriptedPresence>, approval_timeout: Duration) -> Self {
        Self::start_with(presence, approval_timeout, None).await
    }

    pub(crate) async fn start_with(
        presence: Arc<ScriptedPresence>,
        approval_timeout: Duration,
        fill: Option<Arc<dyn keyferryx_core::service::BrowserFillHandler>>,
    ) -> Self {
        // Short, because the sockets inside must fit in 104 bytes below the macOS temp folder.
        let home = std::env::temp_dir().join(format!("kfx-sec-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&home).expect("create security test home");
        let store = Arc::new(MemoryStore::default());
        let mut config = BrokerConfig::new(home.clone(), DeviceId::new(), store)
            .approval_timeout(approval_timeout)
            .presence_timeout(Duration::from_millis(500))
            .machine_id("sec-machine".to_owned());
        if let Some(fill) = fill {
            config = config.with_browser_fill_handler(fill);
        }
        let broker = Broker::start(config, presence).expect("broker start");
        let item = ItemId::try_from(Uuid::new_v4().to_string()).expect("item id");
        #[cfg(unix)]
        let tasks = {
            let endpoints = keyferryx_core::service::default_endpoints(&home).expect("endpoints");
            Some(
                timeout(
                    STEP,
                    keyferryx_core::service::start_all(Arc::clone(&broker), endpoints),
                )
                .await
                .expect("start within bound")
                .expect("start listeners"),
            )
        };
        Self {
            home,
            broker,
            item,
            #[cfg(unix)]
            tasks,
        }
    }

    pub(crate) fn seed_canary_item(&self) {
        self.broker
            .owner_item_add(&ItemInput {
                id: Some(self.item.clone()),
                kind: ItemKind::ApiKey,
                title: TITLE.to_owned(),
                username: None,
                secret: CANARY.to_owned(),
                origin: None,
                tags: vec!["canary".to_owned()],
            })
            .expect("seed canary item");
    }

    #[cfg(unix)]
    pub(crate) fn agent_socket(&self) -> PathBuf {
        self.home.join("agent.sock")
    }

    #[cfg_attr(not(unix), allow(unused_mut))]
    pub(crate) async fn stop(mut self) {
        self.broker.shutdown().await.expect("broker shutdown");
        #[cfg(unix)]
        if let Some(tasks) = self.tasks.take() {
            timeout(STEP, keyferryx_core::service::stop_all(tasks))
                .await
                .expect("stop listeners");
        }
        assert_home_clean(&self.home);
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

pub(crate) fn request(id: &str, method: &str, params: Value) -> String {
    serde_json::to_string(&Envelope {
        id: id.to_owned(),
        method: method.to_owned(),
        params,
    })
    .expect("serialize request")
}

pub(crate) fn error_code(reply: &Reply) -> &str {
    reply
        .error
        .as_ref()
        .expect("expected error reply")
        .code
        .as_str()
}

#[cfg(unix)]
pub(crate) async fn roundtrip(path: &Path, lines: &[String]) -> Vec<Reply> {
    let stream = timeout(STEP, async {
        loop {
            match tokio::net::UnixStream::connect(path).await {
                Ok(stream) => return stream,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("connect socket: {error}"),
            }
        }
    })
    .await
    .expect("connect within bound");
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    for line in lines {
        timeout(STEP, writer.write_all(line.as_bytes()))
            .await
            .expect("write within bound")
            .expect("write request");
        timeout(STEP, writer.write_all(b"\n"))
            .await
            .expect("newline within bound")
            .expect("write newline");
        timeout(STEP, writer.flush())
            .await
            .expect("flush within bound")
            .expect("flush request");
    }
    let mut replies = Vec::with_capacity(lines.len());
    for _ in lines {
        let mut line = String::new();
        timeout(STEP, reader.read_line(&mut line))
            .await
            .expect("reply within bound")
            .expect("read reply");
        assert_no_canary("agent socket reply", line.as_bytes());
        replies.push(serde_json::from_str(&line).expect("parse reply"));
    }
    replies
}
