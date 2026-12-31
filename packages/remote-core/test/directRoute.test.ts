import { raceNativeDirectRoute, type NativeDirectProbeResponse } from "../src/nativeDirectRoute";
import { manualClock } from "./manualClock";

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

  it("stays on the relay when no probe answers before the injected deadline", async () => {
    const clock = manualClock();
    const decision = race(() => new Promise(() => {}), clock);
    clock.advance(2_500);
    expect(await decision).toMatchObject({ transport: "relay", rejected: [{ code: "TIMEOUT" }] });
  });
});
