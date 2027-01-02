import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { createElement } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import * as attachTunnelModule from "../remote/attachTunnel";
import type { TunnelResponse, TunnelTransport, TunnelWebSocket } from "../remote/attachTunnel";
import {
  createAccountConnection,
  ROUTE_SWITCH_CLOSE_CODE,
  ROUTE_SWITCH_CLOSE_REASON,
  type AccountConnection,
  type AccountMachineView,
} from "../remote/accountSession";
import { createNoisePrimitives } from "../remote/noisePrimitives";
import { RemoteTerminal } from "../remote/RemoteTerminal";
import { DirectPathError, WEBRTC_OFFER_PATH } from "../remote/webrtcCarrier";
import { FakeDirectHost, fakePeerFactory, httpJson, type FakePeerConnection } from "../remote/__fixtures__/fakeDirectHost";
import { remoteHostStore } from "../state/remoteHostStore";
import { RemoteApp } from "../remote/RemoteApp";
import { REMOTE_DIRECT_PATH_STORAGE_KEY } from "./storageKeys";

import {
  availableTransports,
  createEndpointRefreshController,
  DEFAULT_PROBE_TIMEOUT_MS,
  detectDirectRuntime,
  ENDPOINT_REFRESH_INTERVAL_MS,
  fetchCapabilitiesPublishedOrigins,
  probeCandidate,
  normalizeDirectCandidateOrigin,
  selectBestDirectCandidate,
  type AuthenticatedProbeVerdict,
  type CandidateEndpoint,
  type EndpointRefreshTimers,
  type EndpointRefreshVisibility,
  type ProbeRoute,
  type PublishedOriginRecord,
  DIRECT_RELAY_STANDBY_MS,
  DIRECT_RETRY_INITIAL_MS,
  createDirectUpgradeController,
  type DirectLink,
  type DirectRouteStats,
} from "./directPathUpgrade";

const LAN: CandidateEndpoint = {
  type: "lan",
  url: "http://192.168.1.20:8787",
  priority: 30,
};
const TAILSCALE: CandidateEndpoint = {
  type: "tailscale",
  url: "http://100.64.0.7:8787",
  priority: 20,
};
const RELAY: CandidateEndpoint = {
  type: "relay",
  url: "https://relay.example.com",
  priority: 10,
};

function okResponse(): Response {
  return { ok: true, status: 200 } as Response;
}

function httpErrorResponse(status: number): Response {
  return { ok: false, status } as Response;
}

/** Mirrors how the browser reports a Private Network Access preflight denial. */
function pnaError(): TypeError {
  return new TypeError(
    "Failed to fetch: blocked by Private Network Access preflight",
  );
}

function mixedContentError(): TypeError {
  return new TypeError("Mixed Content: request to http:// endpoint was blocked");
}

function corsError(): TypeError {
  return new TypeError("Access-Control-Allow-Origin header is missing (CORS)");
}

/** A request that only settles when the caller's AbortController fires. */
function hangingFetch(signal: AbortSignal | undefined): Promise<Response> {
  return new Promise<Response>((_resolve, reject) => {
    signal?.addEventListener("abort", () => {
      const error = new Error("The operation was aborted.");
      error.name = "AbortError";
      reject(error);
    });
  });
}

/**
 * Manual clock replacing `setTimeout`, so timeout behaviour is driven by an explicit
 * `advance(ms)` rather than by waiting on wall-clock time. Works identically under
 * `bun test` and `vitest`, neither of whose fake-timer APIs fully overlap.
 */
interface ManualClock {
  advance: (ms: number) => void;
  pendingCount: () => number;
  restore: () => void;
}

function installManualClock(): ManualClock {
  const realSetTimeout = globalThis.setTimeout;
  const realClearTimeout = globalThis.clearTimeout;
  let currentTime = 0;
  let nextId = 1;
  const scheduled = new Map<number, { at: number; run: () => void }>();

  globalThis.setTimeout = ((handler: () => void, ms?: number) => {
    const id = nextId++;
    scheduled.set(id, { at: currentTime + (ms ?? 0), run: handler });
    return id as unknown as ReturnType<typeof setTimeout>;
  }) as typeof globalThis.setTimeout;

  globalThis.clearTimeout = ((id?: unknown) => {
    if (typeof id === "number") scheduled.delete(id);
  }) as typeof globalThis.clearTimeout;

  return {
    advance(ms: number) {
      currentTime += ms;
      for (const [id, entry] of [...scheduled].sort(
        (a, b) => a[1].at - b[1].at,
      )) {
        if (entry.at <= currentTime) {
          scheduled.delete(id);
          entry.run();
        }
      }
    },
    pendingCount: () => scheduled.size,
    restore() {
      scheduled.clear();
      globalThis.setTimeout = realSetTimeout;
      globalThis.clearTimeout = realClearTimeout;
    },
  };
}

let fetchMock: ReturnType<typeof vi.fn>;
let originalFetch: typeof globalThis.fetch;
let clock: ManualClock | null;
let unhandledRejections: unknown[];
let onUnhandledRejection: (reason: unknown) => void;

beforeEach(() => {
  fetchMock = vi.fn();
  originalFetch = globalThis.fetch;
  globalThis.fetch = fetchMock as unknown as typeof globalThis.fetch;
  clock = null;
  unhandledRejections = [];
  onUnhandledRejection = (reason: unknown) => {
    unhandledRejections.push(reason);
  };
  process.on("unhandledRejection", onUnhandledRejection);
});

afterEach(() => {
  process.off("unhandledRejection", onUnhandledRejection);
  clock?.restore();
  globalThis.fetch = originalFetch;
});

