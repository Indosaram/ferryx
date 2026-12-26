// @vitest-environment node
import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type Handler = (event: { payload: unknown }) => void;
const mocks = vi.hoisted(() => ({
  invoke: vi.fn(), isTauri: vi.fn(() => true), listen: vi.fn(),
  handlers: new Map<string, Handler>(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...args: unknown[]) => mocks.invoke(...args), isTauri: () => mocks.isTauri() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: (...args: unknown[]) => mocks.listen(...args) }));
vi.mock("./tauri", () => ({ bootTrace: vi.fn().mockResolvedValue(undefined) }));

const entry = (hostId = "a", generation = "1", platform = "macos", updatedAtMs = 1) =>
  ({ hostId, generation, platform, updatedAtMs });
let resetStore: (() => void) | undefined;
async function load() {
  resetStore?.();
  vi.resetModules();
  const store = await import("./pairedHostPlatform");
  resetStore = store.resetPairedHostPlatformsForTests;
  return store;
}
function fire(payload: unknown) {
  const handler = mocks.handlers.get("paired_host_platform_changed");
  if (!handler) throw new Error("listener not registered");
  handler({ payload });
}
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}
beforeEach(() => {
  mocks.handlers.clear();
  mocks.invoke.mockReset();
  mocks.isTauri.mockReturnValue(true);
  mocks.listen.mockReset().mockImplementation(async (name: string, handler: Handler) => {
    mocks.handlers.set(name, handler);
    return () => mocks.handlers.delete(name);
  });
});
afterEach(() => { resetStore?.(); vi.restoreAllMocks(); });

