// The ordinary pane chat over one of the supervisor's pane sessions: its requests go to the holder
// by session name, and its transcript says where each message came from.
import {
  desktopChatTargetFor,
  desktopChatTransportFrom,
  type DesktopChatIdentity,
  type DesktopChatRequest,
  type DesktopChatResult,
  type DesktopChatTransport,
} from "./desktopChat";
import { DRAFT_KEY_PREFIX, SUPERVISOR_HELD } from "../remote/chat/composer/draftStorage";
import { referenceDrafts } from "../remote/chat/referenceDraft";
import { desktopChatReply } from "./desktopChatIpc";
import type { SupervisorChatClient } from "./supervisorChat";
import type { SupervisorMessageRecord, SupervisorSession } from "./supervisorChatTypes";
import type { TerminalSession } from "./types";

export const DEFAULT_PANE_SESSION = "default";

/**
 * The holder fills in the real target. This identity only files the composer's drafts, by bot and
 * not by computer, so that a draft stays when the bot moves.
 */
export function supervisorPaneIdentity(botId: string | undefined): DesktopChatIdentity {
  return { hostId: `supervisor:${botId ?? "default"}`, ownerId: "supervisor", epoch: "1" };
}

/** Moves what was typed in the old thread composer into the default session's composer, once. */
export function carryOldDrafts(storage: Storage, botId: string | undefined): void {
  const target = desktopChatTargetFor(supervisorPaneSession(DEFAULT_PANE_SESSION, null), supervisorPaneIdentity(botId));
  if (!target) return;
  const keys = Array.from({ length: storage.length }, (_, index) => storage.key(index));
  for (const key of keys) {
    if (!key?.startsWith(DRAFT_KEY_PREFIX) || key.endsWith(".sent")) continue;
    const parts = JSON.parse(decodeURIComponent(key.slice(DRAFT_KEY_PREFIX.length))) as unknown[];
    if (parts[1] !== `supervisor:${botId ?? "default"}`) continue;
    const { text } = JSON.parse(storage.getItem(key) ?? "{}") as { readonly text?: string };
    if (text) referenceDrafts.set(target, (current) => (current ? `${current}\n${text}` : text));
    storage.removeItem(key);
  }
}

export function supervisorPaneSession(session: string, agent: string | null): TerminalSession {
  const id = `supervisor:${session}`;
  return {
    id,
    cwd: "",
    workspaceId: "",
    worktree: null,
    backendSessionId: id,
    lifecycle: "running",
    agentType: agent,
  };
}

type Held = { readonly session: string; readonly text: string; readonly request: DesktopChatRequest; readonly reason?: string };

const heldKey = (client: SupervisorChatClient) => `${SUPERVISOR_HELD}${client.botId ?? "default"}`;
const heldRows = (client: SupervisorChatClient): readonly Held[] =>
  JSON.parse(window.localStorage.getItem(heldKey(client)) ?? "[]") as Held[];
const hold = (client: SupervisorChatClient, rows: readonly Held[]) =>
  window.localStorage.setItem(heldKey(client), JSON.stringify(rows));
/** No answer from the holder: the message may be sent again under the same request id. */
const unanswered = (status: number | null) => status === null || status >= 500;

/** Sends what waited for the holder. It dedupes by request id, so a repeat after a reload is safe. */
export async function flushHeldMessages(client: SupervisorChatClient): Promise<void> {
  for (const item of heldRows(client)) {
    if (item.reason !== undefined) continue;
    const answer = await client.supervisorPane(item.session, item.request);
    if (!answer.ok && unanswered(answer.error.status)) return;
    const reply = answer.ok ? desktopChatReply<unknown>(item.request, answer.value) : { ok: false as const, message: answer.error.message };
    const rest = heldRows(client).filter((row) => row.request.requestId !== item.request.requestId);
    hold(client, reply.ok ? rest : [...rest, { ...item, reason: reply.message }]);
  }
}

