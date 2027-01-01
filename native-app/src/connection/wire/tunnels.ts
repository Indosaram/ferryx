// Tunnels of the Rust core as the transports of packages/remote-core.
import { tunnelByteStream } from "../../../modules/ferryx-core/src/remoteCore";
import type { FerryxCore, FerryxTunnel } from "../../../modules/ferryx-core/src/core";
import type { ClockPort, TunnelCryptoPort } from "../../../../packages/remote-core/src/ports";
import type { TunnelByteStream, TunnelTransport } from "../../../../packages/remote-core/src/tunnel";
import { createTunnelTransport } from "../../../../packages/remote-core/src/tunnelTransport";

import { ConnectionError } from "../faults";

/** As long as the current app gives one handshake. */
export const HANDSHAKE_TIMEOUT_MS = 10_000;

export type TunnelCore = Pick<FerryxCore, "openTunnel" | "openTunnelOver" | "probeDirectRoute" | "attachPublicKey" | "forgetMachineKey">;

export interface TunnelPorts {
  core: TunnelCore;
  clock: ClockPort;
  crypto: TunnelCryptoPort;
}

export interface OpenedTransport {
  transport: TunnelTransport;
  close(): void;
}

/**
 * A tunnel whose end is known while nobody reads it. An idle HTTP tunnel is not read between two
 * requests, and a relay drops it after two minutes: without the read ahead the next request
 * would be written into it and fail instead of opening a new one. One read is outstanding at most.
 * `onBroken` is for a stream that failed; one the relay finished is no sign of trouble.
 */
export function watchedStream(tunnel: FerryxTunnel, onBroken: () => void = () => {}): TunnelByteStream {
  const stream = tunnelByteStream(tunnel);
  let over = false;
  const pull = (): Promise<Uint8Array> => {
    const next = stream.read();
    next.then(
      (bytes) => void (over ||= bytes.length === 0),
      () => {
        if (over) return;
        over = true;
        onBroken();
      },
    );
    return next;
  };
  let ahead = pull();
  return {
    async read() {
      const bytes = await ahead;
      if (bytes.length > 0) ahead = pull();
      return bytes;
    },
    write: (bytes) => stream.write(bytes),
    close() {
      over = true;
      tunnel.close().catch(() => {});
    },
    get isClosed() {
      return over || stream.isClosed === true;
    },
  };
}

/**
 * The transport of a tunnel. Its sockets are always watched for silence: a phone that changed
 * networks or slept holds sockets that are dead and never say so.
 */
export function transportOf(tunnel: FerryxTunnel, ports: TunnelPorts, onSilent: () => void = () => {}, onBroken?: () => void): OpenedTransport {
  const transport = createTunnelTransport(watchedStream(tunnel, onBroken), { crypto: ports.crypto, clock: ports.clock, onSilent });
  return { transport, close: () => transport.close() };
}

/** What `dialRelay` reads in a failed dial, for the two codes Rust has its own names for. */
const DIAL_CODES: Readonly<Record<string, string>> = { UNREACHABLE: "WEBSOCKET_ERROR", TIMEOUT: "HANDSHAKE_TIMEOUT" };

/** Renames a failed relay handshake so that a home relay that does not answer is passed over. */
export function dialError(error: unknown): unknown {
  const code = (error as { code?: unknown } | null)?.code;
  const known = typeof code === "string" ? DIAL_CODES[code] : undefined;
  return known ? new ConnectionError(known, "the relay session did not open") : error;
}
