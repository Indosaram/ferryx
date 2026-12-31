/**
 * What the host app gives this package. ui binds them to the browser in
 * `ui/src/remote/platformPorts.ts`; the native app binds them to its own modules.
 * The package always calls a port method on its object, so a port may be a class instance.
 */

export interface ClockPort {
  now(): number;
  /** Runs `callback` once after `ms`; the returned function cancels it. */
  after(ms: number, callback: () => void): () => void;
  /** Runs `callback` every `ms` until the returned function is called. */
  every(ms: number, callback: () => void): () => void;
}

/** The runtime's own timers, looked up per call so that fake timers installed later still apply. */
export const systemClock: ClockPort = {
  now: () => Date.now(),
  after(ms, callback) {
    const timer = setTimeout(callback, ms);
    return () => clearTimeout(timer);
  },
  every(ms, callback) {
    const timer = setInterval(callback, ms);
    return () => clearInterval(timer);
  },
};

export interface RandomPort {
  /** `length` bytes of a cryptographically secure generator. */
  randomBytes(length: number): Uint8Array;
}

export interface TunnelCryptoPort extends RandomPort {
  /** Only for the `Sec-WebSocket-Accept` check that RFC 6455 defines over SHA-1. */
  sha1(data: Uint8Array): Promise<Uint8Array>;
}

export interface StorageReadPort {
  getItem(key: string): string | null;
}

/** The app's HTTP client, called with an absolute URL. */
export type FetchPort = (url: string, init?: RequestInit) => Promise<Response>;