describe("candidate origin validation", () => {
  it.each([
    "http://10.0.0.1:8787", "https://172.16.0.1", "http://172.31.255.255",
    "http://192.168.1.1", "http://127.0.0.2", "http://localhost:8787",
    "http://[::1]:8787", "https://100.64.0.1", "https://100.127.255.255",
  ])("accepts private or loopback origin %s", (url) => {
    expect(normalizeDirectCandidateOrigin(url)).toBe(new URL(url).origin);
  });

  it.each([
    "https://evil.example", "https://8.8.8.8", "http://172.15.0.1",
    "http://172.32.0.1", "http://100.63.255.255", "http://100.128.0.1",
    "http://192.168.1.1.evil.example", "http://192.168.1.1@evil.example",
    "http://user:pass@192.168.1.1", "ftp://192.168.1.1", "/relative",
    "http://192.168.1.1/path", "http://192.168.1.1?redirect=evil",
    "http://192.168.1.1#fragment", "http://[2001:4860:4860::8888]",
  ])("rejects unsafe origin without probing %s", async (url) => {
    expect(normalizeDirectCandidateOrigin(url)).toBeNull();
    expect(await probeCandidate({ ...LAN, url })).toMatchObject({ ok: false, reason: "blocked" });
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("never selects an untrusted origin even with the highest priority", async () => {
    fetchMock.mockResolvedValue(okResponse());
    expect(await selectBestDirectCandidate([
      { ...LAN, url: "https://evil.example", priority: 999 }, TAILSCALE, LAN,
    ])).toBe(LAN);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });
});

describe("probeCandidate", () => {
  it("reports a reachable candidate and hits the health endpoint with an abort signal", async () => {
    fetchMock.mockResolvedValue(okResponse());

    const result = await probeCandidate(LAN);

    expect(result.ok).toBe(true);
    expect(result.candidate).toBe(LAN);
    expect(result.reason).toBeUndefined();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0] as [string, RequestInit];
    expect(url).toBe("http://192.168.1.20:8787/api/v1/health");
    expect(init.redirect).toBe("error");
    expect(init.credentials).toBe("omit");
    expect(init.signal).toBeInstanceOf(AbortSignal);
  });

  it("does not double up on slashes when the candidate url has a trailing slash", async () => {
    fetchMock.mockResolvedValue(okResponse());

    await probeCandidate({ ...LAN, url: "http://192.168.1.20:8787/" });

    expect(fetchMock.mock.calls[0][0]).toBe("http://192.168.1.20:8787/api/v1/health");
  });

  it.each([
    ["PNA preflight denial", pnaError()],
    ["Mixed Content block", mixedContentError()],
    ["CORS rejection", corsError()],
  ])("classifies a %s as blocked without an uncaught rejection", async (_label, error) => {
    fetchMock.mockRejectedValue(error);

    const result = await probeCandidate(LAN);

    expect(result.ok).toBe(false);
    expect(result.reason).toBe("blocked");
    await Promise.resolve();
    expect(unhandledRejections).toEqual([]);
  });

  it("classifies a plain network failure as network", async () => {
    fetchMock.mockRejectedValue(new TypeError("Failed to fetch"));

    const result = await probeCandidate(LAN);

    expect(result).toMatchObject({ ok: false, reason: "network" });
  });

  it("treats a non-2xx health response as unreachable", async () => {
    fetchMock.mockResolvedValue(httpErrorResponse(503));

    const result = await probeCandidate(LAN);

    expect(result).toMatchObject({ ok: false, reason: "http-error" });
    expect(result.detail).toContain("503");
  });

  it("aborts and reports a timeout when the health request stalls past the deadline", async () => {
    clock = installManualClock();
    let capturedSignal: AbortSignal | undefined;
    fetchMock.mockImplementation((_url: string, init: RequestInit) => {
      capturedSignal = init.signal ?? undefined;
      return hangingFetch(init.signal ?? undefined);
    });

    const pending = probeCandidate(LAN, 1500);
    clock.advance(1499);
    expect(capturedSignal?.aborted).toBe(false);

    clock.advance(1);
    const result = await pending;

    expect(capturedSignal?.aborted).toBe(true);
    expect(result).toMatchObject({ ok: false, reason: "timeout" });
    expect(unhandledRejections).toEqual([]);
  });

  it("uses the documented default timeout when none is supplied", async () => {
    clock = installManualClock();
    fetchMock.mockImplementation((_url: string, init: RequestInit) =>
      hangingFetch(init.signal ?? undefined),
    );

    const pending = probeCandidate(LAN);
    clock.advance(DEFAULT_PROBE_TIMEOUT_MS);

    await expect(pending).resolves.toMatchObject({ reason: "timeout" });
    expect(DEFAULT_PROBE_TIMEOUT_MS).toBe(1500);
  });

  it("clears its timeout timer once the probe settles", async () => {
    clock = installManualClock();
    fetchMock.mockResolvedValue(okResponse());

    await probeCandidate(LAN, 1500);

    expect(clock.pendingCount()).toBe(0);
  });
});

describe("selectBestDirectCandidate", () => {
  it("upgrades to the fast LAN candidate and probes candidates concurrently", async () => {
    const started: string[] = [];
    let releaseAll: (() => void) | undefined;
    const gate = new Promise<void>((resolve) => {
      releaseAll = resolve;
    });
    fetchMock.mockImplementation((url: string) => {
      started.push(url);
      return gate.then(() => okResponse());
    });

    const pending = selectBestDirectCandidate([TAILSCALE, LAN, RELAY]);
    // Both direct probes are in flight before any of them settles.
    expect(started).toHaveLength(2);
    releaseAll?.();

    expect(await pending).toBe(LAN);
    // The relay is the fallback, never a probe target.
    expect(started.some((url) => url.includes("relay.example.com"))).toBe(false);
  });

  it("falls back to Tailscale when the LAN candidate is blocked by PNA", async () => {
    fetchMock.mockImplementation((url: string) =>
      url.includes("192.168.1.20")
        ? Promise.reject(pnaError())
        : Promise.resolve(okResponse()),
    );

    expect(await selectBestDirectCandidate([LAN, TAILSCALE, RELAY])).toBe(
      TAILSCALE,
    );
    expect(unhandledRejections).toEqual([]);
  });

  it("returns null so the caller stays on the relay when every direct candidate fails", async () => {
    fetchMock.mockRejectedValue(pnaError());

    expect(await selectBestDirectCandidate([LAN, TAILSCALE, RELAY])).toBeNull();
    expect(unhandledRejections).toEqual([]);
  });

  it("returns null when a direct candidate stalls past the timeout", async () => {
    clock = installManualClock();
    fetchMock.mockImplementation((_url: string, init: RequestInit) =>
      hangingFetch(init.signal ?? undefined),
    );

    const pending = selectBestDirectCandidate([LAN, TAILSCALE, RELAY], 800);
    clock.advance(800);

    expect(await pending).toBeNull();
    expect(unhandledRejections).toEqual([]);
  });

  it("still upgrades when the slower reachable candidate outranks a fast one", async () => {
    clock = installManualClock();
    fetchMock.mockImplementation((url: string, init: RequestInit) =>
      url.includes("100.64.0.7")
        ? hangingFetch(init.signal ?? undefined)
        : Promise.resolve(okResponse()),
    );

    const pending = selectBestDirectCandidate([TAILSCALE, LAN, RELAY], 800);
    clock.advance(800);

    expect(await pending).toBe(LAN);
  });

  it("prefers the highest priority reachable candidate regardless of input order", async () => {
    fetchMock.mockResolvedValue(okResponse());

    const highTailscale: CandidateEndpoint = { ...TAILSCALE, priority: 99 };
    expect(await selectBestDirectCandidate([LAN, highTailscale])).toBe(
      highTailscale,
    );
    expect(await selectBestDirectCandidate([highTailscale, LAN])).toBe(
      highTailscale,
    );
  });

  it("returns null for a relay-only candidate list without probing", async () => {
    expect(await selectBestDirectCandidate([RELAY])).toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
  });
});

// A syntactically valid 32-byte key - not a real machine key.
const PINNED_KEY = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdE";
const OTHER_KEY = "ZyXwVuTsRqPoNmLkJiHgFeDcBa9876543210-_ZyXwV";
const MDNS: CandidateEndpoint = { type: "lan", url: "http://maho-mac.local:8787", priority: 30 };

function authenticated(rttMs: number, key = PINNED_KEY): AuthenticatedProbeVerdict {
  return { ok: true, rttMs, authenticatedAttachPublicKey: key };
}

function probeBy(verdicts: Record<string, AuthenticatedProbeVerdict>) {
  return vi.fn<ProbeRoute>(async (candidate) => verdicts[candidate.url] ?? { ok: false, code: "UNREACHABLE" });
}

describe("runtime and transport availability", () => {
  it("keeps the web/PWA runtime relay-only", () => {
    expect(availableTransports("web")).toEqual(["relay"]);
    expect(availableTransports("native-mobile")).toEqual(["direct", "relay"]);
  });

  it("treats only Tauri on a phone or tablet as the native mobile shell", () => {
    const iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)";
    const mac = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_0)";
    expect(detectDirectRuntime({ isTauri: false, userAgent: iphone })).toBe("web");
    expect(detectDirectRuntime({ isTauri: true, userAgent: iphone })).toBe("native-mobile");
    expect(detectDirectRuntime({ isTauri: true, userAgent: mac, maxTouchPoints: 0 })).toBe("web");
    expect(detectDirectRuntime({ isTauri: true, userAgent: mac, maxTouchPoints: 5 })).toBe("native-mobile");
  });
});

