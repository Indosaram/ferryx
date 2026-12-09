import { describe, expect, it } from "vitest";

import { OSR_MODIFIERS, domModifiers, isImeKey, keyInputs, mouseButton, nativeKeyCode, wheelDelta } from "./browserOffscreen";

const keyEvent = (overrides: Partial<KeyboardEvent>) =>
  ({
    key: "a",
    code: "KeyA",
    keyCode: 65,
    repeat: false,
    isComposing: false,
    location: 0,
    shiftKey: false,
    ctrlKey: false,
    altKey: false,
    metaKey: false,
    ...overrides,
  }) as KeyboardEvent;

describe("off-screen Chromium input", () => {
  it("maps DOM modifiers and held buttons to CEF flags", () => {
    expect(domModifiers({ shiftKey: true, ctrlKey: true, altKey: false, metaKey: true, buttons: 1 | 4 })).toBe(
      OSR_MODIFIERS.shift | OSR_MODIFIERS.control | OSR_MODIFIERS.command | OSR_MODIFIERS.leftButton | OSR_MODIFIERS.middleButton,
    );
    expect(
      domModifiers({ shiftKey: false, ctrlKey: false, altKey: true, metaKey: false, getModifierState: (key) => key === "CapsLock" }),
    ).toBe(OSR_MODIFIERS.alt | OSR_MODIFIERS.capsLock);
  });

  it("forwards only page buttons", () => {
    expect([0, 1, 2].map(mouseButton)).toEqual(["left", "middle", "right"]);
    expect(mouseButton(3)).toBeNull();
    expect(mouseButton(4)).toBeNull();
  });

  it("turns wheel deltas into CEF's sign and pixels", () => {
    expect(wheelDelta({ deltaX: 0, deltaY: 120, deltaMode: 0 }, 600)).toEqual({ deltaX: -0, deltaY: -120 });
    expect(wheelDelta({ deltaX: 2, deltaY: -3, deltaMode: 1 }, 600)).toEqual({ deltaX: -80, deltaY: 120 });
    expect(wheelDelta({ deltaX: 0, deltaY: 1, deltaMode: 2 }, 600)).toEqual({ deltaX: -0, deltaY: -600 });
  });

  it("sends a printable keydown as the key and the character it types", () => {
    expect(keyInputs(keyEvent({ key: "A", shiftKey: true }), "down")).toEqual([
      { kind: "key", action: "down", keyCode: 65, nativeCode: 38, character: 0, modifiers: OSR_MODIFIERS.shift },
      { kind: "key", action: "char", keyCode: 65, nativeCode: 38, character: 65, modifiers: OSR_MODIFIERS.shift },
    ]);
    // Release: the key only.
    expect(keyInputs(keyEvent({}), "up")).toHaveLength(1);
  });

  it("types Enter as a carriage return but no character for shortcuts or named keys", () => {
    expect(keyInputs(keyEvent({ key: "Enter", code: "Enter", keyCode: 13 }), "down").map((input) => input.kind === "key" && input.character)).toEqual([0, 13]);
    expect(keyInputs(keyEvent({ key: "a", ctrlKey: true }), "down")).toHaveLength(1);
    expect(keyInputs(keyEvent({ key: "ArrowLeft", code: "ArrowLeft", keyCode: 37 }), "down")).toEqual([
      { kind: "key", action: "down", keyCode: 37, nativeCode: 113, character: 0, modifiers: 0 },
    ]);
  });

  it("marks repeats and keypad keys", () => {
    const [down] = keyInputs(keyEvent({ key: "1", code: "Numpad1", keyCode: 97, repeat: true, location: 3 }), "down");
    expect(down).toMatchObject({ nativeCode: 87, modifiers: OSR_MODIFIERS.repeat | OSR_MODIFIERS.keyPad });
  });

  it("leaves composition keys to the input method", () => {
    expect(isImeKey(keyEvent({ isComposing: true }))).toBe(true);
    expect(isImeKey(keyEvent({ keyCode: 229, key: "Process" }))).toBe(true);
    expect(isImeKey(keyEvent({}))).toBe(false);
  });

  it("knows the physical key of common codes", () => {
    expect(nativeKeyCode("Escape")).toBe(9);
    expect(nativeKeyCode("Space")).toBe(65);
    expect(nativeKeyCode("Unidentified")).toBe(0);
  });
});
