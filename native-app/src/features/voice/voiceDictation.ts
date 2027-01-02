import type { Clock, IdGenerator } from "./clock";
import type {
  DeliveryState,
  DesktopChatSendChoice,
  DictationDispatchResult,
  DictationEngine,
  DictationSubmitRequest,
  DictationSubmitResponse,
  DictationSubmitTransport,
  DictationTargetOutcome,
  DictionaryHintStorage,
  DictionaryLimits,
  NetworkMonitor,
  OfflineQueuedDispatch,
  ParsedDictionaryDraft,
  VoiceDictationAction,
  VoiceDictationState,
  VoiceTargetSession,
} from "./voiceDictationTypes";

export const DEFAULT_SCHEDULED_SEND_MINUTES = 10;
export const DEFAULT_SUBMIT_TIMEOUT_MS = 15_000;
export const FALLBACK_SESSION_LABEL = "Session";

/**
 * CHECK: The contract gives `return /\s$/.test(base) ? base + next : `${base} ${next}`;`
 * without guarding empty `base` or empty `next`, which would prepend a leading space
 * when `base` is `""`. We guard empty strings here to avoid corrupting fresh transcripts.
 */
export function joinUtterance(base: string, next: string): string {
  if (next.length === 0) {
    return base;
  }
  if (base.length === 0) {
    return next;
  }
  return /\s$/.test(base) ? base + next : `${base} ${next}`;
}

export function selectValidInitialSessionIds(
  sessions: readonly VoiceTargetSession[],
  initialSessionIds: readonly string[],
): readonly string[] {
  const validIds = new Set(sessions.map((session) => session.sessionId));
  const seen = new Set<string>();
  const result: string[] = [];
  for (const id of initialSessionIds) {
    if (validIds.has(id) && !seen.has(id)) {
      seen.add(id);
      result.push(id);
    }
  }
  return result;
}

export function parseDictionaryDraft(
  rawDraft: string,
  limits: DictionaryLimits,
): ParsedDictionaryDraft {
  const rawLines = rawDraft.split(/\r?\n/);
  const entries: string[] = [];
  let overLongCount = 0;
  let extraSkippedCount = 0;

  for (const rawLine of rawLines) {
    const trimmed = rawLine.trim();
    if (trimmed.length === 0) {
      continue;
    }
    if (trimmed.length > limits.maxLength) {
      overLongCount += 1;
      continue;
    }
    if (entries.length >= limits.maxEntries) {
      extraSkippedCount += 1;
      continue;
    }
    entries.push(trimmed);
  }

  return {
    entries,
    overLongCount,
    extraSkippedCount,
  };
}

/**
 * CHECK: Server response schema for `referenceChatRoute(sessionId, "submit")` is NOT SHOWN
 * in the contract. This parser validates the expected envelope and fails closed on
 * malformed payloads.
 */
export function parseDictationSubmitResponse(raw: unknown): DictationSubmitResponse {
  if (typeof raw !== "object" || raw === null) {
    return {
      ok: false,
      status: "failed",
      retryable: true,
      errorCode: "MALFORMED_RESPONSE",
      errorMessage: "Server returned a non-object submit response",
    };
  }

  const record = raw as Record<string, unknown>;
  const status = record["status"];
  const ok = record["ok"];
  const retryable =
    typeof record["retryable"] === "boolean" ? record["retryable"] : undefined;
  const errorCode =
    typeof record["errorCode"] === "string" ? record["errorCode"] : undefined;
  const errorMessage =
    typeof record["errorMessage"] === "string" ? record["errorMessage"] : undefined;

  if (status === "sent" || status === "scheduled") {
    return {
      ok: ok === false ? false : true,
      status,
      retryable: false,
    };
  }

  if (status === "failed") {
    return {
      ok: false,
      status: "failed",
      retryable: retryable ?? true,
      errorCode: errorCode ?? "SUBMIT_FAILED",
      errorMessage: errorMessage ?? "Failed to submit dictation",
    };
  }

  return {
    ok: false,
    status: "failed",
    retryable: true,
    errorCode: "MALFORMED_RESPONSE",
    errorMessage: "Server returned an invalid submit status",
  };
}

