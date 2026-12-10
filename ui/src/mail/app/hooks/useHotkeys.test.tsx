import { useEffect, useRef, type ReactElement } from "react";
import { render } from "@testing-library/react";
import { describe, it, expect, vi } from "vitest";
import { formatHotkeyLabel, mailHotkeyCheatsheet, useHotkeys } from "./useHotkeys";

function TestComponent({ onHotkey, keyBinding, shift }: { onHotkey: () => void; keyBinding: string; shift?: boolean }) {
  useHotkeys([{ key: keyBinding, shift, handler: () => onHotkey() }]);
  useEffect(() => {}, []);
  return <input aria-label="field" />;
}

describe("useHotkeys", () => {
  it("fires when key is pressed outside typing targets", () => {
    const onHotkey = vi.fn();
    render(<TestComponent onHotkey={onHotkey} keyBinding="k" />);

    document.dispatchEvent(new KeyboardEvent("keydown", { key: "k" }));

    expect(onHotkey).toHaveBeenCalledOnce();
  });

  it("fires for printable shifted characters like ?", () => {
    const onHotkey = vi.fn();
    render(<TestComponent onHotkey={onHotkey} keyBinding="?" />);

    document.dispatchEvent(new KeyboardEvent("keydown", { key: "/", code: "Slash", shiftKey: true, bubbles: true }));

    expect(onHotkey).toHaveBeenCalledOnce();
  });
});

function ScopedComponent({ onHotkey, enabled = true, handled = true }: { onHotkey: () => void; enabled?: boolean; handled?: boolean }) {
  const ref = useRef<HTMLDivElement>(null);
  useHotkeys([{ key: "e", handler: () => { onHotkey(); return handled; } }, { key: "Escape", handler: () => { onHotkey(); return handled; } }], { scopeRef: ref, enabled });
  return <div ref={ref}><button type="button">inside</button></div>;
}

function renderInPane(ui: ReactElement) {
  const pane = document.createElement("div");
  pane.className = "mail-root";
  pane.tabIndex = -1;
  const outside = document.createElement("button");
  document.body.append(pane, outside);
  const result = render(ui, { container: pane });
  return { ...result, pane, outside, cleanup: () => { result.unmount(); pane.remove(); outside.remove(); } };
}

describe("useHotkeys pane scope", () => {
  it("fires only when the key comes from inside its mail pane", () => {
    const onHotkey = vi.fn();
    const { getByText, outside, cleanup } = renderInPane(<ScopedComponent onHotkey={onHotkey} />);

    outside.dispatchEvent(new KeyboardEvent("keydown", { key: "e", bubbles: true }));
    expect(onHotkey).not.toHaveBeenCalled();

    getByText("inside").dispatchEvent(new KeyboardEvent("keydown", { key: "e", bubbles: true }));
    expect(onHotkey).toHaveBeenCalledOnce();
    cleanup();
  });

  it("does nothing while the pane is hidden", () => {
    const onHotkey = vi.fn();
    const { getByText, cleanup } = renderInPane(<ScopedComponent onHotkey={onHotkey} enabled={false} />);
    getByText("inside").dispatchEvent(new KeyboardEvent("keydown", { key: "e", bubbles: true }));
    expect(onHotkey).not.toHaveBeenCalled();
    cleanup();
  });

  it("two panes never both fire", () => {
    const first = vi.fn();
    const second = vi.fn();
    const a = renderInPane(<ScopedComponent onHotkey={first} />);
    const b = renderInPane(<ScopedComponent onHotkey={second} />);
    a.getByText("inside").dispatchEvent(new KeyboardEvent("keydown", { key: "e", bubbles: true }));
    expect(first).toHaveBeenCalledOnce();
    expect(second).not.toHaveBeenCalled();
    a.cleanup();
    b.cleanup();
  });

  it("leaves Escape alone when the handler did not use it", () => {
    const onHotkey = vi.fn();
    const { getByText, cleanup } = renderInPane(<ScopedComponent onHotkey={onHotkey} handled={false} />);
    const event = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    getByText("inside").dispatchEvent(event);
    expect(onHotkey).toHaveBeenCalledOnce();
    expect(event.defaultPrevented).toBe(false);
    cleanup();
  });

  it("ignores a key the app shortcut registry already handled", () => {
    const onHotkey = vi.fn();
    const { getByText, cleanup } = renderInPane(<ScopedComponent onHotkey={onHotkey} />);
    const claim = (event: KeyboardEvent) => event.preventDefault();
    window.addEventListener("keydown", claim, true);
    getByText("inside").dispatchEvent(new KeyboardEvent("keydown", { key: "e", bubbles: true, cancelable: true }));
    window.removeEventListener("keydown", claim, true);
    expect(onHotkey).not.toHaveBeenCalled();
    cleanup();
  });
});

describe("formatHotkeyLabel", () => {
  it("uses the platform's modifier notation", () => {
    expect(formatHotkeyLabel({ key: "k", mod: true, shift: true }, true)).toBe("⌘⇧K");
    expect(formatHotkeyLabel({ key: "k", mod: true, shift: true }, false)).toBe("Ctrl+Shift+K");
    expect(formatHotkeyLabel({ key: "?" }, false)).toBe("?");
  });
});

describe("mailHotkeyCheatsheet", () => {
  it("lists the live bindings, customized ones included, plus compose send", () => {
    const rows = mailHotkeyCheatsheet([
      { key: "c", descriptionKey: "compose", handler: () => {} },
      { key: "x", ctrl: true, descriptionKey: "custom", handler: () => {} },
      { key: "c", descriptionKey: "duplicate", handler: () => {} },
      { key: "Escape", handler: () => {} },
    ], (key) => key, false);
    expect(rows).toEqual([
      { keys: "c", description: "compose" },
      { keys: "Ctrl+X", description: "custom" },
      { keys: "Ctrl+Enter", description: "app.sendEmail" },
    ]);
    expect(mailHotkeyCheatsheet([], (key) => key, true)).toEqual([{ keys: "⌘Enter", description: "app.sendEmail" }]);
  });
});
