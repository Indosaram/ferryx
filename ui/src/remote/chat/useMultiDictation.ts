/**
 * Shared dictation for the phone client: one hook that the composer, the multi-target voice sheet
 * and swipe-a-session-row dictation all use.
 *
 * Two engines feed it. The browser engine is the probed Web Speech adapter in
 * `referenceDictation.ts`; the host engine records one take on the device and transcribes it on
 * the paired computer through the voice port (`POST /api/v1/voice/transcribe`). The host engine
 * is used only when the person turned host transcription on; a browser without Web Speech (such
 * as Firefox) offers it as the way to dictate at all, and with it off the hook reports a typed
 * `unsupported` error instead of throwing.
 *
 * Recorded audio lives in memory for the one take only; nothing here writes audio to storage.
 * The custom dictionary hints are the only thing persisted, under `ferryx.voice.dictionaryHints`.
 *
 * Delivery to several sessions goes through the reference-chat submit route per target and
 * settles with `Promise.allSettled`, read in the canonical delivery vocabulary. Only a pre-write
 * `failed` target can be retried; `sent`, `queued` and `unknown(held)` targets never are.
 */
import { useCallback, useEffect, useRef, useState } from "react";

import { unknownDeliveryState } from "../../lib/canonicalOutcome";
import type { CanonicalDeliveryState, ScheduledSendPayload, SendMode } from "../../lib/scopedContracts";
import { getMigratedItem, VOICE_DICTIONARY_HINTS_STORAGE_KEY } from "../../lib/storageKeys";
import { deliveryStateOfRefusal } from "../../lib/supervisorPanel/model";
import { errorDetail } from "../../lib/userFacingError";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { tr } from "../../mail/app/i18n/language";
import {
  dictationErrorFrom,
  probeDictation,
  type DictationErrorCode,
  type DictationProbe,
  type DictationSession,
} from "./referenceDictation";
import { REFERENCE_OUTCOME_UNKNOWN_CODE, referenceChatRoute } from "./referenceTypes";

export const VOICE_DICTIONARY_HINTS_KEY = VOICE_DICTIONARY_HINTS_STORAGE_KEY;
export const DICTIONARY_HINTS_MAX_ENTRIES = 100;
export const DICTIONARY_HINT_MAX_LENGTH = 64;
/** `heard => Canonical` maps a misheard word; a plain entry fixes its own spelling and case. */
export const DICTIONARY_HINT_MAP_ARROW = "=>";

export type DictionaryHintStorage = Pick<Storage, "getItem" | "setItem"> & Partial<Pick<Storage, "removeItem">>;

const CONTROL_RE = /[\u0000-\u001f\u007f-\u009f\u200b-\u200f\u202a-\u202e\u2066-\u2069\ufeff]/g;
const WORD_CHAR = "[\\p{L}\\p{N}_]";

function defaultStorage(): DictionaryHintStorage | null {
  try {
    return typeof window !== "undefined" && window.localStorage ? window.localStorage : null;
  } catch {
    return null;
  }
}

function foldKey(value: string): string {
  return value.replace(/\s+/g, " ").trim().toLowerCase();
}

function parseHint(hint: string): { readonly heard: string; readonly canonical: string } | null {
  const at = hint.indexOf(DICTIONARY_HINT_MAP_ARROW);
  if (at < 0) return { heard: hint, canonical: hint };
  const heard = hint.slice(0, at).trim();
  const canonical = hint.slice(at + DICTIONARY_HINT_MAP_ARROW.length).trim();
  return heard && canonical ? { heard, canonical } : null;
}

/**
 * Clean, de-duplicated hints: control characters removed, whitespace collapsed, entries longer
 * than 64 characters dropped, the first entry for a heard word kept, and at most 100 entries.
 */
export function normalizeDictionaryHints(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const hints: string[] = [];
  const seen = new Set<string>();
  for (const item of value) {
    if (hints.length >= DICTIONARY_HINTS_MAX_ENTRIES) break;
    if (typeof item !== "string") continue;
    const hint = item.replace(CONTROL_RE, " ").replace(/\s+/g, " ").trim();
    if (!hint || hint.length > DICTIONARY_HINT_MAX_LENGTH) continue;
    const parsed = parseHint(hint);
    if (!parsed) continue;
    const key = foldKey(parsed.heard);
    if (seen.has(key)) continue;
    seen.add(key);
    hints.push(hint);
  }
  return hints;
}