describe("pairedHostPlatform store", () => {
  it("normalizes the initial list, subscribes once, and keeps unchanged snapshots stable", async () => {
    mocks.invoke.mockResolvedValue({ supported: true, entries: [entry("a", "1", " Darwin ")] });
    const m = await load();
    await Promise.all([m.bootstrapPairedHostPlatforms(), m.bootstrapPairedHostPlatforms()]);
    const snapshot = m.getPairedHostPlatforms();
    expect(snapshot).toEqual({ supported: true, entries: { a: entry() } });
    expect(m.getPairedHostPlatforms()).toBe(snapshot);
    expect(m.getPairedHostPlatform("missing")).toEqual({ supported: true, entry: null });
    const listener = vi.fn();
    const unsubscribe = m.subscribePairedHostPlatforms(listener);
    fire(entry("a", "1", "MAC"));
    expect(m.getPairedHostPlatforms()).toBe(snapshot);
    expect(listener).not.toHaveBeenCalled();
    fire(entry("a", "1", "win32", 2));
    expect(m.getPairedHostPlatform("a").entry?.platform).toBe("windows");
    expect(listener).toHaveBeenCalledTimes(1);
    unsubscribe();
    fire(entry("b", "1", "freebsd"));
    expect(m.getPairedHostPlatform("b").entry?.platform).toBe("unknown");
    expect(listener).toHaveBeenCalledTimes(1);
    await m.bootstrapPairedHostPlatforms();
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(m.PAIRED_HOST_PLATFORM_LIST_COMMAND);
    expect(mocks.listen).toHaveBeenCalledTimes(1);
    expect(mocks.listen.mock.calls[0][0]).toBe(m.PAIRED_HOST_PLATFORM_EVENT);
  });

  it("updates hooks and aggregate subscribers without unstable read loops", async () => {
    mocks.invoke.mockResolvedValue({ supported: true, entries: [entry()] });
    const m = await load();
    const { useSyncExternalStore } = await import("react");
    await m.bootstrapPairedHostPlatforms();
    const { result, rerender } = renderHook(() => ({
      view: m.usePairedHostPlatform("a"),
      snapshot: useSyncExternalStore(m.subscribePairedHostPlatforms, m.getPairedHostPlatforms),
    }));
    const first = result.current;
    rerender();
    expect(result.current.view).toBe(first.view);
    expect(result.current.snapshot).toBe(first.snapshot);
    act(() => fire(entry("a", "2", "linux")));
    expect(result.current.view.entry?.platform).toBe("linux");
    expect(result.current.snapshot.entries.a.generation).toBe("2");
  });

  it.each([false, "UNKNOWN_COMMAND", "UNSUPPORTED", "Command paired_host_platform_list not found"] as const)(
    "degrades terminally for %s even if listener registration failed", async (failure) => {
      mocks.listen.mockRejectedValue({ code: "IO" });
      if (failure === false) mocks.invoke.mockResolvedValue({ supported: false, entries: [entry()] });
      else mocks.invoke.mockRejectedValue(failure.includes(" ") ? failure : { code: failure });
      const m = await load();
      await expect(m.bootstrapPairedHostPlatforms()).resolves.toBeUndefined();
      await m.bootstrapPairedHostPlatforms();
      expect(m.getPairedHostPlatforms()).toEqual({ supported: false, entries: {} });
      expect(mocks.invoke).toHaveBeenCalledTimes(1);
      expect(mocks.listen).toHaveBeenCalledTimes(1);
    },
  );

  it("accepts a live event after an unsupported list without another request", async () => {
    mocks.invoke.mockResolvedValue({ supported: false });
    const m = await load();
    await m.bootstrapPairedHostPlatforms();
    fire(entry());
    expect(m.getPairedHostPlatform("a")).toEqual({ supported: true, entry: entry() });
    await m.bootstrapPairedHostPlatforms();
    expect(mocks.invoke).toHaveBeenCalledTimes(1);
  });

  it.each(["unsupported", "failed", "older"])("preserves a live event against a %s list", async outcome => {
    const response = deferred<unknown>();
    const called = deferred<void>();
    mocks.invoke.mockImplementation(() => { called.resolve(); return response.promise; });
    const m = await load();
    const boot = m.bootstrapPairedHostPlatforms();
    await called.promise;
    fire(entry("a", "10", "windows"));
    if (outcome === "failed") response.reject({ code: "IO" });
    else response.resolve({ supported: outcome !== "unsupported", entries: [entry("a", "9")] });
    await boot;
    expect(m.getPairedHostPlatform("a")).toEqual({ supported: true, entry: entry("a", "10", "windows") });
  });

  it("rejects stale generations and older timestamps without notifying", async () => {
    mocks.invoke.mockResolvedValue({ supported: true, entries: [entry("a", "10", "linux", 5)] });
    const m = await load();
    await m.bootstrapPairedHostPlatforms();
    const snapshot = m.getPairedHostPlatforms();
    const listener = vi.fn();
    m.subscribePairedHostPlatforms(listener);
    fire(entry("a", "9", "windows", 99));
    fire(entry("a", "10", "windows", 4));
    expect(m.getPairedHostPlatforms()).toBe(snapshot);
    expect(listener).not.toHaveBeenCalled();
    fire(entry("a", "11", "windows", 0));
    expect(m.getPairedHostPlatform("a").entry?.generation).toBe("11");
  });

  it("drops malformed list and event identities and timestamps, normalizing invalid platforms", async () => {
    const malformed = [null, [], {}, { ...entry(), hostId: " " }, { ...entry(), hostId: 2 },
      { ...entry(), generation: "" }, { ...entry(), generation: " " }, { ...entry(), generation: 1 },
      { ...entry(), updatedAtMs: NaN }, { ...entry(), updatedAtMs: Infinity }, { ...entry(), updatedAtMs: "1" }];
    mocks.invoke.mockResolvedValue({ supported: true, entries: malformed });
    const m = await load();
    await m.bootstrapPairedHostPlatforms();
    const snapshot = m.getPairedHostPlatforms();
    for (const payload of malformed) fire(payload);
    expect(m.getPairedHostPlatforms()).toBe(snapshot);
    expect(snapshot.entries).toEqual({});
    fire({ ...entry(), platform: { os: "linux" } });
    expect(m.getPairedHostPlatform("a").entry?.platform).toBe("unknown");
    fire(entry("b", "opaque-generation", "unexpected"));
    expect(m.getPairedHostPlatform("b").entry?.platform).toBe("unknown");
    expect(m.getPairedHostPlatform("toString").entry).toBeNull();
    fire(entry("__proto__"));
    expect(m.getPairedHostPlatform("__proto__").entry?.platform).toBe("macos");
  });

  it("retries transient lists with a single listener and disposes exactly once on reset", async () => {
    mocks.invoke.mockRejectedValueOnce({ code: "IO" }).mockResolvedValue({ supported: true, entries: [entry()] });
    const dispose = vi.fn();
    mocks.listen.mockResolvedValue(dispose);
    const m = await load();
    await m.bootstrapPairedHostPlatforms();
    await Promise.all([m.bootstrapPairedHostPlatforms(), m.bootstrapPairedHostPlatforms()]);
    expect(m.getPairedHostPlatform("a").entry).toEqual(entry());
    expect(mocks.invoke).toHaveBeenCalledTimes(2);
    expect(mocks.listen).toHaveBeenCalledTimes(1);
    const listener = vi.fn();
    m.subscribePairedHostPlatforms(listener);
    m.resetPairedHostPlatformsForTests();
    m.resetPairedHostPlatformsForTests();
    expect(dispose).toHaveBeenCalledTimes(1);
    expect(m.getPairedHostPlatforms()).toEqual({ supported: false, entries: {} });
    await m.bootstrapPairedHostPlatforms();
    expect(listener).not.toHaveBeenCalled();
  });

  it("retries listener registration after a transient registration failure", async () => {
    mocks.listen.mockRejectedValueOnce({ code: "IO" });
    mocks.invoke.mockResolvedValue({ supported: true, entries: [] });
    const m = await load();
    await m.bootstrapPairedHostPlatforms();
    await m.bootstrapPairedHostPlatforms();
    fire(entry());
    expect(mocks.listen).toHaveBeenCalledTimes(2);
    expect(m.getPairedHostPlatform("a").entry).toEqual(entry());
  });

  it("disposes late registrations and fences callbacks after HMR reset", async () => {
    const registration = deferred<() => void>();
    const dispose = vi.fn();
    mocks.listen.mockReturnValueOnce(registration.promise);
    const m = await load();
    const boot = m.bootstrapPairedHostPlatforms();
    const handler = mocks.listen.mock.calls[0][1] as Handler;
    m.resetPairedHostPlatformsForTests();
    handler({ payload: entry() });
    registration.resolve(dispose);
    await boot;
    expect(dispose).toHaveBeenCalledTimes(1);
    expect(mocks.invoke).not.toHaveBeenCalled();
    expect(m.getPairedHostPlatforms()).toEqual({ supported: false, entries: {} });
  });

  it("fences a list that resolves after reset", async () => {
    const response = deferred<unknown>();
    const called = deferred<void>();
    mocks.invoke.mockImplementation(() => { called.resolve(); return response.promise; });
    const m = await load();
    const boot = m.bootstrapPairedHostPlatforms();
    await called.promise;
    m.resetPairedHostPlatformsForTests();
    response.resolve({ supported: true, entries: [entry()] });
    await boot;
    expect(m.getPairedHostPlatforms()).toEqual({ supported: false, entries: {} });
  });

  it("makes no native calls outside Tauri", async () => {
    mocks.isTauri.mockReturnValue(false);
    const m = await load();
    await m.bootstrapPairedHostPlatforms();
    expect(mocks.invoke).not.toHaveBeenCalled();
    expect(mocks.listen).not.toHaveBeenCalled();
    const { result } = renderHook(() => m.usePairedHostPlatform("a"));
    expect(result.current).toEqual({ supported: false, entry: null });
  });

  it("does not poll or schedule retries", async () => {
    const interval = vi.spyOn(globalThis, "setInterval");
    const timeout = vi.spyOn(globalThis, "setTimeout");
    mocks.invoke.mockRejectedValue({ code: "IO" });
    const m = await load();
    await m.bootstrapPairedHostPlatforms();
    fire(entry());
    expect(interval).not.toHaveBeenCalled();
    expect(timeout).not.toHaveBeenCalled();
  });
});

