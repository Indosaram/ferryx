import { afterEach, describe, expect, it, vi } from "vitest";

import { hasSelectionAtPoint, installContextMenuGuard } from "./contextMenuGuard";

const cleanups: Array<() => void> = [];

function dispatchContextMenu(
  target: Node,
  init: Partial<MouseEventInit> = {},
): MouseEvent {
  const event = new MouseEvent("contextmenu", { bubbles: true, cancelable: true, ...init });
  target.dispatchEvent(event);
  return event;
}

afterEach(() => {
  for (const cleanup of cleanups.splice(0)) cleanup();
  vi.restoreAllMocks();
  window.getSelection()?.removeAllRanges?.();
  document.body.replaceChildren();
});

describe("installContextMenuGuard", () => {
  it("prevents the native context menu on non-editable desktop content", () => {
    cleanups.push(installContextMenuGuard(true));

    expect(dispatchContextMenu(document.body).defaultPrevented).toBe(true);
  });

  it.each([
    ["input", "input"],
    ["textarea", "textarea"],
  ])("allows the native context menu on a text %s", (_name, tagName) => {
    cleanups.push(installContextMenuGuard(true));
    const element = document.createElement(tagName);
    document.body.append(element);

    expect(dispatchContextMenu(element).defaultPrevented).toBe(false);
  });

  it("blocks non-text inputs and internal hidden focus sinks", () => {
    cleanups.push(installContextMenuGuard(true));
    const checkbox = document.createElement("input");
    checkbox.type = "checkbox";
    const range = document.createElement("input");
    range.type = "range";
    const sink = document.createElement("textarea");
    sink.setAttribute("data-testid", "native-terminal-focus-sink");
    document.body.append(checkbox, range, sink);

    expect(dispatchContextMenu(checkbox).defaultPrevented).toBe(true);
    expect(dispatchContextMenu(range).defaultPrevented).toBe(true);
    expect(dispatchContextMenu(sink).defaultPrevented).toBe(true);
  });

  it("allows the native context menu on contenteditable content including Text node targets", () => {
    cleanups.push(installContextMenuGuard(true));
    const contentEditable = document.createElement("div");
    contentEditable.setAttribute("contenteditable", "true");
    const text = document.createTextNode("hello");
    contentEditable.append(text);
    document.body.append(contentEditable);

    expect(dispatchContextMenu(contentEditable).defaultPrevented).toBe(false);
    expect(dispatchContextMenu(text).defaultPrevented).toBe(false);
  });

  it("allows explicit data-context-menu=allow opt-out regions", () => {
    cleanups.push(installContextMenuGuard(true));
    const region = document.createElement("div");
    region.setAttribute("data-context-menu", "allow");
    const child = document.createElement("span");
    region.append(child);
    document.body.append(region);

    expect(dispatchContextMenu(child).defaultPrevented).toBe(false);
  });

  it("blocks drag-region context menus so WebView default browser menus never leak", () => {
    cleanups.push(installContextMenuGuard(true));
    const bar = document.createElement("div");
    bar.setAttribute("data-tauri-drag-region", "");
    const button = document.createElement("button");
    bar.append(button);
    document.body.append(bar);

    expect(dispatchContextMenu(bar).defaultPrevented).toBe(true);
    expect(dispatchContextMenu(button).defaultPrevented).toBe(true);
  });

  it("allows context menu when pointer is over selected read-only text and respects container scoping", () => {
    cleanups.push(installContextMenuGuard(true));
    const paragraph = document.createElement("p");
    paragraph.textContent = "selectable copyable text";
    const other = document.createElement("div");
    document.body.append(paragraph, other);

    const range = document.createRange();
    range.selectNodeContents(paragraph);
    Object.assign(range, {
      getClientRects: () =>
        [{ left: 10, top: 10, right: 120, bottom: 30, width: 110, height: 20 } as DOMRect] as unknown as DOMRectList,
      intersectsNode: (node: Node) => node === paragraph || paragraph.contains(node),
    });
    vi.spyOn(window, "getSelection").mockReturnValue({
      isCollapsed: false,
      rangeCount: 1,
      toString: () => "selectable",
      getRangeAt: () => range,
    } as unknown as Selection);

    expect(dispatchContextMenu(paragraph, { clientX: 50, clientY: 20 }).defaultPrevented).toBe(false);
    expect(dispatchContextMenu(paragraph, { clientX: 300, clientY: 200 }).defaultPrevented).toBe(true);
    expect(hasSelectionAtPoint(paragraph, 50, 20, paragraph)).toBe(true);
    expect(hasSelectionAtPoint(other, 50, 20, other)).toBe(false);
  });

  it("does not suppress the native context menu in remote mode", () => {
    cleanups.push(installContextMenuGuard(false));

    expect(dispatchContextMenu(document.body).defaultPrevented).toBe(false);
  });

  it("removes the desktop listener during cleanup", () => {
    const cleanup = installContextMenuGuard(true);
    cleanup();

    expect(dispatchContextMenu(document.body).defaultPrevented).toBe(false);
  });
});