export function createInitialVoiceDictationState(options: {
  readonly dictationAvailable: boolean;
  readonly scheduledSendMinutes?: number;
}): VoiceDictationState {
  return {
    open: false,
    sessions: [],
    selectedSessionIds: [],
    committedText: "",
    text: "",
    dictating: false,
    dictationAvailable: options.dictationAvailable,
    dictationError: null,
    sendChoice: "afterTurn",
    scheduledSendMinutes:
      options.scheduledSendMinutes ?? DEFAULT_SCHEDULED_SEND_MINUTES,
    sending: false,
    result: null,
    resultLocked: false,
    dictionaryOpen: false,
    dictionaryHints: [],
    dictionaryDraft: "",
    dictionarySaveStatus: "idle",
    offlineQueue: [],
  };
}

export function voiceDictationReducer(
  state: VoiceDictationState,
  action: VoiceDictationAction,
): VoiceDictationState {
  switch (action.type) {
    case "OPEN": {
      const selectedSessionIds = selectValidInitialSessionIds(
        action.sessions,
        action.initialSessionIds,
      );
      return {
        ...state,
        open: true,
        sessions: [...action.sessions],
        selectedSessionIds,
        committedText: "",
        text: "",
        dictating: false,
        dictationError: null,
        sendChoice: "afterTurn",
        scheduledSendMinutes:
          action.scheduledSendMinutes ?? DEFAULT_SCHEDULED_SEND_MINUTES,
        sending: false,
        result: null,
        resultLocked: false,
        dictionaryOpen: false,
        dictionaryHints: [...action.hints],
        dictionaryDraft: action.hints.join("\n"),
        dictionarySaveStatus: "idle",
      };
    }

    case "CLOSE":
      return {
        ...state,
        open: false,
        dictating: false,
        sending: false,
        dictionaryOpen: false,
      };

    case "TOGGLE_TARGET": {
      // Defect fix: disable target toggling while sending or resultLocked.
      if (state.sending || state.resultLocked) {
        return state;
      }
      const exists = state.sessions.some((s) => s.sessionId === action.sessionId);
      if (!exists) {
        return state;
      }
      const isSelected = state.selectedSessionIds.includes(action.sessionId);
      const nextSelected = isSelected
        ? state.selectedSessionIds.filter((id) => id !== action.sessionId)
        : [...state.selectedSessionIds, action.sessionId];
      return {
        ...state,
        selectedSessionIds: nextSelected,
      };
    }

    case "SET_SEND_CHOICE": {
      // Defect fix: disable send-mode changes while sending or resultLocked.
      if (state.sending || state.resultLocked) {
        return state;
      }
      return {
        ...state,
        sendChoice: action.sendChoice,
      };
    }

    case "DICTATION_STATE_CHANGED":
      return {
        ...state,
        dictating: action.dictating,
      };

    case "DICTATION_PARTIAL":
      if (!state.open || state.sending || state.resultLocked) {
        return state;
      }
      return {
        ...state,
        text: joinUtterance(state.committedText, action.partial),
      };

    case "DICTATION_FINAL": {
      if (!state.open || state.sending || state.resultLocked) {
        return state;
      }
      const committedText = joinUtterance(state.committedText, action.finalText);
      return {
        ...state,
        committedText,
        text: committedText,
      };
    }

    case "DICTATION_ERROR":
      return {
        ...state,
        dictationError: action.error,
        dictating: action.error !== null ? false : state.dictating,
      };

    case "MANUAL_TEXT_CHANGE": {
      // Defect fix: disallow editing transcript while sending or resultLocked.
      if (state.sending || state.resultLocked) {
        return state;
      }
      return {
        ...state,
        committedText: action.text,
        text: action.text,
      };
    }

    case "START_NEW_MESSAGE":
      return {
        ...state,
        committedText: "",
        text: "",
        result: null,
        resultLocked: false,
        dictationError: null,
      };

    case "DISPATCH_START":
      return {
        ...state,
        sending: true,
        dictating: false,
      };

    case "DISPATCH_COMPLETE": {
      const allSucceeded = action.result.outcomes.every(
        (outcome) => outcome.state.state !== "failed",
      );
      const resultLocked = action.result.outcomes.length > 0;
      const mergedQueue = mergeOfflineQueue(state.offlineQueue, action.queuedItems);
      return {
        ...state,
        sending: false,
        result: action.result,
        resultLocked,
        committedText: allSucceeded ? "" : state.committedText,
        text: allSucceeded ? "" : state.text,
        offlineQueue: mergedQueue,
      };
    }

    case "OFFLINE_QUEUE_UPDATED": {
      if (action.updatedResult === null) {
        return {
          ...state,
          offlineQueue: action.offlineQueue,
        };
      }
      const nextResult = action.updatedResult;
      const allSucceeded =
        nextResult.outcomes.length > 0 &&
        nextResult.outcomes.every((o) => o.state.state !== "failed");
      return {
        ...state,
        offlineQueue: action.offlineQueue,
        result: nextResult,
        resultLocked: nextResult.outcomes.length > 0,
        committedText: allSucceeded ? "" : state.committedText,
        text: allSucceeded ? "" : state.text,
      };
    }

    case "TOGGLE_DICTIONARY": {
      const nextOpen = action.open ?? !state.dictionaryOpen;
      return {
        ...state,
        dictionaryOpen: nextOpen,
        dictionarySaveStatus: nextOpen ? "idle" : state.dictionarySaveStatus,
      };
    }

    case "SYNC_DICTIONARY_HINTS":
      // Defect fix: update draft when external hints change while mounted.
      return {
        ...state,
        dictionaryHints: [...action.hints],
        dictionaryDraft: action.hints.join("\n"),
      };

    case "SET_DICTIONARY_DRAFT":
      return {
        ...state,
        dictionaryDraft: action.draft,
        dictionarySaveStatus: "idle",
      };

    case "DICTIONARY_SAVED":
      return {
        ...state,
        dictionaryHints: [...action.hints],
        dictionaryDraft: action.hints.join("\n"),
        dictionarySaveStatus: action.status,
      };
  }
}

