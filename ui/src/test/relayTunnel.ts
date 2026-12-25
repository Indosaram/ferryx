import { vi } from "vitest";
import * as accountAttach from "../remote/accountAttach";
import type { FetchLikeInit, TunnelResponse, TunnelWebSocket } from "../remote/attachTunnel";
import * as relayE2E from "../remote/relayE2E";

export const RELAY_ATTACH_INFO = { attachPublicKey: "machine-attach-key", enrollmentEpoch: "1" };

export type StubRelayTunnel = ReturnType<typeof relayTunnel>;

/** One connection over a host's tunnel: what it carries is recorded per host, being closed is its own. */
function relayConnection({ fetchLike, openWebSocket }: StubRelayTunnel) {
  let closed = false;
  return {
    fetchLike,
    openWebSocket,
    close: () => {
      closed = true;
    },
    get isClosed() {
      return closed;
    },
  };
}

/**
 * Relay `/host/` traffic only travels inside the Noise IK tunnel. This stands in for that tunnel:
 * what it carries is answered by the test's stubbed `fetch` and `WebSocket` at the host's base URL,
 * and each tunnel records exactly what was sent through it.
 */
function relayTunnel(base: string) {
  return {
    fetchLike: vi.fn(async (pathAndQuery: string, init?: FetchLikeInit): Promise<TunnelResponse> => {
      const response = await fetch(`${base}${pathAndQuery}`, {
        method: init?.method,
        headers: init?.headers,
        body: init?.body as BodyInit | undefined,
        signal: init?.signal,
      });
      const headers: Record<string, string> = {};
      response.headers?.forEach((value, key) => {
        headers[key] = value;
      });
      // Suites answer with either a real Response or a double that only offers `text()`.
      const body = typeof response.arrayBuffer === "function"
        ? new Uint8Array(await response.arrayBuffer())
        : new TextEncoder().encode(await response.text());
      return { status: response.status, headers, body };
    }),
    openWebSocket: vi.fn(async (pathAndQuery: string, _headers?: Record<string, string>) =>
      new WebSocket(`${base.replace(/^http/, "ws")}${pathAndQuery}`) as unknown as TunnelWebSocket),
  };
}

export function stubRelayTunnels() {
  const byMachine = new Map<string, StubRelayTunnel>();
  const tunnel = (relayOrigin: string, machineId: string): StubRelayTunnel => {
    let existing = byMachine.get(machineId);
    if (!existing) {
      existing = relayTunnel(`${relayOrigin}/host/${encodeURIComponent(machineId)}`);
      byMachine.set(machineId, existing);
    }
    return existing;
  };
  vi.spyOn(accountAttach, "getOrCreateAttachKey").mockResolvedValue({ publicKey: "attach-pk", privateKey: "attach-sk" });
  const open = vi.spyOn(relayE2E, "openRelayE2ETransport").mockImplementation((params) =>
    relayConnection(tunnel(params.relayOrigin, params.machineId)));
  return {
    open,
    /** Opens a host's tunnel without the app, for a component rendered on its own. */
    register(relayOrigin: string, machineId: string): () => void {
      const base = `${relayOrigin}/host/${encodeURIComponent(machineId)}`;
      return relayE2E.registerRelayE2E(base, relayConnection(tunnel(relayOrigin, machineId)));
    },
    of(machineId: string): StubRelayTunnel {
      const opened = byMachine.get(machineId);
      if (!opened) throw new Error(`No relay tunnel was opened for ${machineId}`);
      return opened;
    },
  };
}
