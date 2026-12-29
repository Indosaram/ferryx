// The ordinary pane chat over one of the supervisor's pane sessions: its requests go to the holder
// by session name, and its transcript says where each message came from.
import { useCallback, useEffect, useMemo, useSyncExternalStore } from "react";

import {
  desktopChatTargetFor,
  desktopChatTransportFrom,
  type DesktopChatIdentity,
  type DesktopChatRequest,
  type DesktopChatResult,
  type DesktopChatTransport,
} from "./desktopChat";
import { DRAFT_KEY_PREFIX, SUPERVISOR_HELD } from "../remote/chat/composer/draftStorage";
import { REFERENCE_DRAFT_STORAGE_PREFIX, referenceDrafts } from "../remote/chat/referenceDraft";
import { REFERENCE_ALLOWED_MEDIA_TYPES, ReferenceFileError, referenceMediaTypeLabel } from "../remote/chat/referenceFiles";
import type { ReferenceFileReceipt, ReferenceFileStagePayload } from "../remote/chat/referenceTypes";
import { resolveMailLanguage } from "../mail/app/i18n/language";
import { desktopChatReply } from "./desktopChatIpc";
import { DESKTOP_CHAT_FILE_CAPABILITY, type DesktopChatFileStaging } from "./desktopChatLane";
import { ATTACHMENT_UNREFERENCED_TTL_MS, type AttachmentMediaType, type ScopeErrorCode } from "./scopedContracts";
import { newRequestId, type SupervisorChatClient } from "./supervisorChat";
import type { ChatError, SupervisorMessageRecord, SupervisorPaneFileLimits, SupervisorSession } from "./supervisorChatTypes";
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

/**
 * Gives every draft written for bot `from` to bot `to`, by session: what was typed while the bot
 * list could not say which bot this computer hosts belongs to the bot it turns out to be. A draft
 * still being sent stays until its send settles; a refused one comes back to `from` and is moved then.
 */
export function carryBotDrafts(from: string, to: string, storage: Storage = window.localStorage): void {
  const prefix = `${REFERENCE_DRAFT_STORAGE_PREFIX}${supervisorPaneIdentity(from).hostId}|`;
  const keys = Array.from({ length: storage.length }, (_, index) => storage.key(index));
  for (const key of keys) {
    if (!key?.startsWith(prefix)) continue;
    const backendSessionId = key.slice(prefix.length);
    const session: TerminalSession = { ...supervisorPaneSession(DEFAULT_PANE_SESSION, null), id: backendSessionId, backendSessionId };
    const source = desktopChatTargetFor(session, supervisorPaneIdentity(from));
    const target = desktopChatTargetFor(session, supervisorPaneIdentity(to));
    if (!source || !target) continue;
    const draft = referenceDrafts.read(source);
    if (draft.sending || draft.text === "") continue;
    // Emptied first: each write notifies the listeners, this carry among them, which must find nothing left to move.
    referenceDrafts.set(source, "");
    referenceDrafts.set(target, (current) => (current ? `${current}\n${draft.text}` : draft.text));
  }
}