function mergeOfflineQueue(
  existing: readonly OfflineQueuedDispatch[],
  incoming: readonly OfflineQueuedDispatch[],
): readonly OfflineQueuedDispatch[] {
  if (incoming.length === 0) {
    return existing;
  }
  const seen = new Set(existing.map((item) => item.requestId));
  const merged = [...existing];
  for (const item of incoming) {
    if (!seen.has(item.requestId)) {
      seen.add(item.requestId);
      merged.push(item);
    }
  }
  return merged;
}

export interface VoiceDictationControllerDeps {
  readonly clock: Clock;
  readonly idGenerator: IdGenerator;
  readonly dictationEngine: DictationEngine;
  readonly submitTransport: DictationSubmitTransport;
  readonly network: NetworkMonitor;
  readonly dictionaryStorage: DictionaryHintStorage | null;
  readonly dictionaryLimits: DictionaryLimits;
  readonly submitTimeoutMs?: number;
  readonly onStateChange?: (state: VoiceDictationState) => void;
}

export type CloseRequestResult = "closed" | "confirm_needed";

export class VoiceDictationController {
  private state: VoiceDictationState;
  private readonly deps: VoiceDictationControllerDeps;
  private readonly submitTimeoutMs: number;
  // Defect fix: synchronous in-flight guard so same-tick double taps cannot double-dispatch.
  private dispatchInFlight = false;
  private flushInFlight = false;
  private sessionEpoch = 0;
  private dictionarySaveSeq = 0;
  private readonly confirmedRequestIds = new Set<string>();

  constructor(deps: VoiceDictationControllerDeps) {
    this.deps = deps;
    this.submitTimeoutMs = deps.submitTimeoutMs ?? DEFAULT_SUBMIT_TIMEOUT_MS;
    this.state = createInitialVoiceDictationState({
      dictationAvailable: deps.dictationEngine.available,
    });
  }

