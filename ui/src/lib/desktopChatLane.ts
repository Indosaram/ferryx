import { useCallback, useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState } from "react";
import type { MobileChatMessageProps } from "../remote/chat/MobileChatMessage";
import type { ReferenceOlderState, ReferencePartRenderContext } from "../remote/chat/MobileChatComponents";
import type { ComposerControlChange, ComposerControlNotice } from "../remote/chat/MobileChatComposer";
import type { ChipItem } from "../remote/chat/composer/chipTypes";
import { classifyReferenceControlResponse } from "../remote/chat/referenceControl";
import { referenceDrafts } from "../remote/chat/referenceDraft";
import {
  SEND_QUEUE_UNSUPPORTED,
  pendingEnqueue,
  useSendQueue,
  type ScheduledSendRow,
  type SendQueueCall,
  type SendQueueParams,
} from "../remote/chat/scheduledSendQueue";
import type { ReferencePayloadResult } from "../remote/chat/referencePayload";
import { referenceAnswerFromText, referenceAnswerHint, type ReferenceTypedAnswer } from "../remote/chat/referencePromptAnswer";
import {
  useReferenceImageCache,
  useStagedAttachmentPreviews,
} from "../remote/chat/useReferenceImageCache";
import {
  REFERENCE_SUBMIT_MAX_CHARS,
  referenceAnswerIsSingleChoice,
  referenceHistoryDisclosure,
  referenceIsOutcomeUnknown,
  referencePromptNeedsConfirmation,
  referenceTargetKey,
  type ReferenceComposerCapabilities,
  type ReferenceHistoryCursor,
  type ReferenceHistoryPage,
  type ReferenceImageRef,
  type ReferencePayloadRef,
  type ReferencePrompt,
  type ReferencePromptAnswerPayload,
  type ReferenceTargetRef,
  type ReferenceTurn,
} from "../remote/chat/referenceTypes";
import { userFacingError } from "./userFacingError";
import { tr } from "../mail/app/i18n/language";
import {
  DESKTOP_CHAT_AMBIGUOUS,
  DESKTOP_CHAT_EXITED,
  DESKTOP_CHAT_HELD,
  CHAT_ALLOW_RESEND_LABEL,
  DESKTOP_CHAT_NO_TARGET,
  DESKTOP_CHAT_OUTCOME_UNKNOWN,
  DESKTOP_CHAT_PROMPT_CHANGED,
  DESKTOP_CHAT_REFRESH_FAILED,
  DESKTOP_CHAT_SEND_FAILED,
  DESKTOP_CHAT_STOP_FAILED,
  DESKTOP_CHAT_STOP_REFUSED,
  DESKTOP_CHAT_TOO_LONG,
  DESKTOP_CHAT_VIEW_ONLY,
  DesktopChatRefusal,
  desktopChatMessagesFromTurns,
  desktopChatMutate,
  desktopChatRestoreDraft,
  desktopChatSessionExited,
  desktopChatStopCapability,
  desktopChatTargetFor,
  desktopChatUniqueIds,
  desktopChatUserTextCount,
  newDesktopChatRequestId,
  type DesktopChatIdentity,
  type DesktopChatTransport,
} from "./desktopChat";
import type { TerminalActivityState } from "./activity";
import type { TerminalSession } from "./types";
import { chatHostRefusalOf, chatNoAgentText, chatNoReaderText, chatRefusedWithoutAgent, sameChatHostRefusal, type ChatHostRefusal } from "./chatHostRefusal";
import {
  ReferenceFileError,
  referenceFileLimitMessage,
  stageReferenceChatFile,
  referenceMentionInsertion,
  referenceMentionPathOf,
  type ReferenceFileLimits,
  type ReferenceFileStagingTransport,
} from "../remote/chat/referenceFiles";
import type { ReferenceFileReceipt } from "../remote/chat/referenceTypes";
import type { AttachmentMediaType, TargetRef } from "./scopedContracts";

/**
 * A file refusal as the person reads it: the surface's own wording when it has one (the
 * supervisor pane names its holder's limits), else the sentence both chat clients show for a file
 * over a limit or of a refused kind. Code and details stay, so a host refusal is still recognised.
 */
export function describeFileRefusal(staging: Pick<DesktopChatFileStaging, "describe">, refusal: ReferenceFileError): ReferenceFileError {
  if (staging.describe) return staging.describe(refusal);
  const limit = referenceFileLimitMessage(refusal.code, refusal.details);
  return limit === null ? refusal : new ReferenceFileError(refusal.code, limit, refusal.retryable, refusal.details);
}

/** Reuse the owning host's advertised upload capability and existing staging adapter. */
export interface DesktopChatFileStaging {
  readonly capabilities: readonly string[];
  readonly transport: ReferenceFileStagingTransport;
  /** The owning host's own bounds, when they differ from the scoped ones. */
  readonly limits?: ReferenceFileLimits;
  /** The types the owning host takes, when they differ from the scoped ones. */
  readonly mediaTypes?: readonly AttachmentMediaType[];
  /** The refusal as this surface words it for the person. */
  readonly describe?: (error: ReferenceFileError) => ReferenceFileError;
  /**
   * Once per target and `restoreKey`: the files staged earlier that `draft` still names, as
   * receipts, the host letting go of this client's others; `null` when the host could not be asked.
   */
  readonly restore?: (target: TargetRef, draft: string) => Promise<DesktopChatRestored | null>;
  /** Names the host the files are staged on: when it changes, `restore` is asked again. */
  readonly restoreKey?: string;
}

/** What `restore` found: the draft's files as receipts, and how its mentions changed. */
export interface DesktopChatRestored {
  readonly files: readonly ReferenceFileReceipt[];
  /** Applied to the draft as it is then: mentions of files staged again, or no longer there. */
  readonly rewrite?: (draft: string) => string;
  /** What the person must know, such as a file to attach again. */
  readonly notice?: ReferenceFileError;
}
export const DESKTOP_CHAT_FILE_CAPABILITY = "pairedPasteUploadV1";

export const DESKTOP_CHAT_DEFAULT_POLL_MS = 2000;

export interface UseDesktopChatArgs {
  readonly session: TerminalSession;
  /** The agent's own observed turn state. Without an observation the pane is not running. */
  readonly activityState?: TerminalActivityState | null;
  readonly identity: DesktopChatIdentity;
  readonly transport: DesktopChatTransport;
  /** Reads run only while visible; state survives being hidden. */
  readonly visible: boolean;
  /** History/prompt poll while visible and not exited; 0 disables polling. */
  readonly pollMs?: number;
  readonly fileStaging?: DesktopChatFileStaging;
  /**
   * The transport reads the chat by its session, not by the pane's agent (the supervisor's own
   * sessions), so a session with no agent named is still read.
   */
  readonly readsWithoutAgent?: boolean;
}

