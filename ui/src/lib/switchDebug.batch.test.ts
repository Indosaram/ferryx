import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import type { SwitchDebugEntry } from "./switchDebug";

// A release-persisted event, so the logger traces it even though the test runner disables
// general switch-debug tracing.
const EVENT = "worktree.select";
const DROP_WARNING = "[ferryx:switch] log sink dropped: queue full";

type BatchArgs = { entries: SwitchDebugEntry[] };

function batchCalls(): SwitchDebugEntry[][] {
  return invoke.mock.calls.map(([command, args]) => {
    expect(command).toBe("cmd_switch_debug_log_batch");
    return (args as BatchArgs).entries;
  });
}

async function loadSwitchDebug() {
  vi.resetModules();
  (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
  return import("./switchDebug");
}

describe("switchDebug batched sink", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    invoke.mockReset();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
  });

  it("sends 100 entries in at most 4 invokes and keeps their order", async () => {
    invoke.mockResolvedValue(undefined);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { switchDebug } = await loadSwitchDebug();

    const sent: number[] = [];
    for (let index = 0; index < 100; index += 1) {
      const entry = switchDebug(EVENT, { index });
      expect(entry).not.toBeNull();
      sent.push(entry!.sequence);
      // Let each completed flush settle, as a real webview does between bursts.
      await vi.advanceTimersByTimeAsync(0);
    }
    await vi.advanceTimersByTimeAsync(250);

    const batches = batchCalls();
    expect(batches.length).toBeGreaterThan(0);
    expect(batches.length).toBeLessThanOrEqual(4);
    expect(batches.flat().map((entry) => entry.sequence)).toEqual(sent);
    expect(batches.flat().map((entry) => entry.details.index)).toEqual(
      Array.from({ length: 100 }, (_, index) => index),
    );
    expect(warn).not.toHaveBeenCalledWith(DROP_WARNING);
  });

  it("drops entries past 64 buffered or in flight with the queue-full warning", async () => {
    let release: () => void = () => {};
    invoke.mockImplementation(
      () => new Promise<void>((resolve) => { release = resolve; }),
    );
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { switchDebug } = await loadSwitchDebug();

    for (let index = 0; index < 70; index += 1) switchDebug(EVENT, { index });
    await vi.advanceTimersByTimeAsync(0);

    const dropWarnings = warn.mock.calls.filter(([message]) => message === DROP_WARNING);
    expect(dropWarnings).toHaveLength(6);
    // The first batch is stuck in flight; the second waits behind it on the chain.
    expect(batchCalls().map((entries) => entries.length)).toEqual([32]);

    release();
    await vi.advanceTimersByTimeAsync(0);
    release();
    await vi.advanceTimersByTimeAsync(0);
    expect(batchCalls().flat().map((entry) => entry.details.index)).toEqual(
      Array.from({ length: 64 }, (_, index) => index),
    );

    // Once the backlog drains, new entries are accepted again.
    switchDebug(EVENT, { index: 70 });
    await vi.advanceTimersByTimeAsync(250);
    expect(batchCalls()).toHaveLength(3);
    expect(warn.mock.calls.filter(([message]) => message === DROP_WARNING)).toHaveLength(6);
  });

  it("flushes a partial batch on pagehide and when the page becomes hidden", async () => {
    invoke.mockResolvedValue(undefined);
    const { switchDebug } = await loadSwitchDebug();

    switchDebug(EVENT, { index: 0 });
    switchDebug(EVENT, { index: 1 });
    window.dispatchEvent(new Event("pagehide"));
    await vi.advanceTimersByTimeAsync(0);
    expect(batchCalls().map((entries) => entries.length)).toEqual([2]);

    switchDebug(EVENT, { index: 2 });
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    document.dispatchEvent(new Event("visibilitychange"));
    visibility.mockRestore();
    await vi.advanceTimersByTimeAsync(0);
    expect(batchCalls().map((entries) => entries.length)).toEqual([2, 1]);

    // Nothing is left for the 250 ms timer to send.
    await vi.advanceTimersByTimeAsync(250);
    expect(batchCalls()).toHaveLength(2);
  });
});