  getState(): VoiceDictationState {
    return this.state;
  }

  private emit(action: VoiceDictationAction): void {
    this.state = voiceDictationReducer(this.state, action);
    this.deps.onStateChange?.(this.state);
  }

  open(options: {
    readonly sessions: readonly VoiceTargetSession[];
    readonly initialSessionIds: readonly string[];
    readonly hints: readonly string[];
    readonly autoStart?: boolean;
    readonly scheduledSendMinutes?: number;
  }): void {
    this.sessionEpoch += 1;
    this.dictionarySaveSeq += 1;
    this.dispatchInFlight = false;
    this.emit({
      type: "OPEN",
      sessions: options.sessions,
      initialSessionIds: options.initialSessionIds,
      hints: options.hints,
      scheduledSendMinutes: options.scheduledSendMinutes,
    });
    if (options.autoStart === true && this.deps.dictationEngine.available) {
      this.startDictation();
    }
  }

  /**
   * Defect fix: closing no longer silently drops unsent text or in-flight work.
   * Call `forceClose()` after user confirmation.
   */
  requestClose(): CloseRequestResult {
    const hasUnsentText = this.state.text.trim().length > 0 && !this.state.resultLocked;
    if (this.dispatchInFlight || this.state.sending || hasUnsentText) {
      return "confirm_needed";
    }
    this.forceClose();
    return "closed";
  }

  forceClose(): void {
    this.sessionEpoch += 1;
    this.dispatchInFlight = false;
    if (this.state.dictating) {
      this.deps.dictationEngine.stop();
    }
    this.emit({ type: "CLOSE" });
  }

  toggleTarget(sessionId: string): void {
    this.emit({ type: "TOGGLE_TARGET", sessionId });
  }

  setSendChoice(sendChoice: DesktopChatSendChoice): void {
    this.emit({ type: "SET_SEND_CHOICE", sendChoice });
  }

  editText(text: string): void {
    this.emit({ type: "MANUAL_TEXT_CHANGE", text });
  }

  startNewMessage(): void {
    if (this.dispatchInFlight || this.state.sending) {
      return;
    }
    this.emit({ type: "START_NEW_MESSAGE" });
  }

  toggleMic(): void {
    if (this.dispatchInFlight || this.state.sending) {
      return;
    }
    if (!this.state.dictating && this.state.resultLocked) {
      this.emit({ type: "START_NEW_MESSAGE" });
    }
    if (this.state.dictating) {
      this.deps.dictationEngine.stop();
      this.emit({ type: "DICTATION_STATE_CHANGED", dictating: false });
    } else if (this.deps.dictationEngine.available) {
      this.startDictation();
    }
  }

  private startDictation(): void {
    this.emit({ type: "DICTATION_ERROR", error: null });
    this.deps.dictationEngine.start(this.state.dictionaryHints, {
      onPartial: (partial) => this.emit({ type: "DICTATION_PARTIAL", partial }),
      onFinal: (finalText) => this.emit({ type: "DICTATION_FINAL", finalText }),
      onError: (error) => this.emit({ type: "DICTATION_ERROR", error }),
      onStateChange: (dictating) =>
        this.emit({ type: "DICTATION_STATE_CHANGED", dictating }),
    });
  }

  syncExternalDictionaryHints(hints: readonly string[]): void {
    this.emit({ type: "SYNC_DICTIONARY_HINTS", hints });
  }

  toggleDictionary(open?: boolean): void {
    this.emit({ type: "TOGGLE_DICTIONARY", open });
  }

  setDictionaryDraft(draft: string): void {
    this.emit({ type: "SET_DICTIONARY_DRAFT", draft });
  }

