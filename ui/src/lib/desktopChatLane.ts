import { useCallback, useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState } from "react";
import type { MobileChatMessageProps } from "../remote/chat/MobileChatMessage";
import type { ReferenceOlderState, ReferencePartRenderContext } from "../remote/chat/MobileChatComponents";
import type { ComposerControlChange, ComposerControlNotice } from "../remote/chat/MobileChatComposer";
import type { ChipItem } from "../remote/chat/composer/chipTypes";
import { classifyReferenceControlResponse } from "../remote/chat/referenceControl";
import { referenceDrafts } from "../remote/chat/referenceDraft";
import {
  FOLLOW_UP_DROPPED_NOTICE,
  referenceFollowUps,
  type FollowUpMessage,
} from "../remote/chat/referenceFollowUp";
import {
  advanceFollowUpIdleClock,
  followUpHistoryAnswerKey,
  followUpIdleMayDeliver,
  followUpNewestTurnKey,
  referenceChatObservedIdle,
  type FollowUpIdleClock,
} from "../remote/chat/referenceFollowUpIdle";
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
import { userFacingError } from "../remote/userFacingError";
import {
  DESKTOP_CHAT_AMBIGUOUS,
  DESKTOP_CHAT_EXITED,
  DESKTOP_CHAT_HELD,
  CHAT_ALLOW_RESEND_LABEL,
  DESKTOP_CHAT_NO_TARGET,
  DESKTOP_CHAT_OUTCOME_UNKNOWN,
  DESKTOP_CHAT_PROMPT_CHANGED,
  DESKTOP_CHAT_QUEUE_BUSY,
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
import { CHAT_NO_AGENT, CHAT_NO_READER, chatHostRefusalOf, chatRefusedWithoutAgent, sameChatHostRefusal, type ChatHostRefusal } from "./chatHostRefusal";
import {
  ReferenceFileError,
  stageReferenceChatFile,
  referenceMentionInsertion,
  referenceMentionPathOf,
  type ReferenceFileStagingTransport,
} from "../remote/chat/referenceFiles";
import type { ReferenceFileReceipt } from "../remote/chat/referenceTypes";

/** Reuse the owning host's advertised upload capability and existing staging adapter. */
export interface DesktopChatFileStaging {
  readonly capabilities: readonly string[];
  readonly transport: ReferenceFileStagingTransport;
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
  readonly queuedMessages: readonly FollowUpMessage[];
  readonly queueMessage: (text: string) => boolean;
  readonly steerMessage: (text: string) => boolean;
  readonly cancelQueued: (id: string) => void;
  readonly editQueued: (id: string, text: string) => void;
  readonly sendQueuedNow: (id: string) => void;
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

const SEND_WARNINGS = [
  CHAT_NO_AGENT,
  DESKTOP_CHAT_SEND_FAILED,
  DESKTOP_CHAT_OUTCOME_UNKNOWN,
  DESKTOP_CHAT_VIEW_ONLY,
  DESKTOP_CHAT_QUEUE_BUSY,
];
const QUEUED_OUTCOME_UNKNOWN =
  "A queued message may have reached the session, but it was not confirmed. It will not be sent again on its own.";
const WORKSPACE_FILES_LIMIT = 40;

const INITIAL_IDLE_CLOCK: FollowUpIdleClock = {
  seq: 0,
  wasIdle: false,
  targetKey: null,
  answeredKey: null,
};

/**
 * What the idle check may believe about a pane. `lifecycle` describes the terminal process, never
 * the agent's turn, so it only says that there is no agent to observe yet, or no longer.
 */
function paneActivityForIdle(
  session: TerminalSession,
  exited: boolean,
  activityState: TerminalActivityState | null,
): string | null {
  if (exited) return "exited";
  if (session.lifecycle === "starting") return "starting";
  return activityState;
}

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
  const [, bumpFollowUps] = useReducer((tick: number) => tick + 1, 0);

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
  const followUpIdleClockRef = useRef<FollowUpIdleClock>(INITIAL_IDLE_CLOCK);
  const followUpIdleConsumedRef = useRef(0);
  const followUpDrainRef = useRef(false);
  const followUpDrainAgainRef = useRef(false);
  const followUpMuteRef = useRef(0);
  const followUpIdleRef = useRef(false);
  const followUpQueueEnabledRef = useRef(false);
  const followUpDeliveredTurnRef = useRef<string | null>(null);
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
  useEffect(() => referenceFollowUps.subscribe(bumpFollowUps), []);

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

  useEffect(() => {
    if (target === null) return;
    const key = referenceTargetKey(target);
    referenceFollowUps.refresh(target);
    const dropped = referenceFollowUps.dropStale(target);
    if (dropped.length > 0) {
      patch(key, (prev) => ({
        ...prev,
        warnings: withWarning(prev.warnings, FOLLOW_UP_DROPPED_NOTICE),
      }));
    }
  }, [patch, target, targetKey]);

  /** An attachment or another send holds the composer, so a queued row cannot go out. */
  const isQueueBusy = useCallback((t: ReferenceTargetRef): boolean =>
    attachingKeys.current.has(referenceTargetKey(t)) || referenceDrafts.read(t).sending || referenceDrafts.isUnknownHeld(t), []);

  /** Takes the busy warning back once nothing holds the queued rows any more. */
  const clearQueueBusy = useCallback((t: ReferenceTargetRef): void => {
    if (isQueueBusy(t)) return;
    patch(referenceTargetKey(t), (prev) => prev.warnings.includes(DESKTOP_CHAT_QUEUE_BUSY)
      ? { ...prev, warnings: prev.warnings.filter((warning) => warning !== DESKTOP_CHAT_QUEUE_BUSY) }
      : prev);
  }, [isQueueBusy, patch]);

  const read = useCallback(async (): Promise<void> => {
    const t = targetRef.current;
    const lane = laneRef.current;
    if (t === null || lane.reading) return;
    const key = referenceTargetKey(t);
    if (lane.key !== key) return;
    // The host reads a chat by its agent; a pane with none would only ever be refused.
    if (registryRef.current === null) {
      patch(key, (prev) => prev.warnings.includes(CHAT_NO_READER)
        ? prev
        : { ...prev, warnings: withWarning(prev.warnings.filter((warning) => warning !== DESKTOP_CHAT_REFRESH_FAILED), CHAT_NO_READER) });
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
          clearQueueBusy(t);
        }
      }
      patch(key, (prev) => {
        let next: LaneState = prev.warnings.includes(CHAT_NO_READER)
          ? { ...prev, warnings: prev.warnings.filter((warning) => warning !== CHAT_NO_READER) }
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
          } else if (history.code === "CONTROL_CONFLICT" && history.message.trim().length > 0) {
            const conflictMessage = history.message.trim();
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
  }, [clearQueueBusy, isCurrent, patch]);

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
        "UNSUPPORTED", `Local chat has no file staging route yet; attach the file by path in the terminal instead.`,
      ) }));
      return;
    }
    if (!staging.capabilities.includes(DESKTOP_CHAT_FILE_CAPABILITY)) {
      patch(key, (prev) => ({ ...prev, attachError: new ReferenceFileError(
        "UNSUPPORTED", `This host does not advertise ${DESKTOP_CHAT_FILE_CAPABILITY}; files cannot be staged.`,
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
        const receipt = await stageReferenceChatFile({ transport: staging.transport }, t, file, signal, {
          fileCount: staged.length,
          turnBytes: staged.reduce((sum, entry) => sum + entry.receipt.sizeBytes, 0),
        });
        if (signal.aborted || !isCurrent(key)) {
          const cleaned = await staging.transport.cancel(t.target, receipt.receipt.attachmentId);
          if (!cleaned) throw new ReferenceFileError("TIMEOUT", "The host did not confirm abandoned upload cleanup.");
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
      patch(key, (prev) => ({ ...prev, attachError: error instanceof ReferenceFileError
        ? error : new ReferenceFileError("UNSUPPORTED", error instanceof Error ? error.message : "File staging failed.") }));
    } finally {
      attachingKeys.current.delete(key);
      patch(key, (prev) => ({ ...prev, attaching: false }));
      clearQueueBusy(t);
    }
  }, [clearQueueBusy, isCurrent, patch]);

  const removeStagedFile = useCallback(async (attachmentId: string): Promise<void> => {
    const t = targetRef.current;
    const staging = fileStagingRef.current;
    if (t === null || staging === undefined) return;
    const key = referenceTargetKey(t);
    const receipt = stateRef.current.stagedFiles.find((entry) => entry.receipt.attachmentId === attachmentId);
    if (!receipt || referenceDrafts.isUnknownHeld(t)) return;
    try {
      if (!await staging.transport.remove(t.target, attachmentId)) {
        throw new ReferenceFileError("TIMEOUT", "The host did not confirm file removal.");
      }
      referenceDrafts.set(t, referenceDrafts.read(t).text.split(receipt.mentionText).join(""));
      revokePreviewRef.current(attachmentId);
      patch(key, (prev) => ({ ...prev, stagedFiles: prev.stagedFiles.filter((entry) => entry !== receipt), attachError: null }));
    } catch (error) {
      patch(key, (prev) => ({ ...prev, attachError: error instanceof ReferenceFileError
        ? error : new ReferenceFileError("UNSUPPORTED", error instanceof Error ? error.message : "File removal failed.") }));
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
        "Local chat has no file staging route yet; attach the file by path in the terminal instead.",
      );
    }
    if (!staging.capabilities.includes(DESKTOP_CHAT_FILE_CAPABILITY)) {
      throw new ReferenceFileError(
        "UNSUPPORTED",
        `This host does not advertise ${DESKTOP_CHAT_FILE_CAPABILITY}; files cannot be staged.`,
      );
    }
    const signal = laneRef.current.controller.signal;
    const receipts: ReferenceFileReceipt[] = [];
    for (const file of files) {
      signal.throwIfAborted();
      receipts.push(await stageReferenceChatFile({ transport: staging.transport }, t, file, signal, {
        fileCount: receipts.length,
        turnBytes: receipts.reduce((sum, entry) => sum + entry.receipt.sizeBytes, 0),
      }));
    }
    return receipts;
  }, []);

  const submit = useCallback(async (
    t: ReferenceTargetRef,
    text: string,
    followUp?: { readonly id: string; readonly requestId: string },
  ): Promise<boolean> => {
    const key = referenceTargetKey(t);
    const requestId = followUp?.requestId ?? newDesktopChatRequestId();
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
      if (followUp !== undefined) {
        referenceFollowUps.complete(t, followUp.id);
        referenceDrafts.end(t);
      } else {
        referenceDrafts.settle(t, text);
        referenceDrafts.end(t, text);
      }
      patch(key, (prev) => ({ ...prev,
        pending: prev.pending.map((entry) => (entry.id === echo.id ? { ...entry, sent: true } : entry)),
        stagedFiles: prev.stagedFiles.filter((entry) => !text.includes(entry.mentionText.trimEnd())),
        warnings: prev.warnings.filter((warning) => !SEND_WARNINGS.includes(warning) && warning !== QUEUED_OUTCOME_UNKNOWN),
      }));
      if (isCurrent(key)) void read();
      return true;
    }
    const unknown = referenceIsOutcomeUnknown(outcome.code);
    if (followUp !== undefined) {
      if (unknown) referenceFollowUps.holdUnknown(t, followUp.id);
      else referenceFollowUps.complete(t, followUp.id);
      referenceDrafts.end(t);
      clearQueueBusy(t);
      if (!unknown) referenceDrafts.set(t, (current) => desktopChatRestoreDraft(current, text));
      const refusal = unknown
        ? QUEUED_OUTCOME_UNKNOWN
        : outcome.code === "FORBIDDEN"
          ? DESKTOP_CHAT_VIEW_ONLY
          : chatRefusedWithoutAgent(outcome)
            ? CHAT_NO_AGENT
            : DESKTOP_CHAT_SEND_FAILED;
      patch(key, (prev) => ({
        ...prev,
        pending: prev.pending.filter((entry) => entry.id !== echo.id),
        warnings: withWarning(prev.warnings, refusal),
        hostRefusal: chatHostRefusalOf(outcome) ?? prev.hostRefusal,
      }));
      return false;
    }
    referenceDrafts.set(t, (current) => desktopChatRestoreDraft(current, text));
    if (unknown) referenceDrafts.holdUnknown(t);
    else referenceDrafts.end(t, text);
    clearQueueBusy(t);
    const refusal =
      outcome.code === "FORBIDDEN"
        ? DESKTOP_CHAT_VIEW_ONLY
        : unknown
          ? DESKTOP_CHAT_OUTCOME_UNKNOWN
          : chatRefusedWithoutAgent(outcome)
            ? CHAT_NO_AGENT
            : DESKTOP_CHAT_SEND_FAILED;
    patch(key, (prev) => ({
      ...prev,
      pending: prev.pending.filter((entry) => entry.id !== echo.id),
      unknown: unknown ? { text, baseline: echo.baseline } : prev.unknown,
      warnings: withWarning(prev.warnings, refusal),
      hostRefusal: chatHostRefusalOf(outcome) ?? prev.hostRefusal,
    }));
    return false;
  }, [clearQueueBusy, isCurrent, patch, read]);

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
        const message = userFacingError({ code: outcome.code }, { action: "send your answer" });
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
    clearQueueBusy(t);
  }, [clearQueueBusy, patch]);

  const queueMessage = useCallback((text: string): boolean => {
    const t = targetRef.current;
    const trimmed = text.trim();
    if (t === null || exitedRef.current || !trimmed) return false;
    if (trimmed.length > REFERENCE_SUBMIT_MAX_CHARS) {
      patch(referenceTargetKey(t), (prev) => ({ ...prev, warnings: withWarning(prev.warnings, DESKTOP_CHAT_TOO_LONG) }));
      return false;
    }
    if (stateRef.current.page?.composer?.followUp.queue !== true) return false;
    if (!isRunningRef.current || stateRef.current.prompt !== null) return false;
    referenceFollowUps.admit(t, trimmed);
    referenceDrafts.set(t, "");
    return true;
  }, [patch]);

  const steerMessage = useCallback((text: string): boolean => {
    if (stateRef.current.page?.composer?.followUp.steer !== true) return false;
    if (!isRunningRef.current || stateRef.current.prompt !== null) return false;
    return send(text);
  }, [send]);

  const cancelQueued = useCallback((id: string) => {
    const t = targetRef.current;
    if (t === null) return;
    referenceFollowUps.cancel(t, id);
  }, []);

  const editQueued = useCallback((id: string, text: string) => {
    const t = targetRef.current;
    const trimmed = text.trim();
    if (t === null || !trimmed) return;
    referenceFollowUps.edit(t, id, trimmed);
  }, []);

  const sendQueuedNow = useCallback((id: string) => {
    const t = targetRef.current;
    if (t === null) return;
    const row = referenceFollowUps.read(t).find((item) => item.id === id);
    if (row?.phase !== "queued") return;
    const key = referenceTargetKey(t);
    const refuse = (warning: string): void =>
      patch(key, (prev) => ({ ...prev, warnings: withWarning(prev.warnings, warning) }));
    // Queued text was not written for the open question, so it never answers one.
    if (stateRef.current.prompt !== null) return refuse(DESKTOP_CHAT_HELD);
    // The composer shows these states on its own button; the queue row has nothing to show them.
    if (isQueueBusy(t)) return refuse(DESKTOP_CHAT_QUEUE_BUSY);
    // Send first: a refused send keeps the row and its place. An accepted one holds the draft
    // lock, so the drain cannot deliver the row before it is cancelled here.
    if (send(row.text)) referenceFollowUps.cancel(t, id);
  }, [isQueueBusy, patch, send]);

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
        controlNotice: { status: "rejected", message: "This option applies only when the session starts." },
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
            controlNotice: { status: "rejected", message: "The agent prompt did not take that choice." },
          }));
        });
        return;
      }
      patch(key, (prev) => ({
        ...prev,
        controlNotice: { status: "picker", message: "Answer the agent prompt to apply this." },
      }));
      return;
    }
    const holdKey = `${key}\u0000${change.controlId}`;
    // Only the unconfirmed value is held: choosing another one is a new decision.
    if (controlUnknownRef.current.get(holdKey) === change.valueId) {
      patch(key, (prev) => ({
        ...prev,
        controlNotice: { status: "unknown", message: "Unverified. This control was not applied again." },
      }));
      return;
    }
    if (controlFlightRef.current !== null) return;
    controlFlightRef.current = key;
    const requestId = newDesktopChatRequestId();
    patch(key, (prev) => ({
      ...prev,
      controlNotice: { status: "pending", message: `Applying ${change.label}…` },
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
            controlNotice: { status: "unknown", message: "Unverified. This control was not applied again." },
          }));
          return;
        }
        patch(key, (prev) => ({
          ...prev,
          controlNotice: { status: "rejected", message: outcome.message || "Rejected." },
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
          controlNotice: { status: "unknown", message: "Unverified. This control was not applied again." },
        }));
        return;
      }
      if (classified.status === "rejected") {
        patch(key, (prev) => ({
          ...prev,
          controlNotice: { status: "rejected", message: classified.message ?? "Rejected." },
        }));
        return;
      }
      patch(key, (prev) => ({
        ...prev,
        controlNotice: { status: "applied", message: "Applied." },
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

  const queuedMessages = target === null ? [] : referenceFollowUps.read(target);
  const canDrainFollowUps = !exited && live.page?.composer?.followUp.queue === true;
  const observedIdle = referenceChatObservedIdle({
    tabPresent: visible && target !== null && !exited,
    activity: paneActivityForIdle(session, exited, activityState),
    promptPresent: prompt !== null,
    promptKnown: live.promptKnown,
    requireExplicitIdle: target !== null && referenceFollowUps.requiresExplicitIdle(target),
  });
  followUpIdleRef.current = observedIdle;
  followUpQueueEnabledRef.current = canDrainFollowUps;

  const rawAnswerKey = followUpHistoryAnswerKey(live.page?.turns);
  const historyAnswerKey =
    rawAnswerKey !== null && rawAnswerKey !== followUpDeliveredTurnRef.current ? rawAnswerKey : null;
  if (followUpIdleClockRef.current.targetKey !== targetKey) {
    followUpIdleConsumedRef.current = 0;
    followUpDeliveredTurnRef.current = null;
  }
  const nextIdleClock = advanceFollowUpIdleClock(
    followUpIdleClockRef.current,
    observedIdle,
    targetKey,
    historyAnswerKey,
  );
  followUpIdleClockRef.current = nextIdleClock;
  const followUpIdleSeq = nextIdleClock.seq;

  useEffect(() => {
    if (target === null || !observedIdle || !canDrainFollowUps) return;
    const key = referenceTargetKey(target);
    const observation = followUpIdleSeq;
    let stopped = false;
    const drain = async () => {
      if (followUpDrainRef.current) {
        followUpDrainAgainRef.current = true;
        return;
      }
      followUpDrainRef.current = true;
      try {
        while (!stopped && isCurrent(key) && followUpIdleRef.current && followUpQueueEnabledRef.current) {
          const observedAt = followUpIdleClockRef.current.seq;
          if (observedAt < observation) break;
          if (!followUpIdleMayDeliver(observedAt, followUpIdleConsumedRef.current, followUpIdleRef.current)) break;
          if (referenceFollowUps.heldUnknown(target) || referenceDrafts.isUnknownHeld(target)) break;
          followUpMuteRef.current += 1;
          const locked = referenceDrafts.begin(target);
          followUpMuteRef.current -= 1;
          if (!locked) break;
          followUpMuteRef.current += 1;
          const item = referenceFollowUps.beginDelivery(target, newDesktopChatRequestId);
          followUpMuteRef.current -= 1;
          if (!item?.requestId) {
            followUpMuteRef.current += 1;
            referenceDrafts.end(target);
            followUpMuteRef.current -= 1;
            break;
          }
          const turns = stateRef.current.page?.turns;
          const deliveredTurnKey = followUpNewestTurnKey(turns?.[turns.length - 1] ?? null);
          const ok = await submit(target, item.text, { id: item.id, requestId: item.requestId });
          if (referenceDrafts.read(target).sending) referenceDrafts.end(target);
          followUpIdleConsumedRef.current = Math.max(followUpIdleConsumedRef.current, observedAt);
          if (ok) followUpDeliveredTurnRef.current = deliveredTurnKey;
          break;
        }
      } finally {
        followUpDrainRef.current = false;
        if (followUpDrainAgainRef.current && !stopped) {
          followUpDrainAgainRef.current = false;
          void drain();
        }
      }
    };
    const kick = () => {
      if (stopped || followUpMuteRef.current > 0) return;
      void drain();
    };
    kick();
    const stopDraft = referenceDrafts.subscribe(() => {
      if (referenceDrafts.read(target).sending) return;
      kick();
    });
    const stopQueue = referenceFollowUps.subscribe(kick);
    return () => {
      stopped = true;
      stopDraft();
      stopQueue();
    };
  }, [canDrainFollowUps, followUpIdleSeq, isCurrent, observedIdle, submit, target]);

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
