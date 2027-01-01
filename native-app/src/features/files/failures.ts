import { strings } from "../../strings";
import { errorCode, type FileReadResponse } from "./reference";

export type Failure = Readonly<{ message: string; detail: string | null; retryable: boolean }>;

const say = strings.files;

/** What the computer's refusals mean to the person. */
const COPY: Readonly<Record<string, string>> = {
  FILE_OUTSIDE_WORKTREE: say.outsideWorktree,
  FILE_NOT_SHOWN_IN_SESSION: say.notShown,
  FILE_NOT_FOUND: say.notFound,
  FILE_BINARY: say.binary,
  FILE_TOO_LARGE: say.tooLarge,
  PAYLOAD_TOO_LARGE: say.tooLarge,
  FILE_CHANGED: say.changed,
  UNSUPPORTED_REMOTE_FILE: say.otherMachine,
  SESSION_NOT_FOUND: say.sessionClosed,
  WORKTREE_NOT_FOUND: say.worktreeGone,
  PERMISSION_DENIED: say.denied,
  INVALID_REQUEST: say.badLink,
  E2E_CHANNEL_REQUIRED: say.needsEncryption,
  REPAIR_REQUIRED: say.needsEncryption,
};

const PASSING = new Set(
  "FILE_CHANGED,TIMEOUT,REQUEST_TIMEOUT,RELAY_TIMEOUT,RELAY_UNREACHABLE,NETWORK,STREAM_CLOSED,SOCKET_CLOSED,TUNNEL_CLOSED,MACHINE_SERVICE_UNAVAILABLE,MACHINE_OFFLINE,HOST_UNAVAILABLE,CAPACITY_EXCEEDED,RATE_LIMITED".split(","),
);

/** Null stands for an answer this app could not read. */
export function failureOf(response: FileReadResponse | null): Failure {
  if (!response) return { message: say.unreadable, detail: null, retryable: true };
  const { status, body } = response;
  const code = errorCode(body);
  // A relay that refuses by itself answers 403 with nothing in it.
  if (status === 403 && code === null && body.trim() === "") return { message: say.relayRefused, detail: "HTTP 403", retryable: false };
  const known = code === null ? undefined : COPY[code];
  return {
    message: known ?? say.failed,
    detail: [code, `HTTP ${status}`].filter(Boolean).join(", "),
    retryable: (code !== null && PASSING.has(code)) || (known === undefined && (status === 408 || status === 429 || status >= 500)),
  };
}

/** A request that got no answer at all. */
export const unreachable = (error: unknown): Failure => ({
  message: say.unreachable,
  detail: error instanceof Error ? error.message : String(error),
  retryable: true,
});

export const broken = (detail: string): Failure => ({ message: say.cannotShow, detail: detail || null, retryable: true });
export const locked: Failure = { message: say.passwordNeeded, detail: null, retryable: false };
