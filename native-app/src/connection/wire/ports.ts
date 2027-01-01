import type { ClockPort, FetchPort, TunnelCryptoPort } from "../../../../packages/remote-core/src/ports";
import { createRelayE2E, type OpenRelayE2ETransportParams, type RelayE2EConnection } from "../../../../packages/remote-core/src/relayE2E";
import type { CreatePeerConnection } from "../../../../packages/remote-core/src/webrtcCarrier";

import { ConnectionError } from "../faults";
import type { AccountSession, AppStatePort, PhoneAccess, HostMemory, RoutePreferences } from "../types";
import type { AccountComputer } from "./accountApi";
import { dialError, HANDSHAKE_TIMEOUT_MS, transportOf, type TunnelCore } from "./tunnels";

export interface WirePorts {
  core: TunnelCore;
  clock: ClockPort;
  crypto: TunnelCryptoPort;
  fetch: FetchPort;
  app: AppStatePort;
  access: PhoneAccess;
  hosts: HostMemory;
  /** The account's computers, shared by every connection; `fresh` takes no answer of before. */
  computers(session: AccountSession, signal: AbortSignal, fresh?: boolean): Promise<AccountComputer[]>;
  preferences(hostId: string): RoutePreferences;
  /** Absent on a phone without WebRTC; the relay then carries everything. */
  createPeerConnection?: CreatePeerConnection;
  clientBuild: string;
  warn(message: string): void;
}

/** Waits for the body of an answer too, but not longer than the request may last. */
async function whole(response: Response, signal: AbortSignal | null | undefined): Promise<Response> {
  let stop = () => {};
  const aborted = new Promise<null>((resolve) => {
    stop = () => resolve(null);
  });
  signal?.addEventListener("abort", stop, { once: true });
  // The status of an answer counts even if its body is lost on the way.
  const body = await Promise.race([response.text().catch(() => ""), aborted]);
  signal?.removeEventListener("abort", stop);
  if (signal?.aborted) throw new TypeError("the body did not arrive in time");
  return new Response(body || null, { status: response.status, headers: response.headers });
}

/**
 * Expo's fetch has an error class of its own for a host that does not answer, and the relay code
 * passes over such a host by the TypeError that the standard asks for. It also answers before the
 * body is there, which would leave the body without the deadline of the request.
 */
export function standardErrors(fetch: FetchPort): FetchPort {
  return async (url, init) => {
    try {
      return await whole(await fetch(url, init), init?.signal);
    } catch (error) {
      if (error instanceof TypeError || init?.signal?.aborted) throw error;
      throw new TypeError("the request got no answer");
    }
  };
}

/** Rust holds the phone's private key, so nothing here has one to give. */
const KEY_IN_RUST = { publicKey: "", privateKey: "" };

const noPlainPath = (): never => {
  throw new ConnectionError("E2E_REQUIRED", "a computer is reached through its encrypted tunnel only");
};

/** A relay path that tells its owner when one of its tunnels failed. */
export interface RelayPath extends RelayE2EConnection {
  onBroken?: () => void;
}

/** An encrypted relay path. It is dialed by its first request. */
export function openRelay(ports: WirePorts, params: Omit<OpenRelayE2ETransportParams, "attachKey">): RelayPath {
  const client = createRelayE2E<never>({
    clock: ports.clock,
    fetch: (url, init) => ports.fetch(url, init),
    clientBuild: () => ports.clientBuild,
    async openTunnel({ relayOrigin, machineId, enrollmentEpoch, machineAttachPublicKey, sessionId, signal, onSilent }) {
      const tunnel = await ports.core
        .openTunnel(
          { relayOrigin, machineId, sessionId, enrollmentEpoch: String(enrollmentEpoch), pinnedMachineAttachPublicKey: machineAttachPublicKey },
          { timeoutMs: HANDSHAKE_TIMEOUT_MS, signal },
        )
        .catch((error: unknown) => {
          throw dialError(error);
        });
      return transportOf(tunnel, ports, onSilent, () => path.onBroken?.());
    },
    // The package can also talk to a host without a tunnel. This app never does.
    fetchWithDeadline: async () => noPlainPath(),
    apiUrl: noPlainPath,
    pageOrigin: () => null,
    ticketedSocketUrl: async () => noPlainPath(),
    ticketRefusalStatus: () => null,
    openSocket: noPlainPath,
  });
  const path: RelayPath = client.openRelayE2ETransport({ ...params, attachKey: KEY_IN_RUST });
  return path;
}