describe("resolvePairedHostPlatform", () => {
  it("prioritizes matching probes, otherwise falls back only to the matching account machine", async () => {
    const m = await load();
    const snapshot: import("./pairedHostPlatform").PairedHostPlatformSnapshot = {
      supported: true, entries: { a: { hostId: "a", generation: "2", platform: "linux", updatedAtMs: 1 } },
    };
    const machines = [{ machineId: "other", platform: "linux" }, { machineId: "machine-a", platform: " WIN32 " }];
    expect(m.resolvePairedHostPlatform("a", "2", snapshot, machines, "machine-a")).toBe("linux");
    expect(m.resolvePairedHostPlatform("a", null, snapshot)).toBe("linux");
    expect(m.resolvePairedHostPlatform("a", undefined, snapshot)).toBe("linux");
    expect(m.resolvePairedHostPlatform("a", "", snapshot)).toBe("linux");
    expect(m.resolvePairedHostPlatform("a", "3", snapshot, machines, "machine-a")).toBe("windows");
    expect(m.resolvePairedHostPlatform("missing", "2", snapshot, machines, "machine-a")).toBe("windows");
    expect(m.resolvePairedHostPlatform("a", "3", snapshot)).toBe("unknown");
    expect(m.resolvePairedHostPlatform("a", "3", snapshot, machines, "missing")).toBe("unknown");
    expect(m.resolvePairedHostPlatform("missing", null, snapshot, machines)).toBe("unknown");
    expect(m.resolvePairedHostPlatform("toString", null, snapshot)).toBe("unknown");
    snapshot.entries.a.platform = "unknown";
    expect(m.resolvePairedHostPlatform("a", "2", snapshot, machines, "machine-a")).toBe("unknown");
  });
});
