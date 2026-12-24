import type { HostEndpoint } from "../state/remoteHostStore";
import type { SessionCreateStartup } from "../lib/chatLaunchTypes";
import { hostRouteKind } from "../lib/homeRelay";
import {
  authorizeRequestInit,
  noteCookieSessionResponse,
  resolveCredential,
  type RemoteAuthCredential,
} from "./cookieAuth";

export {
  SESSION_AGENT_LAUNCH_CAPABILITY,
  type SessionAgentLaunchStartup,
  type SessionCreateStartup,
} from "../lib/chatLaunchTypes";

export interface RemoteSessionCreateRequest {
  readonly requestId: string;
  readonly workspaceId: string;
  readonly worktree: { readonly wsId: string; readonly slug: string } | null;
  readonly worktreePath?: string;
  readonly cols: number;
  readonly rows: number;
  readonly inheritFromSessionId: string | null;
  readonly cwdRelative: string | null;
  readonly startup: SessionCreateStartup;
}

export function buildRemoteSessionCreateRequest(args: {
  readonly requestId: string;
  readonly workspaceId: string;
  readonly worktreeSlug?: string | null;
  readonly worktreePath?: string | null;
  readonly cols?: number;
  readonly rows?: number;
  readonly startup?: SessionCreateStartup;
}): RemoteSessionCreateRequest {
  const worktree = args.worktreeSlug
    ? { wsId: args.workspaceId, slug: args.worktreeSlug }
    : null;
  return {
    requestId: args.requestId,
    workspaceId: args.workspaceId,
    worktree,
    ...(args.worktreePath ? { worktreePath: args.worktreePath } : {}),
    cols: args.cols ?? 80,
    rows: args.rows ?? 24,
    inheritFromSessionId: null,
    cwdRelative: null,
    startup: args.startup ?? { kind: "shell" },
  };
}

// Host API calls go through these: a relay base with an encrypted session never sees plaintext.
export { remoteFetch, remoteOpenSocket, remoteSocketTarget } from "./relayE2E";

/**
 * The base URL of the host's API. It is the canonical relay's for every relay origin, a home node
 * included: only the encrypted transport registered for that base dials the node, so a request
 * without one never reaches a node in plaintext.
 */
export function hostTransportUrl(
  host: HostEndpoint | null,
  transportUrl: string,
  verifiedDirectOrigin: string | null = null,
): string {
  return host?.relayOrigin && host.machineId && hostRouteKind(host, transportUrl, verifiedDirectOrigin) === "relay"
    ? `${host.relayOrigin}/host/${encodeURIComponent(host.machineId)}`
    : transportUrl;
}

export function remoteApiUrl(baseUrl: string, path: string): string {
  return baseUrl === window.location.origin ? path : `${baseUrl}${path}`;
}

export class SocketTicketError extends Error {
  readonly status: number;
  readonly isAuthDenial: boolean;
  constructor(status: number, message?: string) {
    super(message ?? `Socket ticket request failed (${status})`);
    this.name = "SocketTicketError";
    this.status = status;
    this.isAuthDenial = status === 401 || status === 403;
  }
}

/** Deadline for a plain host request (socket ticket, plaintext relay/host API call). */
export const REMOTE_REQUEST_TIMEOUT_MS = 15_000;

/** A plain host request that got no response within its deadline. */
export class RemoteRequestTimeoutError extends Error {
  readonly code = "REQUEST_TIMEOUT";
  constructor(timeoutMs: number) {
    super(`Remote request timed out after ${timeoutMs}ms`);
    this.name = "RemoteRequestTimeoutError";
  }
}

/**
 * `fetch` bounded by `timeoutMs` and the caller's signal (combined by hand: AbortSignal.any is
 * missing on older Safari and some test environments). A caller abort rejects as fetch does;
 * the deadline rejects with RemoteRequestTimeoutError.
 *
 * `timeoutMs` bounds the head as a whole. A relay streams a large response, answering with the
 * head before the body has arrived, so the body is bounded too, but by progress: a read that gets
 * no chunk for `timeoutMs` rejects with RemoteRequestTimeoutError, while a slow body that keeps
 * arriving is never cut. A caller abort errors the body at once.
 */
export async function fetchWithDeadline(
  input: string,
  init: RequestInit = {},
  timeoutMs: number = REMOTE_REQUEST_TIMEOUT_MS,
): Promise<Response> {
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);
  const callerSignal = init.signal ?? null;
  // The caller's own abort ends the deadline too: a fetch that ignores its signal must not keep
  // the timer alive after the caller is gone.
  const onCallerAbort = () => {
    clearTimeout(timer);
    controller.abort(callerSignal?.reason);
  };
  const release = () => {
    clearTimeout(timer);
    callerSignal?.removeEventListener("abort", onCallerAbort);
  };
  if (callerSignal?.aborted) onCallerAbort();
  else callerSignal?.addEventListener("abort", onCallerAbort, { once: true });
  let response: Response;
  try {
    response = await fetch(input, { ...init, signal: controller.signal });
  } catch (error) {
    release();
    if (timedOut) throw new RemoteRequestTimeoutError(timeoutMs);
    throw error;
  }
  // The head arrived in time; from here on only the caller's abort and body progress bound it.
  clearTimeout(timer);
  return boundedBody(response, controller.signal, timeoutMs, release);
}

