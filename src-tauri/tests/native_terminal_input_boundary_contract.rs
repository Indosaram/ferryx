#[allow(unused_imports)]
use crate::support::hermetic_home;
use std::borrow::Cow;

use ferryx_lib::daemon::{DaemonAttachment, DaemonStreamMessage};
use ferryx_lib::ipc::native_terminal::{
    copy_attached_native_selection, encode_attached_native_input, encode_attached_native_mouse,
    encode_attached_native_paste, scroll_attached_native_terminal,
    scrollbar_for_attached_native_terminal, search_attached_native_terminal,
    select_attached_native_terminal, NativeTerminalScrollBehavior, NativeTerminalSelectMode,
};
use ferryx_lib::native_terminal::surface_host::NativeTerminalSurfaceHostState;
use ferryx_lib::native_terminal::{
    KeyModifiers, MouseAction, MouseButton, MouseEvent, MousePosition, NativeTerminal,
    NativeTerminalError, NativeTerminalInput, ScrollViewport, TerminalEngine,
};

fn create_attachment(
    session_id: &str,
) -> (
    tokio::sync::mpsc::Sender<ferryx_lib::daemon::DaemonStreamMessage<'static>>,
    DaemonAttachment,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let stream_task = tokio::spawn(std::future::pending());
    let attachment = DaemonAttachment {
        session_id: session_id.to_string(),
        epoch: 1,
        start_sequence: None,
        end_sequence: None,
        gap: None,
        remote_generation: None,
        vt_query_ownership: ferryx_lib::daemon::protocol::VtQueryOwnership::Client,
        history: bytes::Bytes::new(),
        history_segments: Vec::new(),
        pty_cols: None,
        pty_rows: None,
        messages: rx,
        stream_task,
    };
    (tx, attachment)
}

#[tokio::test]
async fn production_input_boundary_rejects_detached_session_without_resurrecting_native_state() {
    let state = NativeTerminalSurfaceHostState::default();
    let session_id = "native-input-owner";
    let (_tx, attachment) = create_attachment(session_id);

    state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(session_id, attachment, None)
        .expect("attach native daemon stream state");

    let text_input = NativeTerminalInput::Text {
        text: Cow::Borrowed("echo attached\n").into_owned(),
    };
    assert_eq!(
        encode_attached_native_input(&state, session_id, &text_input)
            .expect("attached input encodes"),
        b"echo attached\n"
    );

    let key_input: NativeTerminalInput = serde_json::from_str(
        r#"{
        "keyEvent": {
            "key": "Enter",
            "action": "Press",
            "modifiers": {
                "shift": false,
                "ctrl": false,
                "alt": false,
                "superKey": false,
                "capsLock": false,
                "numLock": false
            },
            "utf8": null
        }
    }"#,
    )
    .expect("deserialize enter key event");

    let encoded_key = encode_attached_native_input(&state, session_id, &key_input)
        .expect("attached key input encodes");
    assert!(!encoded_key.is_empty(), "enter key must encode to bytes");

    state.detach_session(session_id);

    // Text input to detached session must fail and not recreate state
    assert_eq!(
        encode_attached_native_input(&state, session_id, &text_input)
            .expect_err("detached text input must fail before writing")
            .details,
        Some(serde_json::json!({ "inputWritten": false }))
    );
    assert!(
        state.ensure_surface_attached(session_id).is_err(),
        "rejected production text input must not re-attach the detached surface"
    );

    // Key event to detached session must also fail and not recreate state
    assert_eq!(
        encode_attached_native_input(&state, session_id, &key_input)
            .expect_err("detached key input must fail before writing")
            .details,
        Some(serde_json::json!({ "inputWritten": false }))
    );
    assert!(
        state.ensure_surface_attached(session_id).is_err(),
        "rejected production key input must not re-attach the detached surface"
    );
}

#[tokio::test]
async fn production_input_boundary_rejects_unattached_session_without_creating_native_state() {
    let state = NativeTerminalSurfaceHostState::default();
    let unattached_id = "never-attached-session";

    let text_input = NativeTerminalInput::Text {
        text: "hello".to_string(),
    };
    assert_eq!(
        encode_attached_native_input(&state, unattached_id, &text_input)
            .expect_err("unattached text input must fail before writing")
            .details,
        Some(serde_json::json!({ "inputWritten": false }))
    );
    assert!(
        state
            .snapshot_for_session(unattached_id)
            .expect("snapshot lookup for unattached session")
            .is_none(),
        "unattached session must not lazily construct native state"
    );

    let key_input: NativeTerminalInput = serde_json::from_str(
        r#"{
        "keyEvent": {
            "key": "a",
            "action": "Press",
            "modifiers": {
                "shift": false,
                "ctrl": false,
                "alt": false,
                "superKey": false,
                "capsLock": false,
                "numLock": false
            },
            "utf8": null
        }
    }"#,
    )
    .expect("deserialize key event");

    assert_eq!(
        encode_attached_native_input(&state, unattached_id, &key_input)
            .expect_err("unattached key input must fail before writing")
            .details,
        Some(serde_json::json!({ "inputWritten": false }))
    );
    assert!(
        state
            .snapshot_for_session(unattached_id)
            .expect("snapshot lookup after key input on unattached session")
            .is_none(),
        "unattached session must not lazily construct native state on key event"
    );
}

