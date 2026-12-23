/**
 * Off-screen Chromium tabs (Linux, native Wayland session).
 *
 * The engine paints the page into shared memory and the host shows it on a Wayland subsurface
 * over the pane. That surface takes no input, so the pane's own element sees pointer, wheel,
 * key and input-method events and forwards them here to the engine. Coordinates are CSS pixels
 * from the pane's top left, which is what the page lays out in.
 */
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { NativeMenuEntry } from "./nativeMenu";

export const BROWSER_OSR_CURSOR_EVENT = "browser_osr_cursor";
export const BROWSER_OSR_CARET_EVENT = "browser_osr_caret";
export const BROWSER_OSR_CONTEXT_MENU_EVENT = "browser_osr_context_menu";

/** CEF event flags (`cef_event_flags_t`), as the host passes them on. */
export const OSR_MODIFIERS = {
  capsLock: 1 << 0,
  shift: 1 << 1,
  control: 1 << 2,
  alt: 1 << 3,
  leftButton: 1 << 4,
  middleButton: 1 << 5,
  rightButton: 1 << 6,
  command: 1 << 7,
  numLock: 1 << 8,
  keyPad: 1 << 9,
  repeat: 1 << 13,
} as const;

export type OsrMouseButton = "none" | "left" | "middle" | "right";

export type OffscreenInput =
  | { kind: "mouse"; action: "move" | "down" | "up" | "leave"; x: number; y: number; button: OsrMouseButton; clicks: number; modifiers: number }
  | { kind: "wheel"; x: number; y: number; deltaX: number; deltaY: number; modifiers: number }
  | { kind: "key"; action: "down" | "up" | "char"; keyCode: number; nativeCode: number; character: number; modifiers: number }
  | { kind: "ime"; action: "set"; text: string; start: number; end: number }
  | { kind: "ime"; action: "commit"; text: string }
  | { kind: "ime"; action: "finish" | "cancel" }
  | { kind: "focus"; focused: boolean }
  | { kind: "contextMenuSelect"; requestId: number; commandId: number | null };

let offscreenSession: Promise<boolean> | null = null;

/** Whether this session's Chromium tabs paint off screen; asked once per app run. */
export function isOffscreenSession(): Promise<boolean> {
  offscreenSession ??= invoke<boolean>("cmd_browser_engine_offscreen").catch(() => false);
  return offscreenSession;
}

/** Test hook: forget the cached answer. */
export function resetOffscreenSessionForTests(): void {
  offscreenSession = null;
}

export function sendOffscreenInput(browserId: string, input: OffscreenInput): Promise<void> {
  return invoke<void>("cmd_browser_osr_input", { browserId, input });
}

export function onOffscreenCursor(listener: (payload: { browserId: string; cursor: string }) => void): Promise<UnlistenFn> {
  return listen<{ browserId: string; cursor: string }>(BROWSER_OSR_CURSOR_EVENT, (event) => listener(event.payload));
}

export type OffscreenCaret = { browserId: string; x: number; y: number; width: number; height: number };

export function onOffscreenCaret(listener: (payload: OffscreenCaret) => void): Promise<UnlistenFn> {
  return listen<OffscreenCaret>(BROWSER_OSR_CARET_EVENT, (event) => listener(event.payload));
}

export type OffscreenContextMenuPayload = {
  browserId: string;
  requestId: number;
  x: number;
  y: number;
  items: NativeMenuEntry[];
};

export function onOffscreenContextMenu(
  listener: (payload: OffscreenContextMenuPayload) => void,
): Promise<UnlistenFn> {
  return listen<OffscreenContextMenuPayload>(BROWSER_OSR_CONTEXT_MENU_EVENT, (event) => listener(event.payload));
}

type ModifierSource = Pick<KeyboardEvent, "shiftKey" | "ctrlKey" | "altKey" | "metaKey"> & {
  buttons?: number;
  getModifierState?: (key: string) => boolean;
};

/** CEF modifier flags for a DOM keyboard, mouse or wheel event. */
export function domModifiers(event: ModifierSource): number {
  let flags = 0;
  if (event.shiftKey) flags |= OSR_MODIFIERS.shift;
  if (event.ctrlKey) flags |= OSR_MODIFIERS.control;
  if (event.altKey) flags |= OSR_MODIFIERS.alt;
  if (event.metaKey) flags |= OSR_MODIFIERS.command;
  if (event.getModifierState?.("CapsLock")) flags |= OSR_MODIFIERS.capsLock;
  if (event.getModifierState?.("NumLock")) flags |= OSR_MODIFIERS.numLock;
  const buttons = event.buttons ?? 0;
  if (buttons & 1) flags |= OSR_MODIFIERS.leftButton;
  if (buttons & 2) flags |= OSR_MODIFIERS.rightButton;
  if (buttons & 4) flags |= OSR_MODIFIERS.middleButton;
  return flags;
}

/** The engine button of a DOM `MouseEvent.button`; back/forward buttons have no page meaning. */
export function mouseButton(button: number): OsrMouseButton | null {
  switch (button) {
    case 0:
      return "left";
    case 1:
      return "middle";
    case 2:
      return "right";
    default:
      return null;
  }
}

