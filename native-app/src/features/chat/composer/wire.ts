// The requests of a chat. Each is sent once: an answer that did not come leaves open whether the
// computer carried the request out, and is told apart from a refusal.
import type { ChatLane } from "../transcript/contract";
import { jsonOf, recordOf } from "../../machines/agents";
import { canonicalReferenceRegistryId, queuedNothing, referenceChatRoute, type Reply } from "./shared";

const OUTCOME_UNKNOWN = "OPERATION_OUTCOME_UNKNOWN";
export const NO_CONNECTION = "NO_CONNECTION";
export const NO_TARGET = "NO_TARGET";

const SEND_MS = 30_000;
const unknown = (message: string): Reply => ({ ok: false, code: OUTCOME_UNKNOWN, message });
export const isUnknown = (reply: Reply): boolean => !reply.ok && reply.code === OUTCOME_UNKNOWN;

type Mutation = { readonly requestId: string; readonly params: unknown; readonly timeoutMs?: number };

function replyOf(status: number, body: Record<string, unknown> | null): Reply {
  if (status >= 200 && status < 300) return body?.ok === true ? { ok: true, data: body.data } : unknown("The answer could not be read");
  const error = recordOf(body?.error);
  const decided = status >= 400 && status < 500 && status !== 408;
  if (typeof error?.code !== "string") return decided ? { ok: false, code: `HTTP_${status}`, message: "" } : unknown(`HTTP ${status}`);
  const refusal = { ok: false, code: error.code, message: typeof error.message === "string" ? error.message : "", details: error.details } as const;
  // A server between the two that gave up says nothing about the computer.
  return decided || queuedNothing(refusal) ? refusal : unknown(error.code);
}

/** Who a read is about. */
export function readQuery({ target, session }: ChatLane, more: Record<string, string> = {}): string {
  const query = new URLSearchParams(target ? { ownerId: target.target.ownerId, epoch: target.target.epoch, backendSessionId: target.target.backendSessionId } : {});
  query.set("registryId", canonicalReferenceRegistryId(session.agentType ?? ""));
  if (target?.providerSessionId) query.set("providerSessionId", target.providerSessionId);
  for (const [name, value] of Object.entries(more)) query.set(name, value);
  return query.toString();
}

/** One request that changes something. */
export async function post(lane: ChatLane, suffix: string, { requestId, params, timeoutMs = SEND_MS }: Mutation): Promise<Reply> {
  const { target, session, link } = lane;
  if (!target) return { ok: false, code: NO_TARGET, message: "" };
  const connection = link.connection();
  if (!connection) return { ok: false, code: NO_CONNECTION, message: "" };
  const body = {
    requestId,
    target: target.target,
    ...(session.agentType ? { registryId: canonicalReferenceRegistryId(session.agentType) } : {}),
    params,
    // The id of a question depends on the conversation it was read from.
    ...(suffix === "answer" && target.providerSessionId ? { providerSessionId: target.providerSessionId } : {}),
  };
  let reply: Reply;
  try {
    const answer = await connection.fetch(referenceChatRoute(session.sessionId, suffix), {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body), timeoutMs,
    });
    const json = jsonOf(answer);
    // This route answers without data.
    reply = suffix === "prompt/resolve" && json?.ok === true ? { ok: true, data: null } : replyOf(answer.status, json);
  } catch (error) {
    reply = unknown(error instanceof Error ? error.name : "");
  }
  if (!reply.ok && reply.code === "TARGET_EXPIRED") lane.refreshTarget();
  return reply;
}

/** The answer to a read, or null when there was none. */
export async function read(lane: ChatLane, suffix: string, more?: Record<string, string>): Promise<Record<string, unknown> | null> {
  const connection = lane.link.connection();
  if (!connection || !lane.target) return null;
  try {
    const answer = await connection.fetch(`${referenceChatRoute(lane.session.sessionId, suffix)}?${readQuery(lane, more)}`);
    return answer.status >= 200 && answer.status < 300 ? jsonOf(answer) : null;
  } catch {
    return null;
  }
}