export function readDictionaryHints(storage: DictionaryHintStorage | null = defaultStorage()): string[] {
  if (!storage) return [];
  let raw: string | null;
  try {
    raw = getMigratedItem(VOICE_DICTIONARY_HINTS_KEY, storage);
  } catch {
    return [];
  }
  if (raw === null) return [];
  try {
    return normalizeDictionaryHints(JSON.parse(raw));
  } catch {
    return [];
  }
}

/** Saves the normalized hints; `saved` is false when storage is missing or refused the write. */
export function writeDictionaryHints(
  hints: readonly string[],
  storage: DictionaryHintStorage | null = defaultStorage(),
): { readonly hints: string[]; readonly saved: boolean } {
  const normalized = normalizeDictionaryHints(hints);
  if (!storage) return { hints: normalized, saved: false };
  try {
    if (normalized.length === 0 && storage.removeItem) storage.removeItem(VOICE_DICTIONARY_HINTS_KEY);
    else storage.setItem(VOICE_DICTIONARY_HINTS_KEY, JSON.stringify(normalized));
    return { hints: normalized, saved: true };
  } catch {
    return { hints: normalized, saved: false };
  }
}

/** The canonical words a transcriber can be primed with, in hint order. */
export function dictionaryVocabulary(hints: readonly string[]): string[] {
  const words: string[] = [];
  for (const hint of normalizeDictionaryHints(hints)) {
    const canonical = parseHint(hint)?.canonical;
    if (canonical && !words.includes(canonical)) words.push(canonical);
  }
  return words;
}

/** One line a transcriber that takes a prompt can be given, or "" without hints. */
export function dictionaryPromptHint(hints: readonly string[]): string {
  const words = dictionaryVocabulary(hints);
  return words.length === 0 ? "" : `Vocabulary: ${words.join(", ")}.`;
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\/]/g, "\\$&");
}

/**
 * Deterministic post-correction: every whole-word, case-insensitive occurrence of a hint's heard
 * form becomes its canonical form. Longer entries win over shorter ones, a replacement is never
 * re-matched, and text inside a longer word is left alone.
 */
export function applyDictionaryHints(text: string, hints: readonly string[]): string {
  if (!text) return text;
  const map = new Map<string, string>();
  for (const hint of normalizeDictionaryHints(hints)) {
    const parsed = parseHint(hint);
    if (parsed) map.set(foldKey(parsed.heard), parsed.canonical);
  }
  if (map.size === 0) return text;
  const heard = [...map.keys()].sort((a, b) => b.length - a.length || (a < b ? -1 : a > b ? 1 : 0));
  const alternatives = heard.map((word) => escapeRegExp(word).replace(/ /g, "\\s+")).join("|");
  const pattern = new RegExp(`(?<!${WORD_CHAR})(?:${alternatives})(?!${WORD_CHAR})`, "giu");
  return text.replace(pattern, (match) => map.get(foldKey(match)) ?? match);
}

export type DictationEngineKind = "browser" | "host";

export type MultiDictationErrorCode = DictationErrorCode | "unsupported" | "host-unavailable";

export interface MultiDictationError {
  readonly code: MultiDictationErrorCode;
  readonly message: string;
  readonly detail?: string | null;
}

/**
 * Host-side transcription on the paired computer. `port` is the voice port (`remoteVoicePort`
 * on the phone); `transcribe`, when given, carries the vocabulary to a transport that accepts it,
 * otherwise the port's plain transcription is used and the hints apply as post-correction only.
 */
export interface HostSttOption {
  readonly port: Pick<VoiceCallPort, "status" | "record" | "stopRecording" | "transcribe">;
  /** The person turned host transcription on. Off, the browser engine is used when it exists. */
  readonly enabled: boolean;
  readonly transcribe?: (wavBase64: string, vocabulary: readonly string[]) => Promise<string>;
}

export function selectDictationEngine(
  probe: DictationProbe,
  host: HostSttOption | null | undefined,
): DictationEngineKind | null {
  if (host?.enabled) return "host";
  if (probe.available) return "browser";
  return null;
}

function unsupportedError(): MultiDictationError {
  return {
    code: "unsupported",
    message: tr(
      "Dictation is not available in this browser. Turn on host transcription to dictate.",
      "이 브라우저에서는 받아쓰기를 사용할 수 없습니다. 받아쓰려면 호스트 음성 인식을 켜세요.",
    ),
  };
}