  async saveDictionaryDraft(): Promise<ParsedDictionaryDraft> {
    const seq = ++this.dictionarySaveSeq;
    const draftSnapshot = this.state.dictionaryDraft;
    const parsed = parseDictionaryDraft(
      draftSnapshot,
      this.deps.dictionaryLimits,
    );
    let persisted = false;
    if (this.deps.dictionaryStorage !== null) {
      try {
        persisted = await this.deps.dictionaryStorage.save(parsed.entries);
      } catch {
        persisted = false;
      }
    }
    if (seq !== this.dictionarySaveSeq) {
      return parsed;
    }
    const action: VoiceDictationAction = {
      type: "DICTIONARY_SAVED",
      hints: parsed.entries,
      status: persisted ? "saved" : "session_only",
    };
    if (this.state.dictionaryDraft !== draftSnapshot) {
      const liveDraft = this.state.dictionaryDraft;
      this.state = {
        ...voiceDictationReducer(this.state, action),
        dictionaryDraft: liveDraft,
      };
      this.deps.onStateChange?.(this.state);
    } else {
      this.emit(action);
    }
    return parsed;
  }

  async send(): Promise<DictationDispatchResult | null> {
    const trimmed = this.state.text.trim();
    if (
      this.dispatchInFlight ||
      this.state.sending ||
      this.state.resultLocked ||
      this.state.selectedSessionIds.length === 0 ||
      trimmed.length === 0
    ) {
      return null;
    }

    const epoch = this.sessionEpoch;
    this.dispatchInFlight = true;
    const wasDictating = this.state.dictating;
    this.emit({ type: "DISPATCH_START" });
    if (wasDictating) {
      this.deps.dictationEngine.stop();
    }

    // Preserve target ordering as shown in the session list.
    const orderedTargets = this.state.sessions.filter((session) =>
      this.state.selectedSessionIds.includes(session.sessionId),
    );
    const textToSend = this.state.text;
    const sendChoice = this.state.sendChoice;
    const scheduledSendMinutes = this.state.scheduledSendMinutes;

    const plans = orderedTargets.map((session) => ({
      sessionId: session.sessionId,
      sessionLabel: session.label ?? FALLBACK_SESSION_LABEL,
      requestId: this.deps.idGenerator.nextId(),
    }));

    try {
      const { outcomes, queuedItems } = await this.executePlans(
        plans,
        textToSend,
        sendChoice,
        scheduledSendMinutes,
      );
      if (this.sessionEpoch !== epoch) {
        return null;
      }
      const retryableSessionIds = outcomes
        .filter((o) => o.state.state === "failed" && o.retryable)
        .map((o) => o.sessionId);
      const result: DictationDispatchResult = {
        text: textToSend,
        sendChoice,
        scheduledSendMinutes,
        outcomes,
        retryableSessionIds,
      };
      this.emit({ type: "DISPATCH_COMPLETE", result, queuedItems });
      return result;
    } finally {
      if (this.sessionEpoch === epoch) {
        this.dispatchInFlight = false;
      }
    }
  }

  /**
   * Retries ONLY failed targets, reusing their original `requestId` for idempotency.
   */
  async retryFailed(): Promise<DictationDispatchResult | null> {
    const currentResult = this.state.result;
    if (
      this.dispatchInFlight ||
      this.state.sending ||
      currentResult === null ||
      currentResult.retryableSessionIds.length === 0
    ) {
      return null;
    }

    const epoch = this.sessionEpoch;
    this.dispatchInFlight = true;
    this.emit({ type: "DISPATCH_START" });

    const retrySet = new Set(currentResult.retryableSessionIds);
    const plans = currentResult.outcomes
      .filter((o) => retrySet.has(o.sessionId) && o.state.state === "failed")
      .map((o) => ({
        sessionId: o.sessionId,
        sessionLabel: o.sessionLabel,
        requestId: o.requestId,
      }));

    try {
      const { outcomes: retriedOutcomes, queuedItems } = await this.executePlans(
        plans,
        currentResult.text,
        currentResult.sendChoice,
        currentResult.scheduledSendMinutes,
      );
      if (this.sessionEpoch !== epoch) {
        return null;
      }
      const retriedBySession = new Map(
        retriedOutcomes.map((o) => [o.sessionId, o]),
      );
      const mergedOutcomes = currentResult.outcomes.map(
        (existing) => retriedBySession.get(existing.sessionId) ?? existing,
      );
      const retryableSessionIds = mergedOutcomes
        .filter((o) => o.state.state === "failed" && o.retryable)
        .map((o) => o.sessionId);
      const nextResult: DictationDispatchResult = {
        ...currentResult,
        outcomes: mergedOutcomes,
        retryableSessionIds,
      };
      this.emit({
        type: "DISPATCH_COMPLETE",
        result: nextResult,
        queuedItems,
      });
      return nextResult;
    } finally {
      if (this.sessionEpoch === epoch) {
        this.dispatchInFlight = false;
      }
    }
  }

