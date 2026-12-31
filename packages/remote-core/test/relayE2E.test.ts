import { createRelayE2E, RELAY_E2E_AWARE_HEADER, type OpenTunnelParams, type RelayE2EPorts } from "../src/relayE2E";
import { manualClock, StatefulClock } from "./manualClock";

const RELAY = "https://relay.example.test";

/** Ports that fail the test when a request leaves without a tunnel. */
function setup(overrides: Partial<RelayE2EPorts<string>> = {}) {
  const network: string[] = [];
  const refuse = async (url: string): Promise<never> => {
    network.push(url);
    throw new Error(`unexpected request to ${url}`);
  };
  const relay = createRelayE2E<string>({
    clock: manualClock(),
    fetch: refuse,
    fetchWithDeadline: refuse,
    apiUrl: (baseUrl, path) => `${baseUrl}${path}`,
    pageOrigin: () => null,
    ticketedSocketUrl: refuse,
    ticketRefusalStatus: () => null,
    openSocket: (url) => url,
    openTunnel: async () => {
      throw new Error("unexpected attach");
    },
    clientBuild: () => "test-build",
    ...overrides,
  });
  return { relay, network };
}

describe("relay client ports", () => {
  it("sends nothing to a relay host path without a registered tunnel", async () => {
    const { relay, network } = setup();
    for (const base of [`${RELAY}/host/m1`, `${RELAY}/%68ost/m1`, `${RELAY}//host/m1`]) {
      await expect(relay.remoteFetch(base, "/api/v1/sessions")).rejects.toMatchObject({ code: "REPAIR_REQUIRED" });
      await expect(relay.remoteOpenSocket(base, "/api/v1/terminal/s1", "token")).rejects.toMatchObject({ code: "REPAIR_REQUIRED" });
    }
    await expect(relay.remoteFetchE2E("https://192.168.0.10", "/api/v1/mail")).rejects.toMatchObject({ code: "E2E_CHANNEL_REQUIRED" });
    expect(network).toEqual([]);
  });

  it("opens the app's socket on the ticketed URL and maps a 426 ticket refusal", async () => {
    const { relay } = setup({ ticketedSocketUrl: async (base, path) => `${base.replace("https", "wss")}${path}?ticket=t` });
    expect(await relay.remoteOpenSocket("https://192.168.0.10", "/api/v1/terminal/s1?cols=80", "token"))
      .toBe("wss://192.168.0.10/api/v1/terminal/s1?ticket=t&cols=80");

    const refused = setup({ ticketRefusalStatus: () => 426 });
    await expect(refused.relay.remoteOpenSocket("https://192.168.0.10", "/api/v1/terminal/s1", "token"))
      .rejects.toMatchObject({ code: "REPAIR_REQUIRED" });
  });

  it("calls fetch and openTunnel on the object that supplies them", async () => {
    const supplier = () => ({
      calls: [] as string[],
      async fetch(url: string) {
        this.calls.push(url);
        return new Response(JSON.stringify({ sessionId: "s1" }), { status: 200, headers: { [RELAY_E2E_AWARE_HEADER]: "1" } });
      },
      async openTunnel(params: OpenTunnelParams): Promise<never> {
        this.calls.push(params.sessionId);
        throw new Error("attach refused");
      },
    });
    const allocation = `${RELAY}/api/v1/attach/session?e2e=1`;
    const connect = { relayOrigin: RELAY, machineId: "m1", enrollmentEpoch: "1", machineAttachPublicKey: "machine-key", bearer: "device-token" };
    const attachKey = { publicKey: "pub", privateKey: "priv" };

    const ports = Object.assign(supplier(), {
      clock: new StatefulClock(70),
      fetchWithDeadline: async () => new Response(null),
      apiUrl: (baseUrl: string, path: string) => `${baseUrl}${path}`,
      pageOrigin: () => null,
      ticketedSocketUrl: async () => "",
      ticketRefusalStatus: () => null,
      openSocket: (url: string) => url,
      clientBuild: () => "test-build",
    });
    const relay = createRelayE2E<string>(ports);
    await expect(relay.openRelayE2ETransport({ ...connect, attachKey }).fetchLike("/api/v1/sessions")).rejects.toThrow("attach refused");
    expect(ports.calls).toEqual([allocation, "s1"]);
    expect(await relay.allocateE2ESession(RELAY, "device-token", "m1")).toMatchObject({ sessionId: "s1" });

    const deps = supplier();
    await expect(relay.openRelayE2ETransport({ ...connect, attachKey, deps }).fetchLike("/api/v1/sessions")).rejects.toThrow("attach refused");
    expect(deps.calls).toEqual([allocation, "s1"]);
  });

  it("asks an offline machine again only after the backoff on the injected clock", async () => {
    const clock = manualClock();
    let posts = 0;
    const { relay } = setup({
      clock,
      fetch: async () => {
        posts += 1;
        return new Response(JSON.stringify({ code: "MACHINE_OFFLINE" }), { status: 503 });
      },
    });
    const transport = relay.openRelayE2ETransport({
      relayOrigin: RELAY,
      machineId: "m1",
      enrollmentEpoch: "1",
      machineAttachPublicKey: "machine-key",
      attachKey: { publicKey: "pub", privateKey: "priv" },
      bearer: "device-token",
    });
    const request = () => transport.fetchLike("/api/v1/sessions");
    await expect(request()).rejects.toMatchObject({ code: "MACHINE_OFFLINE" });
    clock.advance(1_999);
    await expect(request()).rejects.toMatchObject({ code: "MACHINE_OFFLINE" });
    expect(posts).toBe(1);
    clock.advance(1);
    await expect(request()).rejects.toMatchObject({ code: "MACHINE_OFFLINE" });
    expect(posts).toBe(2);
  });
});