function hostDictationMessage(code: DictationErrorCode): string {
  switch (code) {
    case "permission-denied":
    case "not-allowed":
      return tr(
        "The microphone was refused. Allow it in the browser settings.",
        "마이크 권한이 거부되었습니다. 브라우저 설정에서 허용하세요.",
      );
    case "no-speech":
      return tr("No speech was heard.", "음성이 감지되지 않았습니다.");
    case "network":
    case "unknown":
      return tr(
        "The computer could not transcribe the recording.",
        "컴퓨터가 녹음을 텍스트로 변환하지 못했습니다.",
      );
  }
}

function browserDictationMessage(code: DictationErrorCode): string {
  switch (code) {
    case "permission-denied":
    case "not-allowed":
      return tr(
        "The microphone was refused. Allow it in the browser settings.",
        "마이크 권한이 거부되었습니다. 브라우저 설정에서 허용하세요.",
      );
    case "no-speech":
      return tr("No speech was heard.", "음성이 감지되지 않았습니다.");
    case "network":
      return tr(
        "Dictation couldn't reach the speech service. Try again.",
        "음성 인식 서비스에 연결하지 못했습니다. 다시 시도하세요.",
      );
    case "unknown":
      return tr("Dictation didn't work. Try again.", "받아쓰기에 실패했습니다. 다시 시도하세요.");
  }
}

function hostError(error: unknown): MultiDictationError {
  const message = error instanceof Error ? error.message : typeof error === "string" ? error : "";
  if (message === "nothing-recorded") {
    return { code: "no-speech", message: hostDictationMessage("no-speech"), detail: null };
  }
  if (/microphone was refused/i.test(message)) {
    return { code: "not-allowed", message: hostDictationMessage("not-allowed"), detail: errorDetail(error) };
  }
  const { code } = dictationErrorFrom(message);
  return { code, message: hostDictationMessage(code), detail: errorDetail(error) };
}

export interface UseMultiDictationOptions {
  /** A change discards dictation and drops a late result. */
  readonly fence: string;
  /** A surface that must not keep the microphone open. */
  readonly suspended?: boolean;
  /** The window the Web Speech probe runs against; tests pass a fake. Probed once per mount. */
  readonly speechWindow?: object | null;
  readonly hostStt?: HostSttOption | null;
  readonly storage?: DictionaryHintStorage | null;
  /** Interim transcript, already corrected by the hints. Never a submit. */
  readonly onPartial: (text: string, fence: string) => void;
  /** Final transcript, already corrected by the hints. Never a submit. */
  readonly onFinal: (text: string, fence: string) => void;
  /** Dictation ended (stop, discard or error): the caller forgets its partial span. */
  readonly onSettled?: () => void;
}

export interface MultiDictation {
  readonly engine: DictationEngineKind | null;
  readonly available: boolean;
  readonly dictating: boolean;
  readonly error: MultiDictationError | null;
  readonly hints: readonly string[];
  /** False when the hints could not be saved; they still apply for this session. */
  readonly hintsSaved: boolean;
  readonly start: () => void;
  readonly stop: () => void;
  readonly toggle: () => void;
  readonly discard: () => void;
  readonly setHints: (next: readonly string[]) => boolean;
}

