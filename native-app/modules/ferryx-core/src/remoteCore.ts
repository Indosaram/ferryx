// The ports packages/remote-core asks its host app for, from this module. Types only are taken from
// the package, so it adds nothing to a bundle that does not use it.
import type { NativeDirectProbe } from "../../../../packages/remote-core/src/nativeDirectRoute";
import type { TunnelCryptoPort } from "../../../../packages/remote-core/src/ports";
import type { TunnelByteStream, TunnelCarrier } from "../../../../packages/remote-core/src/tunnel";

import { FerryxCoreError, type FerryxCore, type FerryxTunnel, type NativeByteCarrier } from "./core";

/** A tunnel is the package's byte stream as it is. */
export const tunnelByteStream = (tunnel: FerryxTunnel): TunnelByteStream => tunnel;

/** What the platform supplies for the crypto port: Hermes has no WebCrypto. */
export interface PlatformCrypto {
  /** At most 1024 bytes a call. */
  getRandomBytes(length: number): Uint8Array;
  sha1(data: Uint8Array): Promise<ArrayBuffer>;
}

export function tunnelCryptoPort(platform: PlatformCrypto): TunnelCryptoPort {
  return {
    randomBytes(length) {
      const bytes = new Uint8Array(length);
      for (let offset = 0; offset < length; offset += 1024) {
        bytes.set(platform.getRandomBytes(Math.min(1024, length - offset)), offset);
      }
      return bytes;
    },
    sha1: async (data) => new Uint8Array(await platform.sha1(data)),
  };
}

export function nativeDirectProbe(core: Pick<FerryxCore, "probeDirectRoute">): NativeDirectProbe {
  return async (request, signal) => {
    if (signal.aborted) return { ok: false, code: "TIMEOUT" };
    try {
      return { ok: true, ...(await core.probeDirectRoute(request)) };
    } catch (error) {
      if (!(error instanceof FerryxCoreError)) throw error;
      return { ok: false, code: error.code };
    }
  };
}

/** Bytes a carrier may hold before Rust has taken them; a tunnel cannot slow a data channel down. */
export const MAX_CARRIER_QUEUE_BYTES = 32 * 1024 * 1024;

/**
 * Lends one of the package's carriers (a WebRTC data channel) to Rust, which runs the handshake and
 * the encryption over it. Rust closes it when the tunnel ends or does not open.
 */
export function byteCarrier(carrier: TunnelCarrier, maxQueuedBytes = MAX_CARRIER_QUEUE_BYTES): NativeByteCarrier {
  const queue: ArrayBuffer[] = [];
  let queuedBytes = 0;
  let closed = false;
  let waiting: ((bytes: ArrayBuffer | undefined) => void) | null = null;
  let markOpen: () => void = () => {};
  const opened = new Promise<void>((resolve) => {
    markOpen = resolve;
  });

  const end = () => {
    if (closed) return;
    closed = true;
    markOpen();
    waiting?.(undefined);
    waiting = null;
  };
  const close = () => {
    end();
    carrier.close();
  };

  carrier.listen({
    open: () => markOpen(),
    message(data) {
      if (closed) return;
      // The attach channel is binary; text means this is not the peer we think it is.
      if (typeof data === "string") return close();
      if (waiting) {
        waiting(data);
        waiting = null;
        return;
      }
      queuedBytes += data.byteLength;
      if (queuedBytes > maxQueuedBytes) return close();
      queue.push(data);
    },
    error: () => {},
    close: () => end(),
  });

  return {
    receive() {
      const next = queue.shift();
      if (next) {
        queuedBytes -= next.byteLength;
        return Promise.resolve(next);
      }
      if (closed) return Promise.resolve(undefined);
      return new Promise((resolve) => {
        waiting = resolve;
      });
    },
    async send(bytes) {
      await opened;
      if (closed) throw new FerryxCoreError("UNREACHABLE", "the carrier is closed");
      carrier.send(new Uint8Array(bytes));
      await carrier.drain?.();
    },
    close,
  };
}
