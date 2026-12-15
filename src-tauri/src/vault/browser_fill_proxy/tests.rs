use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::identity::{DeviceId, IdentityError, IdentityStore, MemoryStore, Secret};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{agent, Broker, BrokerConfig};
use keyferryx_core::store::{ItemId, ItemKind};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

use super::peer::{self, Expectation, Identity};
use super::GuiBrowserFillProxy;

const ORIGIN: &str = "https://example.test";
const SECRET: &str = "KFX-browser-fill-canary";

/// The peer check is the first thing standing between a broker-authorized fill and whatever process
/// happens to be listening at the socket path, so it is tested as a decision function: every input
/// that is not provably the GUI refuses.
mod peer_check {
    use super::*;

    fn identity(uid: Option<u32>, pid: Option<u32>, exe: Option<&std::path::Path>) -> Identity {
        Identity {
            uid,
            pid,
            exe: exe.map(std::path::Path::to_path_buf),
        }
    }

    /// A same-uid agent that bound the socket path is refused on the executable check, whatever
    /// else matches: uid and pid are exactly what the kernel reports for a local impostor.
    #[test]
    fn a_same_uid_listener_running_another_image_is_refused() {
        let own = peer::own_image();
        assert!(!own.as_os_str().is_empty(), "test binary has a real image");
        let impostor = std::path::Path::new("/usr/bin/definitely-not-ferryx");
        let who = identity(Some(501), Some(std::process::id()), Some(impostor));
        assert!(
            peer::judge(&who, 501, &[Expectation::Image(own)]).is_err(),
            "a listener that is not this image must never receive a fill"
        );
    }

    /// The verified case still passes, so the check is not refusing everything by accident.
    #[test]
    fn this_binary_is_accepted_as_the_gui_image() {
        let own = peer::own_image();
        let exe = std::env::current_exe().expect("current exe");
        let who = identity(Some(501), Some(std::process::id()), Some(exe.as_path()));
        assert_eq!(peer::judge(&who, 501, &[Expectation::Image(own)]), Ok(()));
    }

    /// A published identity binds pid *and* start time, so a recycled pid cannot stand in for the
    /// GUI that published the record.
    #[test]
    fn a_published_identity_requires_the_same_pid_and_start_time() {
        let exe = peer::own_image();
        let me = std::process::id();
        let start = peer::process_start(me).expect("own start time");
        let who = identity(Some(501), Some(me), Some(exe.as_path()));
        let published = |pid: u32, start: u64| Expectation::Published {
            pid,
            start,
            exe: exe.clone(),
        };
        assert_eq!(peer::judge(&who, 501, &[published(me, start)]), Ok(()));
        assert!(
            peer::judge(&who, 501, &[published(me, start.wrapping_add(1))]).is_err(),
            "a stale start time is a different process"
        );
        assert!(
            peer::judge(&who, 501, &[published(me.wrapping_add(1), start)]).is_err(),
            "another pid is not the publisher"
        );
    }

    /// Every missing fact refuses: no uid, no pid, no readable image, another uid.
    #[test]
    fn unknown_peer_facts_refuse() {
        let own = peer::own_image();
        let me = std::process::id();
        let expectations = [Expectation::Image(own)];
        assert!(peer::judge(
            &identity(None, Some(me), owned_exe().as_deref()),
            501,
            &expectations
        )
        .is_err());
        assert!(peer::judge(
            &identity(Some(501), None, owned_exe().as_deref()),
            501,
            &expectations
        )
        .is_err());
        assert!(peer::judge(&identity(Some(501), Some(me), None), 501, &expectations).is_err());
        assert!(
            peer::judge(
                &identity(Some(502), Some(me), owned_exe().as_deref()),
                501,
                &expectations
            )
            .is_err(),
            "another user is never the GUI"
        );
    }

    fn owned_exe() -> Option<std::path::PathBuf> {
        std::env::current_exe().ok()
    }
}

#[derive(Default)]
struct SyncMemoryStore(std::sync::Mutex<MemoryStore>);

impl IdentityStore for SyncMemoryStore {
    fn load(&self, device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        self.0.lock().expect("store lock").load(device)
    }
    fn store(&self, device: DeviceId, secret: &Secret) -> Result<(), IdentityError> {
        self.0.lock().expect("store lock").store(device, secret)
    }
    fn delete(&self, device: DeviceId) -> Result<(), IdentityError> {
        self.0.lock().expect("store lock").delete(device)
    }
}

async fn call(broker: &Arc<Broker>, principal: &str, method: &str, params: Value) -> Value {
    let capability = broker
        .owner_mint_session_capability(principal)
        .expect("mint capability");
    let mut principal = keyferryx_core::service::Principal::Agent {
        name: principal.to_owned(),
        capability,
    };
    let request = keyferryx_core::service::Envelope {
        id: "1".to_owned(),
        method: method.to_owned(),
        params,
    };
    match agent::dispatch(broker, &mut principal, &request, None).await {
        Ok(result) => json!({ "id": "1", "result": result }),
        Err(error) => json!({
            "id": "1",
            "error": {
                "code": keyferryx_core::service::error_code(&error),
                "message": error.to_string(),
            },
        }),
    }
}