/**
 * `response` with its body read under `signal` (a caller abort errors the body with the abort
 * reason) and an idle bound: a read that gets no chunk within `idleMs` errors the body with
 * RemoteRequestTimeoutError. Either cancels the source. `release` runs once the body ends, fails,
 * is cancelled or is stopped. Chunks are pulled only while the consumer reads, so an unread body
 * holds no timer and data that already arrived stays readable later.
 */
function boundedBody(
  response: Response,
  signal: AbortSignal,
  idleMs: number,
  release: () => void,
): Response {
  const source = response.body;
  // No body to read (HEAD, 204, 304) or a test double without one: nothing is left to bound.
  if (!source) {
    release();
    return response;
  }
  const reader = source.getReader();
  let ended = false;
  let stop: (reason: unknown) => void = () => {};
  const onAbort = () => stop(signal.reason);
  const end = () => {
    ended = true;
    signal.removeEventListener("abort", onAbort);
    release();
  };
  const body = new ReadableStream({
    start(stream) {
      stop = (reason) => {
        if (ended) return;
        end();
        stream.error(reason);
        reader.cancel(reason).catch(() => {});
      };
      if (signal.aborted) onAbort();
      else signal.addEventListener("abort", onAbort, { once: true });
    },
    async pull(stream) {
      const idle = setTimeout(() => stop(new RemoteRequestTimeoutError(idleMs)), idleMs);
      try {
        const chunk = await reader.read();
        if (ended) return;
        if (chunk.done) {
          end();
          stream.close();
        } else {
          stream.enqueue(chunk.value);
        }
      } catch (error) {
        if (ended) return;
        end();
        stream.error(error);
      } finally {
        clearTimeout(idle);
      }
    },
    cancel(reason) {
      if (!ended) end();
      return reader.cancel(reason);
    },
  }, { highWaterMark: 0 });
  return new Response(body, { status: response.status, statusText: response.statusText, headers: response.headers });
}

/** Response header carrying the host's replacement bearer token after a transparent rotation. */
export const ROTATED_TOKEN_HEADER = "x-ferryx-rotated-token";

type TokenRotationListener = (previous: string, fresh: string) => void;
const tokenRotationListeners = new Set<TokenRotationListener>();

/** Subscribe to host-issued token rotations; returns the unsubscribe function. */
export function onDeviceTokenRotated(listener: TokenRotationListener): () => void {
  tokenRotationListeners.add(listener);
  return () => {
    tokenRotationListeners.delete(listener);
  };
}

/**
 * Announces a replacement bearer token the host answered for `previous`. Call it on the
 * reconnect reads (`/api/v1/socket-ticket`, `/api/v1/capabilities`); through a relay only the
 * proxied capabilities read reaches the host, since the relay mints its own socket tickets.
 */
export function noteTokenRotation(previous: string, response: Response): void {
  // Some callers' fetch doubles carry no headers object; treat that as "no rotation".
  const fresh = response.headers?.get(ROTATED_TOKEN_HEADER)?.trim();
  if (!fresh || fresh === previous) return;
  for (const listener of tokenRotationListeners) listener(previous, fresh);
}

/**
 * Each dial (including retries) gets its own target-bound, single-use ticket. A cookie session
 * asks for it with the same-origin cookie and `X-Ferryx-Csrf`, never a bearer.
 */
export async function remoteSocketUrl(
  baseUrl: string,
  target: string,
  auth: string | RemoteAuthCredential,
  signal?: AbortSignal,
): Promise<string> {
  const credential = resolveCredential(auth);
  const base = new URL(baseUrl);
  const socket = new URL(`${baseUrl}${target}`);
  socket.protocol = base.protocol === "https:" ? "wss:" : "ws:";
  const response = await fetchWithDeadline(`${baseUrl}/api/v1/socket-ticket`, authorizeRequestInit(credential, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ target }),
    signal,
  }));
  noteCookieSessionResponse(credential, response.status);
  if (!response.ok) {
    throw new SocketTicketError(response.status, `Socket ticket request failed (${response.status})`);
  }
  if (credential.mode === "bearer") noteTokenRotation(credential.token, response);
  const data: unknown = await response.json();
  if (!data || typeof data !== "object" || !("ticket" in data)
    || typeof data.ticket !== "string" || !data.ticket) throw new Error("Invalid socket ticket response");
  socket.searchParams.set("ticket", data.ticket);
  return socket.toString();
}
