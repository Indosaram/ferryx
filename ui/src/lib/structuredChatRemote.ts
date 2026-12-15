/**
 * Remote adapter for the structured-chat transport (lane G7).
 *
 * The gateway serves `/api/v1/structured-chat` with the credential every other remote surface
 * uses: the device bearer token, or on a loopback browser the same-origin cookie session with
 * `X-Ferryx-Csrf`. This module is the binding point: `bindStructuredChatRemote` installs the
 * credential the app already holds, and a caller with no binding gets a typed refusal rather
 * than a fetch to an empty base URL.
 */
import { remoteFetch, remoteFetchHeld } from "../remote/relayE2E";
import {
  authorizeRequestInit,
  noteCookieSessionResponse,
  type RemoteAuthCredential,
} from "../remote/cookieAuth";
import {
  structuredChatHttpWire,
  structuredChatTransportFrom,
  type StructuredChatOp,
  type StructuredChatRequest,
  type StructuredChatResponse,
  type StructuredChatTransport,
} from "./structuredChatTransport";

/**
 * Deadline for one `events` long-poll. The gateway holds the poll for up to 25 s
 * (`EVENTS_LONG_POLL_TIMEOUT`) before answering an empty page, so the ordinary 15 s request
 * deadline would abort every quiet poll; this one covers the hold plus the relay round trip.
 */
export const STRUCTURED_CHAT_EVENTS_TIMEOUT_MS = 40_000;

export interface StructuredChatRemoteDeps {
  readonly baseUrl: string;
  /** The credential requests carry; takes precedence over `token`. */
  readonly credential?: RemoteAuthCredential;
  /** Bearer shorthand for `credential: { mode: "bearer", token }`. */
  readonly token?: string;
  /** Test seam. Production calls `remoteFetch`. */
  readonly fetchImpl?: (path: string, init: RequestInit) => Promise<Response>;
  /** Fetch for the held `events` long-poll; defaults to `fetchImpl`, else `remoteFetchHeld`. */
  readonly fetchHeldImpl?: (path: string, init: RequestInit) => Promise<Response>;
}

let boundDeps: StructuredChatRemoteDeps | null = null;

/** Install the credentials the remote surface uses. `null` clears them. */
export function bindStructuredChatRemote(deps: StructuredChatRemoteDeps | null): void {
  boundDeps = deps;
}

export function structuredChatRemoteDeps(): StructuredChatRemoteDeps | null {
  return boundDeps;
}

function bindingCredential(deps: StructuredChatRemoteDeps): RemoteAuthCredential | null {
  if (deps.credential) return deps.credential;
  return deps.token ? { mode: "bearer", token: deps.token } : null;
}

/** Build the transport for one binding; no binding or no credential refuses everything. */
export function remoteStructuredChatTransport(deps: StructuredChatRemoteDeps | null = boundDeps): StructuredChatTransport {
  const credential = deps === null ? null : bindingCredential(deps);
  if (deps === null || credential === null) {
    return structuredChatTransportFrom(async () => ({
      status: 401,
      body: { error: { code: "UNAUTHORIZED", message: "This host is not connected yet." } },
    }));
  }
  const send = deps.fetchImpl ?? ((path: string, init: RequestInit) => remoteFetch(deps.baseUrl, path, init));
  // The events long-poll rides its own encrypted channel so a held poll never queues a send.
  const sendHeld =
    deps.fetchHeldImpl ??
    deps.fetchImpl ??
    ((path: string, init: RequestInit) =>
      remoteFetchHeld(deps.baseUrl, path, init, STRUCTURED_CHAT_EVENTS_TIMEOUT_MS));
  const authorized =
    (fetchPath: (path: string, init: RequestInit) => Promise<Response>) =>
    async (path: string, init: RequestInit) => {
      const response = await fetchPath(path, authorizeRequestInit(credential, init));
      noteCookieSessionResponse(credential, response.status);
      return response;
    };
  return structuredChatTransportFrom(
    structuredChatHttpWire(
      { baseUrl: deps.baseUrl, token: credential.mode === "bearer" ? credential.token : "" },
      authorized(send),
      authorized(sendHeld),
    ),
  );
}

/** The transport over the current binding, read at call time so a rebind takes effect at once. */
export function remoteStructuredChat<K extends StructuredChatOp>(
  request: StructuredChatRequest<K>,
  signal: AbortSignal,
): StructuredChatResponse<K> {
  return remoteStructuredChatTransport(boundDeps)(request, signal);
}
