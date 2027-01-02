export type DesktopChatSendChoice = "afterTurn" | "inMinutes";

export interface VoiceTargetSession {
  readonly sessionId: string;
  readonly label: string | null;
}

export interface DictationError {
  readonly code: string;
  readonly message: string;
  readonly detail: string | null;
}

export interface DictationEngineCallbacks {
  readonly onPartial: (partial: string) => void;
  readonly onFinal: (finalText: string) => void;
  readonly onError: (error: DictationError) => void;
  readonly onStateChange: (dictating: boolean) => void;
}

/**
 * CHECK: Exact `useMultiDictation` / `hostStt` API is NOT SHOWN in the contract.
 * This interface models the native STT bridge needed by the controller.
 */
export interface DictationEngine {
  readonly available: boolean;
  start(hints: readonly string[], callbacks: DictationEngineCallbacks): void;
  stop(): void;
}

/**
 * CHECK: Exact storage key and serialization format are NOT SHOWN in the contract.
 */
export interface DictionaryHintStorage {
  save(hints: readonly string[]): Promise<boolean>;
}

/**
 * CHECK: Exact values of DICTIONARY_HINTS_MAX_ENTRIES, DICTIONARY_HINT_MAX_LENGTH,
 * and DICTIONARY_HINT_MAP_ARROW are NOT SHOWN in the contract.
 */
export interface DictionaryLimits {
  readonly maxEntries: number;
  readonly maxLength: number;
  readonly mapArrow: string;
}

export interface ParsedDictionaryDraft {
  readonly entries: readonly string[];
  readonly overLongCount: number;
  readonly extraSkippedCount: number;
}

export type DictionarySaveStatus = "idle" | "saved" | "session_only";

export type DeliveryStateKind =
  | "sent"
  | "scheduled"
  | "queued"
  | "failed";

export interface DeliveryState {
  readonly state: DeliveryStateKind;
  readonly errorCode?: string;
  readonly errorMessage?: string;
}

export interface DictationTargetOutcome {
  readonly sessionId: string;
  readonly sessionLabel: string;
  readonly requestId: string;
  readonly state: DeliveryState;
  readonly retryable: boolean;
}

export interface DictationDispatchResult {
  readonly text: string;
  readonly sendChoice: DesktopChatSendChoice;
  readonly scheduledSendMinutes: number;
  readonly outcomes: readonly DictationTargetOutcome[];
  readonly retryableSessionIds: readonly string[];
}

/**
 * CHECK: Exact HTTP method, request body, response schema, and error codes for
 * `referenceChatRoute(sessionId, "submit")` are NOT SHOWN in the contract.
 */
export interface DictationSubmitRequest {
  readonly sessionId: string;
  readonly requestId: string;
  readonly text: string;
  readonly sendChoice: DesktopChatSendChoice;
  readonly scheduledSendMinutes: number;
}

export interface DictationSubmitResponse {
  readonly ok: boolean;
  readonly status: "sent" | "scheduled" | "failed";
  readonly retryable?: boolean;
  readonly errorCode?: string;
  readonly errorMessage?: string;
}

export interface DictationSubmitTransport {
  submit(
    request: DictationSubmitRequest,
    signal?: AbortSignal,
  ): Promise<unknown>;
}

export interface NetworkMonitor {
  isOnline(): boolean;
}

export interface OfflineQueuedDispatch {
  readonly requestId: string;
  readonly sessionId: string;
  readonly sessionLabel: string;
  readonly text: string;
  readonly sendChoice: DesktopChatSendChoice;
  readonly scheduledSendMinutes: number;
  readonly enqueuedAtMs: number;
}

export interface VoiceDictationState {
  readonly open: boolean;
  readonly sessions: readonly VoiceTargetSession[];
  readonly selectedSessionIds: readonly string[];
  readonly committedText: string;
  readonly text: string;
  readonly dictating: boolean;
  readonly dictationAvailable: boolean;
  readonly dictationError: DictationError | null;
  readonly sendChoice: DesktopChatSendChoice;
  readonly scheduledSendMinutes: number;
  readonly sending: boolean;
  readonly result: DictationDispatchResult | null;
  readonly resultLocked: boolean;
  readonly dictionaryOpen: boolean;
  readonly dictionaryHints: readonly string[];
  readonly dictionaryDraft: string;
  readonly dictionarySaveStatus: DictionarySaveStatus;
  readonly offlineQueue: readonly OfflineQueuedDispatch[];
}

export type VoiceDictationAction =
  | {
      readonly type: "OPEN";
      readonly sessions: readonly VoiceTargetSession[];
      readonly initialSessionIds: readonly string[];
      readonly hints: readonly string[];
      readonly scheduledSendMinutes?: number;
    }
  | { readonly type: "CLOSE" }
  | { readonly type: "TOGGLE_TARGET"; readonly sessionId: string }
  | { readonly type: "SET_SEND_CHOICE"; readonly sendChoice: DesktopChatSendChoice }
  | { readonly type: "DICTATION_STATE_CHANGED"; readonly dictating: boolean }
  | { readonly type: "DICTATION_PARTIAL"; readonly partial: string }
  | { readonly type: "DICTATION_FINAL"; readonly finalText: string }
  | { readonly type: "DICTATION_ERROR"; readonly error: DictationError | null }
  | { readonly type: "MANUAL_TEXT_CHANGE"; readonly text: string }
  | { readonly type: "START_NEW_MESSAGE" }
  | { readonly type: "DISPATCH_START" }
  | {
      readonly type: "DISPATCH_COMPLETE";
      readonly result: DictationDispatchResult;
      readonly queuedItems: readonly OfflineQueuedDispatch[];
    }
  | {
      readonly type: "OFFLINE_QUEUE_UPDATED";
      readonly offlineQueue: readonly OfflineQueuedDispatch[];
      readonly updatedResult: DictationDispatchResult | null;
    }
  | { readonly type: "TOGGLE_DICTIONARY"; readonly open?: boolean }
  | { readonly type: "SYNC_DICTIONARY_HINTS"; readonly hints: readonly string[] }
  | { readonly type: "SET_DICTIONARY_DRAFT"; readonly draft: string }
  | {
      readonly type: "DICTIONARY_SAVED";
      readonly hints: readonly string[];
      readonly status: Exclude<DictionarySaveStatus, "idle">;
    };