/** Pixels per wheel line, as Chromium scrolls one notch. */
const LINE_PIXELS = 40;

/**
 * A DOM wheel event as engine scroll pixels: CEF's sign is the Windows one (positive scrolls
 * up/left), the opposite of the DOM's, and line/page deltas become pixels.
 */
export function wheelDelta(event: Pick<WheelEvent, "deltaX" | "deltaY" | "deltaMode">, pageHeight: number): { deltaX: number; deltaY: number } {
  const unit = event.deltaMode === 1 ? LINE_PIXELS : event.deltaMode === 2 ? Math.max(pageHeight, 1) : 1;
  return { deltaX: -Math.round(event.deltaX * unit), deltaY: -Math.round(event.deltaY * unit) };
}

/**
 * XKB keycodes (Linux evdev code + 8) of the DOM `KeyboardEvent.code` values, so the page sees
 * the physical key (`event.code`) as it would in Chrome.
 */
const XKB_KEYCODES: Record<string, number> = {
  Escape: 9, Digit1: 10, Digit2: 11, Digit3: 12, Digit4: 13, Digit5: 14, Digit6: 15, Digit7: 16, Digit8: 17, Digit9: 18,
  Digit0: 19, Minus: 20, Equal: 21, Backspace: 22, Tab: 23, KeyQ: 24, KeyW: 25, KeyE: 26, KeyR: 27, KeyT: 28, KeyY: 29,
  KeyU: 30, KeyI: 31, KeyO: 32, KeyP: 33, BracketLeft: 34, BracketRight: 35, Enter: 36, ControlLeft: 37, KeyA: 38,
  KeyS: 39, KeyD: 40, KeyF: 41, KeyG: 42, KeyH: 43, KeyJ: 44, KeyK: 45, KeyL: 46, Semicolon: 47, Quote: 48,
  Backquote: 49, ShiftLeft: 50, Backslash: 51, KeyZ: 52, KeyX: 53, KeyC: 54, KeyV: 55, KeyB: 56, KeyN: 57, KeyM: 58,
  Comma: 59, Period: 60, Slash: 61, ShiftRight: 62, NumpadMultiply: 63, AltLeft: 64, Space: 65, CapsLock: 66, F1: 67,
  F2: 68, F3: 69, F4: 70, F5: 71, F6: 72, F7: 73, F8: 74, F9: 75, F10: 76, NumLock: 77, ScrollLock: 78, Numpad7: 79,
  Numpad8: 80, Numpad9: 81, NumpadSubtract: 82, Numpad4: 83, Numpad5: 84, Numpad6: 85, NumpadAdd: 86, Numpad1: 87,
  Numpad2: 88, Numpad3: 89, Numpad0: 90, NumpadDecimal: 91, IntlBackslash: 94, F11: 95, F12: 96, NumpadEnter: 104,
  ControlRight: 105, NumpadDivide: 106, PrintScreen: 107, AltRight: 108, Home: 110, ArrowUp: 111, PageUp: 112,
  ArrowLeft: 113, ArrowRight: 114, End: 115, ArrowDown: 116, PageDown: 117, Insert: 118, Delete: 119, MetaLeft: 133,
  MetaRight: 134, ContextMenu: 135,
};

export function nativeKeyCode(code: string): number {
  return XKB_KEYCODES[code] ?? 0;
}

type KeySource = ModifierSource & Pick<KeyboardEvent, "key" | "code" | "keyCode" | "repeat" | "isComposing" | "location">;

/** Whether a keydown belongs to the input method (composition), which reports text itself. */
export function isImeKey(event: Pick<KeyboardEvent, "isComposing" | "keyCode" | "key">): boolean {
  return event.isComposing || event.keyCode === 229 || event.key === "Process";
}

/**
 * The engine key events for a DOM key event: the key itself, and on keydown the character it
 * types (a printable key without Ctrl/Meta, and Enter as a carriage return, which forms
 * submit on).
 */
export function keyInputs(event: KeySource, action: "down" | "up"): OffscreenInput[] {
  let modifiers = domModifiers(event);
  if (event.repeat) modifiers |= OSR_MODIFIERS.repeat;
  if (event.location === 3) modifiers |= OSR_MODIFIERS.keyPad;
  const base = { keyCode: event.keyCode, nativeCode: nativeKeyCode(event.code), modifiers };
  const inputs: OffscreenInput[] = [{ kind: "key", action, character: 0, ...base }];
  if (action !== "down") return inputs;
  const character = typedCharacter(event);
  if (character !== null) inputs.push({ kind: "key", action: "char", character, ...base });
  return inputs;
}

function typedCharacter(event: Pick<KeyboardEvent, "key" | "ctrlKey" | "metaKey">): number | null {
  if (event.key === "Enter") return 13;
  if (event.ctrlKey || event.metaKey) return null;
  // One UTF-16 unit: anything else (emoji, IME text) arrives as an input-method commit.
  if (event.key.length !== 1) return null;
  return event.key.charCodeAt(0);
}
