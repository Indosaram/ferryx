/**
 * Desktop adapter for the structured-chat transport (lane G7).
 *
 * The GUI and the gateway share one [`StructuredChatStore`] per process, so on the desktop the
 * same operations ride one Tauri command instead of HTTP: a session started over the gateway
 * survives a GUI restart, and a session the GUI created is visible to remote clients. The
 * command's request shape is `{op, sessionId?, body?}` — the wire type this module builds.
 */
import { invoke } from "@tauri-apps/api/core";
import {
  structuredChatIpcWire,
  structuredChatTransportFrom,
  type StructuredChatTransport,
  type StructuredChatWireRequest,
} from "./structuredChatTransport";

export type StructuredChatInvokeRequest = StructuredChatWireRequest;

/** The Tauri command lane G1 registered in `src-tauri/src/ipc/structured_chat.rs`. */
export const STRUCTURED_CHAT_COMMAND = "cmd_structured_chat";

export function desktopStructuredChatTransport(
  call: (request: StructuredChatWireRequest) => Promise<unknown> = (request) =>
    invoke(STRUCTURED_CHAT_COMMAND, { request }),
): StructuredChatTransport {
  return structuredChatTransportFrom(structuredChatIpcWire(call));
}

/** The one instance the desktop surface uses; a test builds its own with `desktopStructuredChatTransport`. */
export const desktopStructuredChat: StructuredChatTransport = desktopStructuredChatTransport();

/**
 * The command that runs a Structured Chat op on the paired host owning a `daemon-session:` pane.
 * This computer's daemon forwards it; no provider ever starts here for such a pane.
 */
export const PAIRED_STRUCTURED_CHAT_COMMAND = "cmd_paired_structured_chat";

/** Where a paired op goes: the pane (for the open) or the host the open answered with. */
export type PairedStructuredChatRoute =
  | { readonly pane: { readonly backendSessionId: string } }
  | { readonly host: { readonly hostId: string } };

export type PairedStructuredChatInvoke = (
  route: PairedStructuredChatRoute,
  request: { readonly op: string; readonly sessionId?: string; readonly body?: unknown },
) => Promise<unknown>;

const invokePaired: PairedStructuredChatInvoke = (route, request) =>
  invoke(PAIRED_STRUCTURED_CHAT_COMMAND, { route, request });

/** Every op for a session that runs on `hostId`, over the same typed transport as a local one. */
export function pairedStructuredChatTransport(
  hostId: string,
  call: PairedStructuredChatInvoke = invokePaired,
): StructuredChatTransport {
  return structuredChatTransportFrom(structuredChatIpcWire((request) => call({ host: { hostId } }, request)));
}

/** The chat a paired pane opened (or reopened): its host, session and directory label. */
export interface PairedStructuredChatOpened {
  readonly hostId: string;
  readonly hostLabel: string;
  readonly sessionId: string;
  readonly cwdLabel: string;
}

/**
 * Opens the Structured Chat beside a paired pane on the host that owns it. The owner resolves
 * the directory from its own session and reuses a running chat for the same provider there, so
 * reopening never starts a second provider. Rejects with the owner's `IpcError` on refusal.
 */
export async function openPairedStructuredChat(
  backendSessionId: string,
  provider: string,
  call: PairedStructuredChatInvoke = invokePaired,
): Promise<PairedStructuredChatOpened> {
  const opened = await call({ pane: { backendSessionId } }, { op: "openForPane", body: { provider } });
  const fields = (typeof opened === "object" && opened !== null ? opened : {}) as Record<string, unknown>;
  const text = (key: string): string | null => {
    const value = fields[key];
    return typeof value === "string" ? value : null;
  };
  const hostId = text("hostId");
  const sessionId = text("sessionId");
  if (hostId === null || hostId === "" || sessionId === null || sessionId === "") {
    throw Object.assign(new Error("The owning host answered the open without a session."), {
      code: "OPERATION_OUTCOME_UNKNOWN",
    });
  }
  // An owner row with no label is named by its id, as the daemon names it in a refusal.
  return { hostId, hostLabel: text("hostLabel")?.trim() || hostId, sessionId, cwdLabel: text("cwdLabel") ?? "." };
}
