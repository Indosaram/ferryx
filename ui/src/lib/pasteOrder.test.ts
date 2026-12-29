import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { PASTE_READ_MAX_WAIT_MS, PasteOrder } from "./pasteOrder";

describe("PasteOrder", () => {
  let log: string[];
  let order: PasteOrder;
  const send = (what: string) => () => { log.push(what); };

  beforeEach(() => {
    vi.useFakeTimers();
    log = [];
    order = new PasteOrder(send("missing"), send("late"));
  });
  afterEach(() => { vi.useRealTimers(); });

  it("keeps the order of the key presses when the second paste is read first", () => {
    const first = order.reserve();
    order.defer(send("a"));
    const second = order.reserve();
    order.defer(send("Enter"));
    second.settle(send("two"));
    expect(log).toEqual([]);
    first.settle(send("one"));
    expect(log).toEqual(["one", "a", "two", "Enter"]);
    expect(order.isPending).toBe(false);
  });

  it("reports a missing paste only when input waits behind it", () => {
    order.reserve().settle(null);
    expect(log).toEqual([]);
    const paste = order.reserve();
    order.defer(send("Enter"));
    paste.settle(null);
    expect(log).toEqual(["missing", "Enter"]);
  });

  it("drops input that needs a missing paste, and sends it again afterwards", () => {
    const paste = order.reserve();
    order.defer(send("Enter"));
    order.defer(send("Ctrl+D"), true);
    paste.settle(null);
    const next = order.reserve();
    order.defer(send("Ctrl+D"), true);
    next.settle(send("text"));
    expect(log).toEqual(["missing", "Enter", "text", "Ctrl+D"]);
  });

  it("stops waiting at the bound and drops text that is read later", () => {
    const paste = order.reserve();
    order.defer(send("Enter"));
    vi.advanceTimersByTime(PASTE_READ_MAX_WAIT_MS - 1);
    expect(log).toEqual([]);
    vi.advanceTimersByTime(1);
    paste.settle(send("text"));
    expect(log).toEqual(["late", "missing", "Enter"]);
  });

  it("still delivers an image whose upload outlasts the bound", () => {
    const paste = order.reserve();
    paste.keepWhenLate();
    vi.advanceTimersByTime(PASTE_READ_MAX_WAIT_MS);
    expect(order.isPending).toBe(false);
    paste.settle(send("image"));
    expect(log).toEqual(["image"]);
  });

  it("delivers a lone paste after the pane is left, and none of a batch", () => {
    const lone = order.reserve();
    expect(order.leave()).toBe(false);
    lone.settle(send("lone"));
    const paste = order.reserve();
    order.defer(send("Enter"));
    expect(order.leave()).toBe(true);
    paste.settle(send("text"));
    vi.advanceTimersByTime(PASTE_READ_MAX_WAIT_MS);
    expect(log).toEqual(["lone"]);
  });
});