#[tokio::test]
async fn production_input_boundary_rejects_invalid_session_id() {
    let state = NativeTerminalSurfaceHostState::default();
    let text_input = NativeTerminalInput::Text {
        text: "hello".to_string(),
    };

    for session_id in ["", "   "] {
        let error = encode_attached_native_input(&state, session_id, &text_input)
            .expect_err("invalid session ids must fail before writing");
        assert_eq!(error.code, ferryx_lib::ipc::IpcErrorCode::InternalError);
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "inputWritten": false }))
        );
    }
}

#[tokio::test]
async fn production_paste_boundary_rejects_detached_and_unattached_session() {
    let state = NativeTerminalSurfaceHostState::default();
    let session_id = "native-paste-session";
    let (_tx, attachment) = create_attachment(session_id);

    state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(session_id, attachment, None)
        .expect("attach daemon stream state");

    let pasted = encode_attached_native_paste(&state, session_id, "hello paste")
        .expect("attached paste encodes");
    assert_eq!(pasted, b"hello paste");

    state.detach_session(session_id);

    // Paste to detached session must fail and not recreate state
    assert!(matches!(
        encode_attached_native_paste(&state, session_id, "after detach"),
        Err(NativeTerminalError::SessionDetached(_))
    ));
    assert!(
        state.ensure_surface_attached(session_id).is_err(),
        "rejected paste must not re-attach the detached surface"
    );

    // Paste to unattached session must fail
    assert!(matches!(
        encode_attached_native_paste(&state, "unattached-session", "test"),
        Err(NativeTerminalError::SessionDetached(_))
    ));
}

#[tokio::test]
async fn production_mouse_boundary_rejects_detached_and_unattached_session() {
    let state = NativeTerminalSurfaceHostState::default();
    let session_id = "native-mouse-session";
    let (_tx, attachment) = create_attachment(session_id);

    state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(session_id, attachment, None)
        .expect("attach daemon stream state");

    let mouse_event = MouseEvent {
        action: MouseAction::Press,
        button: Some(MouseButton::Left),
        position: MousePosition { x: 10.0, y: 20.0 },
        modifiers: KeyModifiers::default(),
        size: None,
        timestamp_ns: None,
    };

    let encoded = encode_attached_native_mouse(&state, session_id, &mouse_event)
        .expect("attached mouse encodes");
    // Initial mode without mouse tracking returns empty bytes (untracked)
    assert!(encoded.is_empty());

    state.detach_session(session_id);

    // Mouse event to detached session must fail and not recreate state
    assert!(matches!(
        encode_attached_native_mouse(&state, session_id, &mouse_event),
        Err(NativeTerminalError::SessionDetached(_))
    ));
    assert!(
        state.ensure_surface_attached(session_id).is_err(),
        "rejected mouse must not re-attach the detached surface"
    );

    // Mouse to unattached session must fail
    assert!(matches!(
        encode_attached_native_mouse(&state, "unattached-session", &mouse_event),
        Err(NativeTerminalError::SessionDetached(_))
    ));
}

#[test]
fn paste_encoding_honors_bracketed_paste_mode_at_boundary() {
    let mut term = NativeTerminal::new(40, 6).expect("create terminal");

    // Plain paste when bracketed-paste is off
    let plain = term.encode_paste("echo foo").expect("encode plain paste");
    assert_eq!(plain, b"echo foo");

    // Enable bracketed paste mode (DEC mode 2004)
    term.feed_str("\x1b[?2004h")
        .expect("enable bracketed paste mode");
    let bracketed = term
        .encode_paste("echo foo")
        .expect("encode bracketed paste");
    assert_eq!(bracketed, b"\x1b[200~echo foo\x1b[201~");

    // Multiline paste normalizes CRLF and wraps in bracketed mode
    let multiline = term
        .encode_paste("first line\r\nsecond line\nthird line")
        .expect("encode multiline paste");
    assert_eq!(
        multiline,
        b"\x1b[200~first line\nsecond line\nthird line\x1b[201~"
    );
}

#[test]
fn search_boundary_returns_match_coordinates_and_handles_absent() {
    let mut term = NativeTerminal::new(40, 6).expect("create terminal");
    term.feed_str("hello search world\r\nsecond search line\r\n")
        .expect("feed text for search");

    let matches = term
        .search_grid("search", true)
        .expect("search grid for 'search'");
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0], (0, 6, 11));
    assert_eq!(matches[1], (1, 7, 12));

    let absent = term
        .search_grid("nonexistent", true)
        .expect("search for absent needle");
    assert!(absent.is_empty());
}

