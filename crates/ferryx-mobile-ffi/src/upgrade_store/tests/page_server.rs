//! Lets `ui/src/remote/upgradeSnapshot.store.test.ts` drive the real store: one request per line on
//! stdin, one answer per line on stdout. Ignored, as it waits for a client.

use std::io::{BufRead, Write};

use serde_json::{json, Value};

use super::*;
use crate::upgrade_store::api::{self, StoreEntry};

fn answer(phone: &Phone, request: &Value) -> Result<Value, StoreError> {
    let args = &request["args"];
    let arg = |name: &str| args[name].clone();
    let text = |name: &str| arg(name).as_str().unwrap_or_default().to_string();
    let store = phone.store();
    Ok(match request["command"].as_str().unwrap_or_default() {
        "upgrade_store_rules" => json!(api::upgrade_store_rules()),
        "upgrade_store_sync" => {
            let snapshot = serde_json::from_value(arg("snapshot")).unwrap();
            json!(api::page_sync(&store, snapshot)?)
        }
        "upgrade_store_record" => {
            let changes = serde_json::from_value(arg("changes")).unwrap();
            json!(api::page_record(&store, changes)?)
        }
        "upgrade_store_put_blob" => json!(api::page_put_blob(
            &store,
            arg("cursor").as_str().map(str::to_string),
            text("key"),
            text("value"),
            text("data"),
        )?),
        "upgrade_store_settle" => json!(store.settle_web(args["settled"] == true)?),
        // The rest is the new app.
        "native" => {
            let entries: Vec<StoreEntry> = serde_json::from_value(arg("entries")).unwrap();
            let changes = entries.into_iter().map(|e| (e.key, e.value)).collect();
            json!(store.record(Writer::Native, changes)?)
        }
        "values" => json!(store.entries()?),
        "pending" => json!(phone.file(PENDING_FILE).exists()),
        other => panic!("unknown command {other}"),
    })
}

#[test]
#[ignore = "started by the exporter's test"]
fn serve() {
    let phone = Phone::new();
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let reply = match answer(&phone, &request) {
            Ok(value) => json!({ "id": request["id"], "value": value }),
            Err(error) => json!({ "id": request["id"], "code": error.code() }),
        };
        // libtest may be in the middle of a line.
        let mut out = std::io::stdout().lock();
        writeln!(out, "\nSTORE {reply}").unwrap();
        out.flush().unwrap();
    }
}
