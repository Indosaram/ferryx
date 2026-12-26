//! `core-tools`: the supervisor tools of one core turn, as a stdio MCP server (`mcp`) or as
//! plain subcommands (`list`, `call`) for a harness without MCP. The turn's credential comes
//! from the environment; the running hub checks it and serves every call.
use std::io::Read;

use ferryx_hub::supervisor::core_tools::{envelope, CREDENTIAL_ENV, SUBCOMMAND};
use serde_json::{json, Value};

const USAGE: &str = "usage: ferryx-cli core-tools <list|call <tool> <json|->|mcp>";

/// The credential of the core turn this process was started by, if any.
pub(crate) fn credential() -> Option<String> {
    std::env::var(CREDENTIAL_ENV)
        .ok()
        .filter(|value| !value.is_empty())
}

pub fn run_core_tools_cli(args: &[String]) -> i32 {
    let Some(credential) = credential() else {
        return fail(
            "UNAUTHORIZED",
            "no core turn credential in this environment",
            1,
        );
    };
    let words: Vec<&str> = args.iter().skip(2).map(String::as_str).collect();
    let (tool, arguments) = match words.as_slice() {
        ["mcp"] => return crate::hub_runtime::run_core_mcp(credential),
        ["list"] => (None, Value::Null),
        ["call", tool, raw] => match arguments(raw) {
            Ok(arguments) => (Some(*tool), arguments),
            Err(message) => return fail("INVALID_REQUEST", &message, 2),
        },
        _ => {
            eprintln!("{SUBCOMMAND}: {USAGE}");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return fail("INTERNAL", &error.to_string(), 1),
    };
    let request = envelope(&credential, tool, &arguments);
    match runtime.block_on(crate::hub_runtime::forward_core_call(request)) {
        Ok(value) => {
            println!("{value}");
            0
        }
        Err(failure) => fail(&failure.code, &failure.message, 1),
    }
}

/// The JSON arguments of a call; `-` reads them from stdin, which needs no shell quoting.
fn arguments(raw: &str) -> Result<Value, String> {
    let text = if raw == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|error| error.to_string())?;
        text
    } else {
        raw.to_owned()
    };
    serde_json::from_str(&text).map_err(|error| format!("arguments are not JSON: {error}"))
}

fn fail(code: &str, message: &str, exit: i32) -> i32 {
    println!("{}", json!({"ok": false, "code": code, "message": message}));
    exit
}
