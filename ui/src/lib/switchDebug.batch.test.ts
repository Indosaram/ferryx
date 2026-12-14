import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import type { SwitchDebugEntry } from "./switchDebug";

// A release-persisted event, so the logger traces it even though the test runner disables
// general switch-debug tracing.
const EVENT = "worktree.select";
const DROP_WARNING = "[ferryx:switch] log sink dropped: queue full";
const FLUSH_DELAY_MS = 1000;
const WINDOW_MS = 30_000;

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

  it("sends 100 entries in one invoke and keeps their order", async () => {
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
    await vi.advanceTimersByTimeAsync(FLUSH_DELAY_MS);

    const batches = batchCalls();
    expect(batches).toHaveLength(1);
    expect(batches.flat().map((entry) => entry.sequence)).toEqual(sent);
    expect(batches.flat().map((entry) => entry.details.index)).toEqual(
      Array.from({ length: 100 }, (_, index) => index),
    );
    expect(warn).not.toHaveBeenCalledWith(DROP_WARNING);
  });

  it("drops entries past 1024 buffered or in flight with the queue-full warning", async () => {
    let release: () => void = () => {};
    invoke.mockImplementation(
      () => new Promise<void>((resolve) => { release = resolve; }),
    );
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { switchDebug } = await loadSwitchDebug();

    for (let index = 0; index < 1030; index += 1) switchDebug(EVENT, { index });
    await vi.advanceTimersByTimeAsync(0);

    const dropWarnings = warn.mock.calls.filter(([message]) => message === DROP_WARNING);
    expect(dropWarnings).toHaveLength(6);
    // The first full batch is stuck in flight; the other three wait behind it on the chain.
    expect(batchCalls().map((entries) => entries.length)).toEqual([256]);

    for (let batch = 0; batch < 4; batch += 1) {
      release();
      await vi.advanceTimersByTimeAsync(0);
    }
    expect(batchCalls().map((entries) => entries.length)).toEqual([256, 256, 256, 256]);
    expect(batchCalls().flat().map((entry) => entry.details.index)).toEqual(
      Array.from({ length: 1024 }, (_, index) => index),
    );

    // Once the backlog drains, new entries are accepted again.
    switchDebug(EVENT, { index: 1030 });
    await vi.advanceTimersByTimeAsync(FLUSH_DELAY_MS);
    expect(batchCalls()).toHaveLength(5);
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

    // Nothing is left for the flush timer to send.
    await vi.advanceTimersByTimeAsync(FLUSH_DELAY_MS);
    expect(batchCalls()).toHaveLength(2);
  });

  it("delivers a 300-entry startup burst in two invokes without dropping any", async () => {
    invoke.mockResolvedValue(undefined);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { switchDebug } = await loadSwitchDebug();

    for (let index = 0; index < 300; index += 1) switchDebug(EVENT, { index });
    await vi.advanceTimersByTimeAsync(0);
    // A full batch goes out at once; the remainder waits for the timer.
    expect(batchCalls().map((entries) => entries.length)).toEqual([256]);

    await vi.advanceTimersByTimeAsync(FLUSH_DELAY_MS);
    expect(batchCalls().map((entries) => entries.length)).toEqual([256, 44]);
    expect(batchCalls().flat().map((entry) => entry.details.index)).toEqual(
      Array.from({ length: 300 }, (_, index) => index),
    );
    expect(warn).not.toHaveBeenCalledWith(DROP_WARNING);
  });

  // todo 14 on the Air: the dev GUI traced about 8.2 entries/s (2981 sequence numbers in 363 s)
  // in clusters that the old 250 ms window turned into 45-67 invokes per 30 s. The acceptance is
  // at most 30 `cmd_switch_debug_log*` invokes per 30 s window.
  it.each([
    { cadence: "clusters of 5 every 610 ms (observed on the Air)", stepMs: 610, perStep: 5 },
    { cadence: "one entry every 600 ms", stepMs: 600, perStep: 1 },
    { cadence: "one entry every 100 ms", stepMs: 100, perStep: 1 },
  ])("keeps steady traffic at <= 30 invokes per 30 s: $cadence", async ({ stepMs, perStep }) => {
    invoke.mockResolvedValue(undefined);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { switchDebug } = await loadSwitchDebug();

    let next = 0;
    for (let elapsed = 0; elapsed < WINDOW_MS; elapsed += stepMs) {
      for (let entry = 0; entry < perStep; entry += 1) {
        switchDebug(EVENT, { index: next });
        next += 1;
      }
      await vi.advanceTimersByTimeAsync(Math.min(stepMs, WINDOW_MS - elapsed));
    }

    expect(batchCalls().length).toBeGreaterThan(0);
    expect(batchCalls().length).toBeLessThanOrEqual(30);

    // Lossless: once the last window closes, every entry has arrived once, in order.
    await vi.advanceTimersByTimeAsync(FLUSH_DELAY_MS);
    expect(batchCalls().flat().map((entry) => entry.details.index)).toEqual(
      Array.from({ length: next }, (_, index) => index),
    );
    expect(warn).not.toHaveBeenCalledWith(DROP_WARNING);
  });
});
