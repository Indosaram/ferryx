use super::*;
use ferryx_rd_proto::InputEventType;
use std::sync::Mutex;

struct RecordedBackend {
    accepted: Mutex<Vec<InputEventType>>,
    fail_on: Option<InputEventType>,
}

impl AgentServerBackend for RecordedBackend {
    fn send_input_event(&self, event: ferryx_rd_proto::InputEvent) -> Result<(), String> {
        if self.fail_on == Some(event.event_type) {
            return Err("fixture transmission failure".into());
        }
        self.accepted.lock().unwrap().push(event.event_type);
        Ok(())
    }
    fn get_screen_info(&self) -> ScreenInfo {
        ScreenInfo {
            width: 64,
            height: 64,
            scale: 1.0,
            logical_width: Some(64),
            logical_height: Some(64),
            monitors: vec![],
            connected_host: "fixture".into(),
        }
    }
    fn get_latest_frame_nv12(&self) -> Option<(u32, u32, Arc<Vec<u8>>)> {
        Some((64, 64, Arc::new(vec![128; 64 * 64 * 3 / 2])))
    }
    fn read_clipboard(&self) -> Result<String, String> {
        Ok("fixture clipboard".into())
    }
    fn write_clipboard(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }
    fn switch_display(
        &self,
        display_index: u8,
    ) -> Result<crate::agent_input::ExtendedScreenInfo, String> {
        let mut info = self.get_extended_screen_info();
        info.active_display = display_index;
        Ok(info)
    }
}

#[test]
fn successful_down_then_failed_up_is_followed_by_reset() {
    let backend = Arc::new(RecordedBackend {
        accepted: Mutex::new(Vec::new()),
        fail_on: Some(InputEventType::LeftMouseUp),
    });
    let response = handle_mcp_message(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"remote_mouse_click","arguments":{"x":1,"y":2}}}"#,
        backend.clone(), &mut InputStateTracker::default(), &mut (0.0, 0.0),
    ).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap()["result"]["isError"],
        true
    );
    let events = backend.accepted.lock().unwrap();
    let down = events
        .iter()
        .position(|event| *event == InputEventType::LeftMouseDown)
        .unwrap();
    let reset = events
        .iter()
        .position(|event| *event == InputEventType::Reset)
        .unwrap();
    assert!(down < reset);
}

fn dispatch_contract_cases() -> [(&'static str, Value, Option<InputEventType>); 18] {
    [
        (
            "remote_mouse_click",
            json!({"x":1,"y":2}),
            Some(InputEventType::LeftMouseDown),
        ),
        (
            "remote_mouse_move",
            json!({"x":1,"y":2}),
            Some(InputEventType::MouseMove),
        ),
        (
            "remote_mouse_down",
            json!({"button":"left"}),
            Some(InputEventType::LeftMouseDown),
        ),
        (
            "remote_mouse_up",
            json!({"button":"left"}),
            Some(InputEventType::LeftMouseUp),
        ),
        (
            "remote_mouse_drag",
            json!({"start_x":1,"start_y":2,"end_x":3,"end_y":4}),
            Some(InputEventType::LeftMouseUp),
        ),
        (
            "remote_mouse_scroll",
            json!({"dx":0,"dy":1}),
            Some(InputEventType::ScrollWheel),
        ),
        (
            "remote_key_press",
            json!({"key":"Enter"}),
            Some(InputEventType::KeyDown),
        ),
        (
            "remote_key_down",
            json!({"key":"Shift"}),
            Some(InputEventType::KeyDown),
        ),
        (
            "remote_key_up",
            json!({"key":"Shift"}),
            Some(InputEventType::KeyUp),
        ),
        (
            "remote_hotkey",
            json!({"keys":["Ctrl","A"]}),
            Some(InputEventType::KeyDown),
        ),
        (
            "remote_type_text",
            json!({"text":"a"}),
            Some(InputEventType::KeyDown),
        ),
        ("remote_release_all", json!({}), Some(InputEventType::Reset)),
        ("remote_get_screen_info", json!({}), None),
        ("remote_take_screenshot", json!({"format":"png"}), None),
        (
            "remote_wait_for_screen_change",
            json!({"last_frame_id":6,"timeout_ms":0}),
            None,
        ),
        ("remote_switch_display", json!({"display_index":0}), None),
        ("remote_clipboard_read", json!({}), None),
        ("remote_clipboard_write", json!({"text":"hi"}), None),
    ]
}

#[test]
fn dispatch_contract_names_equal_advertised_tool_names() {
    let cases = dispatch_contract_cases();
    let contract_names: std::collections::BTreeSet<_> =
        cases.iter().map(|(name, _, _)| *name).collect();
    let tools = list_mcp_tools();
    let tools = tools.as_array().unwrap();
    let advertised_names: std::collections::BTreeSet<_> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(contract_names.len(), cases.len());
    assert_eq!(advertised_names.len(), tools.len());
    assert_eq!(contract_names, advertised_names);
}

#[test]
fn every_advertised_tool_has_a_successful_dispatch_contract() {
    for (name, arguments, expected) in dispatch_contract_cases() {
        let backend = Arc::new(RecordedBackend {
            accepted: Mutex::new(Vec::new()),
            fail_on: None,
        });
        let response = handle_mcp_message(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}}).to_string(),
            backend.clone(), &mut InputStateTracker::default(), &mut (0.0, 0.0),
        ).unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("error").is_none(), "{name}: {response}");
        assert_eq!(response["result"]["isError"], false, "{name}");
        let events = backend.accepted.lock().unwrap();
        match expected {
            Some(event) => assert!(events.contains(&event), "{name}: {events:?}"),
            None => assert!(events.is_empty()),
        }
    }
}

