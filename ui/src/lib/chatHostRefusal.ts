/**
 * A paired host's refusal to serve chat, named.
 *
 * The daemon's forward lane (`remote/reference_chat/paired_forward.rs`) attaches
 * `details: { hostId, hostLabel, cause }` to every refusal whose cause it knows. This reads that
 * structured shape, never the message text, and words the one sentence a chat pane shows for it.
 * `localDaemonTooOld` is the one cause this computer names about itself: its own daemon predates
 * the forward and was never sent it.
 */

import { tr } from "../mail/app/i18n/language";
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
  return { cause: fields.cause, hostId, hostLabel: text(fields.hostLabel) ?? hostId ?? tr("that computer", "그 컴퓨터") };
}

export function chatNoReaderText(): string {
  return tr(
    "No agent is running in this terminal, so there is no chat to show. Open the terminal to see its output.",
    "이 터미널에서 실행 중인 에이전트가 없어 표시할 채팅이 없습니다. 출력을 보려면 터미널을 여세요.",
  );
}

export function chatNoAgentText(): string {
  return tr(
    "No agent is running in this terminal, so that message wasn't sent. It is back in the message box.",
    "이 터미널에서 실행 중인 에이전트가 없어 메시지를 보내지 못했습니다. 메시지는 입력창에 그대로 남아 있습니다.",
  );
}

/** The host refused a message because the pane is back at its shell. */
export function chatRefusedWithoutAgent(failure: { readonly details?: unknown }): boolean {
  const details = failure.details;
  return typeof details === "object" && details !== null && (details as { readonly cause?: unknown }).cause === "noAgent";
}

export function chatHostRefusalText(refusal: ChatHostRefusal): string {
  const host = refusal.hostLabel || tr("that computer", "그 컴퓨터");
  switch (refusal.cause) {
    case "ownerTooOld":
      return tr(
        `Update Ferryx on ${host} to use chat there.`,
        `${host}에서 채팅을 사용하려면 Ferryx를 업데이트하세요.`,
      );
    case "unreachable":
      return reconnectingText();
    case "repairRequired":
      return tr(
        `Pair ${host} again to use chat.`,
        `채팅을 사용하려면 ${host} 기기를 다시 연결하세요.`,
      );
    case "expired":
      return tr(
        `This pane's session on ${host} has ended.`,
        `${host}의 이 창 세션이 종료되었습니다.`,
      );
    case "localDaemonTooOld":
      return tr(
        "Update Ferryx on this computer to use chat here: its background service is older than this app.",
        "이 컴퓨터에서 채팅을 사용하려면 Ferryx를 업데이트하세요. 백그라운드 서비스가 이 앱보다 오래된 버전입니다.",
      );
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
