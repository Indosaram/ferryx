import type { HostMemory, TransportPreference } from "../../connection/types";

/** Keeps what is learned about computers for this run only. */
export function memoryHosts(): HostMemory {
  const transports = new Map<string, TransportPreference>();
  let directPath = true;
  return {
    replaceHints() {},
    rememberRoute() {},
    rememberHome() {},
    replaceToken: async () => {},
    transport: (hostId) => transports.get(hostId) ?? "auto",
    setTransport: (hostId, next) => void transports.set(hostId, next),
    directPath: () => directPath,
    setDirectPath: (next) => void (directPath = next),
  };
}
