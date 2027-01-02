import type { StatusProps } from "../../ui/Status";

/**
 * CHECK: The contract lists `webrtcCarrier.ts` under "Calls & Direct WebRTC Carrier",
 * but confirms voice/video calling UI and call state machines are NOT SHOWN.
 * No call screen is generated. If a future call or direct-carrier status surface is added,
 * it should be specified separately.
 */

export type VoiceLanguage = "en" | "ko";

/**
 * CHECK: Exact union of `DesktopChatSendChoice` is not shown in the contract beyond
 * `"afterTurn"` (default) and `"inMinutes"`. Keep open-ended via `SendModeOption`
 * while preserving the known literals.
 */
export type VoiceSendModeId = "afterTurn" | "inMinutes" | (string & {});

export interface VoiceSendModeOption {
  readonly id: VoiceSendModeId;
  readonly label: string;
  readonly labelKo?: string;
}

export interface VoiceTargetSession {
  readonly sessionId: string;
  /** Display label; falls back to localized "Session" / "세션" when empty. */
  readonly label?: string;
  readonly project?: string;
}

export interface DictationError {
  readonly code: string;
  readonly message: string;
  readonly detail?: string | null;
}

/**
 * External dictation controller interface (replaces unshown `useMultiDictation` / `hostStt`).
 * The integrating screen wires platform STT or host STT callbacks into `registerListeners`.
 */
export interface DictationController {
  readonly available: boolean;
  readonly dictating: boolean;
  readonly error: DictationError | null;
  /**
   * CHECK: Contract notes `hostStt` API and offline behavior are NOT SHOWN.
   * Set `requiresNetwork: true` for server-side STT so offline mode disables the mic;
   * set `false` for on-device speech recognition.
   */
  readonly requiresNetwork?: boolean;
  readonly start: () => void;
  readonly stop: () => void;
  readonly toggle: () => void;
  /**
   * Registers partial and final utterance callbacks; returns an unsubscribe function.
   */
  readonly subscribe: (listeners: {
    readonly onPartial: (partial: string) => void;
    readonly onFinal: (finalText: string) => void;
  }) => () => void;
}

/**
 * CHECK: Exact union of `outcome.state.state` and `deliveryPill(outcome.state)`
 * is not shown in the contract. Known states are modeled here with an extensible fallback.
 */
export type DeliveryStateKind = "pending" | "sending" | "queued" | "scheduled" | "sent" | "delivered" | "failed" | "offline";

export interface DeliveryOutcomeState {
  readonly state: DeliveryStateKind;
  /** Pre-formatted label from `deliveryPill(outcome.state).label`. */
  readonly label: string;
}

export interface DispatchOutcome {
  readonly sessionId: string;
  readonly sessionLabel?: string;
  readonly requestId?: string;
  readonly state: DeliveryOutcomeState;
}

export interface DispatchResult {
  readonly outcomes: readonly DispatchOutcome[];
  readonly retryableSessionIds: readonly string[];
}

export interface DispatchRequest {
  readonly sessionIds: readonly string[];
  readonly text: string;
  readonly sendMode: VoiceSendModeId;
  readonly scheduledSendMinutes: number;
}

/**
 * CHECK: Contract marks `DICTIONARY_HINTS_MAX_ENTRIES`, `DICTIONARY_HINT_MAX_LENGTH`,
 * and `DICTIONARY_HINT_MAP_ARROW` as NOT SHOWN. Passed in via config with defaults.
 */
export interface DictionaryHintsConfig {
  readonly maxEntries: number;
  readonly maxLength: number;
  readonly mapArrow: string;
}

/**
 * Optional visual tokens injected from the app's unshown `ThemeProvider` / `tokens` module.
 * Defaults are provided so the screen renders without importing unshown theme internals.
 */
export interface VoiceThemeTokens {
  readonly surface: string;
  readonly control: string;
  readonly primary: string;
  readonly onPrimary: string;
  readonly text: string;
  readonly textSecondary: string;
  readonly border: string;
  readonly inputBorder: string;
  readonly danger: string;
  readonly largeTextScale: number;
}

/**
 * External functions not shown in the provided shared-component sources.
 */
export interface VoiceExternalDependencies {
  /** Replaces unshown `haptic` from `src/ui/haptics`. */
  readonly haptic?: (kind: "commit" | "success" | "error") => void;
  /** Replaces unshown `deliveryPill` mapping to `StatusProps["kind"]` if custom mapping is needed. */
  readonly mapDeliveryStatusKind?: (state: DeliveryStateKind) => StatusProps["kind"];
  /** Optional theme token overrides from unshown `useTheme()` / `tokens.ts`. */
  readonly theme?: Partial<VoiceThemeTokens>;
}

export interface MultiTargetVoiceSheetProps {
  readonly open: boolean;
  readonly onClose: () => void;

  /** Target sessions available for dictation. */
  readonly sessions: readonly VoiceTargetSession[];
  readonly initialSessionIds: readonly string[];

  /** Async & connectivity states. */
  readonly loading?: boolean;
  readonly slowLoading?: { readonly message: string; readonly onRetry: () => void };
  readonly loadError?: string | null;
  readonly onRetryLoad?: () => void;
  readonly offline?: boolean;

  /** Dictation behavior. */
  readonly autoStart?: boolean;
  readonly dictation: DictationController;

  /** Send modes and scheduled delay (defaults to 10 minutes per contract). */
  readonly sendModes?: readonly VoiceSendModeOption[];
  readonly scheduledSendMinutes?: number;

  /** Dispatch & retry actions (replaces unshown `dispatchDictationToSessions` / `retryDictationDispatch`). */
  readonly onDispatch: (request: DispatchRequest) => Promise<DispatchResult>;
  readonly onRetry: (previousResult: DispatchResult) => Promise<DispatchResult>;

  /** Dictionary hints state & persistence (replaces unshown `DictionaryHintStorage`). */
  readonly dictionaryHints: readonly string[];
  readonly dictionaryConfig?: Partial<DictionaryHintsConfig>;
  /** Returns `true` if persisted to device storage, `false` if only kept in memory for this session. */
  readonly onSaveDictionary: (entries: readonly string[]) => Promise<boolean>;

  /** UI language for bilingual copy (fixes hardcoded English defects from web contract). */
  readonly language?: VoiceLanguage;

  /** Optional injected external dependencies whose sources were not provided. */
  readonly deps?: VoiceExternalDependencies;
}