/** While `to` is shown, drafts of `from` move to it as they appear (see `carryBotDrafts`). */
export function useBotDraftCarry(from: string, to: string | null): void {
  useEffect(() => {
    if (to === null) return;
    carryBotDrafts(from, to);
    return referenceDrafts.subscribe(() => carryBotDrafts(from, to));
  }, [from, to]);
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

const heldKey = (botId: string | undefined) => `${SUPERVISOR_HELD}${botId ?? "default"}`;
const heldRowsOf = (botId: string | undefined): readonly Held[] =>
  JSON.parse(window.localStorage.getItem(heldKey(botId)) ?? "[]") as Held[];
const heldRows = (client: SupervisorChatClient) => heldRowsOf(client.botId);
const heldListeners = new Set<() => void>();
const hold = (client: SupervisorChatClient, rows: readonly Held[]) => {
  window.localStorage.setItem(heldKey(client.botId), JSON.stringify(rows));
  for (const listener of [...heldListeners]) listener();
};

/** How many messages for `botId` wait on this device for the holder; failed ones are not counted. */
export function heldMessageCount(botId: string | undefined): number {
  return heldRowsOf(botId).filter((row) => row.reason === undefined).length;
}

/** The held message count, redrawn whenever a message is held, sent or removed here. */
export function useHeldMessageCount(botId: string | undefined): number {
  const subscribe = useCallback((listener: () => void) => {
    heldListeners.add(listener);
    return () => void heldListeners.delete(listener);
  }, []);
  return useSyncExternalStore(subscribe, () => heldMessageCount(botId));
}
/** The request ids of `session`'s messages that wait on this device for the holder, redrawn as they change. */
export function useHeldRequestIds(botId: string | undefined, session: string): ReadonlySet<string> {
  const subscribe = useCallback((listener: () => void) => {
    heldListeners.add(listener);
    return () => void heldListeners.delete(listener);
  }, []);
  const joined = useSyncExternalStore(subscribe, () =>
    heldRowsOf(botId)
      .filter((row) => row.session === session && row.reason === undefined)
      .map((row) => row.request.requestId)
      .join("\n"),
  );
  return useMemo(() => new Set(joined === "" ? [] : joined.split("\n")), [joined]);
}

/** Held messages handed to the holder right now, and those of them cancelled meanwhile. */
const handing = new Set<string>();
const cancelledWhileHanding = new Set<string>();
/**
 * Held messages cancelled while they were being handed over, which the holder took anyway or may
 * have taken (the hand-over got no answer).
 */
const sentDespiteCancel = new Set<string>();
/** The holder kept the message and its turn goes on; the wait for its reply ended in an update. */
const REPLY_HANDED_OVER = "SUPERVISOR_REPLY_HANDED_OVER";

/**
 * Drops a message held on this device. One already being handed to the holder cannot be called
 * back: it stays cancelled if the holder refuses it, and is listed as sent if the holder takes it.
 */
export function cancelHeldMessage(client: SupervisorChatClient, requestId: string): void {
  if (handing.has(requestId)) cancelledWhileHanding.add(requestId);
  hold(client, heldRows(client).filter((row) => row.request.requestId !== requestId));
}

/** The request ids cancelled here that the holder took before the cancel, redrawn as they change. */
export function useSentDespiteCancel(): ReadonlySet<string> {
  const subscribe = useCallback((listener: () => void) => {
    heldListeners.add(listener);
    return () => void heldListeners.delete(listener);
  }, []);
  const joined = useSyncExternalStore(subscribe, () => [...sentDespiteCancel].join("\n"));
  return useMemo(() => new Set(joined === "" ? [] : joined.split("\n")), [joined]);
}

/** What a message held on this device says in place of "Sending…". */
export function supervisorHeldBubbleText(language: Language): string {
  return FILE_COPY[language].heldBubble;
}

export function supervisorHeldCancelText(language: Language): string {
  return FILE_COPY[language].heldCancel;
}

/** What a message cancelled too late says: the holder already had it. */
export function supervisorHeldSentAnywayText(language: Language): string {
  return FILE_COPY[language].heldSentAnyway;
}

/** No answer from the holder: the message may be sent again under the same request id. */
const unanswered = (status: number | null) => status === null || status >= 500;

/** Codes that say the holder could not be reached, not that it refused. */
const HOLDER_AWAY = new Set(["SUPERVISOR_UNAVAILABLE", "CHAT_OFFLINE", "INVENTORY_INCOMPLETE", "SUPERVISOR_STANDBY"]);

const FILE_COPY = {
  en: {
    away: "The supervisor's computer can't be reached, so files can't be attached now. Your text stays; attach the files again once it is back.",
    older: "The supervisor's computer runs an older Ferryx that can't take files from here. Update Ferryx on that computer to attach files.",
    tooLarge: (files: number, mb: number) => `A message takes up to ${files} files of ${mb} MB each. Send fewer or smaller files.`,
    type: "This file can't be attached. Images, text files and PDFs can.",
    typeNamed: (type: string) => `${type} files can't be attached here. Images, text files and PDFs can.`,
    unreadable: (type: string) =>
      `The agent can't read ${type} images, and the supervisor's computer can't convert them. Save it as JPEG or PNG and attach it again.`,
    gone: "A file of this message is no longer on the supervisor's computer. Attach it again.",
    sent: "This file belongs to a message that was already sent.",
    forbidden: "Files can be attached only in your own sessions, from a device allowed to control the computer.",
    failed: "The file couldn't be saved on the supervisor's computer. Try again.",
    reattach: (names: string) =>
      `The supervisor moved to another computer and ${names} stayed behind. Attach it again; your text is kept.`,
    leftBehind: "Not run: its files stayed on the computer the supervisor moved from. Attach them again and resend.",
    chatOutdated:
      "The supervisor's computer runs an older Ferryx that can't hold this chat. Update Ferryx on that computer; trying again here won't help.",
    chatAway:
      "The supervisor's computer is unreachable, so new sessions can't open. Messages you send are kept here and delivered when it returns.",
    chatWaiting: "Waiting for the supervisor's computer.",
    heldBubble: "Kept on this device until the supervisor's computer answers",
    heldCancel: "Cancel",
    heldSentAnyway: "Already sent; it could not be cancelled",
  },
  ko: {
    away: "수퍼바이저 컴퓨터에 연결할 수 없어 지금은 파일을 첨부할 수 없습니다. 입력한 글은 남아 있으니, 연결되면 파일을 다시 첨부하세요.",
    older: "수퍼바이저 컴퓨터의 Ferryx가 오래된 버전이라 여기서 보낸 파일을 받을 수 없습니다. 그 컴퓨터의 Ferryx를 업데이트하세요.",
    tooLarge: (files: number, mb: number) => `메시지 하나에는 파일을 ${files}개까지, 각각 ${mb}MB까지 첨부할 수 있습니다. 개수나 크기를 줄여 주세요.`,
    type: "이 파일은 첨부할 수 없습니다. 이미지, 텍스트 파일, PDF만 첨부할 수 있습니다.",
    typeNamed: (type: string) => `${type} 파일은 여기에 첨부할 수 없습니다. 이미지, 텍스트 파일, PDF만 첨부할 수 있습니다.`,
    unreadable: (type: string) =>
      `에이전트는 ${type} 이미지를 읽지 못하고, 수퍼바이저 컴퓨터에서 변환할 수도 없습니다. JPEG나 PNG로 저장해 다시 첨부하세요.`,
    gone: "이 메시지의 파일이 수퍼바이저 컴퓨터에 더 이상 없습니다. 다시 첨부하세요.",
    sent: "이미 보낸 메시지에 포함된 파일입니다.",
    forbidden: "파일은 내 세션에서만, 컴퓨터를 제어할 수 있는 기기에서만 첨부할 수 있습니다.",
    failed: "수퍼바이저 컴퓨터에 파일을 저장하지 못했습니다. 다시 시도하세요.",
    reattach: (names: string) =>
      `수퍼바이저가 다른 컴퓨터로 옮겨져 ${names} 파일이 이전 컴퓨터에 남았습니다. 다시 첨부하세요. 입력한 글은 그대로 있습니다.`,
    leftBehind: "실행하지 않았습니다. 첨부 파일이 수퍼바이저가 옮겨지기 전 컴퓨터에 남아 있습니다. 파일을 다시 첨부해 보내세요.",
    chatOutdated:
      "수퍼바이저 컴퓨터의 Ferryx가 오래된 버전이라 이 채팅을 받을 수 없습니다. 그 컴퓨터의 Ferryx를 업데이트하세요. 여기서 다시 시도해도 해결되지 않습니다.",
    chatAway:
      "수퍼바이저 컴퓨터에 연결할 수 없어 새 세션을 열 수 없습니다. 보내는 메시지는 이 기기에 보관했다가 연결되면 전달합니다.",
    chatWaiting: "수퍼바이저 컴퓨터를 기다리는 중입니다.",
    heldBubble: "수퍼바이저 컴퓨터가 응답할 때까지 이 기기에 보관 중",
    heldCancel: "취소",
    heldSentAnyway: "이미 보내져 취소할 수 없었습니다",
  },
} as const;

type Language = keyof typeof FILE_COPY;

/**
 * A holder from before pane sessions has no pane route: its device route answers 404 with no
 * refusal of its own (`httpChatError` names it `HTTP_404`), and a forwarding daemon says so by code.
 */
export function holderLacksPaneChat(error: Pick<ChatError, "code" | "status">): boolean {
  return error.code === "SUPERVISOR_HOLDER_OUTDATED" || (error.status === 404 && error.code === "HTTP_404");
}

/** The same missing route, answered through the desktop's relay as a bare 404 with no refusal. */
function bareMissingRoute(reply: { readonly status: number; readonly body: unknown }): boolean {
  const body = reply.body;
  return reply.status === 404 && !(typeof body === "object" && body !== null && "error" in body);
}

/** What the chat says while the holder runs a Ferryx too old for it. */
export function supervisorHolderOutdatedText(language: Language): string {
  return FILE_COPY[language].chatOutdated;
}

/** What the chat says while the holder cannot be reached: sends are held here. */
export function supervisorHolderAwayText(language: Language): string {
  return FILE_COPY[language].chatAway;
}

/** The types an agent reads as they are: what a holder that names none takes. */
const AGENT_READS: readonly AttachmentMediaType[] = REFERENCE_ALLOWED_MEDIA_TYPES;

/** The folder staged files live in, in the composer's mentions and in a stored message's paths. */
const STAGED_DIR = ".ferryx-reference-chat-files";

/** The composer's mention of a staged file: `@.ferryx-reference-chat-files/<id>/<name>`. */
const STAGED_MENTION = /@\.ferryx-reference-chat-files\/([0-9a-fA-F-]{36})\//g;

/**
 * The holder's `detail` of a waiting message it failed because the files it names stayed on the
 * computer the supervisor moved from (`supervisor_pane_files::FILES_LEFT_BEHIND`).
 */
export const SUPERVISOR_FILES_LEFT_BEHIND = "its files stayed on the computer the supervisor moved from";

/** The note a sent message's failure shows, in the person's language, when the holder gave one. */
export function supervisorPaneFailureNote(detail: string | null, language: Language): string | null {
  if (detail === null) return null;
  if (detail === SUPERVISOR_FILES_LEFT_BEHIND) return FILE_COPY[language].leftBehind;
  // A failed turn stores `{code}: {message}` (messages.rs settle); the holder already words the
  // message for the owner (`held_words`), so only the code is dropped.
  const coded = /^[A-Z][A-Z0-9_]*: ([\s\S]+)$/.exec(detail);
  const words = (coded ? coded[1]! : detail).trim();
  return words === "" ? null : words;
}

const MESSAGE_NOTE = {
  en: { failed: "Failed", uncertain: "Not confirmed: it may have run", stopping: "Stopping" },
  ko: { failed: "실패", uncertain: "확인되지 않음: 실행됐을 수 있습니다", stopping: "멈추는 중" },
} as const;

/**
 * What a sent message's row adds after its origin: its failure, an unconfirmed turn, or a stop the
 * holder has not confirmed yet (the typed `stopping` field, messages.rs `Message::stopping`).
 */
export function supervisorMessageNote(record: SupervisorMessageRecord, language: Language): string | null {
  const words = MESSAGE_NOTE[language];
  switch (record.state) {
    case "failed": {
      const why = supervisorPaneFailureNote(record.detail, language);
      return why ? `${words.failed} · ${why}` : words.failed;
    }
    case "uncertain":
      return words.uncertain;
    default:
      return record.stopping === true ? words.stopping : null;
  }
}

/** What this client staged while the page lives, by attachment id: a holder that lacks it gets it again. */
type Picked = { readonly payload: ReferenceFileStagePayload; readonly mention: string };
const picked = new Map<string, Picked>();
const PICKED_KEPT = 8;

function remember(id: string, entry: Picked): void {
  picked.delete(id.toLowerCase());
  picked.set(id.toLowerCase(), entry);
  for (const oldest of picked.keys()) {
    if (picked.size <= PICKED_KEPT) break;
    picked.delete(oldest);
  }
}

/** The mention of staged file `id` in a draft, with the space after it. */
const mentionOf = (id: string) => new RegExp(`@\\.ferryx-reference-chat-files/${id}/(\\S+) ?`, "gi");

/** The ids of the staged files `text` names. */
export function stagedFileIds(text: string): readonly string[] {
  return [...new Set(Array.from(text.matchAll(STAGED_MENTION), (match) => match[1]!.toLowerCase()))];
}

/**
 * What the holder takes as files: its bounds, `"older"` when its sessions answer names none, or
 * `"away"` while it cannot be reached (or has not answered yet).
 */
export type SupervisorPaneFiles = SupervisorPaneFileLimits | "older" | "away";

/** The holder's refusal of a file, or of a message naming files, as the person reads it. */
function fileRefusal(
  language: Language,
  code: string,
  limits: SupervisorPaneFileLimits | null,
  mediaType?: string,
): ReferenceFileError {
  const copy = FILE_COPY[language];
  const said = (scope: ScopeErrorCode, message: string) => new ReferenceFileError(scope, message);
  if (HOLDER_AWAY.has(code)) return said("UNSUPPORTED", copy.away);
  const label = mediaType === undefined ? null : referenceMediaTypeLabel(mediaType);
  switch (code) {
    case "SUPERVISOR_HOLDER_OUTDATED":
      return said("UNSUPPORTED", copy.older);
    case "PAYLOAD_TOO_LARGE":
      return said(
        "PAYLOAD_TOO_LARGE",
        copy.tooLarge(limits?.maxFiles ?? 8, Math.floor((limits?.maxFileBytes ?? 10 * 1024 * 1024) / (1024 * 1024))),
      );
    case "UNSUPPORTED_MEDIA_TYPE":
      return said("INVALID_REQUEST", copy.unreadable(label ?? "this"));
    case "INVALID_REQUEST":
      return said("INVALID_REQUEST", label === null ? copy.type : copy.typeNamed(label));
    case "NOT_FOUND":
      return said("NOT_FOUND", copy.gone);
    case "REQUEST_CONFLICT":
      return said("REQUEST_CONFLICT", copy.sent);
    case "FORBIDDEN":
      return said("FORBIDDEN", copy.forbidden);
    default:
      return said("UNSUPPORTED", copy.failed);
  }
}

/**
 * The pane chat's file staging for a supervisor session, the same for every client: each file
 * goes to the holder as a `fileStage` request of the session and comes back as the ordinary
 * receipt, whose mention the holder turns into the file's local path when the message is sent.
 */
export function supervisorPaneFileStaging(
  client: SupervisorChatClient,
  session: string,
  files: SupervisorPaneFiles,
  language: Language,
  holder: string | null = null,
): DesktopChatFileStaging {
  const limits = typeof files === "object" ? files : null;
  const refusal = (code: string, mediaType?: string) => fileRefusal(language, code, limits, mediaType);
  // Only a request that got no answer at all means the holder is away; a refusal says why.
  const failedCall = (error: ChatError) =>
    refusal(error.status === null ? "SUPERVISOR_UNAVAILABLE" : holderLacksPaneChat(error) ? "SUPERVISOR_HOLDER_OUTDATED" : error.code);
  const call = async (kind: "fileStage" | "fileRemove" | "fileKeep", params: unknown, mediaType?: string): Promise<unknown> => {
    if (files === "away") throw refusal("SUPERVISOR_UNAVAILABLE");
    if (files === "older") throw refusal("SUPERVISOR_HOLDER_OUTDATED");
    const answer = await client.supervisorPane(session, { kind, requestId: newRequestId(), params });
    if (!answer.ok) throw failedCall(answer.error);
    const body = answer.value.body as { readonly error?: { readonly code?: unknown }; readonly data?: unknown } | null;
    if (body?.error) throw refusal(typeof body.error.code === "string" ? body.error.code : "INTERNAL", mediaType);
    if (answer.value.status < 200 || answer.value.status >= 300) throw refusal("INTERNAL");
    return body?.data;
  };
  type Staged = { readonly receipt?: Record<string, unknown>; readonly displayName?: unknown; readonly mentionText?: unknown };
  // The holder is this session's owning host; the composer names it by the bot.
  const asOwned = (staged: Staged, hostId: string) => ({ ...staged, receipt: { ...staged.receipt, hostId } });
  const receiptOf = (staged: Staged, hostId: string): ReferenceFileReceipt | null => {
    const owned = asOwned(staged, hostId);
    const receipt = owned.receipt as unknown as ReferenceFileReceipt["receipt"];
    return typeof owned.displayName === "string" && typeof owned.mentionText === "string" && typeof receipt.attachmentId === "string"
      ? { receipt, displayName: owned.displayName, mentionText: owned.mentionText }
      : null;
  };
  return {
    capabilities: [DESKTOP_CHAT_FILE_CAPABILITY],
    ...(limits
      ? {
          limits: {
            maxFileBytes: limits.maxFileBytes,
            maxFilesPerTurn: limits.maxFiles,
            maxTurnBytes: limits.maxMessageBytes,
            unreferencedTtlMs: ATTACHMENT_UNREFERENCED_TTL_MS,
          },
        }
      : {}),
    mediaTypes: limits?.mediaTypes ?? AGENT_READS,
    // The composer's own checks (type, size, count) word their refusals for this person too.
    describe: (error) => {
      if (error.code !== "PAYLOAD_TOO_LARGE" && error.code !== "INVALID_REQUEST") return error;
      const named = (error.details as { readonly mediaType?: unknown } | undefined)?.mediaType;
      return refusal(error.code, typeof named === "string" ? named : undefined);
    },
    restoreKey: `${holder ?? ""}|${typeof files === "object" ? "ready" : files}`,
    // The files the draft names, from this holder. One it lacks (the supervisor moved, or the file
    // aged out) is staged here again while this page still has its bytes; otherwise its mention
    // leaves the draft and the person is told to attach it again. The text stays.
    restore: async (target, draft) => {
      if (typeof files !== "object") return null;
      const named = stagedFileIds(draft);
      let data: { readonly files?: readonly Staged[] } | null;
      try {
        data = (await call("fileKeep", { keep: named })) as typeof data;
      } catch {
        // Not asked this time: a send the holder cannot match is refused by it; the next load asks again.
        return null;
      }
      const kept = (data?.files ?? []).flatMap((staged) => receiptOf(staged, target.hostId) ?? []);
      const here = new Set(kept.map((entry) => entry.receipt.attachmentId.toLowerCase()));
      const again: ReferenceFileReceipt[] = [];
      const swaps: (readonly [string, string])[] = [];
      const lost: string[] = [];
      for (const id of named.filter((id) => !here.has(id))) {
        const before = picked.get(id);
        const staged = before
          ? await call("fileStage", before.payload, before.payload.mediaType).then(
              (value) => receiptOf((value ?? {}) as Staged, target.hostId),
              () => null,
            )
          : null;
        if (before && staged) {
          again.push(staged);
          swaps.push([before.mention.trimEnd(), staged.mentionText.trimEnd()]);
          picked.delete(id);
          remember(staged.receipt.attachmentId, { payload: before.payload, mention: staged.mentionText });
        } else {
          lost.push(id);
        }
      }
      if (swaps.length === 0 && lost.length === 0) return { files: kept };
      const names = lost.map((id) => [...draft.matchAll(mentionOf(id))][0]?.[1] ?? id);
      return {
        files: [...kept, ...again],
        rewrite: (text) => {
          let out = text;
          for (const [from, to] of swaps) out = out.split(from).join(to);
          for (const id of lost) out = out.replace(mentionOf(id), "");
          return out;
        },
        ...(lost.length > 0 ? { notice: new ReferenceFileError("NOT_FOUND", FILE_COPY[language].reattach(names.join(", "))) } : {}),
      };
    },
    transport: {
      stage: async (target, payload, signal) => {
        signal.throwIfAborted();
        const data = (await call("fileStage", payload, payload.mediaType)) as Staged | null;
        signal.throwIfAborted();
        const id = data?.receipt?.attachmentId;
        if (typeof id === "string" && typeof data?.mentionText === "string") remember(id, { payload, mention: data.mentionText });
        return asOwned(data ?? {}, target.hostId);
      },
      cancel: async (_target, attachmentId) => {
        await call("fileRemove", { attachmentId });
        picked.delete(attachmentId.toLowerCase());
        return true;
      },
      remove: async (_target, attachmentId) => {
        await call("fileRemove", { attachmentId });
        picked.delete(attachmentId.toLowerCase());
        return true;
      },
    },
  };
}

/** Bots whose held messages are being sent now: a second sender waits for the next round. */
const flushing = new Set<string>();

/**
 * Sends what waited for the holder. The holder dedupes by request id, so a repeat after a reload
 * is safe; one sender per bot at a time keeps two callers from settling the same row twice.
 */
export async function flushHeldMessages(client: SupervisorChatClient, language: Language = "en"): Promise<void> {
  const bot = client.botId ?? "default";
  if (flushing.has(bot)) return;
  flushing.add(bot);
  try {
    for (const item of heldRows(client)) {
      if (item.reason !== undefined) continue;
      const id = item.request.requestId;
      handing.add(id);
      const answer = await client.supervisorPane(item.session, item.request).finally(() => handing.delete(id));
      // A cancel during the hand-over already removed the row; it never comes back.
      const cancelled = cancelledWhileHanding.delete(id);
      // No answer: the holder may have taken it. A cancelled one is gone from the held rows, so it
      // is listed as possibly sent rather than shown as cancelled while it may run.
      if (!answer.ok && unanswered(answer.error.status)) {
        if (cancelled) {
          sentDespiteCancel.add(id);
          hold(client, heldRows(client));
        }
        return;
      }
      const outdated = answer.ok ? bareMissingRoute(answer.value) : holderLacksPaneChat(answer.error);
      const reply = outdated
        ? { ok: false as const, message: FILE_COPY[language].chatOutdated }
        : answer.ok
          ? desktopChatReply<unknown>(item.request, answer.value)
          : { ok: false as const, message: answer.error.message };
      const rest = heldRows(client).filter((row) => row.request.requestId !== id);
      // Kept by the holder with its reply wait ended in an update: taken, as a reply would say.
      const taken = reply.ok || ("code" in reply && reply.code === REPLY_HANDED_OVER);
      if (cancelled && taken) sentDespiteCancel.add(id);
      hold(client, taken || cancelled || reply.ok ? rest : [...rest, { ...item, reason: reply.message }]);
    }
  } finally {
    flushing.delete(bot);
  }
}

/** How often messages held on this device are offered to the holder again. */
const HELD_RETRY_MS = 15_000;

/**
 * The held message count of `client`'s bot; while any wait, they are offered to the holder again
 * on a timer, whether or not a chat surface is open. Mount it where the supervisor panel lives.
 */
export function useHeldMessageDelivery(client: SupervisorChatClient, language: Language): number {
  const held = useHeldMessageCount(client.botId);
  const waiting = held > 0;
  useEffect(() => {
    if (!waiting) return;
    const timer = setInterval(() => void flushHeldMessages(client, language), HELD_RETRY_MS);
    return () => clearInterval(timer);
  }, [client, language, waiting]);
  return held;
}

/** The holder's refusals of a message because of the files it names. */
const FILE_FAILURES = new Set(["NOT_FOUND", "PAYLOAD_TOO_LARGE", "UNSUPPORTED_MEDIA_TYPE"]);

export function supervisorPaneTransport(client: SupervisorChatClient, session: string, language: Language = "en"): DesktopChatTransport {
  const send = async <T>(input: DesktopChatRequest, signal: AbortSignal): Promise<DesktopChatResult<T>> => {
    signal.throwIfAborted();
    const answer = await client.supervisorPane(session, input);
    signal.throwIfAborted();
    const params = input.params as { readonly action?: string; readonly id?: string; readonly text?: string };
    // A message that names files and is refused for them says so in the person's language.
    const namesFiles = params.text?.includes(STAGED_DIR) === true;
    const worded = <R extends { readonly ok: false; readonly code: string; readonly message: string }>(failed: R): R =>
      namesFiles && FILE_FAILURES.has(failed.code) ? { ...failed, message: fileRefusal(language, failed.code, null).message } : failed;
    const mine = () => heldRows(client).filter((row) => row.session === session);
    const rows = () =>
      mine().map((row) => ({
        id: row.request.requestId,
        text: row.text,
        state: row.reason === undefined ? "queued" : "failed",
        reason: row.reason ?? FILE_COPY[language].chatWaiting,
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
    const sends = input.kind === "submit" || (input.kind === "queue" && params.action === "enqueue");
    // The holder stored the message and its turn goes on; only the wait for the reply ran out
    // across a daemon update. It is sent: a failed bubble would invite a resend under a new
    // request id, which is a second turn. The reply comes with the transcript.
    const kept = () => data(input.kind === "queue" ? { rows: rows() } : null);
    if (!answer.ok) {
      if (sends && answer.error.code === REPLY_HANDED_OVER) return kept();
      if (unanswered(answer.error.status)) {
        if (sends) {
          // A retry of a held message carries its request id and replaces it; the same text sent
          // again on purpose is a new message.
          hold(client, [...heldRows(client).filter((row) => row.request.requestId !== input.requestId), { session, text: params.text ?? "", request: input }]);
          return data(input.kind === "queue" ? { rows: rows() } : null);
        }
        if (input.kind === "queue") return data({ rows: rows() });
      }
      if (holderLacksPaneChat(answer.error)) {
        return { ok: false, code: "SUPERVISOR_HOLDER_OUTDATED", message: FILE_COPY[language].chatOutdated };
      }
      return worded({ ok: false, code: answer.error.code, message: answer.error.message });
    }
    if (bareMissingRoute(answer.value)) {
      return { ok: false, code: "SUPERVISOR_HOLDER_OUTDATED", message: FILE_COPY[language].chatOutdated };
    }
    const reply = desktopChatReply<T>(input, answer.value);
    if (!reply.ok && sends && reply.code === REPLY_HANDED_OVER) return kept();
    if (!reply.ok) return worded(reply);
    if (input.kind !== "queue") return reply;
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

/** The surfaces whose name is a word, in Korean; the rest are names and stay as they are. */
const SURFACES_KO: Readonly<Record<string, string>> = { desktop: "앱", phone: "휴대폰" };

export function originLabel(surface: string): string {
  return (resolveMailLanguage() === "ko" ? SURFACES_KO[surface] : undefined) ?? SURFACES[surface] ?? surface;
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
