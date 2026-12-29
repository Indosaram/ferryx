//! MCP surface security tests: tool allowlist, zero-canary replies, owner tool refusal.

use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::canary::{assert_no_canary, STEP};

#[tokio::test]
async fn mcp_tools_list_exposes_only_agent_tools() {
    // Given: the compiled `keyferryx mcp` binary speaking stdio JSON-RPC.
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_keyferryx"))
        .arg("mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn keyferryx mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);
    let mut transcript = String::new();
    // When: initialize and tools/list are exchanged over stdio.
    tokio::time::timeout(STEP, async {
        stdin
            .write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"sec-test","version":"1"}}}
"#,
            )
            .await
            .expect("write init");
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read init");
        transcript.push_str(&line);
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .expect("write initialized");
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .expect("write tools/list");
        let mut tools_reply = String::new();
        reader.read_line(&mut tools_reply).await.expect("read tools");
        transcript.push_str(&tools_reply);
    })
    .await
    .expect("stdio exchange within bound");
    let _ = child.kill().await;
    assert_no_canary("mcp stdio transcript", transcript.as_bytes());
    // Then: tools/list exposes only the agent tools and zero owner/reveal tools.
    let list_line = transcript
        .lines()
        .find(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .is_some_and(|v| v["result"]["tools"].is_array())
        })
        .expect("tools/list frame");
    let list: Value = serde_json::from_str(list_line).expect("parse tools/list");
    let mut names: Vec<String> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "browser_fill_login",
            "exec_with_secret",
            "http_request",
            "lease_status",
            "list_items",
            "need_secret",
            "request_access",
            "revoke_my_leases",
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_list_denied_access_and_browser_fill_refusal_leak_zero_canary() {
    use std::sync::Arc;

    use keyferryx::mcp::{serve_agent_client, SocketAgentClient};
    use keyferryx_core::presence::PresenceMethod;
    use keyferryx_core::service::owner::ItemInput;
    use keyferryx_core::store::{ItemId, ItemKind};
    use rmcp::model::{CallToolRequestParams, ClientConfig, ProtocolVersion};
    use rmcp::ServiceExt as _;
    use serde_json::json;
    use tokio::io::duplex;

    use super::canary::{LiveBroker, CANARY};

    // Given: a live broker with a deny-policy canary item and an MCP stdio session.
    let live = LiveBroker::start(vec![Ok(PresenceMethod::Scripted); 16]).await;
    let item_id =
        ItemId::try_from("99999999-9999-4999-8999-999999999999".to_owned()).expect("item id");
    live.broker
        .owner_item_add(&ItemInput {
            id: Some(item_id.clone()),
            kind: ItemKind::Login,
            title: "mcp-canary".to_owned(),
            username: None,
            secret: CANARY.to_owned(),
            origin: Some("https://app.example".to_owned()),
            tags: vec!["restricted".to_owned()],
        })
        .expect("add canary item");
    live.broker
        .owner_policy_apply(&format!(
            r#"
[[rule]]
match = {{ principal = "*", machine = "*", item = "{item_id}", purpose = "*" }}
action = "deny"
"#
        ))
        .expect("apply deny policy");
    let cap = live
        .broker
        .owner_mint_session_capability("agent:mcp:sec")
        .expect("mint cap");
    let agent_client = Arc::new(SocketAgentClient::new(
        live.temp.path().to_path_buf(),
        Some(cap),
        None,
    ));
    let (server_io, client_io) = duplex(64 * 1024);
    tokio::spawn(async move {
        serve_agent_client(agent_client, server_io)
            .await
            .expect("start mcp")
            .waiting()
            .await
            .expect("wait mcp");
    });
    let client = tokio::time::timeout(
        STEP,
        ClientConfig::default()
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
            .serve(client_io),
    )
    .await
    .expect("mcp init timeout")
    .expect("mcp init");

    // When: list_items, denied request_access, browser_fill_login, and forbidden owner tools run.
    let listed = tokio::time::timeout(
        STEP,
        client
            .peer()
            .call_tool(CallToolRequestParams::new("list_items")),
    )
    .await
    .expect("list_items timeout")
    .expect("list_items");
    let listed_wire = serde_json::to_string(&listed).expect("json");
    assert!(listed_wire.contains("mcp-canary"));
    assert_no_canary("mcp list_items", listed_wire.as_bytes());

    let denied = tokio::time::timeout(
        STEP,
        client.peer().call_tool(
            CallToolRequestParams::new("request_access").with_arguments(
                json!({
                    "item": item_id.to_string(),
                    "purpose": "browser_fill",
                    "reason": "https://app.example",
                })
                .as_object()
                .expect("object")
                .clone(),
            ),
        ),
    )
    .await
    .expect("request_access timeout")
    .expect("request_access");
    assert_eq!(denied.is_error, Some(true));
    assert_no_canary(
        "mcp denied request_access",
        serde_json::to_string(&denied).expect("json").as_bytes(),
    );

    let fill = tokio::time::timeout(
        STEP,
        client.peer().call_tool(
            CallToolRequestParams::new("browser_fill_login").with_arguments(
                json!({ "item": item_id.to_string(), "tab": "1" })
                    .as_object()
                    .expect("object")
                    .clone(),
            ),
        ),
    )
    .await
    .expect("browser_fill_login timeout")
    .expect("browser_fill_login");
    assert_eq!(fill.is_error, Some(true));
    let fill_wire = serde_json::to_string(&fill).expect("json");
    assert!(fill_wire.contains("Unsupported outside Ferryx"));
    assert_no_canary("mcp browser_fill_login", fill_wire.as_bytes());

    for owner_tool in ["reveal", "approvals_decide", "policy_apply", "import"] {
        let err = client
            .peer()
            .call_tool(CallToolRequestParams::new(owner_tool))
            .await
            .expect_err("owner tool must not be routable");
        assert_no_canary("mcp owner tool error", err.to_string().as_bytes());
    }

    client.cancel().await.expect("mcp cancel");
    live.stop().await;
}
