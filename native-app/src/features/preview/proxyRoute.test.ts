import { SESSION } from "../../connection/testing/fakes";
import type { PairedComputer } from "../../connection/types";
import { proxyRouteTo } from "./proxyRoute";

const actualReference = jest.requireActual<typeof import("./reference")>("./reference");
let mockDialRelay: typeof actualReference.dialRelay | null = null;
jest.mock("./reference", () => ({
  ...jest.requireActual<typeof import("./reference")>("./reference"),
  dialRelay: (...args: Parameters<typeof actualReference.dialRelay>) => (mockDialRelay ?? actualReference.dialRelay)(...args),
}));

const MACHINE = { machineId: "m", attachPublicKey: "key-m", enrollmentEpoch: 3 };
const signal = new AbortController().signal;

function service(machines: unknown) {
  const calls: { url: string; bearer: string | null; redirect: string | undefined }[] = [];
  const fetch = jest.fn(async (url: string, init: RequestInit = {}) => {
    calls.push({ url, bearer: new Headers(init.headers).get("authorization"), redirect: init.redirect });
    return new Response(JSON.stringify(url.endsWith("/machines") ? machines : { sessionId: "session-9" }));
  });
  return { calls, ports: { fetch: fetch as unknown as typeof globalThis.fetch, session: () => SESSION } };
}

test("a computer of the account is reached with its key and a new relay session", async () => {
  const { calls, ports } = service([{ machineId: "other", attachPublicKey: "key-other", enrollmentEpoch: 1 }, MACHINE]);
  expect(await proxyRouteTo(ports, { kind: "account", machineId: "m", name: "Mac" }, "relay", signal)).toEqual({
    machineId: "m",
    sessionId: "session-9",
    enrollmentEpoch: "3",
    pinnedMachineAttachPublicKey: "key-m",
    relayOrigin: "https://relay.test",
    directWsUrl: undefined,
  });
  expect(calls.every(({ bearer, redirect }) => bearer === `Bearer ${SESSION.token}` && redirect === "error")).toBe(true);
});

test("a computer whose key the service does not name is not dialed", async () => {
  const { calls, ports } = service([{ machineId: "m", enrollmentEpoch: 3 }]);
  await expect(proxyRouteTo(ports, { kind: "account", machineId: "m", name: "Mac" }, "relay", signal)).rejects.toMatchObject({ code: "MEDIA_ROUTE_UNAVAILABLE" });
  expect(calls).toHaveLength(1);
});

const PAIRED: PairedComputer = { hostId: "h", machineId: "m", deviceToken: "device-1", hints: [], attachPublicKey: "key-m", enrollmentEpoch: "3", relayOrigin: "https://relay.test", lastRoute: { kind: "lan", url: "ws://192.168.0.5:4000/attach" } } as unknown as PairedComputer;

test("a direct connection gives the proxy the same direct address and asks no relay", async () => {
  const { calls, ports } = service([]);
  expect(await proxyRouteTo(ports, { kind: "paired", computer: PAIRED, name: "Mac" }, "lan", signal)).toMatchObject({ sessionId: "direct", directWsUrl: "ws://192.168.0.5:4000/attach", pinnedMachineAttachPublicKey: "key-m" });
  expect(calls).toEqual([]);
});

test("before any address is stored, the best published one of the same kind is used", async () => {
  const { calls, ports } = service([]);
  const hints: PairedComputer["hints"] = [
    { type: "lan", url: "http://192.168.0.7:4000", priority: 10 },
    { type: "lan", url: "http://192.168.0.8:4000", priority: 30 },
    { type: "tailscale", url: "http://100.64.0.1:4000", priority: 90 },
  ];
  const fresh: PairedComputer = { ...PAIRED, lastRoute: undefined, hints };
  expect(await proxyRouteTo(ports, { kind: "paired", computer: fresh, name: "Mac" }, "lan", signal)).toMatchObject({ sessionId: "direct", directWsUrl: "ws://192.168.0.8:4000" });
  expect(calls).toEqual([]);
});

test("a paired computer over the relay is dialed with its own token", async () => {
  const { calls, ports } = service([]);
  expect(await proxyRouteTo(ports, { kind: "paired", computer: PAIRED, name: "Mac" }, "relay", signal)).toMatchObject({ sessionId: "session-9", relayOrigin: "https://relay.test", directWsUrl: undefined });
  expect(calls.map(({ bearer }) => bearer)).toEqual(["Bearer device-1"]);
});

test("a pairing without a key is refused before anything is sent", async () => {
  const { calls, ports } = service([]);
  await expect(proxyRouteTo(ports, { kind: "paired", computer: { ...PAIRED, attachPublicKey: undefined } as PairedComputer, name: "Mac" }, "relay", signal)).rejects.toMatchObject({ code: "REPAIR_REQUIRED" });
  expect(calls).toEqual([]);
});

test("aborting the caller signal cancels relay allocation even when dialRelay passes an attempt signal", async () => {
  const caller = new AbortController();
  const attempt = new AbortController();
  let fetchSignal: AbortSignal | null | undefined;
  const fetch = jest.fn(async (_url: string, init: RequestInit = {}) => {
    fetchSignal = init.signal;
    caller.abort();
    return new Response(JSON.stringify({ sessionId: "session-9" }));
  });
  mockDialRelay = (async (options) => {
    const answer = await options.allocate(options.relayOrigin, attempt.signal);
    return options.open(options.relayOrigin, answer.sessionId);
  }) as typeof actualReference.dialRelay;
  try {
    await expect(
      proxyRouteTo({ fetch: fetch as unknown as typeof globalThis.fetch, session: () => SESSION }, { kind: "paired", computer: PAIRED, name: "Mac" }, "relay", caller.signal),
    ).rejects.toThrow();
    expect(fetchSignal?.aborted).toBe(true);
  } finally {
    mockDialRelay = null;
  }
});