describe("selectBestDirectCandidate authenticated race", () => {
  it("never probes on the web/PWA runtime and refuses a forced direct mode there", async () => {
    const probeRoute = probeBy({ [LAN.url]: authenticated(5) });
    const base = { probeRoute, pinnedAttachPubKey: PINNED_KEY, runtime: "web" as const };

    expect(await selectBestDirectCandidate([LAN, RELAY], { ...base, transportPreference: "auto" }))
      .toEqual({ transport: "relay", reason: "PWA_RELAY_ONLY_MIXED_CONTENT", rejected: [] });
    expect(await selectBestDirectCandidate([LAN, RELAY], { ...base, transportPreference: "direct" }))
      .toMatchObject({ transport: "none", code: "PWA_RELAY_ONLY_MIXED_CONTENT" });
    expect(probeRoute).not.toHaveBeenCalled();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("never probes when the host is set to relay", async () => {
    const probeRoute = probeBy({ [LAN.url]: authenticated(5) });
    const decision = await selectBestDirectCandidate([LAN], {
      probeRoute, pinnedAttachPubKey: PINNED_KEY, runtime: "native-mobile", transportPreference: "relay",
    });
    expect(decision).toEqual({ transport: "relay", reason: "RELAY_PREFERRED", rejected: [] });
    expect(probeRoute).not.toHaveBeenCalled();
  });

  it("rejects a spoofed LAN peer and picks the authenticated route, caching it", async () => {
    const probeRoute = probeBy({
      [LAN.url]: { ok: false, code: "HANDSHAKE_FAILED" },
      [TAILSCALE.url]: authenticated(42),
    });
    const decision = await selectBestDirectCandidate([LAN, TAILSCALE, RELAY], {
      probeRoute, pinnedAttachPubKey: PINNED_KEY, runtime: "native-mobile", now: () => 1234,
    });
    expect(decision).toEqual({
      transport: "direct",
      candidate: TAILSCALE,
      route: { origin: TAILSCALE.url, kind: "tailscale", rttMs: 42, observedAtMs: 1234 },
      rejected: [{ candidate: LAN, code: "HANDSHAKE_FAILED" }],
    });
    expect(probeRoute.mock.calls.map(([candidate, key, signal]) => [candidate.url, key, signal instanceof AbortSignal]))
      .toEqual([[LAN.url, PINNED_KEY, true], [TAILSCALE.url, PINNED_KEY, true]]);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("picks the lowest-RTT authenticated route regardless of priority", async () => {
    const probeRoute = probeBy({ [LAN.url]: authenticated(40), [TAILSCALE.url]: authenticated(12) });
    const decision = await selectBestDirectCandidate([LAN, TAILSCALE], {
      probeRoute, pinnedAttachPubKey: PINNED_KEY, runtime: "native-mobile",
    });
    expect(decision).toMatchObject({ transport: "direct", candidate: TAILSCALE, route: { rttMs: 12 } });
  });

  it("accepts an mDNS .local route and a base64 spelling of the pinned key", async () => {
    const base64Spelling = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789+/AbCdE=";
    const probeRoute = probeBy({ [MDNS.url]: authenticated(3, base64Spelling) });
    const decision = await selectBestDirectCandidate([MDNS], {
      probeRoute, pinnedAttachPubKey: PINNED_KEY, runtime: "native-mobile",
    });
    expect(decision).toMatchObject({ transport: "direct", route: { origin: MDNS.url, kind: "lan" } });
  });

  it("refuses a success verdict that proved no key, such as a health response", async () => {
    const healthOnly = { ok: true, rttMs: 1 } as unknown as AuthenticatedProbeVerdict;
    const decision = await selectBestDirectCandidate([LAN], {
      probeRoute: probeBy({ [LAN.url]: healthOnly }), pinnedAttachPubKey: PINNED_KEY, runtime: "native-mobile",
    });
    expect(decision).toEqual({
      transport: "relay",
      reason: "NO_AUTHENTICATED_DIRECT_ROUTE",
      rejected: [{ candidate: LAN, code: "UNAUTHENTICATED" }],
    });
  });

  it("rejects a route proving a different machine key as MACHINE_KEY_CHANGED", async () => {
    const decision = await selectBestDirectCandidate([LAN], {
      probeRoute: probeBy({ [LAN.url]: authenticated(1, OTHER_KEY) }),
      pinnedAttachPubKey: PINNED_KEY,
      runtime: "native-mobile",
    });
    expect(decision).toEqual({
      transport: "relay",
      reason: "MACHINE_KEY_CHANGED",
      rejected: [{ candidate: LAN, code: "MACHINE_KEY_CHANGED" }],
    });
  });

  it("refuses with DIRECT_ROUTE_UNAVAILABLE in forced direct mode instead of using the relay", async () => {
    const probeRoute = probeBy({
      [LAN.url]: { ok: false, code: "HANDSHAKE_FAILED" },
      [TAILSCALE.url]: authenticated(1, OTHER_KEY),
    });
    const decision = await selectBestDirectCandidate([LAN, TAILSCALE, RELAY], {
      probeRoute, pinnedAttachPubKey: PINNED_KEY, runtime: "native-mobile", transportPreference: "direct",
    });
    expect(decision).toMatchObject({ transport: "none", code: "DIRECT_ROUTE_UNAVAILABLE", machineKeyChanged: true });
    expect(probeRoute.mock.calls.some(([candidate]) => candidate.type === "relay")).toBe(false);
  });

  it("times out a probe that ignores its abort signal and skips untrusted origins", async () => {
    clock = installManualClock();
    const signals: AbortSignal[] = [];
    const probeRoute = vi.fn<ProbeRoute>((_candidate, _key, signal) => {
      signals.push(signal);
      return new Promise<AuthenticatedProbeVerdict>(() => {});
    });
    const pending = selectBestDirectCandidate([LAN, { ...LAN, url: "https://evil.example" }], {
      probeRoute, pinnedAttachPubKey: PINNED_KEY, runtime: "native-mobile", transportPreference: "direct", timeoutMs: 900,
    });
    clock.advance(900);

    expect(await pending).toMatchObject({
      transport: "none",
      code: "DIRECT_ROUTE_UNAVAILABLE",
      rejected: [{ candidate: LAN, code: "TIMEOUT" }],
    });
    expect(probeRoute).toHaveBeenCalledTimes(1);
    expect(signals[0].aborted).toBe(true);
    expect(clock.pendingCount()).toBe(0);
  });
});

function fakeIntervals() {
  const active = new Map<number, { callback: () => void; ms: number }>();
  let nextId = 0;
  const timers: EndpointRefreshTimers = {
    setInterval(callback, ms) {
      nextId += 1;
      active.set(nextId, { callback, ms });
      return nextId;
    },
    clearInterval(handle) {
      active.delete(handle as number);
    },
  };
  return { timers, active, fire: () => [...active.values()].forEach((entry) => entry.callback()) };
}

function fakeVisibility(initial: string) {
  let state = initial;
  const listeners = new Set<() => void>();
  const visibility: EndpointRefreshVisibility = {
    state: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
  return {
    visibility,
    listenerCount: () => listeners.size,
    set(next: string) {
      state = next;
      listeners.forEach((listener) => listener());
    },
  };
}

const PUBLISHED: PublishedOriginRecord[] = [
  { kind: "lan", origin: "http://192.168.1.30:43821/", observedAt: 7 },
  { kind: "lan", origin: "https://evil.example", observedAt: 7 },
];

describe("createEndpointRefreshController", () => {
  it("replaces hints every 5 minutes only while connected and visible", async () => {
    const intervals = fakeIntervals();
    const page = fakeVisibility("visible");
    let resolveReplaced!: (rows: PublishedOriginRecord[]) => void;
    const replaced = new Promise<PublishedOriginRecord[]>((resolve) => { resolveReplaced = resolve; });
    const fetchPublishedOrigins = vi.fn(async () => PUBLISHED);
    const controller = createEndpointRefreshController({
      fetchPublishedOrigins, replaceHints: resolveReplaced, timers: intervals.timers, visibility: page.visibility,
    });

    expect(intervals.active.size).toBe(0);
    controller.setConnected(true);
    expect([...intervals.active.values()].map((entry) => entry.ms)).toEqual([ENDPOINT_REFRESH_INTERVAL_MS]);
    expect(ENDPOINT_REFRESH_INTERVAL_MS).toBe(300_000);
    expect(fetchPublishedOrigins).not.toHaveBeenCalled();

    intervals.fire();
    expect(await replaced).toEqual([{ kind: "lan", origin: "http://192.168.1.30:43821", observedAt: 7 }]);

    page.set("hidden");
    expect(controller.isActive()).toBe(false);
    expect(intervals.active.size).toBe(0);

    page.set("visible");
    expect(intervals.active.size).toBe(1);
    controller.setConnected(false);
    expect(intervals.active.size).toBe(0);
    expect(await controller.refreshNow()).toBe(false);
    expect(fetchPublishedOrigins).toHaveBeenCalledTimes(1);

    controller.dispose();
    expect(page.listenerCount()).toBe(0);
  });

  it("discards a read that finishes after the page was hidden", async () => {
    const intervals = fakeIntervals();
    const page = fakeVisibility("visible");
    let finish!: (rows: PublishedOriginRecord[]) => void;
    let observedSignal: AbortSignal | undefined;
    const replaceHints = vi.fn();
    const controller = createEndpointRefreshController({
      fetchPublishedOrigins: (signal) => {
        observedSignal = signal;
        return new Promise((resolve) => { finish = resolve; });
      },
      replaceHints,
      timers: intervals.timers,
      visibility: page.visibility,
    });
    controller.setConnected(true);

    const pending = controller.refreshNow();
    page.set("hidden");
    expect(observedSignal?.aborted).toBe(true);
    finish(PUBLISHED);

    expect(await pending).toBe(false);
    expect(replaceHints).not.toHaveBeenCalled();
  });

  it("keeps the previous hints when the read fails", async () => {
    const page = fakeVisibility("visible");
    const replaceHints = vi.fn();
    const onError = vi.fn();
    const controller = createEndpointRefreshController({
      fetchPublishedOrigins: async () => { throw new Error("offline"); },
      replaceHints,
      onError,
      timers: fakeIntervals().timers,
      visibility: page.visibility,
    });
    controller.setConnected(true);

    expect(await controller.refreshNow()).toBe(false);
    expect(replaceHints).not.toHaveBeenCalled();
    expect(onError).toHaveBeenCalledTimes(1);
  });

  it("reads publishedOrigins from the authenticated capabilities route", async () => {
    const fetchCapabilities = vi.fn(async () => ({
      status: 200,
      body: JSON.stringify({ machineId: "m1", publishedOrigins: PUBLISHED }),
    }));
    const rows = await fetchCapabilitiesPublishedOrigins(fetchCapabilities, new AbortController().signal);
    expect(fetchCapabilities).toHaveBeenCalledWith("/api/v1/capabilities", expect.objectContaining({ signal: expect.any(AbortSignal) }));
    expect(rows).toEqual([{ kind: "lan", origin: "http://192.168.1.30:43821", observedAt: 7 }]);

    const denied = vi.fn(async () => ({ status: 401, body: "" }));
    await expect(fetchCapabilitiesPublishedOrigins(denied, new AbortController().signal)).rejects.toThrow("CAPABILITIES_UNAVAILABLE");
  });
});

// ---------------------------------------------------------------------------------------------
// WebRTC direct upgrade
// ---------------------------------------------------------------------------------------------

const RELAY_URL = "https://relay.example.test";
const MACHINE_ID = "machine-direct";
const DIRECT_SESSION_ID = "fxw1|0d7f5c2a-6f3e-4a51-8d2b-9c1e4f7a3b20";
const STUN = ["stun:stun.l.google.com:19302", "stun:stun.cloudflare.com:3478"];
/** A new host's capabilities, as `/api/v1/capabilities` serves them with WebRTC on. */
const NEW_HOST_CAPABILITIES = {
  machineId: MACHINE_ID,
  publishedOrigins: [{ kind: "lan", origin: "http://192.168.1.20:8080", observedAt: 1 }],
  directOfferV2: true,
  directNatClass: "endpoint_independent",
  directWebRtcV1: true,
  stunServers: STUN,
};

function toBase64(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}

function jsonBody(status: number, body: unknown): TunnelResponse {
  return { status, headers: { "content-type": "application/json" }, body: new TextEncoder().encode(JSON.stringify(body)) };
}

function decodeJson(response: TunnelResponse): unknown {
  return JSON.parse(new TextDecoder().decode(response.body));
}

interface RecordedRequest {
  path: string;
  headers: Record<string, string>;
  body: unknown;
}

function fakeRelay(capabilities: unknown, sessionId = DIRECT_SESSION_ID) {
  const requests: RecordedRequest[] = [];
  const transport: TunnelTransport = {
    fetchLike: vi.fn(async (path: string, init?: attachTunnelModule.FetchLikeInit) => {
      const body = typeof init?.body === "string" ? JSON.parse(init.body) : null;
      requests.push({ path, headers: init?.headers ?? {}, body });
      if (path === "/api/v1/capabilities") return jsonBody(200, capabilities);
      if (path === WEBRTC_OFFER_PATH) return jsonBody(200, { sdp: "v=0\r\ns=fake-answer\r\n", sessionId });
      return jsonBody(200, { route: "relay" });
    }),
    openWebSocket: vi.fn(),
    close: vi.fn(),
    isClosed: false,
  };
  return { transport, requests, paths: () => requests.map((request) => request.path) };
}

function routeReaches(conn: AccountConnection, route: DirectRouteStats["route"]): Promise<DirectRouteStats> {
  return routeStatsWhere(conn, (stats) => stats.route === route);
}

function routeStatsWhere(conn: AccountConnection, done: (stats: DirectRouteStats) => boolean): Promise<DirectRouteStats> {
  return new Promise((resolve) => {
    const current = conn.routeStats();
    if (current && done(current)) {
      resolve(current);
      return;
    }
    const unsubscribe = conn.subscribeRoute((stats) => {
      if (!done(stats)) return;
      unsubscribe();
      resolve(stats);
    });
  });
}

async function directFixture(options: { capabilities?: unknown } = {}) {
  const primitives = createNoisePrimitives();
  const hostKeys = await primitives.generateEphemeralKey();
  const deviceKeys = await primitives.generateEphemeralKey();
  const machine: AccountMachineView = {
    machineRecordId: "rec-direct",
    machineId: MACHINE_ID,
    displayName: "Desk",
    publicKey: "pub",
    attachPublicKey: toBase64(hostKeys.publicKey),
    relayOrigin: RELAY_URL,
    platform: "linux",
    online: true,
    enrollmentEpoch: "5",
    lastSeenAt: 0,
  };
  // One host session per offer, as the host issues a fresh session for each.
  const hosts: FakeDirectHost[] = [];
  const peers: FakePeerConnection[] = [];
  const relay = fakeRelay(options.capabilities ?? NEW_HOST_CAPABILITIES);
  const httpClose = vi.fn();
  const conn = createAccountConnection({
    relayUrl: RELAY_URL,
    accountSessionToken: "account-token",
    machine,
    deviceToken: "device-token",
    httpTransport: relay.transport,
    httpClose,
    attachKey: { publicKey: toBase64(deviceKeys.publicKey), privateKey: toBase64(deviceKeys.privateKey) },
    directPath: {
      createPeerConnection: fakePeerFactory((peer) => {
        peers.push(peer);
        peer.onAnswer = () => {
          const host = new FakeDirectHost({
            machineId: MACHINE_ID,
            enrollmentEpoch: "5",
            sessionId: DIRECT_SESSION_ID,
            keys: hostKeys,
            respond: (request) => httpJson(200, { route: "direct", line: request.split("\r\n")[0] }),
          });
          hosts.push(host);
          host.attach(peer.channel!);
          queueMicrotask(() => peer.channel!.open());
        };
      }),
    },
  });
  return { conn, hosts, peers, relay, httpClose, deviceKeys };
}

describe("WebRTC direct upgrade", () => {
  afterEach(() => {
    cleanup();
    remoteHostStore.reset();
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    localStorage.clear();
  });

  it("upgrade switches new requests to direct after attach", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    const { conn, hosts, peers, relay, httpClose, deviceKeys } = await directFixture();
    const host = () => hosts[0];

    const direct = await routeReaches(conn, "direct");
    expect(direct).toMatchObject({ machineId: MACHINE_ID, reason: null, attempts: 1, successes: 1 });
    expect(window.__ferryxRouteStats).toMatchObject({ route: "direct", machineId: MACHINE_ID });

    // Signalling rode the relay tunnel with the device bearer and the host's STUN servers.
    expect(relay.paths()).toEqual(["/api/v1/capabilities", WEBRTC_OFFER_PATH]);
    const offer = relay.requests[1];
    expect(offer.headers.Authorization).toBe("Bearer device-token");
    expect(Object.keys(offer.body as object).sort()).toEqual(["sdp", "sessionNonce"]);
    expect(peers[0].configuration.iceServers).toEqual([{ urls: STUN }]);
    expect(peers[0].channel).toMatchObject({ label: "ferryx", ordered: true });
    // The DataChannel attach proved this device's key against the pinned machine key.
    expect(host().initiatorKey).toEqual(deviceKeys.publicKey);
    expect(host().muxed).toBe(true);

    const response = await conn.transport.fetchLike("/api/v1/health", { headers: { Authorization: "Bearer device-token" } });
    expect(decodeJson(response)).toEqual({ route: "direct", line: "GET /api/v1/health HTTP/1.1" });
    expect(relay.paths()).not.toContain("/api/v1/health");

    // The relay tunnel is a hot standby for 60 s, then closes.
    await vi.advanceTimersByTimeAsync(DIRECT_RELAY_STANDBY_MS - 1);
    expect(httpClose).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(httpClose).toHaveBeenCalledTimes(1);
    expect(conn.isClosed).toBe(false);
    conn.close();
  });

  it("ice failure falls back to relay within 3s using fake timers", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    const { conn, peers, relay, httpClose } = await directFixture();
    await routeReaches(conn, "direct");

    const failedAt = Date.now();
    const fellBack = routeReaches(conn, "relay");
    peers[0].setIceState("failed");
    await vi.advanceTimersByTimeAsync(3000);
    const relayed = await fellBack;
    expect(relayed.changedAtMs - failedAt).toBeLessThanOrEqual(3000);
    expect(relayed).toMatchObject({ reason: "ice_failed", failures: { ice_failed: 1 } });
    expect(conn.routeStats()?.nextRetryAtMs).toBe(relayed.changedAtMs + DIRECT_RETRY_INITIAL_MS);
    expect(peers[0].closed).toBe(true);

    // The standby relay was still open, so new requests go straight back to it.
    const response = await conn.transport.fetchLike("/api/v1/health");
    expect(decodeJson(response)).toEqual({ route: "relay" });
    expect(relay.paths()).toContain("/api/v1/health");
    expect(httpClose).not.toHaveBeenCalled();

    // The direct path is retried after the backoff, on the same relay tunnel.
    await vi.advanceTimersByTimeAsync(DIRECT_RETRY_INITIAL_MS);
    await routeReaches(conn, "direct");
    expect(peers).toHaveLength(2);
    expect(conn.routeStats()).toMatchObject({ attempts: 2, successes: 2 });
    conn.close();
  });

  it("no offer when capability absent", async () => {
    const legacy: Record<string, unknown> = { ...NEW_HOST_CAPABILITIES };
    delete legacy.directWebRtcV1;
    delete legacy.stunServers;
    const { conn, peers, relay } = await directFixture({ capabilities: legacy });
    await routeStatsWhere(conn, (stats) => stats.reason === "unsupported");
    expect(relay.paths()).toEqual(["/api/v1/capabilities"]);
    expect(peers).toHaveLength(0);
    expect(conn.routeStats()?.route).toBe("relay");
    conn.close();
  });

  it("setting off disables upgrade", async () => {
    localStorage.setItem(REMOTE_DIRECT_PATH_STORAGE_KEY, "0");
    const { conn, peers, relay } = await directFixture();
    expect(conn.routeStats()).toMatchObject({ route: "relay", reason: "disabled" });
    expect(relay.paths()).toEqual([]);
    expect(peers).toHaveLength(0);

    // Turning it back on upgrades the live connection; turning it off again drops to the relay.
    localStorage.removeItem(REMOTE_DIRECT_PATH_STORAGE_KEY);
    conn.refreshDirectPath();
    await routeReaches(conn, "direct");
    localStorage.setItem(REMOTE_DIRECT_PATH_STORAGE_KEY, "0");
    conn.refreshDirectPath();
    expect(conn.routeStats()).toMatchObject({ route: "relay", reason: "disabled" });
    expect(peers[0].closed).toBe(true);
    conn.close();
  });

  it("no offer for PIN-paired client", async () => {
    // A PIN-paired host that advertises WebRTC, reached through the real app entry point: the
    // client reads its capabilities but never offers and never builds a peer connection.
    const PeerConnection = vi.fn();
    vi.stubGlobal("RTCPeerConnection", PeerConnection);
    class Socket {
      onopen: (() => void) | null = null;
      onclose: (() => void) | null = null;
      onerror: (() => void) | null = null;
      onmessage: (() => void) | null = null;
      readyState = 0;
      close = vi.fn();
      send = vi.fn();
      constructor(readonly url: string) {}
    }
    vi.stubGlobal("WebSocket", Socket);
    const urls: string[] = [];
    let capabilitiesFetched!: () => void;
    const capabilitiesRead = new Promise<void>((resolve) => {
      capabilitiesFetched = resolve;
    });
    vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input instanceof Request ? input.url : input);
      urls.push(url);
      if (url.includes("/api/v1/socket-ticket")) return Response.json({ ticket: "ticket", expiresAt: 9999999999 });
      if (url.includes("/api/v1/capabilities")) {
        capabilitiesFetched();
        return Response.json(NEW_HOST_CAPABILITIES);
      }
      return Response.json({ activeContext: { workspaceId: "workspace", sessionId: "terminal", terminalTabs: [] }, projects: [], sessions: [] });
    }));
    localStorage.setItem("ferryx_remote_token_host-pin", "pin-token");
    remoteHostStore.setHosts([{ hostId: "host-pin", name: "Desk", address: "http://192.168.1.20:8080", transport: "mdns", authStatus: "paired", online: true }]);
    await act(async () => {
      render(createElement(RemoteApp));
    });
    await act(async () => {
      remoteHostStore.setActiveHost("host-pin");
    });
    await act(async () => {
      await capabilitiesRead;
    });
    expect(urls.some((url) => url.startsWith("http://192.168.1.20:8080/api/v1/"))).toBe(true);
    expect(urls.filter((url) => url.includes(WEBRTC_OFFER_PATH))).toEqual([]);
    expect(PeerConnection).not.toHaveBeenCalled();
  });

  it("a route toggle during an attempt leaves exactly one live link", async () => {
    const opens: { resolve: () => void; link: DirectLink; close: ReturnType<typeof vi.fn>; closed: Promise<void> }[] = [];
    const switches: (DirectLink | null)[] = [];
    // Each event the test waits for resolves the next waiter registered for it.
    let onOpen: (() => void) | null = null;
    let onSwitch: (() => void) | null = null;
    const nextOpen = () => new Promise<void>((resolve) => {
      onOpen = resolve;
    });
    const nextSwitch = () => new Promise<void>((resolve) => {
      onSwitch = resolve;
    });
    let enabled = true;
    const controller = createDirectUpgradeController({
      machineId: MACHINE_ID,
      enabled: () => enabled,
      webRtcAvailable: () => true,
      readCapabilities: async () => ({ webRtc: true, stunServers: STUN }),
      openDirect: () => new Promise<DirectLink>((resolve) => {
        let markClosed!: () => void;
        const closed = new Promise<void>((done) => {
          markClosed = done;
        });
        const close = vi.fn(() => markClosed());
        const link: DirectLink = {
          transport: fakeRelay(null).transport,
          openWebSocket: vi.fn(),
          closed: new Promise<string>(() => {}),
          close,
        };
        opens.push({ resolve: () => resolve(link), link, close, closed });
        onOpen?.();
      }),
      onSwitch: (link) => {
        switches.push(link);
        onSwitch?.();
      },
    });
    const firstOpen = nextOpen();
    controller.start();
    await firstOpen;
    expect(opens).toHaveLength(1);
    // Off then on while the first offer is still in flight starts a second attempt.
    const secondOpen = nextOpen();
    enabled = false;
    controller.refresh();
    enabled = true;
    controller.refresh();
    await secondOpen;
    expect(opens).toHaveLength(2);

    const switched = nextSwitch();
    opens[1].resolve();
    await switched;
    expect(controller.link).toBe(opens[1].link);
    opens[0].resolve();
    await opens[0].closed;
    expect(opens[0].close).toHaveBeenCalledTimes(1);
    expect(controller.link).toBe(opens[1].link);
    expect(opens[1].close).not.toHaveBeenCalled();
    expect(switches).toEqual([opens[1].link]);
    controller.dispose();
    expect(opens[1].close).toHaveBeenCalledTimes(1);
  });

  it("retries a failed capabilities read on the backoff", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    const readCapabilities = vi.fn()
      .mockRejectedValueOnce(new attachTunnelModule.TunnelError("CAPABILITIES_UNAVAILABLE", "HTTP 401", 401))
      .mockResolvedValue({ webRtc: false, stunServers: [] });
    const controller = createDirectUpgradeController({
      machineId: MACHINE_ID,
      webRtcAvailable: () => true,
      readCapabilities,
      openDirect: vi.fn(),
    });
    controller.start();
    await vi.advanceTimersByTimeAsync(0);
    expect(controller.stats().reason).toBe("capabilities_failed");
    expect(controller.stats().reasonDetail).toBe("CAPABILITIES_UNAVAILABLE status=401");
    expect(controller.stats().nextRetryAtMs).toBe(Date.now() + DIRECT_RETRY_INITIAL_MS);
    await vi.advanceTimersByTimeAsync(DIRECT_RETRY_INITIAL_MS);
    expect(readCapabilities).toHaveBeenCalledTimes(2);
    expect(controller.stats().reason).toBe("unsupported");
    expect(controller.stats().reasonDetail).toBeNull();
    controller.dispose();
  });

  it("legacy capabilities parser ignores directWebRtcV1 and stunServers", async () => {
    // The released parser reads a new host's capabilities and the attach proceeds as before.
    const origins = await fetchCapabilitiesPublishedOrigins(
      async () => ({ status: 200, body: JSON.stringify(NEW_HOST_CAPABILITIES) }),
      new AbortController().signal,
    );
    expect(origins).toEqual([{ kind: "lan", origin: "http://192.168.1.20:8080", observedAt: 1 }]);
  });

  it("closes the direct link when closed resolves so peer resources are released", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    let resolveClosed!: (reason: string) => void;
    const close = vi.fn();
    const link: DirectLink = {
      transport: fakeRelay(null).transport,
      openWebSocket: vi.fn(),
      closed: new Promise<string>((resolve) => {
        resolveClosed = resolve;
      }),
      close,
    };
    const switches: (DirectLink | null)[] = [];
    const controller = createDirectUpgradeController({
      machineId: MACHINE_ID,
      webRtcAvailable: () => true,
      readCapabilities: async () => ({ webRtc: true, stunServers: STUN }),
      openDirect: vi.fn(async () => link),
      onSwitch: (next) => switches.push(next),
    });

    controller.start();
    await vi.advanceTimersByTimeAsync(0);
    expect(controller.link).toBe(link);
    expect(close).not.toHaveBeenCalled();

    // Simulate a mux-side close resolving `opened.closed` while the peer connection is still open.
    resolveClosed("channel_closed");
    await vi.advanceTimersByTimeAsync(0);
    expect(controller.link).toBeNull();
    expect(switches).toEqual([link, null]);
    expect(close).toHaveBeenCalledTimes(1);
    expect(controller.stats()).toMatchObject({ route: "relay", reason: "channel_closed" });
    controller.dispose();
  });

  it("resets retry backoff when direct path is disabled and re-enabled", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    let enabled = true;
    const openDirect = vi.fn(async () => {
      throw new DirectPathError("ice_failed", "ice failed");
    });
    const controller = createDirectUpgradeController({
      machineId: MACHINE_ID,
      enabled: () => enabled,
      webRtcAvailable: () => true,
      readCapabilities: async () => ({ webRtc: true, stunServers: STUN }),
      openDirect,
    });

    controller.start();
    await vi.advanceTimersByTimeAsync(0);
    expect(controller.stats().reason).toBe("ice_failed");
    expect(controller.stats().nextRetryAtMs).toBe(Date.now() + DIRECT_RETRY_INITIAL_MS);

    // Second failure doubles the backoff to 2x initial.
    await vi.advanceTimersByTimeAsync(DIRECT_RETRY_INITIAL_MS);
    expect(controller.stats().nextRetryAtMs).toBe(Date.now() + DIRECT_RETRY_INITIAL_MS * 2);

    // User toggles Relay -> Auto: backoff resets back to the initial interval.
    enabled = false;
    controller.refresh();
    expect(controller.stats().reason).toBe("disabled");
    enabled = true;
    controller.refresh();
    await vi.advanceTimersByTimeAsync(0);
    expect(controller.stats().nextRetryAtMs).toBe(Date.now() + DIRECT_RETRY_INITIAL_MS);
    controller.dispose();
  });
});