#[test]
fn scroll_boundary_maps_each_behavior_variant_to_engine() {
    let mut term = NativeTerminal::new(40, 6).expect("create terminal");
    let lines = (0..50)
        .map(|i| format!("row-{i:03}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    term.feed_str(&lines).expect("feed lines");

    // Top
    let top_variant = NativeTerminalScrollBehavior::Top;
    assert_eq!(top_variant.to_scroll_viewport(), ScrollViewport::Top);
    term.scroll_viewport(top_variant.to_scroll_viewport())
        .expect("scroll to top");
    assert!(term
        .render_snapshot()
        .expect("snapshot")
        .row_text(0)
        .starts_with("row-000"));

    // Bottom
    let bottom_variant = NativeTerminalScrollBehavior::Bottom;
    assert_eq!(bottom_variant.to_scroll_viewport(), ScrollViewport::Bottom);
    term.scroll_viewport(bottom_variant.to_scroll_viewport())
        .expect("scroll to bottom");
    assert!(term
        .render_snapshot()
        .expect("snapshot")
        .row_text(0)
        .starts_with("row-044"));

    // Delta
    let delta_variant = NativeTerminalScrollBehavior::Delta { rows: -10 };
    assert_eq!(
        delta_variant.to_scroll_viewport(),
        ScrollViewport::Delta(-10)
    );
    term.scroll_viewport(delta_variant.to_scroll_viewport())
        .expect("scroll delta");
    assert!(term
        .render_snapshot()
        .expect("snapshot after upward delta")
        .row_text(0)
        .starts_with("row-034"));

    // Row
    let row_variant = NativeTerminalScrollBehavior::Row { offset: 5 };
    assert_eq!(row_variant.to_scroll_viewport(), ScrollViewport::Row(5));
    term.scroll_viewport(row_variant.to_scroll_viewport())
        .expect("scroll row");
    assert!(term
        .render_snapshot()
        .expect("snapshot after row scroll")
        .row_text(0)
        .starts_with("row-005"));
}

#[tokio::test]
async fn attached_scrollbar_boundary_tracks_native_viewport_position() {
    let state = NativeTerminalSurfaceHostState::default();
    let session_id = "native-scrollbar-boundary";
    let (tx, attachment) = create_attachment(session_id);
    state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(session_id, attachment, None)
        .expect("attach native session");
    let mut updates = state
        .subscribe_session_update(session_id)
        .expect("subscribe to native output");

    let history = (0..100)
        .map(|row| format!("row-{row:03}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    tx.send(DaemonStreamMessage::Output {
        session_id: Cow::Borrowed(session_id),
        sequence: 1,
        data: bytes::Bytes::from(history.into_bytes()),
        metrics_read_unix_micros: None,
    })
    .await
    .expect("send scrollback output");
    tokio::time::timeout(std::time::Duration::from_secs(2), updates.changed())
        .await
        .expect("output update arrives")
        .expect("update sender stays open");

    let bottom = scrollbar_for_attached_native_terminal(&state, session_id)
        .expect("read scrollbar at live prompt");
    assert!(bottom.total > bottom.len, "fixture must create scrollback");
    assert_eq!(bottom.offset + bottom.len, bottom.total);

    scroll_attached_native_terminal(&state, session_id, ScrollViewport::Top)
        .expect("scroll to top");
    let top =
        scrollbar_for_attached_native_terminal(&state, session_id).expect("read scrollbar at top");
    assert_eq!(top.total, bottom.total);
    assert_eq!(top.len, bottom.len);
    assert_eq!(top.offset, 0);
}

#[test]
fn scroll_behavior_serde_wire_contract_matches_frontend_payloads() {
    // Given: valid frontend JSON payloads for scroll behavior
    let delta_json = r#"{"type":"delta","rows":3}"#;
    let delta_neg_json = r#"{"type":"delta","rows":-3}"#;
    let top_json = r#"{"type":"top"}"#;
    let bottom_json = r#"{"type":"bottom"}"#;
    let row_json = r#"{"type":"row","offset":5}"#;
    let prompt_json = r#"{"type":"prompt","delta":-1}"#;

    // When: deserializing from JSON wire representation
    let delta: NativeTerminalScrollBehavior =
        serde_json::from_str(delta_json).expect("deserialize delta");
    let delta_neg: NativeTerminalScrollBehavior =
        serde_json::from_str(delta_neg_json).expect("deserialize negative delta");
    let top: NativeTerminalScrollBehavior =
        serde_json::from_str(top_json).expect("deserialize top");
    let bottom: NativeTerminalScrollBehavior =
        serde_json::from_str(bottom_json).expect("deserialize bottom");
    let row: NativeTerminalScrollBehavior =
        serde_json::from_str(row_json).expect("deserialize row");
    let prompt: NativeTerminalScrollBehavior =
        serde_json::from_str(prompt_json).expect("deserialize prompt");

    // Then: correct variants and viewport mapping
    assert_eq!(delta, NativeTerminalScrollBehavior::Delta { rows: 3 });
    assert_eq!(delta.to_scroll_viewport(), ScrollViewport::Delta(3));

    assert_eq!(delta_neg, NativeTerminalScrollBehavior::Delta { rows: -3 });
    assert_eq!(delta_neg.to_scroll_viewport(), ScrollViewport::Delta(-3));

    assert_eq!(top, NativeTerminalScrollBehavior::Top);
    assert_eq!(top.to_scroll_viewport(), ScrollViewport::Top);

    assert_eq!(bottom, NativeTerminalScrollBehavior::Bottom);
    assert_eq!(bottom.to_scroll_viewport(), ScrollViewport::Bottom);

    assert_eq!(row, NativeTerminalScrollBehavior::Row { offset: 5 });
    assert_eq!(row.to_scroll_viewport(), ScrollViewport::Row(5));

    assert_eq!(prompt, NativeTerminalScrollBehavior::Prompt { delta: -1 });
    assert_eq!(prompt.to_scroll_viewport(), ScrollViewport::Prompt(-1));

    // Regressive externally-tagged format {"Delta":{"rows":3}} without "type" field must fail deserialization
    let regressive_delta_json = r#"{"Delta":{"rows":3}}"#;
    assert!(
        serde_json::from_str::<NativeTerminalScrollBehavior>(regressive_delta_json).is_err(),
        "Externally tagged JSON object without 'type' discriminator must fail deserialization"
    );
}

#[tokio::test]
async fn selection_and_search_boundaries_reject_detached_and_unattached_sessions() {
    let state = NativeTerminalSurfaceHostState::default();
    let session_id = "native-select-search-session";
    let (tx, attachment) = create_attachment(session_id);

    state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(session_id, attachment, None)
        .expect("attach daemon stream state");

    let mut updates = state
        .subscribe_session_update(session_id)
        .expect("subscribe session update");

    // Feed known bytes into the attached session via live DaemonStreamMessage::Output
    tx.send(DaemonStreamMessage::Output {
        session_id: Cow::Borrowed(session_id),
        sequence: 1,
        data: bytes::Bytes::from_static(b"alpha selection-needle-xyz omega\r\nsecond line\r\n"),
        metrics_read_unix_micros: None,
    })
    .await
    .expect("send output message to daemon stream");

    tokio::time::timeout(std::time::Duration::from_secs(2), updates.changed())
        .await
        .expect("output processed within bounded timeout")
        .expect("update sender remains connected");

    // Selection on attached session selects actual session content
    let select_all_receipt =
        select_attached_native_terminal(&state, session_id, &NativeTerminalSelectMode::All)
            .expect("attached select-all succeeds");
    let selected_text = select_all_receipt
        .text
        .expect("select all should produce selection text on non-empty terminal");
    assert!(
        selected_text.contains("selection-needle-xyz"),
        "selection must contain session's live terminal content"
    );

    let copy_text = copy_attached_native_selection(&state, session_id)
        .expect("attached copy selection succeeds");
    assert!(
        copy_text.contains("selection-needle-xyz"),
        "copied text must match active selection in session's terminal"
    );

    // Word selection at column 6 row 0
    let select_word_receipt = select_attached_native_terminal(
        &state,
        session_id,
        &NativeTerminalSelectMode::Word { col: 6, row: 0 },
    )
    .expect("word selection succeeds");
    assert_eq!(
        select_word_receipt.text.as_deref(),
        Some("selection-needle-xyz")
    );

    // Line selection at row 1
    let select_line_receipt = select_attached_native_terminal(
        &state,
        session_id,
        &NativeTerminalSelectMode::Line { row: 1 },
    )
    .expect("line selection succeeds");
    assert_eq!(
        select_line_receipt.text.as_deref().map(str::trim),
        Some("second line")
    );

    // Search on attached session finds match coordinates
    let search_receipt =
        search_attached_native_terminal(&state, session_id, "selection-needle-xyz", true, false)
            .expect("attached search succeeds");
    assert_eq!(search_receipt.total_matches, 1);
    assert_eq!(search_receipt.matches[0].row, 0);
    assert_eq!(search_receipt.matches[0].start_col, 6);
    assert_eq!(search_receipt.matches[0].end_col, 25);

    let absent_search =
        search_attached_native_terminal(&state, session_id, "nonexistent", true, false)
            .expect("absent search succeeds");
    assert_eq!(absent_search.total_matches, 0);
    assert!(absent_search.matches.is_empty());

    // The regex flag decides whether the same query is a pattern or literal text.
    for (regex, total_matches) in [(true, 1), (false, 0)] {
        let receipt =
            search_attached_native_terminal(&state, session_id, "needle-[xyz]+", true, regex)
                .expect("attached search succeeds");
        assert_eq!(receipt.total_matches, total_matches, "regex={regex}");
    }

    let scroll_res = scroll_attached_native_terminal(
        &state,
        session_id,
        NativeTerminalScrollBehavior::Top.to_scroll_viewport(),
    );
    assert!(scroll_res.is_ok());

    state.detach_session(session_id);

    // After detach, select / copy / search / scroll must be rejected
    assert!(matches!(
        select_attached_native_terminal(&state, session_id, &NativeTerminalSelectMode::All),
        Err(NativeTerminalError::SessionDetached(_))
    ));
    assert!(matches!(
        copy_attached_native_selection(&state, session_id),
        Err(NativeTerminalError::SessionDetached(_))
    ));
    assert!(matches!(
        search_attached_native_terminal(&state, session_id, "foo", true, false),
        Err(NativeTerminalError::SessionDetached(_))
    ));
    assert!(matches!(
        scroll_attached_native_terminal(
            &state,
            session_id,
            NativeTerminalScrollBehavior::Top.to_scroll_viewport()
        ),
        Err(NativeTerminalError::SessionDetached(_))
    ));
}

#[test]
fn native_terminal_commands_are_registered_in_tauri_generate_handler() {
    let lib_rs_source = include_str!("../src/lib.rs");
    let generate_handler_block = lib_rs_source
        .split("tauri::generate_handler![")
        .nth(1)
        .expect("must contain generate_handler! macro invocation")
        .split(']')
        .next()
        .expect("generate_handler! closing bracket");

    let required_commands = [
        "cmd_native_terminal_attach",
        "cmd_native_terminal_detach",
        "cmd_native_terminal_set_bounds",
        "cmd_native_terminal_set_focus",
        "cmd_native_terminal_send_input",
        "cmd_native_terminal_scroll",
        "cmd_native_terminal_scrollbar",
        "cmd_native_terminal_set_scrollbar_overlay",
        "cmd_native_terminal_set_attention_frame",
        "cmd_native_terminal_select",
        "cmd_native_terminal_copy_selection",
        "cmd_native_terminal_paste",
        "cmd_native_terminal_clipboard_content",
        "cmd_native_terminal_mouse",
        "cmd_native_terminal_search",
        "cmd_native_terminal_line_at",
    ];

    for cmd in required_commands {
        assert!(
            generate_handler_block.contains(cmd),
            "Command '{cmd}' must be present in tauri::generate_handler![...] in src-tauri/src/lib.rs"
        );
    }
}

#[tokio::test]
async fn option_as_alt_disabled_strips_the_alt_modifier_from_encoded_keys() {
    let state = NativeTerminalSurfaceHostState::default();
    let session_id = "native-option-as-alt";
    let (_tx, attachment) = create_attachment(session_id);
    state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(session_id, attachment, None)
        .expect("attach native daemon stream state");

    let alt_b: NativeTerminalInput = serde_json::from_str(
        r#"{
        "keyEvent": {
            "key": "b",
            "action": "Press",
            "modifiers": {
                "shift": false,
                "ctrl": false,
                "alt": true,
                "superKey": false,
                "capsLock": false,
                "numLock": false
            },
            "utf8": null
        }
    }"#,
    )
    .expect("deserialize alt key event");

    ferryx_lib::terminal::set_terminal_preference_overrides(
        ferryx_lib::terminal::TerminalPreferenceOverrides {
            macos_option_as_alt: Some(true),
            ..Default::default()
        },
    );
    let with_alt =
        encode_attached_native_input(&state, session_id, &alt_b).expect("encode with alt enabled");

    ferryx_lib::terminal::set_terminal_preference_overrides(
        ferryx_lib::terminal::TerminalPreferenceOverrides {
            macos_option_as_alt: Some(false),
            ..Default::default()
        },
    );
    let without_alt =
        encode_attached_native_input(&state, session_id, &alt_b).expect("encode with alt disabled");

    ferryx_lib::terminal::set_terminal_preference_overrides(Default::default());

    if cfg!(target_os = "macos") {
        assert_eq!(
            with_alt, b"\x1bb",
            "option-as-alt enabled must emit the ESC-prefixed Meta sequence"
        );
        assert_eq!(
            without_alt, b"b",
            "option-as-alt disabled must not inject an ESC prefix"
        );
    } else {
        assert_eq!(with_alt, without_alt);
    }
}

#[tokio::test]
async fn production_input_boundary_encodes_ctrl_v_image_paste_shortcut_to_pty_byte_0x16() {
    let state = NativeTerminalSurfaceHostState::default();
    let session_id = "native-c2-ctrl-v";
    let (_tx, attachment) = create_attachment(session_id);
    state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(session_id, attachment, None)
        .expect("attach native daemon stream state");

    // Exact IPC payload produced by NativeTerminalPane on DOM image paste
    let ctrl_v_press: NativeTerminalInput = serde_json::from_str(
        r#"{
        "keyEvent": {
            "key": "v",
            "action": "Press",
            "modifiers": {
                "shift": false,
                "ctrl": true,
                "alt": false,
                "superKey": false,
                "capsLock": false,
                "numLock": false
            },
            "utf8": null
        }
    }"#,
    )
    .expect("deserialize ctrl+v key event");

    let encoded_press = encode_attached_native_input(&state, session_id, &ctrl_v_press)
        .expect("encode attached ctrl+v input");

    // 0x16 is ASCII SYN (decimal 22 / Ctrl+V) expected by terminal CLI applications like Claude Code
    assert_eq!(
        encoded_press,
        vec![0x16],
        "Ctrl+V press must encode to exactly one 0x16 byte ready for PTY delivery"
    );

    let ctrl_v_release: NativeTerminalInput = serde_json::from_str(
        r#"{
        "keyEvent": {
            "key": "v",
            "action": "Release",
            "modifiers": {
                "shift": false,
                "ctrl": true,
                "alt": false,
                "superKey": false,
                "capsLock": false,
                "numLock": false
            },
            "utf8": null
        }
    }"#,
    )
    .expect("deserialize ctrl+v release event");

    let encoded_release = encode_attached_native_input(&state, session_id, &ctrl_v_release)
        .expect("encode attached ctrl+v release");

    assert!(
        encoded_release.is_empty(),
        "key release must not emit duplicate bytes to the PTY"
    );
}

