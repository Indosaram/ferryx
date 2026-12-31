import { raceNativeDirectRoute, type NativeDirectProbeResponse } from "../src/nativeDirectRoute";
import { manualClock, StatefulClock } from "./manualClock";

const LAN = { type: "lan" as const, url: "http://192.168.0.10:8443", priority: 100 };

const race = (nativeDirectProbe: () => Promise<NativeDirectProbeResponse>, clock = manualClock()) =>
  raceNativeDirectRoute({
    candidates: [LAN],
    machineId: "m1",
    enrollmentEpoch: "1",
    machineAttachPublicKey: "pinned",
    runtime: "native-mobile",
    nativeDirectProbe,
    clock,
  });

describe("native direct route", () => {
  it("wins only when the probe proved the pinned key", async () => {
    expect(await race(async () => ({ ok: true, rttMs: 4, machineAttachPublicKey: "pinned" })))
      .toMatchObject({ transport: "direct", route: { origin: LAN.url, observedAtMs: 0 } });
    expect(await race(async () => ({ ok: true, rttMs: 4, machineAttachPublicKey: "other" })))
      .toMatchObject({ transport: "relay", reason: "MACHINE_KEY_CHANGED" });
  });

  it("calls the clock and the probe on their own objects", async () => {
    const host = {
      candidates: [LAN],
      machineId: "m1",
      enrollmentEpoch: "1",
      machineAttachPublicKey: "pinned",
      runtime: "native-mobile" as const,
      clock: new StatefulClock(70),
      async nativeDirectProbe(): Promise<NativeDirectProbeResponse> {
        return { ok: true, rttMs: 4, machineAttachPublicKey: this.machineAttachPublicKey };
      },
    };
    expect(await raceNativeDirectRoute(host)).toMatchObject({ transport: "direct", route: { observedAtMs: 70 } });

    const wallClock = { ...host, wallMs: 90, now() { return this.wallMs; } };
    expect(await raceNativeDirectRoute(wallClock)).toMatchObject({ transport: "direct", route: { observedAtMs: 90 } });
  });

  it("stays on the relay when no probe answers before the injected deadline", async () => {
    const clock = manualClock();
    const decision = race(() => new Promise(() => {}), clock);
    clock.advance(2_500);
    expect(await decision).toMatchObject({ transport: "relay", rejected: [{ code: "TIMEOUT" }] });
  });
});