  /**
   * CHECK: Offline queue and reconnect flush policy are NOT SHOWN in the contract.
   * Flushes queued dispatches FIFO under their original `requestId`s when online,
   * skipping any `requestId` already confirmed delivered.
   */
  async flushOfflineQueue(): Promise<void> {
    if (
      this.flushInFlight ||
      !this.deps.network.isOnline() ||
      this.state.offlineQueue.length === 0
    ) {
      return;
    }

    this.flushInFlight = true;
    try {
      const snapshot = [...this.state.offlineQueue];
      const removedRequestIds = new Set<string>();
      const processedOutcomes = new Map<string, DictationTargetOutcome>();

      for (const item of snapshot) {
        if (this.confirmedRequestIds.has(item.requestId)) {
          removedRequestIds.add(item.requestId);
          continue;
        }
        if (!this.deps.network.isOnline()) {
          continue;
        }

        const outcome = await this.submitSingle({
          sessionId: item.sessionId,
          sessionLabel: item.sessionLabel,
          requestId: item.requestId,
          text: item.text,
          sendChoice: item.sendChoice,
          scheduledSendMinutes: item.scheduledSendMinutes,
        });

        if (outcome.state.state === "failed" && !this.deps.network.isOnline()) {
          continue;
        }

        processedOutcomes.set(item.requestId, outcome);
      }

      const liveResult = this.state.result;
      const liveResultRequestIds = new Set(
        liveResult?.outcomes.map((o) => o.requestId) ?? [],
      );
      let updatedResult: DictationDispatchResult | null = null;
      if (liveResult !== null) {
        let matchedAny = false;
        const nextOutcomes = liveResult.outcomes.map((existing) => {
          const updated = processedOutcomes.get(existing.requestId);
          if (updated !== undefined) {
            matchedAny = true;
            return updated;
          }
          return existing;
        });
        if (matchedAny) {
          const retryableSessionIds = nextOutcomes
            .filter((o) => o.state.state === "failed" && o.retryable)
            .map((o) => o.sessionId);
          updatedResult = {
            ...liveResult,
            outcomes: nextOutcomes,
            retryableSessionIds,
          };
        }
      }

      const nextQueue = this.state.offlineQueue.filter((item) => {
        if (removedRequestIds.has(item.requestId)) {
          return false;
        }
        const outcome = processedOutcomes.get(item.requestId);
        if (outcome === undefined) {
          return true;
        }
        if (outcome.state.state === "failed" && outcome.retryable) {
          return !liveResultRequestIds.has(item.requestId);
        }
        return false;
      });

      this.emit({
        type: "OFFLINE_QUEUE_UPDATED",
        offlineQueue: nextQueue,
        updatedResult,
      });
    } finally {
      this.flushInFlight = false;
    }
  }

