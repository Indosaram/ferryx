import { useCallback, useEffect, useRef, useState } from "react";
import {
  applyDictionaryHints,
  dictionaryVocabulary,
  readDictionaryHints,
} from "../remote/chat/useMultiDictation";
import type { VoiceCallPort } from "./voiceCall";
import { desktopVoicePort } from "./voiceCallPort";

export const TERMINAL_DICTATION_PASTE_EVENT = "ferryx:terminal-dictation-paste";
export const TOGGLE_CHAT_DICTATION_EVENT = "ferryx:toggle-chat-dictation";

export interface TerminalDictationPasteDetail {
  readonly sessionId: string;
  readonly text: string;
}

export interface ToggleChatDictationDetail {
  readonly sessionId: string;
}

export type TerminalDictationPhase = "idle" | "recording" | "transcribing" | "error";

export interface TerminalDictationTarget {
  readonly sessionId: string;
  readonly vocabulary?: readonly string[];
}

export interface UseTerminalDictationOptions {
  readonly port?: VoiceCallPort;
  readonly onInsert: (sessionId: string, text: string) => void;
  readonly onUnavailable?: (reason: string) => void;
}

export interface TerminalDictationState {
  readonly phase: TerminalDictationPhase;
  readonly targetSessionId: string | null;
  readonly error: string | null;
  readonly toggle: (target: TerminalDictationTarget) => void;
  readonly cancel: () => void;
  readonly dismissError: () => void;
}

function mergeVocabulary(
  base: readonly string[],
  extras?: readonly string[],
): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const raw of [...base, ...(extras ?? [])]) {
    const trimmed = raw.trim();
    if (!trimmed || seen.has(trimmed)) continue;
    seen.add(trimmed);
    out.push(trimmed);
  }
  return out;
}

function dictationErrorMessage(thrown: unknown): string {
  const message =
    thrown instanceof Error
      ? thrown.message
      : typeof thrown === "string"
        ? thrown
        : "";
  if (message === "nothing-recorded") {
    return "No speech was heard.";
  }
  if (/microphone was refused/i.test(message)) {
    return "The microphone was refused. Allow it in system settings.";
  }
  return message.trim() || "Voice dictation failed.";
}

/**
 * Applies the user's custom dictionary hints and strips every line break so dictated
 * text pasted into a terminal can never execute a shell command automatically.
 */
export function sanitizeTerminalDictationText(
  text: string,
  hints: readonly string[] = readDictionaryHints(),
): string {
  if (!text) return "";
  const corrected = applyDictionaryHints(text, hints);
  return corrected.replace(/\r\n|\r|\n/g, " ").trim();
}

export function useTerminalDictation(
  options: UseTerminalDictationOptions,
): TerminalDictationState {
  const [defaultPort] = useState<VoiceCallPort | null>(() =>
    options.port ? null : desktopVoicePort(),
  );
  const port = options.port ?? defaultPort!;
  const portRef = useRef(port);
  portRef.current = port;

  const optionsRef = useRef(options);
  optionsRef.current = options;

  const [phase, setPhase] = useState<TerminalDictationPhase>("idle");
  const [targetSessionId, setTargetSessionId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const phaseRef = useRef<TerminalDictationPhase>("idle");
  const busyRef = useRef(false);
  const cancelledRef = useRef(false);
  const runTokenRef = useRef(0);

  const setPhaseSync = useCallback((next: TerminalDictationPhase) => {
    phaseRef.current = next;
    setPhase(next);
  }, []);

  const cancel = useCallback(() => {
    cancelledRef.current = true;
    busyRef.current = false;
    runTokenRef.current += 1;
    portRef.current.stopRecording();
    setPhaseSync("idle");
    setTargetSessionId(null);
    setError(null);
  }, [setPhaseSync]);

  const dismissError = useCallback(() => {
    if (phaseRef.current !== "error") return;
    setPhaseSync("idle");
    setTargetSessionId(null);
    setError(null);
  }, [setPhaseSync]);

  const toggle = useCallback(
    (target: TerminalDictationTarget) => {
      if (phaseRef.current === "recording") {
        // Settle the in-flight capture so recorded audio is transcribed and inserted.
        portRef.current.stopRecording();
        return;
      }
      if (phaseRef.current === "transcribing" || busyRef.current) {
        return;
      }
      if (!target.sessionId) return;

      cancelledRef.current = false;
      busyRef.current = true;
      const token = ++runTokenRef.current;
      const activePort = portRef.current;
      setError(null);
      setTargetSessionId(target.sessionId);

      const isCurrent = () =>
        token === runTokenRef.current && !cancelledRef.current;

      void (async () => {
        try {
          const status = await activePort.status();
          if (!isCurrent()) return;
          if (!status.available) {
            const reason =
              status.reason?.trim() ||
              "Voice dictation is not set up. Open Voice settings to configure it.";
            setTargetSessionId(null);
            setError(reason);
            setPhaseSync("error");
            optionsRef.current.onUnavailable?.(reason);
            return;
          }

          setPhaseSync("recording");
          const wav = await activePort.record(status);
          if (!isCurrent()) {
            setPhaseSync("idle");
            setTargetSessionId(null);
            return;
          }

          setPhaseSync("transcribing");
          const hints = readDictionaryHints();
          const vocabulary = mergeVocabulary(
            dictionaryVocabulary(hints),
            target.vocabulary,
          );
          const raw = await activePort.transcribe(wav, { vocabulary });
          if (!isCurrent()) return;

          const sanitized = sanitizeTerminalDictationText(
            typeof raw === "string" ? raw : "",
            hints,
          );
          if (sanitized.length > 0) {
            optionsRef.current.onInsert(target.sessionId, sanitized);
          }
          setPhaseSync("idle");
          setTargetSessionId(null);
          setError(null);
        } catch (thrown) {
          if (!isCurrent()) return;
          setTargetSessionId(null);
          setError(dictationErrorMessage(thrown));
          setPhaseSync("error");
        } finally {
          if (token === runTokenRef.current) {
            busyRef.current = false;
          }
        }
      })();
    },
    [setPhaseSync],
  );

  useEffect(() => {
    if (phase !== "recording") return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopPropagation();
      cancel();
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [cancel, phase]);

  useEffect(
    () => () => {
      cancelledRef.current = true;
      busyRef.current = false;
      runTokenRef.current += 1;
      portRef.current.stopRecording();
    },
    [],
  );

  return {
    phase,
    targetSessionId,
    error,
    toggle,
    cancel,
    dismissError,
  };
}
