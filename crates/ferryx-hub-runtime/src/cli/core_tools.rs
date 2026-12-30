//! `core-tools`: the supervisor tools of one core turn, as a stdio MCP server (`mcp`) or as
//! plain subcommands (`list`, `call`) for a harness without MCP. The turn's credential comes
//! from the private file `--credential-file` names (a pane session's, read again at each call);
//! the running hub checks it and serves every call.
use std::io::Read;
use std::path::PathBuf;

use async_trait::async_trait;
use ferryx_hub::mcp::CoreCredential;
use ferryx_hub::supervisor::core_tools::{envelope, CREDENTIAL_FILE_FLAG, SUBCOMMAND};
use ferryx_hub::supervisor::request::RequestFailure;
use serde_json::{json, Value};

const USAGE: &str =
    "usage: ferryx-cli core-tools --credential-file <path> <list|call <tool> <json|->|mcp>";

/// A pane session's private credential file.
pub struct CredentialSource(PathBuf);

#[async_trait]
impl CoreCredential for CredentialSource {
    async fn read(&self) -> Result<String, RequestFailure> {
        let credential = tokio::fs::read_to_string(&self.0)
            .await
            .map_err(|error| {
                RequestFailure::new(
                    "UNAUTHORIZED",
                    format!("the credential file cannot be read: {error}"),
                )
            })?
            .trim()
            .to_owned();
        if credential.is_empty() {
            return Err(RequestFailure::new(
                "UNAUTHORIZED",
                "the core turn credential is empty",
            ));
        }
        Ok(credential)
    }
}

pub fn run_core_tools_cli(args: &[String]) -> i32 {
    let words: Vec<&str> = args.iter().skip(2).map(String::as_str).collect();
    let (source, words) = match words.as_slice() {
        [flag, path, rest @ ..] if *flag == CREDENTIAL_FILE_FLAG => {
            (CredentialSource(PathBuf::from(path)), rest)
        }
        _ => return fail("UNAUTHORIZED", "no credential file was named", 1),
    };
    let (tool, arguments) = match words {
        ["mcp"] => return crate::hub_runtime::run_core_mcp(source),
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
    let answer = runtime.block_on(async {
        let credential = source.read().await?;
        crate::hub_runtime::forward_core_call(envelope(&credential, tool, &arguments)).await
    });
    match answer {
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