#[tokio::test]
async fn test_double_click_selection_via_surface_host_boundary() {
    use ferryx_lib::ipc::native_terminal::{
        copy_attached_native_selection, select_attached_native_terminal_with_mouse,
    };
    use ferryx_lib::native_terminal::{
        MouseAction, MouseButton, MouseEvent, MousePosition, MouseRendererSize,
    };

    let state = NativeTerminalSurfaceHostState::default();
    let session_id = "test-double-click-session";
    let (_tx, attachment) = create_attachment(session_id);

    state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(session_id, attachment, None)
        .expect("attach native daemon stream state");

    // Feed text into session terminal
    state
        .with_session_terminal(session_id, |term| term.feed(b"hello world ferryx\r\n"))
        .expect("feed text");

    let size = MouseRendererSize {
        screen_width: 800,
        screen_height: 480,
        cell_width: 10,
        cell_height: 20,
        padding_top: 0,
        padding_bottom: 0,
        padding_right: 0,
        padding_left: 0,
    };

    let event = |action, time_ns| MouseEvent {
        action,
        button: (action == MouseAction::Press).then_some(MouseButton::Left),
        position: MousePosition { x: 75.0, y: 10.0 }, // Col 7 = 'o' in "world"
        modifiers: Default::default(),
        size: Some(size),
        timestamp_ns: Some(time_ns),
    };

    // Click 1
    select_attached_native_terminal_with_mouse(
        &state,
        session_id,
        &event(MouseAction::Press, 1_000_000_000),
    )
    .expect("press 1");
    select_attached_native_terminal_with_mouse(
        &state,
        session_id,
        &event(MouseAction::Release, 1_050_000_000),
    )
    .expect("release 1");

    let sel1 = copy_attached_native_selection(&state, session_id).expect("copy sel 1");
    println!("AFTER CLICK 1: {:?}", sel1);

    // Click 2
    select_attached_native_terminal_with_mouse(
        &state,
        session_id,
        &event(MouseAction::Press, 1_200_000_000),
    )
    .expect("press 2");
    select_attached_native_terminal_with_mouse(
        &state,
        session_id,
        &event(MouseAction::Release, 1_250_000_000),
    )
    .expect("release 2");

    let sel2 = copy_attached_native_selection(&state, session_id).expect("copy sel 2");
    println!("AFTER CLICK 2: {:?}", sel2);
    assert_eq!(sel2, "world".to_string());
}

