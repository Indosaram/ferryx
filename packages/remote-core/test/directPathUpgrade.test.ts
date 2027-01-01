import {
  createDirectUpgradeController,
  createEndpointRefreshController,
  DIRECT_RETRY_INITIAL_MS,
  DIRECT_RETRY_MAX_MS,
  probeCandidate,
  readDirectPathEnabled,
  writeDirectPathEnabled,
  type DirectRouteStats,
  type ProbePorts,
} from "../src/directPathUpgrade";
import { manualClock } from "./manualClock";

const LAN = { type: "lan" as const, url: "http://192.168.0.10:8443", priority: 100 };

/** Lets promise chains that are already resolved run. */
const settle = async () => {
  for (let turn = 0; turn < 10; turn += 1) await Promise.resolve();
};

describe("direct path ports", () => {
  it("times a probe out on the injected clock and aborts the request", async () => {
    const clock = manualClock();
    const ports: ProbePorts = {
      clock,
      now: () => clock.now(),
      fetch: (_url, init) => new Promise((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => reject(new Error("aborted")));
      }),
    };
    const pending = probeCandidate(ports, LAN, 900);
    clock.advance(900);
    expect(await pending).toMatchObject({ ok: false, reason: "timeout", durationMs: 900 });
  });

  it("retries a failing capabilities read with a doubling, capped delay", async () => {
    const clock = manualClock();
    const warnings: string[] = [];
    const shown: DirectRouteStats[] = [];
    let retracted: DirectRouteStats | null = null;
    let reads = 0;
    const controller = createDirectUpgradeController(
      {
        machineId: "m1",
        publishStats: true,
        readCapabilities: async () => {
          reads += 1;
          throw Object.assign(new Error("no"), { code: "CAPABILITIES_UNAVAILABLE", status: 401 });
        },
        openDirect: () => new Promise(() => {}),
      },
      {
        clock,
        warn: (message) => warnings.push(message),
        statsSink: { publish: (stats) => shown.push(stats), retract: (stats) => { retracted = stats; } },
      },
    );
    controller.start();
    await settle();
    let delay = DIRECT_RETRY_INITIAL_MS;
    for (let read = 1; read <= 8; read += 1) {
      expect(reads).toBe(read);
      expect(controller.stats().nextRetryAtMs).toBe(clock.now() + delay);
      clock.advance(delay - 1);
      await settle();
      expect(reads).toBe(read);
      clock.advance(1);
      await settle();
      delay = Math.min(delay * 2, DIRECT_RETRY_MAX_MS);
    }
    expect(warnings[0]).toBe("direct path: capabilities read failed: CAPABILITIES_UNAVAILABLE status=401");
    expect(shown[shown.length - 1]).toBe(controller.stats());
    controller.dispose();
    expect(retracted).toBe(controller.stats());
    clock.advance(DIRECT_RETRY_MAX_MS);
    expect(reads).toBe(9);
  });

  it("refreshes hints only while connected and visible", () => {
    let state = "hidden";
    let changed = () => {};
    const intervals: number[] = [];
    let cleared = 0;
    const controller = createEndpointRefreshController({
      fetchPublishedOrigins: async () => [],
      replaceHints: () => {},
      timers: { setInterval: (_callback, ms) => intervals.push(ms), clearInterval: () => { cleared += 1; } },
      visibility: { state: () => state, subscribe: (listener) => { changed = listener; return () => {}; } },
    });
    controller.setConnected(true);
    expect(intervals).toEqual([]);
    state = "visible";
    changed();
    expect(intervals).toEqual([300_000]);
    state = "hidden";
    changed();
    expect(cleared).toBe(1);
    controller.dispose();
  });

  it("keeps the direct path setting on unless it is stored as 0", () => {
    const values = new Map<string, string>();
    const storage = {
      getItem: (key: string) => values.get(key) ?? null,
      setItem: (key: string, value: string) => void values.set(key, value),
      removeItem: (key: string) => void values.delete(key),
    };
    expect(readDirectPathEnabled(storage, "k")).toBe(true);
    writeDirectPathEnabled(storage, "k", false);
    expect(values.get("k")).toBe("0");
    expect(readDirectPathEnabled(storage, "k")).toBe(false);
    writeDirectPathEnabled(storage, "k", true);
    expect(values.has("k")).toBe(false);
  });
});