export function supervisorPaneTransport(client: SupervisorChatClient, session: string): DesktopChatTransport {
  const send = async <T>(input: DesktopChatRequest, signal: AbortSignal): Promise<DesktopChatResult<T>> => {
    signal.throwIfAborted();
    const answer = await client.supervisorPane(session, input);
    signal.throwIfAborted();
    const params = input.params as { readonly action?: string; readonly id?: string; readonly text?: string };
    const mine = () => heldRows(client).filter((row) => row.session === session);
    const rows = () =>
      mine().map((row) => ({
        id: row.request.requestId,
        text: row.text,
        state: row.reason === undefined ? "queued" : "failed",
        reason: row.reason ?? "Waiting for the supervisor's computer.",
      }));
    const data = (value: unknown): DesktopChatResult<T> => ({ ok: true, data: value as T });
    // A held message is edited or removed here: the holder has never seen it.
    if (input.kind === "queue" && (params.action === "remove" || params.action === "edit") && mine().some((row) => row.request.requestId === params.id)) {
      hold(
        client,
        heldRows(client).flatMap((row) => {
          if (row.request.requestId !== params.id) return [row];
          if (params.action === "remove") return [];
          const text = params.text ?? row.text;
          return [{ session, text, request: { ...row.request, params: { ...(row.request.params as object), text } } as DesktopChatRequest }];
        }),
      );
      return data({ rows: rows() });
    }
    if (!answer.ok) {
      const sends = input.kind === "submit" || (input.kind === "queue" && params.action === "enqueue");
      if (unanswered(answer.error.status)) {
        if (sends) {
          hold(client, [...heldRows(client).filter((row) => row.request.requestId !== input.requestId), { session, text: params.text ?? "", request: input }]);
          return data(input.kind === "queue" ? { rows: rows() } : null);
        }
        if (input.kind === "queue") return data({ rows: rows() });
      }
      return { ok: false, code: answer.error.code, message: answer.error.message };
    }
    const reply = desktopChatReply<T>(input, answer.value);
    if (input.kind !== "queue" || !reply.ok) return reply;
    return data({ rows: [...(reply.data as { readonly rows: readonly unknown[] }).rows, ...rows()] });
  };
  return desktopChatTransportFrom({
    history: send,
    prompt: send,
    submit: send,
    stop: send,
    answer: send,
    resolvePrompt: send,
    payload: send,
    image: send,
    workspaceFiles: send,
    queue: send,
  });
}

const SURFACES: Readonly<Record<string, string>> = {
  desktop: "App",
  phone: "Phone",
  cli: "CLI",
  mcp: "MCP",
  system: "Ferryx",
  slack: "Slack",
  telegram: "Telegram",
  discord: "Discord",
};

export function originLabel(surface: string): string {
  return SURFACES[surface] ?? surface;
}

/** The records behind each row the hub typed, in order. A row without a request id gets none. */
export function recordsByRow(
  rows: readonly { readonly id: string; readonly requestIds?: readonly string[] }[],
  records: readonly SupervisorMessageRecord[],
): ReadonlyMap<string, readonly SupervisorMessageRecord[]> {
  const byRequest = new Map(records.map((record) => [record.requestId, record]));
  const found = new Map<string, readonly SupervisorMessageRecord[]>();
  for (const row of rows) {
    const mine = (row.requestIds ?? []).flatMap((id) => byRequest.get(id) ?? []);
    if (mine.length > 0) found.set(row.id, mine);
  }
  return found;
}

export function sessionStatusText(session: SupervisorSession, language: "en" | "ko"): string {
  const ko = language === "ko";
  if (session.waitingOnOwner) return ko ? "확인 필요" : "Needs you";
  switch (session.state) {
    case "idle":
      return ko ? "쉬는 중" : "Not running";
    case "starting":
      return ko ? "시작 중" : "Starting";
    case "failing":
      return ko ? "시작 실패, 다시 시도 예정" : "Failed to start, will retry";
    case "refused":
      return ko ? "실행할 수 없음" : "Can't run";
    case "stopped":
      return ko ? "중지됨" : "Stopped";
    case "retired":
      return ko ? "종료됨" : "Retired";
    case "live":
      if (session.activity === "working") return ko ? "작업 중" : "Working";
      if (session.activity === "blocked") return ko ? "대기 중" : "Blocked";
      return ko ? "준비됨" : "Ready";
  }
}