#[tokio::test]
async fn test_double_click_on_url_selects_whole_url_via_surface_host_boundary() {
    use ferryx_lib::ipc::native_terminal::{
        copy_attached_native_selection, select_attached_native_terminal_with_mouse,
    };
    use ferryx_lib::native_terminal::{
        MouseAction, MouseButton, MouseEvent, MousePosition, MouseRendererSize,
    };

    let state = NativeTerminalSurfaceHostState::default();
    let session_id = "test-double-click-url-session";
    let (_tx, attachment) = create_attachment(session_id);

    state
        .attach_daemon_attachment::<tauri::AppHandle<tauri::Wry>>(session_id, attachment, None)
        .expect("attach native daemon stream state");

    state
        .with_session_terminal(session_id, |term| {
            term.feed(b"open https://ferryx.dev/docs?tab=a#b now\r\n")
        })
        .expect("feed text");

    let size = MouseRendererSize {
        screen_width: 800,
        screen_height: 480,
        cell_width: 10,
        cell_height: 20,
        padding_top: 0,
        padding_bottom: 0,
        padding_right: 0,
        padding_left: 0,
    };

    // x = 165.0 is col 16, inside the URL host ("open " occupies cols 0..4).
    let event = |action, time_ns| MouseEvent {
        action,
        button: (action == MouseAction::Press).then_some(MouseButton::Left),
        position: MousePosition { x: 165.0, y: 10.0 },
        modifiers: Default::default(),
        size: Some(size),
        timestamp_ns: Some(time_ns),
    };

    select_attached_native_terminal_with_mouse(
        &state,
        session_id,
        &event(MouseAction::Press, 1_000_000_000),
    )
    .expect("press 1");
    select_attached_native_terminal_with_mouse(
        &state,
        session_id,
        &event(MouseAction::Release, 1_050_000_000),
    )
    .expect("release 1");
    select_attached_native_terminal_with_mouse(
        &state,
        session_id,
        &event(MouseAction::Press, 1_200_000_000),
    )
    .expect("press 2");
    select_attached_native_terminal_with_mouse(
        &state,
        session_id,
        &event(MouseAction::Release, 1_250_000_000),
    )
    .expect("release 2");

    assert_eq!(
        copy_attached_native_selection(&state, session_id).expect("copy url selection"),
        "https://ferryx.dev/docs?tab=a#b".to_string(),
    );
}

