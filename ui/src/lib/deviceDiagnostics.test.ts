import { describe, expect, it, vi } from "vitest";
import {
  createDeviceDiagnosticsRing,
  createDiagnosticsUploader,
  DEVICE_DIAGNOSTICS_ENABLED_STORAGE_KEY,
  DEVICE_DIAGNOSTICS_STORAGE_KEY,
  DIAGNOSTICS_UPLOAD_INTERVAL_MS,
  MAX_DIAGNOSTIC_BYTES,
  MAX_DIAGNOSTIC_EVENTS,
  sanitizeDiagnosticEvent,
  serializedDiagnosticsBytes,
} from "./deviceDiagnostics";

function memoryStorage(initial: Record<string, string> = {}) {
  const values = new Map(Object.entries(initial));
  return {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => { values.set(key, value); },
    removeItem: (key: string) => { values.delete(key); },
    values,
  };
}

describe("sanitizeDiagnosticEvent", () => {
  it("keeps only allowlisted keys and drops unknown ones", () => {
    const event = sanitizeDiagnosticEvent({
      kind: "route_race_fail",
      atMs: 1_000,
      code: "DIRECT_ROUTE_UNAVAILABLE",
      route: "lan",
      durationMs: 120,
      token: "secret-bearer",
      url: "https://host.example/?token=abc",
      message: "free text",
    });
    expect(event).toEqual({ kind: "route_race_fail", atMs: 1_000, code: "DIRECT_ROUTE_UNAVAILABLE", route: "lan", durationMs: 120 });
  });

  it("refuses an unknown kind and drops prose, URLs and PIN-like values from identifiers", () => {
    expect(sanitizeDiagnosticEvent({ kind: "keystroke", atMs: 1 })).toBeNull();
    expect(sanitizeDiagnosticEvent({ kind: "tunnel_open", atMs: 1, code: "https://relay/?ticket=x" })).toEqual({ kind: "tunnel_open", atMs: 1 });
    expect(sanitizeDiagnosticEvent({ kind: "tunnel_open", atMs: 1, code: "PIN_123456" })).toEqual({ kind: "tunnel_open", atMs: 1 });
    expect(sanitizeDiagnosticEvent({ kind: "stalled_read", atMs: 1, read: "Loading worktrees" })).toEqual({ kind: "stalled_read", atMs: 1 });
    expect(sanitizeDiagnosticEvent({ kind: "schema_gate", atMs: 1, schema: "incompatible" })).toEqual({ kind: "schema_gate", atMs: 1, schema: "incompatible" });
  });
});

describe("device diagnostics ring", () => {
  it("keeps at most 512 events, dropping the oldest", () => {
    const ring = createDeviceDiagnosticsRing({ storage: null });
    for (let index = 0; index < MAX_DIAGNOSTIC_EVENTS + 10; index += 1) ring.record({ kind: "tunnel_open", atMs: index });
    const events = ring.snapshot();
    expect(MAX_DIAGNOSTIC_EVENTS).toBe(512);
    expect(events).toHaveLength(512);
    expect(events[0].atMs).toBe(10);
  });

  it("never exceeds the byte cap, and its byte count matches the serialized ring", () => {
    const ring = createDeviceDiagnosticsRing({ storage: null, maxEvents: 10_000, maxBytes: 1_024 });
    for (let index = 0; index < 200; index += 1) {
      ring.record({ kind: "route_race_fail", atMs: index, code: "DIRECT_ROUTE_UNAVAILABLE", route: "tailscale", durationMs: index });
    }
    expect(ring.byteSize()).toBeLessThanOrEqual(1_024);
    expect(ring.byteSize()).toBe(serializedDiagnosticsBytes(ring.snapshot()));
    expect(MAX_DIAGNOSTIC_BYTES).toBe(256 * 1024);
  });

  it("persists sanitized events and restores them, and recording can be turned off", () => {
    const storage = memoryStorage();
    const ring = createDeviceDiagnosticsRing({ storage });
    ring.record({ kind: "tunnel_close", atMs: 5, attempt: 2, secret: "x" });
    expect(JSON.parse(storage.values.get(DEVICE_DIAGNOSTICS_STORAGE_KEY) ?? "[]")).toEqual([{ kind: "tunnel_close", atMs: 5, attempt: 2 }]);
    expect(createDeviceDiagnosticsRing({ storage }).snapshot()).toEqual([{ kind: "tunnel_close", atMs: 5, attempt: 2 }]);

    storage.setItem(DEVICE_DIAGNOSTICS_ENABLED_STORAGE_KEY, "false");
    expect(ring.record({ kind: "tunnel_open", atMs: 6 })).toBe(false);
    expect(ring.snapshot()).toHaveLength(1);
  });

  it("acknowledging an upload keeps events recorded after it", () => {
    const ring = createDeviceDiagnosticsRing({ storage: null });
    ring.record({ kind: "tunnel_open", atMs: 1 });
    const batch = ring.snapshot();
    ring.record({ kind: "tunnel_close", atMs: 2 });
    ring.acknowledge(batch);
    expect(ring.snapshot()).toEqual([{ kind: "tunnel_close", atMs: 2 }]);
  });
});

describe("diagnostics uploader", () => {
  it("uploads the ring once, then throttles for 30 s, and drops only what landed", async () => {
    let clock = 1_000;
    const ring = createDeviceDiagnosticsRing({ storage: null });
    ring.record({ kind: "tunnel_open", atMs: 1 });
    const send = vi.fn(async (_body: string) => ({ status: 204 }));
    const uploader = createDiagnosticsUploader({ ring, send, now: () => clock });

    await expect(uploader.flush()).resolves.toBe("sent");
    expect(JSON.parse(send.mock.calls[0][0])).toEqual({ schema: 1, events: [{ kind: "tunnel_open", atMs: 1 }] });
    expect(ring.snapshot()).toEqual([]);

    ring.record({ kind: "tunnel_close", atMs: 2 });
    clock += DIAGNOSTICS_UPLOAD_INTERVAL_MS - 1;
    await expect(uploader.flush()).resolves.toBe("throttled");
    clock += 1;
    await expect(uploader.flush()).resolves.toBe("sent");
    expect(send).toHaveBeenCalledTimes(2);
  });

  it("keeps the events when the host refuses or the channel is missing", async () => {
    let clock = 0;
    const ring = createDeviceDiagnosticsRing({ storage: null });
    ring.record({ kind: "tunnel_open", atMs: 1 });
    const refused = createDiagnosticsUploader({ ring, send: async () => ({ status: 413 }), now: () => clock });
    await expect(refused.flush()).resolves.toBe("failed");
    expect(ring.snapshot()).toHaveLength(1);

    clock += DIAGNOSTICS_UPLOAD_INTERVAL_MS;
    const missing = createDiagnosticsUploader({ ring, send: async () => { throw new Error("E2E_CHANNEL_REQUIRED"); }, now: () => clock });
    await expect(missing.flush()).resolves.toBe("failed");
    expect(ring.snapshot()).toHaveLength(1);
  });

  it("an empty ring sends nothing", async () => {
    const send = vi.fn(async () => ({ status: 204 }));
    const uploader = createDiagnosticsUploader({ ring: createDeviceDiagnosticsRing({ storage: null }), send });
    await expect(uploader.flush()).resolves.toBe("empty");
    expect(send).not.toHaveBeenCalled();
  });
});
