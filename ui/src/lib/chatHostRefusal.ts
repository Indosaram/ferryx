/**
 * A paired host's refusal to serve chat, named.
 *
 * The daemon's forward lane (`remote/reference_chat/paired_forward.rs`) attaches
 * `details: { hostId, hostLabel, cause }` to every refusal whose cause it knows. This reads that
 * structured shape, never the message text, and words the one sentence a chat pane shows for it.
 * `localDaemonTooOld` is the one cause this computer names about itself: its own daemon predates
 * the forward and was never sent it.
 */

import { reconnectingText } from "./supervisorConnection";

export type ChatHostRefusalCause = "ownerTooOld" | "unreachable" | "repairRequired" | "expired" | "localDaemonTooOld";

export interface ChatHostRefusal {
  readonly cause: ChatHostRefusalCause;
  readonly hostId: string | null;
  readonly hostLabel: string;
}

const CAUSES: ReadonlySet<string> = new Set<ChatHostRefusalCause>([
  "ownerTooOld",
  "unreachable",
  "repairRequired",
  "expired",
  "localDaemonTooOld",
]);

function isCause(value: unknown): value is ChatHostRefusalCause {
  return typeof value === "string" && CAUSES.has(value);
}

function text(value: unknown): string | null {
  return typeof value === "string" && value.trim() !== "" ? value.trim() : null;
}

export function chatHostRefusalOf(failure: unknown): ChatHostRefusal | null {
  if (typeof failure !== "object" || failure === null) return null;
  const details = (failure as { readonly details?: unknown }).details;
  if (typeof details !== "object" || details === null) return null;
  const fields = details as Readonly<Record<string, unknown>>;
  if (!isCause(fields.cause)) return null;
  const hostId = text(fields.hostId);
  return { cause: fields.cause, hostId, hostLabel: text(fields.hostLabel) ?? hostId ?? "that computer" };
}

export function chatNoReaderText(): string {
  return "No agent is running in this terminal, so there is no chat to show. Open the terminal to see its output.";
}

export function chatNoAgentText(): string {
  return "No agent is running in this terminal, so that message wasn't sent. It is back in the message box.";
}

/** The host refused a message because the pane is back at its shell. */
export function chatRefusedWithoutAgent(failure: { readonly details?: unknown }): boolean {
  const details = failure.details;
  return typeof details === "object" && details !== null && (details as { readonly cause?: unknown }).cause === "noAgent";
}

export function chatHostRefusalText(refusal: ChatHostRefusal): string {
  const host = refusal.hostLabel || "that computer";
  switch (refusal.cause) {
    case "ownerTooOld":
      return `Update Ferryx on ${host} to use chat there.`;
    case "unreachable":
      return reconnectingText();
    case "repairRequired":
      return `Pair ${host} again to use chat.`;
    case "expired":
      return `This pane's session on ${host} has ended.`;
    case "localDaemonTooOld":
      return "Update Ferryx on this computer to use chat here: its background service is older than this app.";
  }
}

/** Retry can only help where waiting cannot fix it and an update isn't required. */
export function chatHostRefusalRetryable(refusal: ChatHostRefusal): boolean {
  return refusal.cause !== "ownerTooOld" && refusal.cause !== "localDaemonTooOld" && refusal.cause !== "unreachable";
}

export function sameChatHostRefusal(left: ChatHostRefusal | null, right: ChatHostRefusal | null): boolean {
  return left === right || (left !== null && right !== null && left.cause === right.cause &&
    left.hostId === right.hostId && left.hostLabel === right.hostLabel);
}