#[test]
fn command_wheel_preserves_noncentral_cell_and_ctrl() {
    use ferryx_lib::ipc::native_terminal::{native_scroll_outcome, NativeTerminalWheelContext};
    use ferryx_lib::native_terminal::composition::{CellMetrics, LogicalBounds};
    use ferryx_lib::native_terminal::TerminalWheelOutcome;
    let mut term = NativeTerminal::new(80, 24).expect("terminal");
    term.feed(b"\x1b[?1000h\x1b[?1006h").expect("tracking");
    let bounds = LogicalBounds {
        x: 100.0,
        y: 50.0,
        width: 800.0,
        height: 480.0,
        scale_factor: 1.5,
    };
    let cells = CellMetrics {
        width_px: 15,
        height_px: 30,
    };
    let wheel: NativeTerminalWheelContext = serde_json::from_value(serde_json::json!({
        "position": {"x": 25.0, "y": 70.0},
        "modifiers": {"shift": false, "ctrl": true, "alt": false, "superKey": false, "capsLock": false, "numLock": false}
    })).expect("actual wire context");
    let outcome = native_scroll_outcome(
        &term,
        Some(&bounds),
        Some(&cells),
        &NativeTerminalScrollBehavior::Delta { rows: -1 },
        Some(&wheel),
    )
    .expect("command policy");
    assert_eq!(
        outcome,
        TerminalWheelOutcome::WritePty(b"\x1b[<80;3;4M".to_vec())
    );
}