export function useMultiDictation(options: UseMultiDictationOptions): MultiDictation {
  const { fence, suspended = false, hostStt = null } = options;
  const [probe] = useState<DictationProbe>(() =>
    probeDictation(
      options.speechWindow !== undefined ? options.speechWindow : typeof window === "undefined" ? undefined : window,
    ),
  );
  const [storage] = useState<DictionaryHintStorage | null>(() =>
    options.storage !== undefined ? options.storage : defaultStorage(),
  );
  const [hints, setHintState] = useState<readonly string[]>(() => readDictionaryHints(storage));
  const [hintsSaved, setHintsSaved] = useState(true);
  const [dictating, setDictating] = useState(false);
  const [error, setError] = useState<MultiDictationError | null>(null);

  const callbacksRef = useRef(options);
  callbacksRef.current = options;
  const hintsRef = useRef(hints);
  hintsRef.current = hints;
  const fenceRef = useRef(fence);
  fenceRef.current = fence;
  const hostRef = useRef(hostStt);
  hostRef.current = hostStt;
  const sessionRef = useRef<DictationSession | null>(null);
  const hostActiveRef = useRef<HostSttOption | null>(null);
  const hostTokenRef = useRef(0);

  const engine = selectDictationEngine(probe, hostStt);

  const settle = useCallback(() => {
    setDictating(false);
    callbacksRef.current.onSettled?.();
  }, []);

  const discard = useCallback(() => {
    sessionRef.current?.discard();
    sessionRef.current = null;
    hostTokenRef.current += 1;
    const host = hostActiveRef.current;
    hostActiveRef.current = null;
    host?.port.stopRecording();
    settle();
  }, [settle]);

  const stop = useCallback(() => {
    if (sessionRef.current) {
      sessionRef.current.stop();
      sessionRef.current = null;
      settle();
      return;
    }
    // The take settles with what it has and is still transcribed for the same fence.
    hostActiveRef.current?.port.stopRecording();
  }, [settle]);

  const startHost = useCallback((host: HostSttOption, startFence: string) => {
    const token = ++hostTokenRef.current;
    hostActiveRef.current = host;
    setDictating(true);
    const current = () => token === hostTokenRef.current && fenceRef.current === startFence;
    void (async () => {
      try {
        const status = await host.port.status();
        if (!current()) return;
        if (!status.available) {
          setError({
            code: "host-unavailable",
            message: tr(
              "Host transcription is not set up on this computer.",
              "이 컴퓨터에 호스트 음성 인식이 설정되어 있지 않습니다.",
            ),
          });
          return;
        }
        const wav = await host.port.record(status);
        if (!current()) return;
        const raw = host.transcribe
          ? await host.transcribe(wav, dictionaryVocabulary(hintsRef.current))
          : await host.port.transcribe(wav);
        if (!current()) return;
        const text = applyDictionaryHints(typeof raw === "string" ? raw : "", hintsRef.current);
        if (text.trim()) callbacksRef.current.onFinal(text, startFence);
      } catch (thrown) {
        if (current()) setError(hostError(thrown));
      } finally {
        if (token === hostTokenRef.current) {
          hostActiveRef.current = null;
          settle();
        }
      }
    })();
  }, [settle]);

  const start = useCallback(() => {
    if (suspended || sessionRef.current || hostActiveRef.current) return;
    setError(null);
    const startFence = fenceRef.current;
    const selected = selectDictationEngine(probe, hostRef.current);
    if (selected === null) {
      setError(unsupportedError());
      return;
    }
    if (selected === "host" && hostRef.current) {
      startHost(hostRef.current, startFence);
      return;
    }
    if (!probe.available) return;
    const session = probe.create({
      onPartial: (text) => {
        if (fenceRef.current !== startFence) return;
        callbacksRef.current.onPartial(applyDictionaryHints(text, hintsRef.current), startFence);
      },
      onFinal: (text) => {
        if (fenceRef.current !== startFence) return;
        callbacksRef.current.onFinal(applyDictionaryHints(text, hintsRef.current), startFence);
      },
      onError: (failure) => {
        if (fenceRef.current !== startFence) return;
        setError({
          code: failure.code,
          message: browserDictationMessage(failure.code),
          detail: failure.message || null,
        });
        if (failure.code === "permission-denied" || failure.code === "not-allowed") {
          discard();
          return;
        }
        sessionRef.current?.stop();
        sessionRef.current = null;
        settle();
      },
    });
    sessionRef.current = session;
    setDictating(true);
    session.start(startFence);
  }, [discard, probe, settle, startHost, suspended]);

  const toggle = useCallback(() => {
    if (sessionRef.current || hostActiveRef.current) stop();
    else start();
  }, [start, stop]);

  const setHints = useCallback((next: readonly string[]) => {
    const written = writeDictionaryHints(next, storage);
    setHintState(written.hints);
    setHintsSaved(written.saved);
    return written.saved;
  }, [storage]);

  useEffect(() => {
    discard();
  }, [fence, discard]);

  useEffect(() => {
    if (suspended) discard();
  }, [suspended, discard]);

  useEffect(() => () => {
    sessionRef.current?.discard();
    sessionRef.current = null;
    hostTokenRef.current += 1;
    hostActiveRef.current?.port.stopRecording();
    hostActiveRef.current = null;
  }, []);

  return {
    engine,
    available: engine !== null,
    dictating,
    error,
    hints,
    hintsSaved,
    start,
    stop,
    toggle,
    discard,
    setHints,
  };
}