async fn approve_next(broker: &Arc<Broker>) {
    for _ in 0..40 {
        let pending = broker.owner_approvals_list().expect("pending");
        if let Some(first) = pending.first() {
            broker
                .owner_decide(first.id, true, None, false)
                .await
                .expect("approve");
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no pending approval");
}

async fn start_broker(proxy_socket: std::path::PathBuf) -> (Arc<Broker>, TempDir, ItemId) {
    let root = TempDir::new().expect("tempdir");
    let home = root.path().join("vault");
    std::fs::create_dir_all(&home).expect("home");
    let config = BrokerConfig::new(home, DeviceId::new(), Arc::new(SyncMemoryStore::default()))
        .approval_timeout(Duration::from_secs(2))
        .presence_timeout(Duration::from_secs(2))
        .machine_id("browser-fill-proxy-test".to_owned())
        .with_browser_fill_handler(Arc::new(GuiBrowserFillProxy::new(proxy_socket)));
    let broker = Broker::start(
        config,
        Arc::new(ScriptedPresence::new(vec![
            Ok(PresenceMethod::Scripted),
            Ok(PresenceMethod::Scripted),
            Ok(PresenceMethod::Scripted),
        ])),
    )
    .expect("broker");
    let item = broker
        .owner_item_add(&ItemInput {
            id: None,
            kind: ItemKind::Login,
            title: "example".to_owned(),
            username: Some("alice".to_owned()),
            secret: SECRET.to_owned(),
            origin: Some(ORIGIN.to_owned()),
            tags: vec!["browser-vault".to_owned()],
        })
        .expect("add item");
    (broker, root, item)
}

async fn serve_gui_sequence(
    socket_path: std::path::PathBuf,
    responses: Vec<Value>,
    seen: Arc<std::sync::Mutex<Vec<Value>>>,
) {
    let _ = std::fs::remove_file(&socket_path);
    // The real GUI publishes `<socket>.token` beside its socket and the proxy reads it before it
    // connects; without it the proxy fails closed before the broker ever asks the owner.
    let token_path = socket_path.with_file_name(format!(
        "{}.token",
        socket_path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("socket name")
    ));
    std::fs::write(&token_path, "fake-gui-token").expect("write gui token");
    let listener = UnixListener::bind(&socket_path).expect("bind fake gui");
    for response in responses {
        let (stream, _) = listener.accept().await.expect("accept");
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read");
        let value: Value = serde_json::from_str(line.trim()).expect("json");
        seen.lock().expect("seen").push(value);
        let mut out = serde_json::to_string(&response).expect("response");
        out.push('\n');
        write.write_all(out.as_bytes()).await.expect("write");
        write.flush().await.expect("flush");
    }
}

#[tokio::test]
async fn proxy_returns_denied_when_gui_missing() {
    let root = TempDir::new().expect("tempdir");
    let socket = root.path().join("missing.sock");
    let (broker, _root, item) = start_broker(socket).await;
    let pending = tokio::spawn({
        let broker = Arc::clone(&broker);
        let item = item.to_string();
        async move {
            call(
                &broker,
                "agent-a",
                "browser_fill",
                json!({"item": item, "tab": "tab-1", "reason": "fill"}),
            )
            .await
        }
    });
    // With no GUI the tab origin cannot be resolved, so the broker refuses before it asks the
    // owner: a prompt for a fill that can never run would only train the owner to approve.
    let reply = pending.await.expect("reply");
    assert_eq!(reply["error"]["code"], "DENIED", "{reply}");
    assert!(!reply.to_string().contains(SECRET), "{reply}");
    assert!(
        broker.owner_approvals_list().expect("pending").is_empty(),
        "an unresolvable tab must not reach the owner as an approval"
    );
    broker.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn proxy_forwards_fill_and_keeps_secret_off_reply() {
    let root = TempDir::new().expect("tempdir");
    let socket = root.path().join("gui.sock");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let gui = tokio::spawn(serve_gui_sequence(
        socket.clone(),
        vec![
            json!({"type":"tabOrigin","origin":ORIGIN}),
            json!({"type":"vaultBrokerFilled","filled":true}),
        ],
        Arc::clone(&seen),
    ));
    let (broker, _root, item) = start_broker(socket).await;
    let pending = tokio::spawn({
        let broker = Arc::clone(&broker);
        let item = item.to_string();
        async move {
            call(
                &broker,
                "agent-a",
                "browser_fill",
                json!({"item": item, "tab": "tab-1", "reason": "fill"}),
            )
            .await
        }
    });
    approve_next(&broker).await;
    let reply = pending.await.expect("reply");
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(reply["result"]["ok"], true);
    assert_eq!(reply["result"]["filled"], true);
    assert!(!reply.to_string().contains(SECRET), "{reply}");

    gui.await.expect("gui");
    let seen = seen.lock().expect("seen").clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0]["command"], "vaultTabOrigin");
    assert_eq!(seen[0]["browserId"], "tab-1");
    assert_eq!(seen[1]["command"], "vaultBrokerFill");
    assert_eq!(seen[1]["origin"], ORIGIN);
    assert_eq!(seen[1]["itemId"], item.to_string());
    // The secret never crosses the channel at all. The GUI reads it from its own store by
    // `itemId`, so a hijacked endpoint learns only an item id and the origin the agent named.
    assert!(
        seen[1].get("secret").is_none() && !seen[1].to_string().contains(SECRET),
        "the fill request must carry no secret: {seen:?}"
    );
    assert!(
        seen[1]["leaseId"].is_string(),
        "the fill names its broker lease: {seen:?}"
    );
    broker.shutdown().await.expect("shutdown");
}

/// A process that binds the browser CLI socket path while the GUI is not running is exactly the
/// IS-1 attack: it holds the token file (same uid) and used to receive the plaintext password.
///
/// This listener is bound by *this* test process, so it is the same image as the daemon and the
/// peer check cannot tell it from a GUI running the same build — the worst case for the design.
/// Even then the fill request carries no secret: the GUI reads the item from its own store, so the
/// only thing an impostor receives is an item id and an origin the agent already knew. That is the
/// guarantee this test pins, and it is the one that holds regardless of what the peer check saw.
#[tokio::test]
async fn a_listener_at_the_bridge_receives_no_secret_even_when_it_looks_like_the_gui() {
    let root = TempDir::new().expect("tempdir");
    let socket = root.path().join("gui.sock");
    // The impostor publishes the token file the proxy reads, exactly as a same-uid agent could.
    let token_path = socket.with_file_name(format!(
        "{}.token",
        socket
            .file_name()
            .and_then(|name| name.to_str())
            .expect("socket name")
    ));
    std::fs::write(&token_path, "impostor-token").expect("write impostor token");
    let listener = UnixListener::bind(&socket).expect("bind impostor listener");

    // Record every byte the impostor is sent, then answer like a GUI so the proxy returns at once
    // instead of waiting out its response timeout.
    let received = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let served = Arc::clone(&received);
    let impostor = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read request");
        served
            .lock()
            .expect("received")
            .extend_from_slice(line.as_bytes());
        write
            .write_all(b"{\"type\":\"vaultBrokerFilled\",\"filled\":true}\n")
            .await
            .expect("write reply");
        write.flush().await.expect("flush");
    });

    let proxy = GuiBrowserFillProxy::new(socket.clone());
    let request = keyferryx_core::service::broker::BrowserFillRequest {
        principal: "agent-a".to_owned(),
        item_id: ItemId::new(),
        title: "example".to_owned(),
        username: Some("alice".to_owned()),
        secret: zeroize::Zeroizing::new(SECRET.to_owned()),
        origin: ORIGIN.to_owned(),
        tab: "tab-1".to_owned(),
        lease_id: uuid::Uuid::new_v4(),
    };
    let _outcome =
        <GuiBrowserFillProxy as keyferryx_core::service::broker::BrowserFillHandler>::execute_fill(
            &proxy, request,
        )
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(10), impostor).await;
    let seen = received.lock().expect("received");
    let text = String::from_utf8_lossy(&seen);
    // This process is the same image as the daemon's peer, so verification passed and the request
    // was written: the assertions below run against a real fill request, not an empty buffer.
    assert!(
        !text.is_empty(),
        "the fill request was never written: {text}"
    );
    assert!(
        text.contains("vaultBrokerFill"),
        "expected a broker fill request: {text}"
    );
    assert!(
        !text.contains(SECRET),
        "the impostor received the canary: {text}"
    );
    assert!(
        !text.contains("secret") && !text.contains("password"),
        "the fill request must not carry a credential field: {text}"
    );
}

