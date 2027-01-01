// Stands in for the stored state of the phone until plan todo 5 brings it. It reports that the
// identity is not there, so nothing is dialed and the core makes no identity of its own.
import type { HostMemory, PhoneAccess, TransportPreference } from "./types";

export const waitingAccess: PhoneAccess = {
  session: () => null,
  attachIdentity: () => "importing",
  sessionEnded: () => {},
  subscribe: () => () => {},
};

/** Keeps the choices of this run only. */
export function memoryHosts(): HostMemory {
  const transports = new Map<string, TransportPreference>();
  let directPath = true;
  return {
    replaceHints: () => {},
    rememberRoute: () => {},
    rememberHome: () => {},
    replaceToken: async () => {},
    transport: (hostId) => transports.get(hostId) ?? "auto",
    setTransport: (hostId, next) => void transports.set(hostId, next),
    directPath: () => directPath,
    setDirectPath: (next) => void (directPath = next),
  };
}
