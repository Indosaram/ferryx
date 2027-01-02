// What the transcript asks its computer, over the connection that is open now.
import { ConnectionError } from "../../../connection/faults";
import type { Link } from "../../../connection/link";
import {
  canonicalReferenceRegistryId, classifyReferenceHistoryBody, encodeReferenceHistoryAfter, type HistoryAnchor, type HistoryCursor, type HistoryDelta, type HistoryPage,
  loadReferencePayload, type PayloadRef, type PayloadResult, type LegacyPage, readAgentConversation, referenceChatRoute, type ReferenceTargetRef,
} from "./shared";

const PAGE = 200;

export class ChatRefused extends Error {
  override readonly name = "ChatRefused";
  readonly code: string;
  constructor(code: string) {
    super(`The computer refused the chat: ${code}`);
    this.code = code;
  }
}

export const codeOf = (error: unknown): string => {
  const code = (error as { code?: unknown } | null)?.code;
  return typeof code === "string" ? code : "FAILED";
};

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null && !Array.isArray(value);
const word = (value: unknown): string | null => (typeof value === "string" && value.trim() ? value.trim() : null);

/** What came from outside as JSON; null where it is none. */
export function parsedJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

export type HistoryRead =
  | { readonly kind: "page"; readonly page: HistoryPage; /** As it was sent, for the fingerprints of its turns. */ readonly body: string }
  | { readonly kind: "delta"; readonly delta: HistoryDelta }
  | { readonly kind: "reset" };

/** Who the computer is for a chat. */
export type Identity = { readonly epoch: string; readonly hostId: string; readonly ownerId: string | null; readonly capabilities: readonly string[] };
export type HostImage = { readonly uri: string; readonly mediaType: string; readonly base64: string; readonly thumbnail: boolean };

export type ChatRequests = ReturnType<typeof createChatRequests>;