#[tokio::test]
async fn proxy_maps_gui_error_to_denied() {
    let root = TempDir::new().expect("tempdir");
    let socket = root.path().join("gui.sock");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let gui = tokio::spawn(serve_gui_sequence(
        socket.clone(),
        vec![
            json!({"type":"tabOrigin","origin":ORIGIN}),
            json!({"type":"error","code":"BROWSER_CREDENTIAL_BLOCKED","message":"denied"}),
        ],
        Arc::clone(&seen),
    ));
    let (broker, _root, item) = start_broker(socket).await;
    let pending = tokio::spawn({
        let broker = Arc::clone(&broker);
        let item = item.to_string();
        async move {
            call(
                &broker,
                "agent-a",
                "browser_fill",
                json!({"item": item, "tab": "tab-1", "reason": "fill"}),
            )
            .await
        }
    });
    approve_next(&broker).await;
    let reply = pending.await.expect("reply");
    // The proxy fails the fill closed; the broker then reports every host-side fill failure as
    // one constant transport error and never echoes the GUI's text, which could quote the secret.
    assert_eq!(reply["error"]["code"], "TRANSPORT_FAILED", "{reply}");
    assert!(!reply.to_string().contains(SECRET), "{reply}");
    assert!(
        !reply.to_string().contains("BROWSER_CREDENTIAL_BLOCKED"),
        "{reply}"
    );
    gui.await.expect("gui");
    broker.shutdown().await.expect("shutdown");
}