export interface DictationSubmitRequest {
  /** Always `referenceChatRoute(sessionId, "submit")`. */
  readonly path: string;
  readonly payload: ScheduledSendPayload;
}

export type DictationSubmitResult =
  | { readonly ok: true }
  | { readonly ok: false; readonly code: string; readonly message: string };

/** Posts one scheduled send; a throw means the outcome is unknown and the target is held. */
export type DictationSubmit = (request: DictationSubmitRequest) => Promise<DictationSubmitResult>;

export interface DictationTargetOutcome {
  readonly sessionId: string;
  readonly requestId: string;
  readonly state: CanonicalDeliveryState;
}

export interface DictationDispatchResult {
  readonly batchId: string;
  readonly text: string;
  readonly mode: SendMode;
  readonly outcomes: readonly DictationTargetOutcome[];
  /** Pre-write `failed` targets only: never `sent`, `queued` or `unknown(held)`. */
  readonly retryableSessionIds: readonly string[];
}

/** The idempotency key of one target in one batch; a retry of that target reuses it. */
export function dictationRequestId(batchId: string, sessionId: string): string {
  return `${batchId}:${sessionId}`;
}

export function newDictationBatchId(): string {
  const crypto = (globalThis as { crypto?: { randomUUID?: () => string } }).crypto;
  if (typeof crypto?.randomUUID === "function") return `dictation-${crypto.randomUUID()}`;
  return `dictation-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

function outcomeUnknownMessage(): string {
  return tr("The send may have reached the session.", "메시지가 세션에 전달되었을 수 있습니다.");
}

async function settleTargets(
  batchId: string,
  text: string,
  mode: SendMode,
  sessionIds: readonly string[],
  submit: DictationSubmit,
): Promise<DictationTargetOutcome[]> {
  const targets = sessionIds.map((sessionId) => ({ sessionId, requestId: dictationRequestId(batchId, sessionId) }));
  const settled = await Promise.allSettled(
    targets.map(({ sessionId, requestId }) =>
      Promise.resolve().then(() =>
        submit({ path: referenceChatRoute(sessionId, "submit"), payload: { requestId, sessionId, text, mode } }),
      ),
    ),
  );
  return targets.map(({ sessionId, requestId }, index) => {
    const result = settled[index];
    const state: CanonicalDeliveryState =
      result?.status !== "fulfilled"
        ? unknownDeliveryState(REFERENCE_OUTCOME_UNKNOWN_CODE, outcomeUnknownMessage())
        : result.value.ok
          ? { state: "sent", receipt: { requestId, sessionId } }
          : deliveryStateOfRefusal(result.value.code, result.value.message);
    return { sessionId, requestId, state };
  });
}

function retryableOf(outcomes: readonly DictationTargetOutcome[]): string[] {
  return outcomes.filter((outcome) => outcome.state.state === "failed").map((outcome) => outcome.sessionId);
}

/** Sends one transcript to every target at once. Empty text or no target sends nothing. */
export async function dispatchDictationToSessions(input: {
  readonly batchId: string;
  readonly text: string;
  readonly sessionIds: readonly string[];
  readonly mode: SendMode;
  readonly submit: DictationSubmit;
}): Promise<DictationDispatchResult> {
  const text = input.text.trim();
  const sessionIds = [...new Set(input.sessionIds.filter((id) => id.length > 0))];
  const outcomes = text && sessionIds.length > 0
    ? await settleTargets(input.batchId, text, input.mode, sessionIds, input.submit)
    : [];
  return { batchId: input.batchId, text, mode: input.mode, outcomes, retryableSessionIds: retryableOf(outcomes) };
}

/**
 * Resends only the batch's pre-write `failed` targets under their original request ids; every
 * other outcome is carried over untouched.
 */
export async function retryDictationDispatch(
  previous: DictationDispatchResult,
  submit: DictationSubmit,
): Promise<DictationDispatchResult> {
  const retryable = new Set(retryableOf(previous.outcomes));
  if (retryable.size === 0) return { ...previous, retryableSessionIds: [] };
  const retried = await settleTargets(previous.batchId, previous.text, previous.mode, [...retryable], submit);
  const byId = new Map(retried.map((outcome) => [outcome.sessionId, outcome]));
  const outcomes = previous.outcomes.map((outcome) => byId.get(outcome.sessionId) ?? outcome);
  return { ...previous, outcomes, retryableSessionIds: retryableOf(outcomes) };
}
