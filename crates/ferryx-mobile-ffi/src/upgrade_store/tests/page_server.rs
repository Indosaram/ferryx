//! Lets `ui/src/remote/upgradeSnapshot.test.ts` drive the real store: one request per line on stdin,
//! one answer per line on stdout. Ignored, as it waits for a client.

use std::io::{BufRead, Write};

use serde_json::{json, Value};

use super::*;
use crate::upgrade_store::api::{self, StoreEntry};

fn answer(phone: &Phone, store: &mut UpgradeStore, request: &Value) -> Result<Value, StoreError> {
    let args = &request["args"];
    Ok(match request["command"].as_str().unwrap_or_default() {
        // What the shell hands to a page of a new process.
        "shell" => serde_json::from_str(&api::page_start(WebState::before_page(phone))).unwrap(),
        "upgrade_store_request" => api::answer(
            store,
            serde_json::from_value(args["request"].clone()).unwrap(),
        )?,
        // The rest is the new app.
        "takeOver" => match serde_json::from_value(args["snapshot"].clone()).unwrap() {
            None => json!(store.take_over(None, TakeOverChoice::Copy)?),
            Some(page) => {
                json!(store.take_over(Some(&api::page(page)), TakeOverChoice::Nothing)?)
            }
        },
        "record" => {
            let entries: Vec<StoreEntry> = serde_json::from_value(args["entries"].clone()).unwrap();
            let changes = entries
                .into_iter()
                .map(|entry| (entry.key, entry.value))
                .collect();
            json!(store.record(changes)?)
        }
        "values" => json!(store.entries()?),
        "pending" => json!(phone.file(PENDING_FILE).exists()),
        // A new process, which has no key yet.
        "lock" => {
            *store = phone.store();
            phone.keystore.lock().unwrap().error =
                (args["locked"] == true).then(|| KeystoreError::Unavailable("locked".into()));
            Value::Null
        }
        "makeNewer" => {
            let mut newer = std::fs::read(phone.file(STORE_FILE)).unwrap();
            newer[6..8].copy_from_slice(&(disk::FORMAT + 1).to_be_bytes());
            std::fs::write(phone.file(STORE_FILE), newer).unwrap();
            Value::Null
        }
        "damage" => {
            std::fs::write(phone.file(STORE_FILE), b"damaged").unwrap();
            Value::Null
        }
        other => panic!("unknown command {other}"),
    })
}

#[test]
#[ignore = "started by the exporter's test"]
fn serve() {
    let phone = Phone::new();
    let mut store = phone.store();
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let reply = match answer(&phone, &mut store, &request) {
            Ok(value) => json!({ "id": request["id"], "value": value }),
            Err(error) => json!({ "id": request["id"], "code": error.code() }),
        };
        // libtest may be in the middle of a line.
        let mut out = std::io::stdout().lock();
        writeln!(out, "\nSTORE {reply}").unwrap();
        out.flush().unwrap();
    }
}