export function createChatRequests(link: Pick<Link, "connection">, sessionId: string, agentType: string) {
  /** Computers that know an mhc transcript only as `omo`. */
  const readerOnly = new Set<string>();
  const readerId = canonicalReferenceRegistryId(agentType);

  async function get(path: string, signal?: AbortSignal): Promise<{ status: number; text: string }> {
    const connection = link.connection();
    if (!connection) throw new ConnectionError("MACHINE_OFFLINE", "The computer is not connected");
    const { status, body } = await connection.fetch(path, { signal });
    signal?.throwIfAborted();
    return { status, text: new TextDecoder().decode(body) };
  }

  async function json(path: string, signal?: AbortSignal): Promise<{ body: unknown; text: string }> {
    const { status, text } = await get(path, signal);
    const body = parsedJson(text);
    if (status >= 200 && status < 300) return { body, text };
    const error = isRecord(body) ? (isRecord(body.error) ? body.error : body) : {};
    throw new ChatRefused(word(error.code) ?? `HTTP_${status}`);
  }

  /** A read names no host: the computer answers as itself, also after it got another name. */
  function query({ target, providerSessionId }: ReferenceTargetRef, registryId: string, more: Record<string, string> = {}): string {
    return new URLSearchParams({
      ownerId: target.ownerId,
      epoch: target.epoch,
      backendSessionId: target.backendSessionId,
      registryId,
      ...(providerSessionId ? { providerSessionId } : {}),
      ...more,
    }).toString();
  }

  async function read(target: ReferenceTargetRef, registryId: string, where: Record<string, string>, signal?: AbortSignal): Promise<HistoryRead> {
    const { body, text } = await json(`${referenceChatRoute(sessionId, "history")}?${query(target, registryId, { limit: String(PAGE), ...where })}`, signal);
    const answer = classifyReferenceHistoryBody(body);
    if (answer.kind === "page") return { kind: "page", page: answer.page, body: text };
    return answer.response.mode === "delta" ? { kind: "delta", delta: answer.response } : { kind: "reset" };
  }

  /**
   * The computer lists the models of the command line that the id names, so mhc is read as `maho`. One
   * that does not know `maho` answers with plain terminal output and is asked again as `omo`.
   */
  async function history(target: ReferenceTargetRef, where: { after?: HistoryAnchor | null; cursor?: HistoryCursor }, signal?: AbortSignal): Promise<HistoryRead> {
    const place: Record<string, string> = where.after
      ? { after: encodeReferenceHistoryAfter(where.after) }
      : where.cursor
        ? { cursor: String(where.cursor.offset), cursorStream: where.cursor.streamId }
        : {};
    const computer = `${target.target.ownerId}/${target.target.epoch}`;
    if (readerId !== "omo" || agentType.trim().toLowerCase() === "omo" || readerOnly.has(computer)) return read(target, readerId, place, signal);
    const first = await read(target, "maho", place, signal);
    if (first.kind !== "page" || first.page.availability !== "scrollback") return first;
    const second = await read(target, readerId, place, signal);
    if (second.kind !== "page" || second.page.availability !== "scrollback") readerOnly.add(computer);
    return second;
  }

  return {
    history,
    legacy: (cursor: number | null, signal?: AbortSignal): Promise<LegacyPage> => readAgentConversation(sessionId, cursor, (path) => get(path, signal), signal),
    async identity(signal?: AbortSignal): Promise<Identity> {
      const { body } = await json("/api/v1/capabilities", signal);
      const epoch = isRecord(body) ? word(body.daemonEpoch) : null;
      if (!isRecord(body) || epoch === null || !/^(0|[1-9]\d*)$/.test(epoch)) throw new ChatRefused("MALFORMED_RESPONSE");
      return {
        epoch,
        hostId: word(body.referenceHostId) ?? word(body.hostId) ?? "local",
        ownerId: word(body.referenceOwnerId),
        capabilities: Array.isArray(body.capabilities) ? body.capabilities.filter((name): name is string => typeof name === "string") : [],
      };
    },
    /** The conversation that the agent of the session writes. Null where the computer names none or two. */
    async providerSession(signal?: AbortSignal): Promise<string | null> {
      const { body } = await json("/api/v1/sessions", signal);
      const rows = Array.isArray(body) ? body : isRecord(body) && Array.isArray(body.sessions) ? body.sessions : null;
      if (!rows) throw new ChatRefused("MALFORMED_RESPONSE");
      return providerSessionOf(rows, sessionId);
    },
    payload: (target: ReferenceTargetRef, ref: string | PayloadRef, signal?: AbortSignal): Promise<PayloadResult> =>
      loadReferencePayload(sessionId, target, ref, {
        baseUrl: "",
        // The connection signs its requests itself.
        token: "connection",
        registryId: agentType,
        signal,
        async fetchImpl(path) {
          const { status, text } = await get(path, signal);
          return { ok: status >= 200 && status < 300, status, json: async () => JSON.parse(text) as unknown };
        },
      }),
    async image(target: ReferenceTargetRef, ref: string, original: boolean, signal?: AbortSignal): Promise<HostImage> {
      const { body } = await json(`${referenceChatRoute(sessionId, "image")}?${query(target, readerId, { ref, ...(original ? {} : { thumbnail: "true" }) })}`, signal);
      const mediaType = isRecord(body) ? word(body.mediaType) : null;
      if (!isRecord(body) || !mediaType?.startsWith("image/") || typeof body.contentBase64 !== "string") throw new ChatRefused("MALFORMED_RESPONSE");
      return { uri: `data:${mediaType};base64,${body.contentBase64}`, mediaType, base64: body.contentBase64, thumbnail: body.thumbnail === true };
    },
  };
}

export function providerSessionOf(rows: readonly unknown[], sessionId: string): string | null {
  const found = new Set<string>();
  for (const row of rows) {
    if (!isRecord(row) || !isRecord(row.providerSession)) continue;
    const named = word(row.sessionId) ?? (isRecord(row.target) ? word(row.target.sessionId) : null);
    const id = word(row.providerSession.id);
    if (named === sessionId && id) found.add(id);
  }
  return found.size === 1 ? [...found][0]! : null;
}
