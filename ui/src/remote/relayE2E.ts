import { createRelayE2E } from "@ferryx/remote-core/relayE2E";
import { fetchWithDeadline, remoteApiUrl, remoteSocketUrl, SocketTicketError } from "./remoteClient";

export {
  CLIENT_BUILD_HEADER,
  directCandidateKeepsTrafficPrivate,
  E2E_ALLOCATION_BACKOFF_INITIAL_MS,
  E2E_ALLOCATION_BACKOFF_MAX_MS,
  E2E_CHANNEL_REQUIRED,
  E2E_REQUIRED,
  E2E_UNSUPPORTED,
  isPermanentRelayE2EFailure,
  RELAY_E2E_AWARE_HEADER,
  RELAY_REPAIR_MESSAGE,
  RelayE2EError,
  relayE2EState,
  RelayRepairRequiredError,
  REPAIR_REQUIRED,
  type OpenRelayE2ETransportParams,
  type RelayE2EConnection,
  type RelayE2EDeps,
  type RelayE2ETransport,
} from "@ferryx/remote-core/relayE2E";

/** The build identity sent to the relay so it can tell which clients still use plaintext. */
export function clientBuild(): string {
  return typeof __FERRYX_BUILD__ === "string" && __FERRYX_BUILD__ ? __FERRYX_BUILD__ : "dev";
}

// remoteClient re-exports this module, so its bindings are read when a request is made, never here.
export const {
  registerRelayE2E,
  relayE2EFor,
  remoteFetch,
  remoteFetchE2E,
  remoteSocketTarget,
  remoteOpenSocket,
  allocateE2ESession,
  openRelayE2ETransport,
} = createRelayE2E<WebSocket>({
  fetch: (url, init) => fetch(url, init),
  fetchWithDeadline: (url, init) => fetchWithDeadline(url, init),
  apiUrl: (baseUrl, path) => remoteApiUrl(baseUrl, path),
  pageOrigin: () => (typeof globalThis.location?.origin === "string" ? globalThis.location.origin : null),
  ticketedSocketUrl: (baseUrl, path, token, signal) => remoteSocketUrl(baseUrl, path, token, signal),
  ticketRefusalStatus: (error) => (error instanceof SocketTicketError ? error.status : null),
  openSocket: (url) => new WebSocket(url),
  // Loaded on first use: a static import would pull the account/inventory modules into every
  // importer of remoteClient.
  openTunnel: async (params) => (await import("./accountSession")).openTunnel(params),
  clientBuild,
});
