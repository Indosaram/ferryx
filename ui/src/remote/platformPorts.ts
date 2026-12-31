import type { StorageReadPort, TunnelCryptoPort } from "@ferryx/remote-core/ports";

/** The browser's Web Crypto, read per call because a page without it must fail at use, not at load. */
export const webCrypto: TunnelCryptoPort = {
  randomBytes: (length) => crypto.getRandomValues(new Uint8Array(length)),
  sha1: async (data) => new Uint8Array(await crypto.subtle.digest("SHA-1", data as Uint8Array<ArrayBuffer>)),
};

/** This page's localStorage. Reading it can throw, so a caller handles that as "nothing stored". */
export const pageStorage: StorageReadPort = {
  getItem: (key) => window.localStorage.getItem(key),
};