#[test]
fn command_shift_wheel_moves_only_primary_viewport() {
    use ferryx_lib::ipc::native_terminal::{native_scroll_outcome, NativeTerminalWheelContext};
    use ferryx_lib::native_terminal::TerminalWheelOutcome;
    let mut term = NativeTerminal::new(80, 24).expect("terminal");
    let mut sibling = NativeTerminal::new(80, 24).expect("sibling");
    let history = (0..200)
        .map(|row| format!("row-{row:03}\r\n"))
        .collect::<String>();
    term.feed(history.as_bytes()).expect("history");
    sibling.feed(history.as_bytes()).expect("sibling history");
    term.feed(b"\x1b[?1000h\x1b[?1006h").expect("tracking");
    let before = term.scrollbar().expect("before").offset;
    let sibling_before = sibling.scrollbar().expect("sibling before").offset;
    let wheel = NativeTerminalWheelContext {
        position: MousePosition { x: 25.0, y: 70.0 },
        modifiers: KeyModifiers {
            shift: true,
            ..Default::default()
        },
    };
    let outcome = native_scroll_outcome(
        &term,
        None,
        None,
        &NativeTerminalScrollBehavior::Delta { rows: -3 },
        Some(&wheel),
    )
    .expect("command policy");
    // This variant is the command's zero-PTY-write branch.
    assert_eq!(
        outcome,
        TerminalWheelOutcome::ScrollViewport(ScrollViewport::Delta(-3))
    );
    if let TerminalWheelOutcome::ScrollViewport(scroll) = outcome {
        term.scroll_viewport(scroll)
            .expect("command viewport dispatch");
    }
    assert_eq!(term.scrollbar().expect("after").offset, before - 3);
    assert_eq!(
        sibling.scrollbar().expect("sibling after").offset,
        sibling_before
    );
}

#[test]
fn command_wheel_rows_never_wrap_i16() {
    use ferryx_lib::ipc::native_terminal::native_scroll_outcome;
    use ferryx_lib::native_terminal::TerminalWheelOutcome;
    let term = NativeTerminal::new(80, 24).expect("terminal");
    for rows in [65536, -65536] {
        let outcome = native_scroll_outcome(
            &term,
            None,
            None,
            &NativeTerminalScrollBehavior::Delta { rows },
            None,
        )
        .expect("command policy");
        let expected = rows.clamp(i16::MIN as isize, i16::MAX as isize);
        assert_eq!(
            outcome,
            TerminalWheelOutcome::ScrollViewport(ScrollViewport::Delta(expected))
        );
    }
    assert_eq!(
        native_scroll_outcome(
            &term,
            None,
            None,
            &NativeTerminalScrollBehavior::Delta { rows: 0 },
            None
        )
        .expect("zero"),
        TerminalWheelOutcome::None
    );
}

/// A tracking pane must keep its PTY mouse reports (TUI hit-testing) while a plain left
/// drag still paints a native selection, because shift is an undiscoverable escape hatch.
/// Returns `(select, report)`.
fn expected_mouse_routes(action: MouseAction, button: Option<MouseButton>) -> (bool, bool) {
    match (action, button) {
        (MouseAction::Press | MouseAction::Release, None | Some(MouseButton::Left)) => (true, true),
        (MouseAction::Press | MouseAction::Release, Some(_)) => (false, true),
        // A held-button drag extends the selection; bare motion is hover and must not.
        (MouseAction::Motion, Some(MouseButton::Left)) => (true, true),
        (MouseAction::Motion, _) => (false, true),
    }
}

