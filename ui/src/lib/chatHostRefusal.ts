/**
 * A paired host's refusal to serve chat, named.
 *
 * The daemon's forward lanes (`remote/reference_chat/paired_forward.rs` and
 * `remote/structured_chat_forward.rs`) attach `details: { hostId, hostLabel, cause }` to every
 * refusal whose cause they know. This reads that structured shape, never the message text, and
 * words the one sentence a chat pane shows for it.
 */

export type ChatHostRefusalCause = "ownerTooOld" | "unreachable" | "repairRequired" | "expired";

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
  return { cause: fields.cause, hostId, hostLabel: text(fields.hostLabel) ?? hostId ?? "the remote machine" };
}

export function chatHostRefusalText(refusal: ChatHostRefusal): string {
  const host = refusal.hostLabel;
  switch (refusal.cause) {
    case "ownerTooOld":
      return `Update Ferryx on ${host} to use chat there.`;
    case "unreachable":
      return `${host} is not reachable right now.`;
    case "repairRequired":
      return `Pair ${host} again to use chat.`;
    case "expired":
      return `This pane's session on ${host} has ended.`;
  }
}

/** Retry can only help where the host may answer differently; an older Ferryx will not. */
export function chatHostRefusalRetryable(refusal: ChatHostRefusal): boolean {
  return refusal.cause !== "ownerTooOld";
}

export function sameChatHostRefusal(left: ChatHostRefusal | null, right: ChatHostRefusal | null): boolean {
  return left === right || (left !== null && right !== null && left.cause === right.cause &&
    left.hostId === right.hostId && left.hostLabel === right.hostLabel);
}