export interface DesktopChatLane {
  readonly stagedFiles: readonly ReferenceFileReceipt[];
  readonly attaching: boolean;
  readonly attachError: ReferenceFileError | null;
  readonly attachFiles: (files: readonly File[]) => Promise<void>;
  /**
   * Stage files for a prompt's answer field (G6's `ReferencePromptCard.onAttachAnswerFiles`).
   * Nothing here touches the draft or the composer's staged files: an answer set is the card's
   * own, so the same host route returns receipts and the card decides what the answer text says.
   * A refusal throws, and the card reports it against the files that asked for it.
   */
  readonly attachAnswerFiles: (files: readonly File[]) => Promise<readonly ReferenceFileReceipt[]>;
  readonly removeStagedFile: (attachmentId: string) => Promise<void>;
  readonly attachmentPreviewUrl: (receipt: ReferenceFileReceipt) => string | null;
  readonly referenceContext: ReferencePartRenderContext;
  readonly searchWorkspaceFiles: (query: string) => Promise<readonly ChipItem[]>;
  readonly applyControl: (change: ComposerControlChange) => void;
  readonly controlNotice: ComposerControlNotice | null;
  readonly queuedMessages: readonly ScheduledSendRow[];
  readonly queueMessage: (text: string) => boolean;
  readonly steerMessage: (text: string) => boolean;
  readonly cancelQueued: (id: string) => void;
  readonly editQueued: (id: string, text: string) => void;
  readonly sendQueuedNow: (id: string) => void;
  readonly retryQueued: (id: string) => void;
  readonly interruptQueued: (id: string) => void;
  readonly target: ReferenceTargetRef | null;
  readonly exited: boolean;
  readonly messages: readonly MobileChatMessageProps[];
  readonly pageDisclosure: string | null;
  readonly composerCapabilities: ReferenceComposerCapabilities | null;
  readonly hasOlderPage: boolean;
  readonly loadedOlder: boolean;
  readonly olderState: ReferenceOlderState;
  readonly warnings: readonly string[];
  readonly composerWarning: string | null;
  readonly composerWarningAction: { readonly label: string; readonly onAction: () => void } | null;
  /**
   * Why the paired host that owns this pane refused the latest read, send or file, named by the
   * daemon's `details.cause`. Cleared by the next read that succeeds.
   */
  readonly hostRefusal: ChatHostRefusal | null;
  /**
   * Whether a history page has ever been read for this pane's target. Until one has, the lane has
   * no transcript to show, so a pane refused on first open shows the refusal alone.
   */
  readonly historyLoaded: boolean;
  /** Drops the named refusal (and a file error that carried one) and reads again at once. */
  readonly retryHost: () => Promise<void>;
  readonly composerPlaceholder: string | undefined;
  readonly draft: string;
  readonly draftUnsaved: boolean;
  readonly isRunning: boolean;
  readonly prompt: ReferencePrompt | null;
  readonly screenRevision: string | null;
  readonly promptGeneration: number;
  readonly promptError: string | null;
  readonly typedAnswer: ReferenceTypedAnswer | null;
  readonly setDraft: (text: string) => void;
  /** The composer's send. `false` keeps the text in the box. */
  readonly send: (text: string) => boolean;
  readonly stop: () => Promise<void>;
  /** For `ReferencePromptCard.onAnswer`: throws `DesktopChatRefusal` carrying the wire code. */
  readonly answerPrompt: (payload: ReferencePromptAnswerPayload) => Promise<boolean>;
  readonly dismissAmbiguousPrompt: () => Promise<void>;
  readonly onPromptChanged: () => void;
  readonly clearTypedAnswer: () => void;
  readonly loadOlder: () => Promise<void>;
  readonly refresh: () => Promise<void>;
}

interface PendingEcho {
  readonly id: string;
  readonly text: string;
  readonly baseline: number;
  readonly at: number;
  /** The host took it; the echo stays until a transcript turn replaces it. */
  readonly sent: boolean;
}

interface LaneState {
  readonly key: string | null;
  readonly stagedFiles: readonly ReferenceFileReceipt[];
  readonly attaching: boolean;
  readonly attachError: ReferenceFileError | null;
  readonly page: ReferenceHistoryPage | null;
  readonly older: readonly ReferenceTurn[];
  readonly olderCursor: ReferenceHistoryCursor | null;
  readonly olderHasMore: boolean;
  readonly olderState: ReferenceOlderState;
  readonly pending: readonly PendingEcho[];
  readonly unknown: { readonly text: string; readonly baseline: number } | null;
  readonly prompt: ReferencePrompt | null;
  readonly promptKnown: boolean;
  readonly screenRevision: string | null;
  readonly promptGeneration: number;
  readonly promptError: string | null;
  readonly typedAnswer: ReferenceTypedAnswer | null;
  readonly warnings: readonly string[];
  readonly conflictWarning: string | null;
  readonly controlNotice: ComposerControlNotice | null;
  readonly loadingPayloadRef: string | null;
  readonly loadedPayloads: Readonly<Record<string, ReferencePayloadResult>>;
  readonly hostRefusal: ChatHostRefusal | null;
}

function emptyLane(key: string | null): LaneState {
  return {
    key,
    stagedFiles: [],
    attaching: false,
    attachError: null,
    page: null,
    older: [],
    olderCursor: null,
    olderHasMore: false,
    olderState: "idle",
    pending: [],
    unknown: null,
    prompt: null,
    promptKnown: false,
    screenRevision: null,
    promptGeneration: 0,
    promptError: null,
    typedAnswer: null,
    warnings: [],
    conflictWarning: null,
    controlNotice: null,
    loadingPayloadRef: null,
    loadedPayloads: {},
    hostRefusal: null,
  };
}

/** Whether a queue refusal says the host has no queue, rather than anything else it refused. */
function missingQueue(reply: unknown): boolean {
  const cause = chatHostRefusalOf(reply)?.cause;
  return cause === "ownerTooOld" || cause === "localDaemonTooOld";
}

function withWarning(warnings: readonly string[], warning: string): readonly string[] {
  return warnings.includes(warning) ? warnings : [...warnings, warning];
}

function sameJsonValue(left: unknown, right: unknown): boolean {
  if (Object.is(left, right)) return true;
  if (left === null || right === null || typeof left !== "object" || typeof right !== "object") return false;
  if (Array.isArray(left) || Array.isArray(right)) {
    if (!Array.isArray(left) || !Array.isArray(right) || left.length !== right.length) return false;
    for (let index = 0; index < left.length; index += 1) {
      if (!sameJsonValue(left[index], right[index])) return false;
    }
    return true;
  }
  const leftObj = left as Record<string, unknown>;
  const rightObj = right as Record<string, unknown>;
  const leftKeys = Object.keys(leftObj);
  const rightKeys = Object.keys(rightObj);
  if (leftKeys.length !== rightKeys.length) return false;
  for (const key of leftKeys) {
    if (!Object.prototype.hasOwnProperty.call(rightObj, key)) return false;
    if (!sameJsonValue(leftObj[key], rightObj[key])) return false;
  }
  return true;
}

function sameHistoryPage(previous: ReferenceHistoryPage | null, next: ReferenceHistoryPage): boolean {
  if (previous === next) return true;
  if (previous === null) return false;
  if (
    previous.generation !== next.generation ||
    previous.turns.length !== next.turns.length ||
    previous.hasMore !== next.hasMore ||
    previous.source !== next.source ||
    previous.availability !== next.availability ||
    previous.unavailableReason !== next.unavailableReason
  ) {
    return false;
  }
  return (
    sameJsonValue(previous.cursor ?? null, next.cursor ?? null) &&
    sameJsonValue(previous.composer ?? null, next.composer ?? null) &&
    sameJsonValue(previous.turns, next.turns)
  );
}

function sendWarnings(): readonly string[] {
  return [
    chatNoAgentText(),
    DESKTOP_CHAT_SEND_FAILED,
    DESKTOP_CHAT_OUTCOME_UNKNOWN,
    DESKTOP_CHAT_VIEW_ONLY,
    SEND_QUEUE_UNSUPPORTED,
  ];
}
const WORKSPACE_FILES_LIMIT = 40;

/** Mutations are never aborted: an aborted submit could still have landed. They are fenced instead. */
const MUTATION_SIGNAL = new AbortController().signal;

interface Lane {
  readonly key: string | null;
  readonly controller: AbortController;
  reading: boolean;
}

