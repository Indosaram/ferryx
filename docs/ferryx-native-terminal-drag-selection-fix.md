# Ferryx Native Terminal Drag-Selection Resolution

## 1. Issue Summary
In Ferryx native terminal (libghostty-vt + WGPU native surface), dragging with the mouse to select text was either failing or not rendering the active selection highlight in the viewport.

## 2. Root Cause Analysis
1. **Selection Screen vs Viewport Row Offset**:
   - `selection_range` in `src-tauri/src/native_terminal/selection.rs` converted Ghostty grid points using `GHOSTTY_POINT_TAG_SCREEN`.
   - `GHOSTTY_POINT_TAG_SCREEN` coordinates are absolute row indices spanning the full history buffer (including scrollback).
   - The renderer (`instances.rs`) expects 0-indexed viewport row coordinates `[0, visible_rows)`.
   - Without adjusting for the current scrollbar offset (`start_screen.y - offset`), any history or scrollback offset shifted selection coordinates out of the visible row range, causing `selection_range` checks to drop or misplace highlights.
2. **Mouse Tracking Bypass for Left-Click Selection**:
   - When interactive CLI agents (like TUI/omo) enable terminal mouse tracking, mouse motions are forwarded as PTY escape sequences rather than OS text selection.
   - `cmd_native_terminal_mouse` needed strict routing (`is_plain_left_selection`) to guarantee native selection gestures take priority when the user performs standard left-click drag selections without modifier keys.
3. **Execution Environment & Dev Runner**:
   - The user's running environment was previously executing the installed release `.app` bundle from `/Applications/Ferryx.app` which lacked the latest source fixes.
   - Per explicit workflow constraints, launching via `bun tauri dev` compiled and mounted the debug binary with the corrected selection and scrollback offset logic.

## 3. Key Fixes Applied
- `src-tauri/src/native_terminal/selection.rs`:
  - Queried `super::scroll::query_scrollbar(handle)` to obtain `offset` and `len`.
  - Normalized `start_screen.y` and `end_screen.y` by clamping and subtracting `offset` to produce correct 0-based viewport row bounds `(start_col, start_row, end_col, end_row)`.
  - Screen rows outside the visible viewport range are clamped to `(0, 0)` or `(cols - 1, len - 1)`.
- `src-tauri/src/ipc/native_terminal.rs`:
  - Verified `is_plain_left_selection` logic ensuring left-mouse button drag actions directly invoke `select_attached_native_terminal_with_mouse`.
- `ui/src/components/NativeTerminalPane.tsx`:
  - Verified window pointer event lifecycle: `onPointerDown` initiates `pointerDragRef`, throttles `Motion` events to the backend on `pointermove`, and releases cleanly on `pointerup`.

## 4. Verification
- Cargo contract test: `cargo test --manifest-path src-tauri/Cargo.toml --test native_terminal_renderer_contract test_pointer_drag_selection_renders_visible_selection_artifact_png` (passed with visible gold selection background RGBA validation).
- Frontend Vitest suite: `bun run --cwd ui test src/components/NativeTerminalPane.test.tsx` (all pointer press, drag selection, and mouse tracking tests passed).
- User manual E2E check in live `bun tauri dev` environment confirmed text drag selection is fully functional.

## 5. Follow-up Regression: Tracking TUIs Lost Drag Selection (Claude Code)

### Symptom
Inside Claude Code (and any program that enables terminal mouse tracking) a plain left drag
produced no text selection at all, so there was nothing to copy.

### Cause
Commit `a0d76b20b` ("fix(windows): resolve PRs #2/#3") replaced the `is_plain_left_selection`
policy with `native_mouse_routes`, which made the routing mutually exclusive: with tracking on,
the PTY got every unshifted event and the selection gesture got nothing. Claude Code enables
`1000/1002/1003/1006` in its alternate screen, so `mouse_tracking_enabled` was always true and
every drag was swallowed as a mouse report. Shift (the only override) was undiscoverable.

### Policy (current)
`native_mouse_routes(tracking, event) -> (select, report)`:

| State | Press / Release | Motion (held left) | Motion (no button) |
|-------|-----------------|--------------------|--------------------|
| tracking off | select | select | select |
| tracking on + Shift | select | select | select |
| tracking on | select + report | select + report | report only |

Nothing is written to the PTY when tracking is off or Shift is held. Hover motion is report-only
so moving the pointer across a tracking pane never starts or extends a selection.

Frontend contract that makes the backend distinction possible (`NativeTerminalPane.tsx`):

- Drag motion is sent as `"Motion", "Left"` so the backend can separate a held-button drag
  from hover motion.
- On `pointerup` the coalesced motion is flushed before the release, so a short drag still
  reaches the backend as press -> motion -> release instead of a degenerate same-cell click.
- Release is sent as `"Release", "Left"`; SGR encodes a null button as code 3, and a release
  naming no button is dropped entirely under button-event tracking (`1002`), which would leave
  the program's own click state stuck.

### Verification
- `cargo test --manifest-path src-tauri/Cargo.toml --test native_terminal_input_boundary_contract`:
  `command_mouse_tracking_reports_buttons_and_selects_on_plain_left_drag` covers every
  action/button pair, and `command_plain_left_drag_selects_text_while_tracking_tui_still_sees_the_drag`
  feeds Claude Code's exact tracking modes, asserts the selected text, and asserts the TUI receives
  press/drag/release.
- `bun run --cwd ui test src/components/NativeTerminalPane` covers the frontend drag contract,
  including the flush-before-release case.
