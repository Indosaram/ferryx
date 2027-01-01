//! Runs the tunnels of `ferryx-mobile-ffi` for a TypeScript process that has no native module.
//!
//!   ferryx-core-host <key directory>
//!   ferryx-core-host direct <identity file> <address> <file of the bound keys>
//!   ferryx-core-host machine <identity file> <relay> <machine token> <ICE address> [file of the bound keys]
//!
//! A line of JSON in is one call `{ id, op, ... }`; a line out is its answer `{ id, ok }` or
//! `{ id, code }`. `{ op: "store", call, args }` is for the stored state of the phone, see `store`. A line `{ channel, what, ... }` asks for a channel that the process owns, and
//! `{ op: "channel", ask, ... }` answers it. Calls overlap, as they do on the phone, and writes keep their order.

mod carriers;
mod machine;
mod store;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use ferryx_mobile_ffi::attach_bridge::{
    client_public_key, device_identity, forget_pin, prove_direct_route, BridgeError, StreamParams,
};
use ferryx_mobile_ffi::tunnel::{ByteCarrier, Tunnel};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};

use carriers::{Asked, ForeignChannel, LoopbackRelay};

type Tunnels = Arc<Mutex<HashMap<u64, Arc<Tunnel>>>>;

fn reply(id: u64, result: Result<Value, BridgeError>) {
    match result {
        Ok(value) => println!("{}", json!({ "id": id, "ok": value })),
        Err(error) => println!("{}", json!({ "id": id, "code": error.code() })),
    }
}

async fn run(
    dir: PathBuf,
    tunnels: Tunnels,
    asked: Arc<Asked>,
    call: &Value,
    id: u64,
) -> Result<Value, BridgeError> {
    let parameters = |name: &str| call[name].clone();
    let tunnel = || {
        let key = call["tunnel"].as_u64().unwrap_or_default();
        tunnels
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .ok_or(BridgeError::Unreachable)
    };
    match call["op"].as_str() {
        Some("key") => client_public_key(&dir).await.map(Value::from),
        Some("forget") => forget_pin(&dir, call["machineId"].as_str().unwrap_or_default().into())
            .await
            .map(|()| Value::Null),
        Some("probe") => {
            let request = serde_json::from_value(parameters("request"))
                .map_err(|_| BridgeError::InvalidRequest)?;
            let identity = device_identity(&dir).await?;
            let route = prove_direct_route(&dir, &identity, &request).await?;
            Ok(
                json!({ "rttMs": route.rtt_ms, "machineAttachPublicKey": route.machine_attach_public_key }),
            )
        }
        Some("open") => {
            let params: StreamParams = serde_json::from_value(parameters("params"))
                .map_err(|_| BridgeError::InvalidRequest)?;
            let timeout = Duration::from_millis(call["timeoutMs"].as_u64().unwrap_or(10_000));
            let loopback = params
                .relay_origin
                .as_deref()
                .filter(|origin| origin.starts_with("http://"));
            let carrier: Option<Arc<dyn ByteCarrier>> = match (call["channel"].as_u64(), loopback) {
                (Some(channel), _) => Some(Arc::new(ForeignChannel { channel, asked })),
                (None, Some(origin)) => {
                    let relay = LoopbackRelay::dial(origin, &params.session_id).await;
                    Some(relay.ok_or(BridgeError::Unreachable)?)
                }
                (None, None) => None,
            };
            let opened = match carrier {
                Some(carrier) => Tunnel::open_over(&dir, &params, carrier, timeout).await?,
                None => Tunnel::open(&dir, &params, timeout).await?,
            };
            tunnels.lock().unwrap().insert(id, opened);
            Ok(json!(id))
        }
        Some("read") => {
            let bytes = tunnel()?.read_next().await?;
            Ok(bytes.map_or(Value::Null, |bytes| STANDARD.encode(bytes).into()))
        }
        Some("close") => {
            let key = call["tunnel"].as_u64().unwrap_or_default();
            let closing = tunnels.lock().unwrap().remove(&key);
            if let Some(tunnel) = closing {
                tunnel.shut_down().await;
            }
            Ok(Value::Null)
        }
        _ => Err(BridgeError::InvalidRequest),
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [mode, identity, relay, token, ice_ip, bound @ ..] = args.as_slice() {
        assert_eq!(mode, "machine");
        return machine::run(identity, relay, token, ice_ip, bound.first().cloned()).await;
    }
    if let [mode, identity, address, bound] = args.as_slice() {
        assert_eq!(mode, "direct");
        return machine::listen(identity, address, bound).await;
    }
    let dir = PathBuf::from(args.first().expect("key directory"));
    let phone = store::open(&dir);
    let tunnels = Tunnels::default();
    let asked = Arc::<Asked>::default();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await.expect("stdin") {
        let call: Value = serde_json::from_str(&line).expect("a call");
        if call["op"] == "channel" {
            asked.answer(&call);
            continue;
        }
        let id = call["id"].as_u64().expect("an id");
        if call["op"] == "store" {
            // Blocks, as nothing else may run on a phone that takes its data over.
            let name = call["call"].as_str().unwrap_or_default();
            match store::call(&phone, &dir, name, &call["args"]) {
                Ok(value) => println!("{}", json!({ "id": id, "ok": value })),
                Err(error) => println!("{}", json!({ "id": id, "code": error.code() })),
            }
            continue;
        }
        if call["op"] == "write" {
            // Queued here and not in the task, so that the writes go out in the order of the lines.
            let tunnel = tunnels
                .lock()
                .unwrap()
                .get(&call["tunnel"].as_u64().unwrap_or_default())
                .cloned();
            let bytes = STANDARD
                .decode(call["data"].as_str().unwrap_or_default())
                .expect("base64");
            let written = tunnel.map(|tunnel| tunnel.write_all(bytes));
            tokio::spawn(async move {
                let result = match written {
                    Some(written) => written.await,
                    None => Err(BridgeError::Unreachable),
                };
                reply(id, result.map(|()| Value::Null));
            });
            continue;
        }
        let (dir, tunnels, asked) = (dir.clone(), Arc::clone(&tunnels), Arc::clone(&asked));
        tokio::spawn(async move { reply(id, run(dir, tunnels, asked, &call, id).await) });
    }
}