describe("terminal reconnect across a route switch", () => {
  const RELAY_ORIGIN = "https://relay.example.test";

  class FakeSocket {
    readyState = 0;
    readonly closes: [number | undefined, string | undefined][] = [];
    private markClosed!: () => void;
    /** Resolves on the first `close()` call. */
    readonly closed = new Promise<void>((resolve) => {
      this.markClosed = resolve;
    });
    binaryType = "arraybuffer";
    onopen: ((event?: unknown) => void) | null = null;
    onmessage: ((event: { data: unknown }) => void) | null = null;
    onerror: ((event?: unknown) => void) | null = null;
    onclose: ((event?: unknown) => void) | null = null;
    send = vi.fn();
    close(code?: number, reason?: string) {
      this.closes.push([code, reason]);
      this.markClosed();
      if (this.readyState === 3) return;
      this.readyState = 3;
      this.onclose?.({ code: code ?? 1000, reason: reason ?? "", wasClean: true });
    }
  }

  type WriteFrame = { type: "remoteWrite"; generation: string; data: string; inputSeq?: number };

  function writes(ws: FakeSocket): WriteFrame[] {
    return ws.send.mock.calls
      .map(([data]) => (typeof data === "string" ? JSON.parse(data) : null))
      .filter((frame): frame is WriteFrame => frame?.type === "remoteWrite");
  }

  function attach(ws: FakeSocket, generation: string) {
    act(() => {
      ws.readyState = 1;
      ws.onopen?.();
      ws.onmessage?.({ data: JSON.stringify({ type: "remoteStatus", state: "connected", generation, capabilities: ["inputAckV1"], ptyIncarnation: "inc-1", inputEpoch: 1 }) });
      ws.onmessage?.({ data: JSON.stringify({ type: "grid", cols: 80, rows: 20, cursor: { x: 0, y: 0, visible: false, blinking: false, wideTail: false, visualStyle: "block" }, lines: [] }) });
    });
  }

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("terminal sockets reconnect with last seq on switch", async () => {
    vi.useFakeTimers();
    // The relay path: one allocated session and one tunnel per socket.
    let sessions = 0;
    vi.stubGlobal("fetch", vi.fn(async () => new Response(JSON.stringify({ sessionId: `sess-${++sessions}` }), { status: 200 })));
    const relaySockets: { path: string; socket: FakeSocket }[] = [];
    let relayOpened!: () => void;
    const relayOpen = new Promise<void>((resolve) => {
      relayOpened = resolve;
    });
    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async () => ({
      transport: {
        fetchLike: vi.fn(),
        openWebSocket: vi.fn(async (path: string) => {
          const socket = new FakeSocket();
          relaySockets.push({ path, socket });
          relayOpened();
          return socket as unknown as TunnelWebSocket;
        }),
        close: vi.fn(),
      },
      close: vi.fn(),
    }));

    const directSockets: { path: string; headers?: Record<string, string>; socket: FakeSocket }[] = [];
    let openLink!: (link: DirectLink) => void;
    let directOpened!: () => void;
    const directOpen = new Promise<void>((resolve) => {
      directOpened = resolve;
    });
    const link: DirectLink = {
      transport: fakeRelay(null).transport,
      openWebSocket: vi.fn(async (path: string, headers?: Record<string, string>) => {
        const socket = new FakeSocket();
        directSockets.push({ path, headers, socket });
        directOpened();
        return socket as unknown as TunnelWebSocket;
      }),
      closed: new Promise<string>(() => {}),
      close: vi.fn(),
    };
    const conn = createAccountConnection({
      relayUrl: RELAY_ORIGIN,
      accountSessionToken: "account-token",
      machine: {
        machineRecordId: "rec", machineId: MACHINE_ID, displayName: "Desk", publicKey: "pub",
        attachPublicKey: "attach-pub", relayOrigin: RELAY_ORIGIN, platform: "linux", online: true,
        enrollmentEpoch: "1", lastSeenAt: 0,
      },
      deviceToken: "device-token",
      httpTransport: fakeRelay(NEW_HOST_CAPABILITIES).transport,
      httpClose: vi.fn(),
      attachKey: { publicKey: "device-pub", privateKey: "device-priv" },
      directPath: { openDirect: () => new Promise<DirectLink>((resolve) => { openLink = resolve; }) },
    });

    render(createElement(RemoteTerminal, {
      sessionId: "seq",
      token: "unused",
      createWebSocket: (path: string) => conn.openWebSocket(path),
    }));
    await act(async () => {
      await relayOpen;
    });
    expect(relaySockets).toHaveLength(1);
    const relayed = relaySockets[0];
    attach(relayed.socket, "g1");
    fireEvent.keyDown(screen.getByTestId("remote-terminal-grid"), { key: "a" });
    const sent = writes(relayed.socket);
    expect(sent).toMatchObject([{ data: "a", inputSeq: 1 }]);

    // The direct path authenticates: the relayed terminal socket is closed for a redial...
    await act(async () => {
      openLink(link);
      await relayed.socket.closed;
    });
    expect(relayed.socket.closes).toEqual([[ROUTE_SWITCH_CLOSE_CODE, ROUTE_SWITCH_CLOSE_REASON]]);
    // ...and the terminal's own backoff redial reaches the direct path with the same socket path.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
      await directOpen;
    });
    expect(directSockets).toHaveLength(1);
    expect(directSockets[0].path).toBe(relayed.path);
    expect(directSockets[0].headers).toEqual({ Authorization: "Bearer device-token" });

    // The unacknowledged input replays on the direct socket with its original sequence number.
    attach(directSockets[0].socket, "g2");
    expect(writes(directSockets[0].socket)).toEqual(sent.map((frame) => ({ ...frame, generation: "g2" })));
    expect(relaySockets).toHaveLength(1);
    conn.close();
  });
});