  private async executePlans(
    plans: readonly {
      readonly sessionId: string;
      readonly sessionLabel: string;
      readonly requestId: string;
    }[],
    text: string,
    sendChoice: DesktopChatSendChoice,
    scheduledSendMinutes: number,
  ): Promise<{
    readonly outcomes: readonly DictationTargetOutcome[];
    readonly queuedItems: readonly OfflineQueuedDispatch[];
  }> {
    if (!this.deps.network.isOnline()) {
      const now = this.deps.clock.now();
      const queuedItems: OfflineQueuedDispatch[] = plans.map((plan) => ({
        requestId: plan.requestId,
        sessionId: plan.sessionId,
        sessionLabel: plan.sessionLabel,
        text,
        sendChoice,
        scheduledSendMinutes,
        enqueuedAtMs: now,
      }));
      const outcomes: DictationTargetOutcome[] = plans.map((plan) => ({
        sessionId: plan.sessionId,
        sessionLabel: plan.sessionLabel,
        requestId: plan.requestId,
        state: { state: "queued" },
        retryable: false,
      }));
      return { outcomes, queuedItems };
    }

    /**
     * CHECK: Multi-session dispatch ordering (parallel vs sequential) is NOT SHOWN
     * in the contract. We dispatch concurrently and preserve `plans` array order
     * in the returned `outcomes`.
     */
    const outcomes = await Promise.all(
      plans.map((plan) =>
        this.submitSingle({
          sessionId: plan.sessionId,
          sessionLabel: plan.sessionLabel,
          requestId: plan.requestId,
          text,
          sendChoice,
          scheduledSendMinutes,
        }),
      ),
    );

    return { outcomes, queuedItems: [] };
  }

  private async submitSingle(params: {
    readonly sessionId: string;
    readonly sessionLabel: string;
    readonly requestId: string;
    readonly text: string;
    readonly sendChoice: DesktopChatSendChoice;
    readonly scheduledSendMinutes: number;
  }): Promise<DictationTargetOutcome> {
    if (this.confirmedRequestIds.has(params.requestId)) {
      return {
        sessionId: params.sessionId,
        sessionLabel: params.sessionLabel,
        requestId: params.requestId,
        state: {
          state: params.sendChoice === "inMinutes" ? "scheduled" : "sent",
        },
        retryable: false,
      };
    }

    const request: DictationSubmitRequest = {
      sessionId: params.sessionId,
      requestId: params.requestId,
      text: params.text,
      sendChoice: params.sendChoice,
      scheduledSendMinutes: params.scheduledSendMinutes,
    };

    const controller = new AbortController();
    let timedOut = false;

    const timeoutPromise = new Promise<never>((_, reject) => {
      const handle = this.deps.clock.setTimeout(() => {
        timedOut = true;
        controller.abort();
        reject(new Error("SUBMIT_TIMEOUT"));
      }, this.submitTimeoutMs);

      controller.signal.addEventListener(
        "abort",
        () => {
          if (!timedOut) {
            this.deps.clock.clearTimeout(handle);
          }
        },
        { once: true },
      );
    });

    try {
      const raw = await Promise.race([
        this.deps.submitTransport.submit(request, controller.signal),
        timeoutPromise,
      ]);
      // Cancel timeout timer cleanly on completion.
      if (!timedOut) {
        controller.abort();
      }
      const parsed = parseDictationSubmitResponse(raw);
      if (parsed.ok && (parsed.status === "sent" || parsed.status === "scheduled")) {
        this.confirmedRequestIds.add(params.requestId);
        return {
          sessionId: params.sessionId,
          sessionLabel: params.sessionLabel,
          requestId: params.requestId,
          state: { state: parsed.status },
          retryable: false,
        };
      }
      const failedState: DeliveryState = {
        state: "failed",
        errorCode: parsed.errorCode ?? "SUBMIT_FAILED",
        errorMessage: parsed.errorMessage ?? "Failed to submit dictation",
      };
      return {
        sessionId: params.sessionId,
        sessionLabel: params.sessionLabel,
        requestId: params.requestId,
        state: failedState,
        retryable: parsed.retryable ?? true,
      };
    } catch (error) {
      if (!timedOut) {
        controller.abort();
      }
      const message =
        timedOut
          ? "Request timed out"
          : error instanceof Error
            ? error.message
            : "Unknown submit error";
      return {
        sessionId: params.sessionId,
        sessionLabel: params.sessionLabel,
        requestId: params.requestId,
        state: {
          state: "failed",
          errorCode: timedOut ? "TIMEOUT" : "TRANSPORT_ERROR",
          errorMessage: message,
        },
        retryable: true,
      };
    }
  }
}