export function useDesktopChat({
  session,
  activityState = null,
  identity,
  transport,
  visible,
  pollMs = DESKTOP_CHAT_DEFAULT_POLL_MS,
  fileStaging,
  readsWithoutAgent = false,
}: UseDesktopChatArgs): DesktopChatLane {
  const exited = desktopChatSessionExited(session);
  const { hostId, ownerId, epoch } = identity;
  const target = useMemo(
    () => desktopChatTargetFor(session, { hostId, ownerId, epoch }),
    [hostId, ownerId, epoch, session],
  );
  const targetKey = target === null ? null : referenceTargetKey(target);
  const registryId = session.agentType ?? null;

  const [state, setState] = useState<LaneState>(() => emptyLane(targetKey));
  const live = state.key === targetKey ? state : emptyLane(targetKey);
  const [looseDraft, setLooseDraft] = useState("");
  const [, bumpDrafts] = useReducer((tick: number) => tick + 1, 0);

  const transportRef = useRef(transport);
  transportRef.current = transport;
  const fileStagingRef = useRef(fileStaging);
  fileStagingRef.current = fileStaging;
  const attachingKeys = useRef(new Set<string>());
  const targetRef = useRef(target);
  const registryRef = useRef(registryId);
  registryRef.current = registryId;
  const exitedRef = useRef(exited);
  exitedRef.current = exited;
  const stateRef = useRef(live);
  stateRef.current = live;
  const laneRef = useRef<Lane>({ key: targetKey, controller: new AbortController(), reading: false });
  const stopInFlightRef = useRef(new Set<string>());
  const controlFlightRef = useRef<string | null>(null);
  const controlUnknownRef = useRef(new Map<string, string>());
  const payloadFlightRef = useRef<string | null>(null);
  const isRunningRef = useRef(false);

  useLayoutEffect(() => {
    targetRef.current = target;
    if (laneRef.current.key === targetKey) return;
    laneRef.current.controller.abort();
    laneRef.current = { key: targetKey, controller: new AbortController(), reading: false };
    payloadFlightRef.current = null;
    controlFlightRef.current = null;
  }, [target, targetKey]);

  useEffect(() => {
    if (laneRef.current.controller.signal.aborted) {
      laneRef.current = { key: targetKey, controller: new AbortController(), reading: false };
    }
    const lane = laneRef.current;
    return () => lane.controller.abort();
  }, [targetKey]);
  useEffect(() => referenceDrafts.subscribe(bumpDrafts), []);

  const stagedPreviews = useStagedAttachmentPreviews(live.stagedFiles);
  const registerPreviewRef = useRef(stagedPreviews.registerPreview);
  registerPreviewRef.current = stagedPreviews.registerPreview;
  const revokePreviewRef = useRef(stagedPreviews.revokePreview);
  revokePreviewRef.current = stagedPreviews.revokePreview;

  const isCurrent = useCallback((key: string) => laneRef.current.key === key, []);

  const patch = useCallback((key: string, update: (prev: LaneState) => LaneState) => {
    if (!isCurrent(key)) return;
    setState((prev) => update(prev.key === key ? prev : emptyLane(key)));
  }, [isCurrent]);

  // Staged files outlive the page: a draft that still names them gets them back.
  const restoredKeys = useRef(new Set<string>());
  const restoreStaged = fileStaging?.restore;
  const restoreKey = fileStaging?.restoreKey ?? "";
  useEffect(() => {
    const t = targetRef.current;
    const asked = `${targetKey}\n${restoreKey}`;
    if (t === null || targetKey === null || restoreStaged === undefined || restoredKeys.current.has(asked)) return;
    const key = targetKey;
    const signal = laneRef.current.controller.signal;
    void restoreStaged(t.target, referenceDrafts.read(t).text).then((restored) => {
      if (restored === null || signal.aborted || !isCurrent(key)) return;
      restoredKeys.current.add(asked);
      if (restored.rewrite) referenceDrafts.set(t, restored.rewrite(referenceDrafts.read(t).text));
      const draft = referenceDrafts.read(t).text;
      const back = new Set(restored.files.map((entry) => entry.receipt.attachmentId));
      patch(key, (prev) => ({
        ...prev,
        // A chip stays only while the draft still names its file on this host.
        stagedFiles: [
          ...prev.stagedFiles.filter((entry) => !back.has(entry.receipt.attachmentId) && (restored.rewrite === undefined || draft.includes(entry.mentionText.trimEnd()))),
          ...restored.files,
        ],
        attachError: restored.notice ?? prev.attachError,
      }));
    });
  }, [isCurrent, patch, restoreKey, restoreStaged, targetKey]);

  const read = useCallback(async (): Promise<void> => {
    const t = targetRef.current;
    const lane = laneRef.current;
    if (t === null || lane.reading) return;
    const key = referenceTargetKey(t);
    if (lane.key !== key) return;
    // The host reads a chat by its agent; a pane with none would only ever be refused.
    if (registryRef.current === null && !readsWithoutAgent) {
      const noReader = chatNoReaderText();
      patch(key, (prev) => prev.warnings.includes(noReader)
        ? prev
        : { ...prev, warnings: withWarning(prev.warnings.filter((warning) => warning !== DESKTOP_CHAT_REFRESH_FAILED), noReader) });
      return;
    }
    lane.reading = true;
    const signal = lane.controller.signal;
    const request = { target: t, registryId: registryRef.current };
    try {
      const [history, promptRead] = await Promise.all([
        transportRef.current(
          { ...request, kind: "history", requestId: newDesktopChatRequestId(), params: { cursor: null } },
          signal,
        ),
        exitedRef.current
          ? null
          : transportRef.current({ ...request, kind: "prompt", requestId: newDesktopChatRequestId(), params: {} }, signal),
      ]);
      if (signal.aborted || !isCurrent(key)) return;
      if (history.ok) {
        const page = history.data;
        const unknown = stateRef.current.unknown;
        if (unknown !== null && desktopChatUserTextCount(page.turns, unknown.text) > unknown.baseline) {
          referenceDrafts.settle(t, unknown.text);
          referenceDrafts.end(t);
        }
      }
      patch(key, (prev) => {
        const noReader = chatNoReaderText();
        let next: LaneState = prev.warnings.includes(noReader)
          ? { ...prev, warnings: prev.warnings.filter((warning) => warning !== noReader) }
          : prev;
        if (history.ok) {
          const page = history.data;
          const sameGeneration = prev.page === null || prev.page.generation === page.generation;
          const pageUnchanged = sameHistoryPage(prev.page, page);
          const confirmed =
            prev.unknown !== null && desktopChatUserTextCount(page.turns, prev.unknown.text) > prev.unknown.baseline;
          const nextPending = prev.pending.length === 0
            ? prev.pending
            : prev.pending.filter((echo) => desktopChatUserTextCount(page.turns, echo.text) <= echo.baseline);
          const pendingChanged = nextPending.length !== prev.pending.length;
          const nextWarnings = next.warnings.filter(
            (warning) =>
              warning !== DESKTOP_CHAT_REFRESH_FAILED &&
              warning !== prev.conflictWarning &&
              !(confirmed && warning === DESKTOP_CHAT_OUTCOME_UNKNOWN),
          );
          const warningsChanged = nextWarnings.length !== next.warnings.length || prev.conflictWarning !== null;
          const refusalCleared = prev.hostRefusal !== null;
          if (!pageUnchanged || !sameGeneration || pendingChanged || confirmed || warningsChanged || refusalCleared) {
            next = {
              ...next,
              page: pageUnchanged ? prev.page : page,
              ...(sameGeneration ? {} : { older: [], olderCursor: null, olderHasMore: false, olderState: "idle" as const }),
              pending: pendingChanged ? nextPending : prev.pending,
              unknown: confirmed ? null : prev.unknown,
              warnings: warningsChanged ? nextWarnings : next.warnings,
              conflictWarning: null,
              hostRefusal: null,
            };
          }
        } else {
          // A refusal the owning host's daemon named is shown as that sentence, not as a refresh
          // failure; the poll keeps asking and clears it once the host answers.
          const refusal = chatHostRefusalOf(history);
          if (refusal !== null) {
            if (!sameChatHostRefusal(next.hostRefusal, refusal)) next = { ...next, hostRefusal: refusal };
          } else if (history.code === "NOT_FOUND" && prev.page === null) {
            // The agent has written no conversation yet; its first message starts one.
            if (next.warnings.includes(DESKTOP_CHAT_REFRESH_FAILED) || prev.conflictWarning !== null) {
              next = {
                ...next,
                warnings: next.warnings.filter(
                  (warning) => warning !== DESKTOP_CHAT_REFRESH_FAILED && warning !== prev.conflictWarning,
                ),
                conflictWarning: null,
              };
            }
          } else if (history.code === "CONTROL_CONFLICT") {
            const conflictMessage = userFacingError({ code: history.code });
            const baseWarnings = next.warnings.filter(
              (warning) => warning !== DESKTOP_CHAT_REFRESH_FAILED && warning !== prev.conflictWarning,
            );
            const nextWarnings = withWarning(baseWarnings, conflictMessage);
            if (prev.conflictWarning !== conflictMessage || nextWarnings.length !== next.warnings.length) {
              next = { ...next, warnings: nextWarnings, conflictWarning: conflictMessage };
            }
          } else {
            const baseWarnings = prev.conflictWarning === null
              ? next.warnings
              : next.warnings.filter((warning) => warning !== prev.conflictWarning);
            const nextWarnings = withWarning(baseWarnings, DESKTOP_CHAT_REFRESH_FAILED);
            if (nextWarnings !== next.warnings || prev.conflictWarning !== null) {
              next = { ...next, warnings: nextWarnings, conflictWarning: null };
            }
          }
        }
        if (promptRead !== null && promptRead.ok) {
          const { prompt, screenRevision } = promptRead.data;
          const promptWithStatus = prompt === null || promptRead.data.answerStatus == null
            ? prompt
            : { ...prompt, answerStatus: promptRead.data.answerStatus };
          // The id names the card. A timer beside it moves only the screen revision, which must not
          // take the reader's picks away.
          const newCard = promptWithStatus?.id !== prev.prompt?.id;
          const moved = newCard || screenRevision !== prev.screenRevision;
          if (promptWithStatus === null || screenRevision === null) {
            if (
              !next.promptKnown ||
              next.prompt !== null ||
              next.screenRevision !== null ||
              next.typedAnswer !== null ||
              next.promptError !== null
            ) {
              next = { ...next, prompt: null, promptKnown: true, screenRevision: null, typedAnswer: null, promptError: null };
            }
          } else if (moved || !next.promptKnown) {
            next = {
              ...next,
              prompt: promptWithStatus,
              promptKnown: true,
              screenRevision,
              promptGeneration: newCard ? prev.promptGeneration + 1 : prev.promptGeneration,
              typedAnswer: promptWithStatus.id === prev.prompt?.id ? prev.typedAnswer : null,
            };
          }
        } else if (promptRead !== null) {
          const refusal = chatHostRefusalOf(promptRead.ok ? null : promptRead);
          const nextWarnings = refusal === null ? withWarning(next.warnings, DESKTOP_CHAT_REFRESH_FAILED) : next.warnings;
          const hostRefusal = refusal === null || sameChatHostRefusal(next.hostRefusal, refusal) ? next.hostRefusal : refusal;
          if (
            next.promptKnown ||
            next.prompt !== null || next.screenRevision !== null || next.typedAnswer !== null ||
            nextWarnings !== next.warnings || hostRefusal !== next.hostRefusal
          ) {
            next = {
              ...next,
              prompt: null,
              promptKnown: false,
              screenRevision: null,
              typedAnswer: null,
              warnings: nextWarnings,
              hostRefusal,
            };
          }
        }
        return next;
      });
    } catch {
      if (signal.aborted || !isCurrent(key)) return;
      patch(key, (prev) => ({ ...prev, warnings: withWarning(prev.warnings, DESKTOP_CHAT_REFRESH_FAILED) }));
    } finally {
      lane.reading = false;
    }
  }, [isCurrent, patch, readsWithoutAgent]);

  useEffect(() => {
    if (!visible || targetKey === null) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const hidden = () => typeof document !== "undefined" && document.hidden;
    const clear = () => {
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
    };
    const schedule = () => {
      clear();
      if (cancelled || exited || pollMs <= 0 || hidden()) return;
      timer = setTimeout(() => {
        timer = null;
        void poll();
      }, pollMs);
    };
    const poll = async (): Promise<void> => {
      if (cancelled || hidden()) return;
      await read();
      schedule();
    };
    const onVisibilityChange = () => {
      if (cancelled) return;
      if (hidden()) {
        clear();
        return;
      }
      void poll();
    };
    if (!hidden()) void poll();
    if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      cancelled = true;
      clear();
      if (typeof document !== "undefined") document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [visible, targetKey, exited, pollMs, read]);

  const loadOlder = useCallback(async (): Promise<void> => {
    const t = targetRef.current;
    const current = stateRef.current;
    const cursor = current.older.length > 0 ? current.olderCursor : current.page?.cursor ?? null;
    if (t === null || cursor === null || current.olderState === "loading" || current.page === null) return;
    const key = referenceTargetKey(t);
    const generation = current.page.generation;
    const signal = laneRef.current.controller.signal;
    patch(key, (prev) => ({ ...prev, olderState: "loading" }));
    try {
      const result = await transportRef.current(
        { kind: "history", requestId: newDesktopChatRequestId(), target: t, registryId: registryRef.current, params: { cursor } },
        signal,
      );
      if (signal.aborted) return;
      patch(key, (prev) => {
        if (!result.ok || result.data.generation !== generation || prev.page?.generation !== generation) {
          return { ...prev, olderState: "failed" };
        }
        return {
          ...prev,
          older: [...result.data.turns, ...prev.older],
          olderCursor: result.data.cursor ?? null,
          olderHasMore: result.data.hasMore && result.data.cursor != null,
          olderState: "idle",
        };
      });
    } catch {
      if (!signal.aborted) patch(key, (prev) => ({ ...prev, olderState: "failed" }));
    }
  }, [patch]);

  const attachFiles = useCallback(async (files: readonly File[]): Promise<void> => {
    const t = targetRef.current;
    if (t === null || exitedRef.current || files.length === 0) return;
    const key = referenceTargetKey(t);
    if (attachingKeys.current.has(key)) return;
    const staging = fileStagingRef.current;
    if (!staging) {
      patch(key, (prev) => ({ ...prev, attachError: new ReferenceFileError(
        "UNSUPPORTED",
        tr(
          "Files can't be attached in local chat yet. Attach the file by path in the terminal instead.",
          "로컬 채팅에서는 아직 파일을 첨부할 수 없습니다. 대신 터미널에서 경로로 파일을 첨부하세요.",
        ),
      ) }));
      return;
    }
    if (!staging.capabilities.includes(DESKTOP_CHAT_FILE_CAPABILITY)) {
      patch(key, (prev) => ({ ...prev, attachError: new ReferenceFileError(
        "UNSUPPORTED",
        tr(
          "This computer doesn't support attaching files to chat yet. Update Ferryx on that computer.",
          "이 컴퓨터는 아직 채팅에 파일 첨부를 지원하지 않습니다. 그 컴퓨터의 Ferryx를 업데이트하세요.",
        ),
      ) }));
      return;
    }
    attachingKeys.current.add(key);
    patch(key, (prev) => ({ ...prev, attaching: true, attachError: null }));
    const signal = laneRef.current.controller.signal;
    const staged = [...stateRef.current.stagedFiles];
    let at = 0;
    try {
      for (const file of files) {
        const receipt = await stageReferenceChatFile({ transport: staging.transport, limits: staging.limits, mediaTypes: staging.mediaTypes }, t, file, signal, {
          fileCount: staged.length,
          turnBytes: staged.reduce((sum, entry) => sum + entry.receipt.sizeBytes, 0),
        });
        if (signal.aborted || !isCurrent(key)) {
          const cleaned = await staging.transport.cancel(t.target, receipt.receipt.attachmentId);
          if (!cleaned) {
            throw new ReferenceFileError(
              "TIMEOUT",
              tr("That computer didn't confirm canceling the upload.", "그 컴퓨터가 업로드 취소를 확인하지 않았습니다."),
            );
          }
          return;
        }
        staged.push(receipt);
        registerPreviewRef.current(receipt.receipt.attachmentId, file);
        const path = referenceMentionPathOf(receipt.mentionText)!;
        const inserted = referenceMentionInsertion(referenceDrafts.read(t).text, path, at);
        at = inserted.caret;
        referenceDrafts.set(t, inserted.text);
        patch(key, (prev) => ({ ...prev, stagedFiles: [...prev.stagedFiles, receipt] }));
      }
    } catch (error) {
      const refusal = error instanceof ReferenceFileError
        ? error
        : new ReferenceFileError("UNSUPPORTED", userFacingError(error, { lead: tr("Couldn't attach the file.", "파일을 첨부하지 못했습니다.") }));
      patch(key, (prev) => ({ ...prev, attachError: describeFileRefusal(staging, refusal) }));
    } finally {
      attachingKeys.current.delete(key);
      patch(key, (prev) => ({ ...prev, attaching: false }));
    }
  }, [isCurrent, patch]);

  const removeStagedFile = useCallback(async (attachmentId: string): Promise<void> => {
    const t = targetRef.current;
    const staging = fileStagingRef.current;
    if (t === null || staging === undefined) return;
    const key = referenceTargetKey(t);
    const receipt = stateRef.current.stagedFiles.find((entry) => entry.receipt.attachmentId === attachmentId);
    if (!receipt || referenceDrafts.isUnknownHeld(t)) return;
    try {
      if (!await staging.transport.remove(t.target, attachmentId)) {
        throw new ReferenceFileError(
          "TIMEOUT",
          tr("That computer didn't confirm removing the file.", "그 컴퓨터가 파일 제거를 확인하지 않았습니다."),
        );
      }
      referenceDrafts.set(t, referenceDrafts.read(t).text.split(receipt.mentionText).join(""));
      revokePreviewRef.current(attachmentId);
      patch(key, (prev) => ({ ...prev, stagedFiles: prev.stagedFiles.filter((entry) => entry !== receipt), attachError: null }));
    } catch (error) {
      const refusal = error instanceof ReferenceFileError
        ? error
        : new ReferenceFileError("UNSUPPORTED", userFacingError(error, { lead: tr("Couldn't remove the file.", "파일을 제거하지 못했습니다.") }));
      patch(key, (prev) => ({ ...prev, attachError: describeFileRefusal(staging, refusal) }));
    }
  }, [patch]);

  // A prompt's answer files: the same host route and receipt as the composer's, with none of
  // the composer's state. The card owns the answer set; a refusal reaches it as a throw.
  const attachAnswerFiles = useCallback(async (files: readonly File[]): Promise<readonly ReferenceFileReceipt[]> => {
    const t = targetRef.current;
    if (t === null || exitedRef.current || files.length === 0) return [];
    const staging = fileStagingRef.current;
    if (!staging) {
      throw new ReferenceFileError(
        "UNSUPPORTED",
        tr(
          "Files can't be attached in local chat yet. Attach the file by path in the terminal instead.",
          "로컬 채팅에서는 아직 파일을 첨부할 수 없습니다. 대신 터미널에서 경로로 파일을 첨부하세요.",
        ),
      );
    }
    if (!staging.capabilities.includes(DESKTOP_CHAT_FILE_CAPABILITY)) {
      throw new ReferenceFileError(
        "UNSUPPORTED",
        tr(
          "This computer doesn't support attaching files to chat yet. Update Ferryx on that computer.",
          "이 컴퓨터는 아직 채팅에 파일 첨부를 지원하지 않습니다. 그 컴퓨터의 Ferryx를 업데이트하세요.",
        ),
      );
    }
    const signal = laneRef.current.controller.signal;
    const receipts: ReferenceFileReceipt[] = [];
    for (const file of files) {
      signal.throwIfAborted();
      receipts.push(await stageReferenceChatFile({ transport: staging.transport, limits: staging.limits, mediaTypes: staging.mediaTypes }, t, file, signal, {
        fileCount: receipts.length,
        turnBytes: receipts.reduce((sum, entry) => sum + entry.receipt.sizeBytes, 0),
      }));
    }
    return receipts;
  }, []);

  const submit = useCallback(async (
    t: ReferenceTargetRef,
    text: string,
  ): Promise<boolean> => {
    const key = referenceTargetKey(t);
    const requestId = newDesktopChatRequestId();
    const turns = [...stateRef.current.older, ...(stateRef.current.page?.turns ?? [])];
    const echo: PendingEcho = {
      id: `pending-${requestId}`,
      text,
      baseline: desktopChatUserTextCount(turns, text),
      at: Date.now(),
      sent: false,
    };
    patch(key, (prev) => ({
      ...prev,
      pending: [...prev.pending, echo],
      controlNotice: prev.controlNotice?.status === "applied" ? null : prev.controlNotice,
    }));
    // Files already live on the owning host. Editable path mentions travel in text;
    // attachmentIds is intentionally empty, never an unfinished upload-id lane.
    const outcome = await desktopChatMutate(() =>
      transportRef.current(
        { kind: "submit", requestId, target: t, registryId: registryRef.current, params: { text, attachmentIds: [], origin: "chat" } },
        MUTATION_SIGNAL,
      ),
    );
    if (outcome.ok) {
      referenceDrafts.settle(t, text);
      referenceDrafts.end(t, text);
      const clearWarnings = sendWarnings();
      patch(key, (prev) => ({ ...prev,
        pending: prev.pending.map((entry) => (entry.id === echo.id ? { ...entry, sent: true } : entry)),
        stagedFiles: prev.stagedFiles.filter((entry) => !text.includes(entry.mentionText.trimEnd())),
        warnings: prev.warnings.filter((warning) => !clearWarnings.includes(warning)),
      }));
      if (isCurrent(key)) void read();
      return true;
    }
    const unknown = referenceIsOutcomeUnknown(outcome.code);
    referenceDrafts.set(t, (current) => desktopChatRestoreDraft(current, text));
    if (unknown) referenceDrafts.holdUnknown(t);
    else referenceDrafts.end(t, text);
    const refusal =
      outcome.code === "FORBIDDEN"
        ? DESKTOP_CHAT_VIEW_ONLY
        : unknown
          ? DESKTOP_CHAT_OUTCOME_UNKNOWN
          : chatRefusedWithoutAgent(outcome)
            ? chatNoAgentText()
            : DESKTOP_CHAT_SEND_FAILED;
    patch(key, (prev) => ({
      ...prev,
      pending: prev.pending.filter((entry) => entry.id !== echo.id),
      unknown: unknown ? { text, baseline: echo.baseline } : prev.unknown,
      warnings: withWarning(prev.warnings, refusal),
      hostRefusal: chatHostRefusalOf(outcome) ?? prev.hostRefusal,
    }));
    return false;
  }, [isCurrent, patch, read]);

  const answerPrompt = useCallback(async (payload: ReferencePromptAnswerPayload): Promise<boolean> => {
    const t = targetRef.current;
    if (t === null) throw new DesktopChatRefusal("UNAUTHORIZED", DESKTOP_CHAT_NO_TARGET);
    const key = referenceTargetKey(t);
    const generation = stateRef.current.promptGeneration;
    const outcome = await desktopChatMutate(() =>
      transportRef.current(
        { kind: "answer", requestId: newDesktopChatRequestId(), target: t, registryId: registryRef.current, params: payload },
        MUTATION_SIGNAL,
      ),
    );
    const latest = stateRef.current;
    const stillThisCard =
      isCurrent(key) &&
      latest.promptGeneration === generation &&
      latest.prompt?.id === payload.promptId;
    if (!outcome.ok) {
      if (stillThisCard) {
        const message = userFacingError({ code: outcome.code }, { lead: tr("Couldn't send your answer.", "답변을 보내지 못했습니다.") });
        patch(key, (prev) => ({ ...prev, promptError: message, hostRefusal: chatHostRefusalOf(outcome) ?? prev.hostRefusal }));
      }
      throw new DesktopChatRefusal(outcome.code, outcome.message);
    }
    if (!stillThisCard) return true;
    patch(key, (prev) => ({
      ...prev,
      prompt: null,
      screenRevision: null,
      typedAnswer: null,
      promptError: null,
      promptGeneration: prev.promptGeneration + 1,
    }));
    void read();
    return true;
  }, [isCurrent, patch, read]);

  const dismissAmbiguousPrompt = useCallback(async (): Promise<void> => {
    const t = targetRef.current;
    const current = stateRef.current;
    if (t === null || current.prompt === null || current.screenRevision === null) return;
    const key = referenceTargetKey(t);
    const promptId = current.prompt.id;
    const screenRevision = current.screenRevision;
    const response = await transportRef.current(
      { kind: "resolvePrompt", requestId: newDesktopChatRequestId(), target: t, registryId: registryRef.current,
        params: { promptId, screenRevision } },
      MUTATION_SIGNAL,
    );
    if (!response.ok) throw new DesktopChatRefusal(response.code, response.message);
    patch(key, (prev) => ({ ...prev, prompt: null, screenRevision: null, promptGeneration: prev.promptGeneration + 1 }));
    void read();
  }, [patch, read]);

  const send = useCallback((text: string): boolean => {
    const t = targetRef.current;
    const key = t === null ? null : referenceTargetKey(t);
    const warn = (warning: string): false => {
      if (key !== null) patch(key, (prev) => ({ ...prev, warnings: withWarning(prev.warnings, warning) }));
      return false;
    };
    if (exitedRef.current) return warn(DESKTOP_CHAT_EXITED);
    if (t === null || key === null) return false;
    if (attachingKeys.current.has(key) || stateRef.current.attachError !== null) return false;
    const { prompt, screenRevision } = stateRef.current;
    if (prompt !== null) {
      if (stateRef.current.stagedFiles.length > 0) return warn(DESKTOP_CHAT_HELD);
      const typed = referenceAnswerFromText(prompt, text);
      if (typed === null) return warn(DESKTOP_CHAT_HELD);
      if (referencePromptNeedsConfirmation(prompt, typed)) {
        patch(key, (prev) => ({ ...prev, typedAnswer: typed }));
        return true;
      }
      if (!referenceAnswerIsSingleChoice(typed)) return warn(DESKTOP_CHAT_AMBIGUOUS);
      if (screenRevision === null) {
        patch(key, (prev) => ({ ...prev, promptError: DESKTOP_CHAT_PROMPT_CHANGED }));
        return false;
      }
      void answerPrompt({ promptId: prompt.id, screenRevision, answer: typed }).catch(() => {
        referenceDrafts.set(t, (current) => desktopChatRestoreDraft(current, text));
      });
      return true;
    }
    const trimmed = text.trim();
    if (!trimmed) return false;
    if (trimmed.length > REFERENCE_SUBMIT_MAX_CHARS) return warn(DESKTOP_CHAT_TOO_LONG);
    if (!referenceDrafts.begin(t, trimmed)) return false;
    void submit(t, trimmed);
    return true;
  }, [answerPrompt, patch, submit]);

  const stop = useCallback(async (): Promise<void> => {
    const t = targetRef.current;
    if (t === null || exitedRef.current) return;
    const key = referenceTargetKey(t);
    const capability = desktopChatStopCapability(registryRef.current);
    if (capability === "refused") {
      patch(key, (prev) => ({ ...prev, warnings: withWarning(prev.warnings, DESKTOP_CHAT_STOP_REFUSED) }));
      return;
    }
    if (stopInFlightRef.current.has(key)) return;
    stopInFlightRef.current.add(key);
    try {
      const outcome = await desktopChatMutate(() =>
        transportRef.current(
          { kind: "stop", requestId: newDesktopChatRequestId(), target: t, registryId: registryRef.current, params: { capability } },
          MUTATION_SIGNAL,
        ),
      );
      if (!outcome.ok) {
        patch(key, (prev) => ({
          ...prev,
          warnings: withWarning(prev.warnings, DESKTOP_CHAT_STOP_FAILED),
          hostRefusal: chatHostRefusalOf(outcome) ?? prev.hostRefusal,
        }));
      }
    } finally {
      stopInFlightRef.current.delete(key);
    }
  }, [patch]);

  const setDraft = useCallback((text: string) => {
    const t = targetRef.current;
    if (t === null) setLooseDraft(text);
    else referenceDrafts.set(t, text);
  }, []);

  const onPromptChanged = useCallback(() => {
    if (targetKey === null) return;
    patch(targetKey, (prev) => ({ ...prev, promptError: DESKTOP_CHAT_PROMPT_CHANGED }));
    void read();
  }, [patch, read, targetKey]);

  const clearTypedAnswer = useCallback(() => {
    if (targetKey !== null) patch(targetKey, (prev) => ({ ...prev, typedAnswer: null }));
  }, [patch, targetKey]);

  const retryHost = useCallback(async (): Promise<void> => {
    const t = targetRef.current;
    if (t === null) return;
    patch(referenceTargetKey(t), (prev) => ({
      ...prev,
      hostRefusal: null,
      attachError: chatHostRefusalOf(prev.attachError) === null ? prev.attachError : null,
    }));
    await read();
  }, [patch, read]);

  const releaseUnknown = useCallback(() => {
    const t = targetRef.current;
    if (t === null) return;
    referenceDrafts.end(t);
    patch(referenceTargetKey(t), (prev) => ({
      ...prev,
      unknown: null,
      warnings: prev.warnings.filter((warning) => warning !== DESKTOP_CHAT_OUTCOME_UNKNOWN),
    }));
  }, [patch]);

  // A host that offered the queue for this pane keeps it after the pane exits, when its page no
  // longer offers a composer.
  const queueHosts = useRef(new Set<string>());
  if (targetKey !== null && live.page?.composer?.followUp.queue === true) queueHosts.current.add(targetKey);
  const queueKnown = targetKey !== null && queueHosts.current.has(targetKey);

  const queueCall = useCallback<SendQueueCall>(
    (at, params, requestId) =>
      transportRef.current(
        { kind: "queue", requestId, target: at, registryId: registryRef.current, params },
        MUTATION_SIGNAL,
      ),
    [],
  );
  const { rows: queuedMessages, run: runQueue } = useSendQueue({
    target,
    call: queueCall,
    // An exited pane keeps showing its rows: an unknown or failed one must stay visible.
    enabled: visible && queueKnown,
    pollMs,
    onMigrationRefused: (at) =>
      patch(referenceTargetKey(at), (prev) => ({
        ...prev,
        warnings: withWarning(
          prev.warnings,
          tr("Couldn't move queued messages to that computer.", "대기 중인 메시지를 그 컴퓨터로 옮기지 못했습니다."),
        ),
      })),
  });

  /** Runs one queue request and says why when the host refuses it. */
  const requestQueue = useCallback(async (
    t: ReferenceTargetRef,
    params: SendQueueParams,
    requestId?: string,
  ) => {
    const reply = await runQueue(t, params, requestId);
    const key = referenceTargetKey(t);
    if (!reply.ok) {
      const refusal =
        reply.code === "FORBIDDEN"
          ? DESKTOP_CHAT_VIEW_ONLY
          : missingQueue(reply)
            ? SEND_QUEUE_UNSUPPORTED
            : userFacingError({ code: reply.code }, { lead: tr("Couldn't update the message queue.", "메시지 대기열을 업데이트하지 못했습니다.") });
      patch(key, (prev) => ({
        ...prev,
        warnings: withWarning(prev.warnings, refusal),
        hostRefusal: chatHostRefusalOf(reply) ?? prev.hostRefusal,
      }));
    }
    return reply;
  }, [patch, runQueue]);

  /** The ids of messages whose enqueue was not confirmed, so queuing one again cannot double it. */
  const pendingEnqueues = useRef(new Map<string, string>());

  const queueMessage = useCallback((text: string): boolean => {
    const t = targetRef.current;
    const trimmed = text.trim();
    if (t === null || exitedRef.current || !trimmed) return false;
    const key = referenceTargetKey(t);
    if (trimmed.length > REFERENCE_SUBMIT_MAX_CHARS) {
      patch(key, (prev) => ({ ...prev, warnings: withWarning(prev.warnings, DESKTOP_CHAT_TOO_LONG) }));
      return false;
    }
    if (stateRef.current.page?.composer?.followUp.queue !== true) return false;
    if (!isRunningRef.current || stateRef.current.prompt !== null) return false;
    if (attachingKeys.current.has(key) || stateRef.current.attachError !== null) return false;
    if (!referenceDrafts.begin(t, trimmed)) return false;
    const pending = pendingEnqueue(pendingEnqueues.current, key, trimmed);
    void requestQueue(t, { action: "enqueue", text: trimmed }, pending.id).then((reply) => {
      // The text leaves the composer only once the host holds the row.
      if (reply.ok) {
        pending.settle();
        referenceDrafts.settle(t, trimmed);
        patch(key, (prev) => ({
          ...prev,
          stagedFiles: prev.stagedFiles.filter((entry) => !trimmed.includes(entry.mentionText.trimEnd())),
        }));
      }
      referenceDrafts.end(t, trimmed);
    });
    return false;
  }, [patch, requestQueue]);

  const steerMessage = useCallback((text: string): boolean => {
    if (stateRef.current.page?.composer?.followUp.steer !== true) return false;
    if (!isRunningRef.current || stateRef.current.prompt !== null) return false;
    return send(text);
  }, [send]);

  const actOnQueued = useCallback((params: SendQueueParams) => {
    const t = targetRef.current;
    if (t !== null) void requestQueue(t, params);
  }, [requestQueue]);
  const cancelQueued = useCallback((id: string) => actOnQueued({ action: "remove", id }), [actOnQueued]);
  const editQueued = useCallback((id: string, text: string) => {
    const trimmed = text.trim();
    if (trimmed) actOnQueued({ action: "edit", id, text: trimmed });
  }, [actOnQueued]);
  const retryQueued = useCallback((id: string) => actOnQueued({ action: "retry", id }), [actOnQueued]);
  const sendQueuedNow = useCallback((id: string) => {
    const t = targetRef.current;
    if (t === null) return;
    // Queued text was not written for the open question, so it never answers one.
    if (stateRef.current.prompt !== null) {
      patch(referenceTargetKey(t), (prev) => ({ ...prev, warnings: withWarning(prev.warnings, DESKTOP_CHAT_HELD) }));
      return;
    }
    actOnQueued({ action: "sendNow", id });
  }, [actOnQueued, patch]);

  const interruptQueued = useCallback((_id: string) => {
    void stop();
  }, [stop]);

  const applyControl = useCallback((change: ComposerControlChange) => {
    const t = targetRef.current;
    if (t === null || exitedRef.current) return;
    const key = referenceTargetKey(t);
    if (change.apply === "start-only") {
      patch(key, (prev) => ({
        ...prev,
        controlNotice: {
          status: "rejected",
          message: tr("This option applies only when the session starts.", "이 옵션은 세션이 시작될 때만 적용됩니다."),
        },
      }));
      return;
    }
    if (change.apply === "agent-picker") {
      const { prompt: activePrompt, screenRevision: activeRevision } = stateRef.current;
      const index =
        activePrompt?.options.findIndex(
          (option) => option.label === change.label || option.label === change.valueId,
        ) ?? -1;
      if (activePrompt && activeRevision && index >= 0) {
        void answerPrompt({
          promptId: activePrompt.id,
          screenRevision: activeRevision,
          answer: { optionIndex: index },
        }).catch(() => {
          patch(key, (prev) => ({
            ...prev,
            controlNotice: {
              status: "rejected",
              message: tr("The agent prompt did not take that choice.", "에이전트 질문이 그 선택을 받아들이지 않았습니다."),
            },
          }));
        });
        return;
      }
      patch(key, (prev) => ({
        ...prev,
        controlNotice: {
          status: "picker",
          message: tr("Answer the agent prompt to apply this.", "이 설정을 적용하려면 에이전트 질문에 답하세요."),
        },
      }));
      return;
    }
    const holdKey = `${key}\u0000${change.controlId}`;
    // Only the unconfirmed value is held: choosing another one is a new decision.
    if (controlUnknownRef.current.get(holdKey) === change.valueId) {
      patch(key, (prev) => ({
        ...prev,
        controlNotice: {
          status: "unknown",
          message: tr("Unverified. This control was not applied again.", "확인되지 않았습니다. 이 설정은 다시 적용되지 않았습니다."),
        },
      }));
      return;
    }
    if (controlFlightRef.current !== null) return;
    controlFlightRef.current = key;
    const requestId = newDesktopChatRequestId();
    patch(key, (prev) => ({
      ...prev,
      controlNotice: { status: "pending", message: tr(`Applying ${change.label}…`, `${change.label} 적용 중…`) },
    }));
    void desktopChatMutate(() =>
      transportRef.current(
        {
          kind: "control",
          requestId,
          target: t,
          registryId: registryRef.current,
          params: {
            controlId: change.controlId,
            valueId: change.valueId,
            apply: change.apply,
          },
        },
        MUTATION_SIGNAL,
      ),
    ).then((outcome) => {
      if (controlFlightRef.current === key) controlFlightRef.current = null;
      if (!isCurrent(key)) return;
      if (!outcome.ok) {
        const unknown = referenceIsOutcomeUnknown(outcome.code) || outcome.code === "TIMEOUT";
        if (unknown) {
          controlUnknownRef.current.set(holdKey, change.valueId);
          patch(key, (prev) => ({
            ...prev,
            controlNotice: {
              status: "unknown",
              message: tr("Unverified. This control was not applied again.", "확인되지 않았습니다. 이 설정은 다시 적용되지 않았습니다."),
            },
          }));
          return;
        }
        patch(key, (prev) => ({
          ...prev,
          controlNotice: {
            status: "rejected",
            message: userFacingError({ code: outcome.code }, { lead: tr("Couldn't apply that setting.", "설정을 적용하지 못했습니다.") }),
          },
          hostRefusal: chatHostRefusalOf(outcome) ?? prev.hostRefusal,
        }));
        return;
      }
      const classified =
        outcome.data !== null && typeof outcome.data === "object"
          ? classifyReferenceControlResponse(200, { ok: true, data: outcome.data }, requestId)
          : { status: "applied" as const, requestId };
      if (classified.status === "unknown") {
        controlUnknownRef.current.set(holdKey, change.valueId);
        patch(key, (prev) => ({
          ...prev,
          controlNotice: {
            status: "unknown",
            message: tr("Unverified. This control was not applied again.", "확인되지 않았습니다. 이 설정은 다시 적용되지 않았습니다."),
          },
        }));
        return;
      }
      if (classified.status === "rejected") {
        patch(key, (prev) => ({
          ...prev,
          controlNotice: {
            status: "rejected",
            message: tr("Couldn't apply that setting.", "설정을 적용하지 못했습니다."),
          },
        }));
        return;
      }
      patch(key, (prev) => ({
        ...prev,
        controlNotice: { status: "applied", message: tr("Applied.", "적용했습니다.") },
      }));
      void read();
    });
  }, [answerPrompt, isCurrent, patch, read]);

  const loadImage = useCallback(async (image: ReferenceImageRef, signal: AbortSignal, original: boolean) => {
    const t = targetRef.current;
    if (t === null || signal.aborted) return null;
    const result = await transportRef.current(
      {
        kind: "image",
        requestId: newDesktopChatRequestId(),
        target: t,
        registryId: registryRef.current,
        params: { ref: image.ref, thumbnail: !original },
      },
      signal,
    );
    return result.ok ? result.data : null;
  }, []);

  const resolveImageUrl = useReferenceImageCache({
    enabled: visible && target !== null,
    targetKey,
    loadImage,
  });

  const onLoadPayload = useCallback((payload: ReferencePayloadRef) => {
    const t = targetRef.current;
    const lane = laneRef.current;
    if (t === null || lane.controller.signal.aborted) return;
    if (payloadFlightRef.current === payload.ref) return;
    const key = referenceTargetKey(t);
    if (!isCurrent(key)) return;
    payloadFlightRef.current = payload.ref;
    patch(key, (prev) => ({ ...prev, loadingPayloadRef: payload.ref }));
    const signal = lane.controller.signal;
    void transportRef.current(
      {
        kind: "payload",
        requestId: newDesktopChatRequestId(),
        target: t,
        registryId: registryRef.current,
        params: { ref: payload.ref },
      },
      signal,
    )
      .then((result) => {
        if (signal.aborted || !isCurrent(key)) return;
        const resolved: ReferencePayloadResult = result.ok
          ? result.data
          : result.code === "TARGET_EXPIRED"
            ? { status: "expired" }
            : result.code === "NOT_FOUND"
              ? { status: "notFound" }
              : { status: "unavailable", code: result.code };
        patch(key, (prev) => ({
          ...prev,
          loadedPayloads: { ...prev.loadedPayloads, [payload.ref]: resolved },
        }));
      })
      .catch(() => {
        if (signal.aborted || !isCurrent(key)) return;
        patch(key, (prev) => ({
          ...prev,
          loadedPayloads: { ...prev.loadedPayloads, [payload.ref]: { status: "unavailable", code: "NETWORK_ERROR" } },
        }));
      })
      .finally(() => {
        if (payloadFlightRef.current === payload.ref) payloadFlightRef.current = null;
        patch(key, (prev) => (prev.loadingPayloadRef === payload.ref ? { ...prev, loadingPayloadRef: null } : prev));
      });
  }, [isCurrent, patch]);

  const referenceContext = useMemo<ReferencePartRenderContext>(
    () => ({
      resolveImageUrl,
      onLoadPayload,
      loadingPayloadRef: live.loadingPayloadRef,
      loadedPayloads: live.loadedPayloads,
    }),
    [live.loadedPayloads, live.loadingPayloadRef, onLoadPayload, resolveImageUrl],
  );

  const searchWorkspaceFiles = useCallback(async (query: string): Promise<readonly ChipItem[]> => {
    const t = targetRef.current;
    const signal = laneRef.current.controller.signal;
    if (t === null || exitedRef.current || signal.aborted) return [];
    try {
      const result = await transportRef.current(
        {
          kind: "workspaceFiles",
          requestId: newDesktopChatRequestId(),
          target: t,
          registryId: registryRef.current,
          params: { q: query, limit: WORKSPACE_FILES_LIMIT },
        },
        signal,
      );
      if (!result.ok || signal.aborted) return [];
      return result.data.files.map((file) => ({ id: file, kind: "file" as const, label: file }));
    } catch {
      return [];
    }
  }, []);

  const messages = useMemo(() => {
    const turns = desktopChatMessagesFromTurns([...live.older, ...(live.page?.turns ?? [])]);
    const echoes: MobileChatMessageProps[] = live.pending.map((echo) => ({
      id: echo.id,
      role: "user",
      content: echo.text,
      timestamp: echo.at,
      pending: !echo.sent,
    }));
    return desktopChatUniqueIds([...turns, ...echoes]);
  }, [live.older, live.page, live.pending]);

  const unknownHeld = target !== null && referenceDrafts.isUnknownHeld(target);
  const draft = target === null ? looseDraft : referenceDrafts.read(target).text;
  const prompt = exited ? null : live.prompt;
  const isRunning = !exited && (activityState === "working" || prompt !== null);
  isRunningRef.current = isRunning;

  return {
    stagedFiles: live.stagedFiles,
    attaching: live.attaching,
    attachError: live.attachError,
    attachFiles,
    attachAnswerFiles,
    removeStagedFile,
    attachmentPreviewUrl: stagedPreviews.previewUrl,
    referenceContext,
    searchWorkspaceFiles,
    applyControl,
    controlNotice: live.controlNotice,
    queuedMessages,
    queueMessage,
    steerMessage,
    cancelQueued,
    editQueued,
    sendQueuedNow,
    retryQueued,
    interruptQueued,
    target,
    exited,
    messages,
    pageDisclosure: live.page === null ? null : referenceHistoryDisclosure(live.page),
    composerCapabilities: exited ? null : live.page?.composer ?? null,
    hasOlderPage: live.older.length > 0 ? live.olderHasMore : Boolean(live.page?.hasMore && live.page.cursor),
    loadedOlder: live.older.length > 0,
    olderState: live.olderState,
    warnings: live.warnings,
    composerWarning: exited
      ? DESKTOP_CHAT_EXITED
      : target === null
        ? DESKTOP_CHAT_NO_TARGET
        : unknownHeld
          ? DESKTOP_CHAT_OUTCOME_UNKNOWN
          : null,
    composerWarningAction: unknownHeld && !exited ? { label: CHAT_ALLOW_RESEND_LABEL, onAction: releaseUnknown } : null,
    hostRefusal: live.hostRefusal ?? chatHostRefusalOf(live.attachError),
    historyLoaded: live.page !== null,
    retryHost,
    composerPlaceholder: prompt !== null ? referenceAnswerHint(prompt) : undefined,
    draft,
    draftUnsaved: target !== null && referenceDrafts.isUnsaved(target),
    isRunning,
    prompt,
    screenRevision: exited ? null : live.screenRevision,
    promptGeneration: live.promptGeneration,
    promptError: live.promptError,
    typedAnswer: live.typedAnswer,
    setDraft,
    send,
    stop,
    answerPrompt,
    dismissAmbiguousPrompt,
    onPromptChanged,
    clearTypedAnswer,
    loadOlder,
    refresh: read,
  };
}
