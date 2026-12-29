// The ordinary pane chat over one of the supervisor's pane sessions: its requests go to the holder
// by session name, and its transcript says where each message came from.
import {
  desktopChatTransportFrom,
  type DesktopChatIdentity,
  type DesktopChatRequest,
  type DesktopChatResult,
  type DesktopChatTransport,
} from "./desktopChat";
import { desktopChatReply } from "./desktopChatIpc";
import type { SupervisorChatClient } from "./supervisorChat";
import type { SupervisorMessageRecord, SupervisorSession } from "./supervisorChatTypes";
import type { TerminalSession } from "./types";

export const DEFAULT_PANE_SESSION = "default";

/**
 * The holder fills in the real target. This identity only files the composer's drafts: by the
 * computer that serves the bot, so that revoking it removes them, and by the bot.
 */
export function supervisorPaneIdentity(hostId: string, botId: string | undefined): DesktopChatIdentity {
  return { hostId, ownerId: `supervisor:${botId ?? "default"}`, epoch: "1" };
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

export function supervisorPaneTransport(client: SupervisorChatClient, session: string): DesktopChatTransport {
  const send = async <T>(input: DesktopChatRequest, signal: AbortSignal): Promise<DesktopChatResult<T>> => {
    signal.throwIfAborted();
    const answer = await client.supervisorPane(session, input);
    signal.throwIfAborted();
    if (!answer.ok) return { ok: false, code: answer.error.code, message: answer.error.message };
    return desktopChatReply<T>(input, answer.value);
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

/**
 * The record behind each user row of the transcript, by its text, newest first: a message sent
 * twice keeps each sending's own origin.
 */
export function recordsByRow<Row extends { readonly id: string; readonly role: string; readonly content: string }>(
  rows: readonly Row[],
  records: readonly SupervisorMessageRecord[],
): ReadonlyMap<string, SupervisorMessageRecord> {
  const left = [...records];
  const found = new Map<string, SupervisorMessageRecord>();
  for (let index = rows.length - 1; index >= 0; index -= 1) {
    const row = rows[index]!;
    if (row.role !== "user") continue;
    const text = row.content.trim();
    for (let at = left.length - 1; at >= 0; at -= 1) {
      if (left[at]!.text.trim() !== text) continue;
      found.set(row.id, left[at]!);
      left.splice(at, 1);
      break;
    }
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
