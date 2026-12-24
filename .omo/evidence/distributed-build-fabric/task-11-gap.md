# Task 11: what stayed in src-tauri/src/native_terminal and why

Moved to crates/ferryx-native-terminal (13415 lines): renderer/, composition, input, scroll,
wheel, focus_gesture, surface_error, surface_snapshot, snapshot_slot, child_surface. The frame data
types SessionRenderInput and NativeTerminalSurfaceReceipt moved into snapshot_slot.

Stayed (20065 lines): surface_host, surface_adapter, surface_shell, platform/, mod.rs.
surface_host drives the daemon client, IPC commands and the window registry; surface_adapter and
platform/ are Tauri- and OS-window-typed; surface_shell is the window seam and names
platform::PlatformCompositorTarget.

The Arc<crate::daemon::DaemonClient> alias edge was NOT replaced. The name is
`ferryx_daemon_client::daemon::client::DaemonClient<ServerLifecycle>` (src-tauri/src/daemon/client.rs:600):
it binds the backend's ServerLifecycle. Its users are surface_host.rs:5005,5023,5265,5285,7250,7312.
No moved file needs it. Making the host generic over the lifecycle would not let surface_host leave
while the ipc, tauri and window_registry edges below remain.

Of the other crate::daemon lines, the protocol types (VtQueryOwnership, PaneAttachTuple,
AgentState*, ...), DaemonAttachment and DaemonStreamMessage are re-exports of the daemon crates:
they are paths to rewrite when the host moves, not backend edges.

Line numbers are the first four hits per file.

## crate::daemon::DaemonClient (6 lines)
- src-tauri/src/native_terminal/surface_host.rs:5005,5023,5265,5285 (+2)

## crate::daemon (other; protocol types already live in crates) (116 lines)
- src-tauri/src/native_terminal/surface_host.rs:30,191,198,201 (+112)

## crate::ipc::qa_barrier (71 lines)
- src-tauri/src/native_terminal/surface_host.rs:1210,1220,1274,1319 (+64)
- src-tauri/src/native_terminal/platform/windows.rs:320,411,482

## crate::ipc::debug (11 lines)
- src-tauri/src/native_terminal/surface_host.rs:1102,1132,1133,1326 (+7)

## crate::ipc::native_terminal (25 lines)
- src-tauri/src/native_terminal/surface_host.rs:2616,2711,3393,9762 (+21)

## crate::ipc (other) (3 lines)
- src-tauri/src/native_terminal/surface_host.rs:8124
- src-tauri/src/native_terminal/platform/macos.rs:694,695

## crate::window_registry (9 lines)
- src-tauri/src/native_terminal/surface_host.rs:10434,10519,10755,10801 (+2)
- src-tauri/src/native_terminal/surface_adapter.rs:8
- src-tauri/src/native_terminal/platform/windows_focus.rs:265,307

## crate::terminal (8 lines)
- src-tauri/src/native_terminal/surface_host.rs:4138,4407,9247,10210 (+4)

## crate::agent_detect (6 lines)
- src-tauri/src/native_terminal/surface_host.rs:230,746,4538,6321 (+2)

## tauri (116 lines)
- src-tauri/src/native_terminal/surface_host.rs:3715,3732,3771,3872 (+93)
- src-tauri/src/native_terminal/surface_adapter.rs:6,16,35,42 (+5)
- src-tauri/src/native_terminal/platform/macos.rs:33,693
- src-tauri/src/native_terminal/platform/windows.rs:25,235
- src-tauri/src/native_terminal/platform/windows_focus.rs:17,305,306
- src-tauri/src/native_terminal/platform/linux.rs:29
- src-tauri/src/native_terminal/platform/fallback.rs:7
- src-tauri/src/native_terminal/platform/mod.rs:22

## mock window (tauri::test) in tests (39 lines)
- src-tauri/src/native_terminal/surface_host.rs:3715,3732,3771,3872 (+35)

## platform module (4 lines)
- src-tauri/src/native_terminal/surface_host.rs:16
- src-tauri/src/native_terminal/surface_adapter.rs:11
- src-tauri/src/native_terminal/surface_shell.rs:10
- src-tauri/src/native_terminal/platform/linux.rs:38