#[test]
fn command_mouse_tracking_reports_buttons_and_selects_on_plain_left_drag() {
    use ferryx_lib::ipc::native_terminal::native_mouse_routes;
    use ferryx_lib::native_terminal::MouseRendererSize;
    for (action, button, expected) in [
        (MouseAction::Press, Some(MouseButton::Left), "\x1b[<0;3;4M"),
        (
            MouseAction::Press,
            Some(MouseButton::Middle),
            "\x1b[<1;3;4M",
        ),
        (MouseAction::Press, Some(MouseButton::Right), "\x1b[<2;3;4M"),
        (
            MouseAction::Motion,
            Some(MouseButton::Left),
            "\x1b[<32;3;4M",
        ),
        (MouseAction::Motion, None, "\x1b[<35;3;4M"),
        (
            MouseAction::Release,
            Some(MouseButton::Right),
            "\x1b[<2;3;4m",
        ),
    ] {
        let mut term = NativeTerminal::new(80, 24).expect("terminal");
        term.feed(b"\x1b[?1003h\x1b[?1006h")
            .expect("all motion tracking");
        let event = MouseEvent {
            action,
            button,
            position: MousePosition { x: 25.0, y: 70.0 },
            modifiers: Default::default(),
            timestamp_ns: None,
            size: Some(MouseRendererSize {
                screen_width: 800,
                screen_height: 480,
                cell_width: 10,
                cell_height: 20,
                padding_top: 0,
                padding_bottom: 0,
                padding_left: 0,
                padding_right: 0,
            }),
        };
        let tracking = term.mouse_tracking_enabled().expect("mode");
        let (select, report) = native_mouse_routes(tracking, &event);
        assert_eq!(
            (select, report),
            expected_mouse_routes(action, button),
            "{action:?} {button:?}"
        );
        // Tracking panes still receive the bytes for the same event that selects.
        let bytes = if report {
            term.encode_mouse(&event).expect("actual Ghostty encoder")
        } else {
            Vec::new()
        };
        assert_eq!(bytes, expected.as_bytes(), "{action:?} {button:?}");
        // Shift is the escape hatch: selection only, no PTY write.
        let shifted = MouseEvent {
            modifiers: KeyModifiers {
                shift: true,
                ..Default::default()
            },
            ..event
        };
        assert_eq!(native_mouse_routes(true, &shifted), (true, false));
        // An untracked term owns the pointer: every button event is a selection.
        let untracked = NativeTerminal::new(80, 24).expect("terminal");
        assert!(!untracked.mouse_tracking_enabled().expect("mode"));
        assert_eq!(native_mouse_routes(false, &event), (true, false));
    }
}

/// End-to-end shape of the bug this guards: a TUI that enables mouse tracking (Claude Code
/// sends 1000/1002/1003/1006) made every plain left drag a PTY report, so the pane never
/// selected anything. The same drag must now both paint the selection and still be reported.
#[test]
fn command_plain_left_drag_selects_text_while_tracking_tui_still_sees_the_drag() {
    use ferryx_lib::ipc::native_terminal::native_mouse_routes;
    use ferryx_lib::native_terminal::MouseRendererSize;

    let size = MouseRendererSize {
        screen_width: 800,
        screen_height: 480,
        cell_width: 10,
        cell_height: 20,
        padding_top: 0,
        padding_bottom: 0,
        padding_left: 0,
        padding_right: 0,
    };
    let mut term = NativeTerminal::new(80, 24).expect("terminal");
    term.feed(b"hello selectable world\r\n")
        .expect("row 0 text");
    term.feed(b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h")
        .expect("mouse tracking on, exactly as Claude Code enables it");
    assert!(term.mouse_tracking_enabled().expect("mode"));

    // Press on column 0, drag past the end of the text, release there.
    let mut reported = Vec::new();
    for (action, button, x, expected) in [
        (
            MouseAction::Press,
            Some(MouseButton::Left),
            5.0,
            "\x1b[<0;1;1M",
        ),
        (
            MouseAction::Motion,
            Some(MouseButton::Left),
            225.0,
            "\x1b[<32;23;1M",
        ),
        (
            MouseAction::Release,
            Some(MouseButton::Left),
            225.0,
            "\x1b[<0;23;1m",
        ),
    ] {
        let event = MouseEvent {
            action,
            button,
            position: MousePosition { x, y: 10.0 },
            modifiers: KeyModifiers::default(),
            timestamp_ns: None,
            size: Some(size),
        };
        let (select, report) = native_mouse_routes(true, &event);
        assert!(select, "{action:?} must drive the native selection");
        assert!(report, "{action:?} must still reach the tracking TUI");
        let bytes = term.encode_mouse(&event).expect("encoder");
        assert_eq!(bytes, expected.as_bytes(), "{action:?}");
        reported.extend(bytes);
        term.handle_mouse_gesture(&event)
            .expect("selection gesture");
    }

    let selected = term
        .selection_text()
        .expect("query drag selection")
        .expect("a plain left drag must leave a native selection");
    assert_eq!(
        selected.trim_end(),
        "hello selectable world",
        "selection must cover the dragged range"
    );
    assert_eq!(
        reported,
        b"\x1b[<0;1;1M\x1b[<32;23;1M\x1b[<0;23;1m".to_vec(),
        "the TUI must see press, drag and release for the same gesture"
    );

    // Button-event tracking (1002) is what most TUIs enable. The encoder drops a release
    // that names no button, so the frontend must send the released button or the program
    // never sees the gesture end and keeps its own click state stuck.
    let mut button_mode = NativeTerminal::new(80, 24).expect("terminal");
    button_mode
        .feed(b"\x1b[?1002h\x1b[?1006h")
        .expect("button-event tracking");
    assert!(button_mode.mouse_tracking_enabled().expect("mode"));
    let release = MouseEvent {
        action: MouseAction::Release,
        button: Some(MouseButton::Left),
        position: MousePosition { x: 25.0, y: 10.0 },
        modifiers: KeyModifiers::default(),
        timestamp_ns: None,
        size: Some(size),
    };
    assert_eq!(
        button_mode.encode_mouse(&release).expect("encoder"),
        b"\x1b[<0;3;1m",
        "a named left release must reach the program"
    );
    let unnamed = MouseEvent {
        button: None,
        ..release
    };
    assert!(
        button_mode
            .encode_mouse(&unnamed)
            .expect("encoder")
            .is_empty(),
        "a release with no button is not reported under 1002"
    );
}