fn call(backend: &Arc<RecordedBackend>, name: &str, arguments: Value) -> Value {
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}});
    let response = handle_mcp_message(
        &request.to_string(),
        backend.clone(),
        &mut InputStateTracker::default(),
        &mut (0.0, 0.0),
    )
    .unwrap();
    serde_json::from_str(&response).unwrap()
}

#[test]
fn rejected_calls_carry_a_reason_and_next() {
    let backend = Arc::new(RecordedBackend {
        accepted: Mutex::new(Vec::new()),
        fail_on: None,
    });
    for (name, arguments, reason) in [
        (
            "remote_key_press",
            json!({"key":"NoSuchKey"}),
            "unknown_key",
        ),
        ("remote_hotkey", json!({"keys":[]}), "empty_hotkey"),
        (
            "remote_type_text",
            json!({"text":"a".repeat(2049)}),
            "action_too_large",
        ),
        ("remote_key_press", json!({}), "invalid_request"),
        ("remote_no_such_tool", json!({}), "unknown_tool"),
    ] {
        let response = call(&backend, name, arguments);
        let error = &response["error"];
        assert_eq!(error["code"], -32602, "{response}");
        assert!(error["message"].is_string(), "{response}");
        assert_eq!(error["data"]["reason"], reason);
        assert!(
            !error["data"]["next"].as_array().unwrap().is_empty(),
            "{response}"
        );
        assert!(error["data"].get("applied").is_none(), "{response}");
    }
    assert!(backend.accepted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_typing_reports_reason_and_applied_on_both_entry_points() {
    // "ab" is four key events and the Hangul that follows is the first to fail.
    let arguments = json!({"text":"ab한","delay_ms":0});
    let backend = Arc::new(RecordedBackend {
        accepted: Mutex::new(Vec::new()),
        fail_on: Some(InputEventType::UnicodeChar),
    });
    let blocking = call(&backend, "remote_type_text", arguments.clone());
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"remote_type_text","arguments":arguments}});
    let cancellable = dispatch::handle_mcp_message_cancellable(
        &request.to_string(),
        backend,
        &mut InputStateTracker::default(),
        &mut (0.0, 0.0),
    )
    .await
    .unwrap();
    let cancellable: Value = serde_json::from_str(&cancellable).unwrap();
    for response in [blocking, cancellable] {
        let result = &response["result"];
        assert_eq!(result["isError"], true, "{response}");
        assert_eq!(result["content"][0]["text"], "fixture transmission failure");
        assert_eq!(result["data"]["reason"], "backend_error");
        assert_eq!(result["data"]["applied"], 4);
        let next = result["data"]["next"].as_array().unwrap();
        assert!(
            next.last()
                .unwrap()
                .as_str()
                .unwrap()
                .contains("character 2 "),
            "{response}"
        );
        let text: Value =
            serde_json::from_str(result["content"][1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, result["data"]);
    }
}
