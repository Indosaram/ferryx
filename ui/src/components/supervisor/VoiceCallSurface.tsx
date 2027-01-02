import { CheckCircle2, Loader2, Mic, MicOff, Phone, PhoneOff, Radio } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { cn } from "../../lib/cn";
import {
  desktopLiveVoicePort,
  getAttachedLiveVoicePort,
  isLiveVoiceConnectionError,
  isLiveVoiceNormalCloseReason,
  isLiveVoiceReconnectableClose,
  liveVoiceClosePlainError,
  liveVoicePlainError,
  liveVoiceProviderLabel,
  type LiveVoiceAudioChannel,
  type LiveVoicePort,
  type LiveVoiceProvider,
  type LiveVoiceServerEvent,
} from "../../lib/liveVoiceClient";
import { reconnectingText, useReconnectRetry } from "../../lib/supervisorConnection";
import type { UnifiedSupervisorClient, UnifiedSupervisorView } from "../../lib/unifiedSupervisor";
import type { PlainError } from "../../lib/userFacingError";
import { answerVoiceTurn, type VoiceCallPort, type VoiceCallStatus } from "../../lib/voiceCall";
import { SupervisorReconnecting } from "../supervisorPanel/SupervisorReconnecting";
import { ErrorNote } from "../ui/ErrorNote";
import { useModalDialog } from "../useModalDialog";
import { PixelCallCanvas } from "./PixelCallCanvas";

import { tr } from "../../mail/app/i18n/language";
type Phase =
  | "opening"
  | "reconnecting"
  | "unavailable"
  | "idle"
  | "listening"
  | "transcribing"
  | "thinking"
  | "speaking"
  | "error";

type Line = { id: number; itemId?: string; who: "owner" | "supervisor"; text: string };

type DecisionNotice = { id: number; sessionRef: string; promptId: string; optionIndex: number };

function formatElapsed(seconds: number): string {
  const mins = Math.floor(seconds / 60);
  const secs = seconds % 60;
  return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
}

function isDesktopTauriRuntime(): boolean {
  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return false;
  const nav = typeof navigator !== "undefined" ? navigator : null;
  const ua = nav?.userAgent ?? "";
  const platform = nav?.platform ?? "";
  return !(/iPhone|iPad|iPod|Android/i.test(ua) || /iPhone|iPad|iPod|Android/i.test(platform));
}

export function VoiceCallSurface({
  view,
  client,
  projectId,
  port,
  livePort,
  threadId,
  activeSessionRef,
  activeSessionTitle,
  onConverse,
  onClose,
}: {
  view: UnifiedSupervisorView | null;
  client: UnifiedSupervisorClient | null;
  projectId: string | null;
  port: VoiceCallPort | null;
  livePort?: LiveVoicePort | null;
  threadId?: string | null;
  activeSessionRef?: string | null;
  activeSessionTitle?: string | null;
  onConverse?: (text: string) => Promise<string>;
  onClose: () => void;
}) {
  const resolvedLivePort = useMemo<LiveVoicePort | null>(() => {
    if (livePort === null) return null;
    if (livePort !== undefined) return livePort;
    const attached = getAttachedLiveVoicePort(port);
    if (attached) return attached;
    if (isDesktopTauriRuntime()) return desktopLiveVoicePort();
    return null;
  }, [livePort, port]);

  const hasAnyPort = Boolean(port || resolvedLivePort);
  const [phase, setPhase] = useState<Phase>(hasAnyPort ? "opening" : "unavailable");
  const [status, setStatus] = useState<VoiceCallStatus | null>(null);
  const [liveMode, setLiveMode] = useState(false);
  const [liveProvider, setLiveProvider] = useState<LiveVoiceProvider | null>(null);
  const [toolStatus, setToolStatus] = useState<string | null>(null);
  const [decisionNotices, setDecisionNotices] = useState<DecisionNotice[]>([]);
  const [lines, setLines] = useState<Line[]>([]);
  const [error, setError] = useState<PlainError | string | null>(
    hasAnyPort ? null : tr("Voice is not configured here. Type below instead.", "여기에는 음성이 설정되어 있지 않습니다. 아래에 입력하세요."),
  );
  const [draft, setDraft] = useState("");
  const [muted, setMuted] = useState(false);
  const [elapsedSeconds, setElapsedSeconds] = useState(0);
  const nextId = useRef(1);
  const alive = useRef(true);
  const busy = useRef(false);
  const liveChannelRef = useRef<LiveVoiceAudioChannel | null>(null);
  const liveSessionIdRef = useRef<string | null>(null);
  const reconnectTargetRef = useRef<"live" | "turn" | null>(null);
  const clientRef = useRef(client);
  clientRef.current = client;
  const activeSessionRefCurrent = useRef(activeSessionRef);
  activeSessionRefCurrent.current = activeSessionRef;
  const activeSessionTitleCurrent = useRef(activeSessionTitle);
  activeSessionTitleCurrent.current = activeSessionTitle;
  const { dialogRef } = useModalDialog({ onEscape: onClose });

  const say = useCallback((who: Line["who"], text: string) => {
    if (!text.trim()) return;
    setLines((current) => [...current, { id: nextId.current++, who, text }]);
  }, []);

  const applyCaptionDelta = useCallback((who: Line["who"], itemId: string, delta: string) => {
    if (!delta) return;
    setLines((current) => {
      const idx = current.findIndex((line) => line.itemId === itemId);
      if (idx >= 0) {
        const next = current.slice();
        const existing = next[idx]!;
        next[idx] = { ...existing, text: `${existing.text}${delta}` };
        return next;
      }
      return [...current, { id: nextId.current++, itemId, who, text: delta }];
    });
  }, []);

  const applyCaptionDone = useCallback((who: Line["who"], itemId: string, text: string) => {
    setLines((current) => {
      const idx = current.findIndex((line) => line.itemId === itemId);
      if (idx >= 0) {
        const next = current.slice();
        next[idx] = { ...next[idx]!, who, text };
        return next;
      }
      if (!text.trim()) return current;
      return [...current, { id: nextId.current++, itemId, who, text }];
    });
  }, []);

  const teardownLiveRefs = useCallback(() => {
    const channel = liveChannelRef.current;
    const sessionId = liveSessionIdRef.current;
    liveChannelRef.current = null;
    liveSessionIdRef.current = null;
    if (channel) {
      void channel.close("client_stop").catch(() => undefined);
    }
    if (sessionId && resolvedLivePort) {
      void resolvedLivePort.stopSession(sessionId).catch(() => undefined);
    }
  }, [resolvedLivePort]);

  const enterReconnecting = useCallback(
    (target: "live" | "turn") => {
      reconnectTargetRef.current = target;
      setToolStatus(null);
      setError(null);
      if (target === "live") {
        teardownLiveRefs();
      }
      setPhase("reconnecting");
    },
    [teardownLiveRefs],
  );

  const handleLiveEvent = useCallback(
    (event: LiveVoiceServerEvent) => {
      if (!alive.current) return;
      switch (event.type) {
        case "ready":
          reconnectTargetRef.current = null;
          setLiveProvider(event.provider);
          setPhase("listening");
          setError(null);
          break;
        case "state_changed":
          if (event.state === "listening") {
            setPhase("listening");
            setToolStatus(null);
          } else if (event.state === "thinking") {
            setPhase("thinking");
          } else if (event.state === "speaking") {
            setPhase("speaking");
            setToolStatus(null);
          } else {
            setPhase("idle");
            setToolStatus(null);
          }
          break;
        case "caption_delta":
          applyCaptionDelta(event.role === "user" ? "owner" : "supervisor", event.itemId, event.delta);
          break;
        case "caption_done":
          applyCaptionDone(event.role === "user" ? "owner" : "supervisor", event.itemId, event.text);
          break;
        case "barge_in_ack":
          liveChannelRef.current?.cutPlayback();
          setPhase("listening");
          setToolStatus(null);
          break;
        case "tool_status":
          setToolStatus(event.summary || event.name);
          break;
        case "decision_resolved":
          setToolStatus(null);
          setDecisionNotices((current) => [
            ...current.slice(-3),
            {
              id: nextId.current++,
              sessionRef: event.sessionRef,
              promptId: event.promptId,
              optionIndex: event.optionIndex,
            },
          ]);
          clientRef.current?.refresh();
          break;
        case "error":
          if (isLiveVoiceConnectionError({ code: event.code })) {
            enterReconnecting("live");
          } else {
            setError(
              liveVoicePlainError(
                { code: event.code, message: event.message },
                "The voice call ran into a problem.",
              ),
            );
          }
          break;
        case "closed":
          setToolStatus(null);
          if (isLiveVoiceNormalCloseReason(event.reason)) {
            setPhase("idle");
          } else if (isLiveVoiceReconnectableClose(event.reason)) {
            enterReconnecting("live");
          } else {
            setError(liveVoiceClosePlainError(event.reason));
            setPhase("error");
          }
          break;
      }
    },
    [applyCaptionDelta, applyCaptionDone, enterReconnecting],
  );

  const openTurnByTurn = useCallback(async () => {
    if (!port) {
      reconnectTargetRef.current = null;
      setPhase("unavailable");
      setError(tr("Voice is not configured here. Type below instead.", "여기에는 음성이 설정되어 있지 않습니다. 아래에 입력하세요."));
      return;
    }
    try {
      const next = await port.status();
      if (!alive.current) return;
      reconnectTargetRef.current = null;
      setStatus(next);
      setPhase(next.available ? "idle" : "unavailable");
      if (!next.available) {
        setError({
          text: "Voice isn't available on this computer. Type below instead.",
          detail: next.reason ?? null,
        });
      } else {
        setError(null);
      }
    } catch (cause: unknown) {
      if (!alive.current) return;
      if (isLiveVoiceConnectionError(cause)) {
        enterReconnecting("turn");
        return;
      }
      reconnectTargetRef.current = null;
      setPhase("unavailable");
      setError(
        liveVoicePlainError(
          cause,
          "Couldn't check whether voice is available.",
        ),
      );
    }
  }, [enterReconnecting, port]);

  const connectLive = useCallback(async () => {
    if (!resolvedLivePort) return;
    try {
      const sessionRef = activeSessionRefCurrent.current;
      const sessionTitle = activeSessionTitleCurrent.current;
      const session = await resolvedLivePort.startSession({
        includePendingDecisions: true,
        ...(threadId ? { threadId } : {}),
        ...(sessionRef ? { activeSessionRef: sessionRef } : {}),
        ...(sessionTitle ? { activeSessionTitle: sessionTitle } : {}),
      });
      if (!alive.current) {
        void resolvedLivePort.stopSession(session.sessionId).catch(() => undefined);
        return;
      }
      liveSessionIdRef.current = session.sessionId;
      reconnectTargetRef.current = null;
      setLiveMode(true);
      setLiveProvider(session.provider);
      setError(null);
      setPhase("listening");

      const channel = await resolvedLivePort.openAudioChannel(session, {
        onEvent: handleLiveEvent,
        onError: (message, code) => {
          if (!alive.current) return;
          if (isLiveVoiceConnectionError({ code })) {
            enterReconnecting("live");
            return;
          }
          setError(
            liveVoicePlainError(
              { code, message },
              "The voice call ran into a problem.",
            ),
          );
        },
        onClose: (reason) => {
          if (!alive.current) return;
          if (isLiveVoiceNormalCloseReason(reason)) return;
          if (isLiveVoiceReconnectableClose(reason)) {
            enterReconnecting("live");
            return;
          }
          setError(liveVoiceClosePlainError(reason));
          setPhase("error");
        },
      });
      // Torn down while the audio opened: a retry may already hold another call.
      if (!alive.current || liveSessionIdRef.current !== session.sessionId) {
        void channel.close("client_stop").catch(() => undefined);
        void resolvedLivePort.stopSession(session.sessionId).catch(() => undefined);
        return;
      }
      liveChannelRef.current = channel;
    } catch (cause: unknown) {
      if (!alive.current) return;
      if (isLiveVoiceConnectionError(cause)) {
        enterReconnecting("live");
        return;
      }
      reconnectTargetRef.current = null;
      setLiveMode(false);
      setError(liveVoicePlainError(cause, "Couldn't start the voice call."));
      setPhase("error");
    }
  }, [enterReconnecting, handleLiveEvent, resolvedLivePort, threadId]);

  useReconnectRetry(phase === "reconnecting", async () => {
    if (!alive.current) return;
    if (reconnectTargetRef.current === "live" && resolvedLivePort) {
      await connectLive();
      return;
    }
    if (reconnectTargetRef.current === "turn") {
      await openTurnByTurn();
    }
  });

  useEffect(() => {
    const startedAt = Date.now();
    const timer = window.setInterval(() => {
      setElapsedSeconds(Math.max(0, Math.floor((Date.now() - startedAt) / 1000)));
    }, 1000);
    return () => window.clearInterval(timer);
  }, []);

  useEffect(() => {
    alive.current = true;
    reconnectTargetRef.current = null;
    setLiveMode(false);
    setLiveProvider(null);
    setToolStatus(null);
    setDecisionNotices([]);

    if (!resolvedLivePort) {
      void openTurnByTurn();
      return () => {
        alive.current = false;
        port?.stopRecording();
        port?.stopPlayback();
      };
    }

    void (async () => {
      let capsAvailable = false;
      try {
        const caps = await resolvedLivePort.capabilities();
        capsAvailable = caps.available === true;
      } catch {
        capsAvailable = false;
      }
      if (!alive.current) return;

      if (!capsAvailable) {
        await openTurnByTurn();
        return;
      }

      await connectLive();
    })();

    return () => {
      alive.current = false;
      teardownLiveRefs();
      port?.stopRecording();
      port?.stopPlayback();
    };
  }, [connectLive, openTurnByTurn, port, resolvedLivePort, teardownLiveRefs]);

  const askSupervisor = useCallback(
    async (text: string): Promise<string> => {
      if (client) {
        const turn = await answerVoiceTurn({ transcript: text, client, view, projectId });
        if (turn.mutated) client.refresh();
        return turn.speech;
      }
      if (onConverse) return onConverse(text);
      return "";
    },
    [client, onConverse, projectId, view],
  );

  const listen = useCallback(async () => {
    if (busy.current || !port || !status?.available || muted) return;
    busy.current = true;
    setError(null);
    setPhase("listening");
    try {
      const wav = await port.record(status);
      if (!alive.current) return;
      setPhase("transcribing");
      const transcript = await port.transcribe(wav);
      if (!alive.current) return;
      if (!transcript.trim()) {
        setPhase("idle");
        return;
      }
      say("owner", transcript);
      setPhase("thinking");
      const replyText = await askSupervisor(transcript);
      if (!alive.current) return;
      say("supervisor", replyText);
      if (!replyText.trim() || !status.speakAvailable) {
        setPhase("idle");
        return;
      }
      setPhase("speaking");
      const spoken = await port.speak(replyText);
      if (!alive.current) return;
      await port.play(spoken);
      if (!alive.current) return;
      setPhase("idle");
    } catch (cause) {
      if (!alive.current) return;
      const code =
        cause && typeof cause === "object" && typeof (cause as { code?: unknown }).code === "string"
          ? (cause as { code: string }).code
          : null;
      if (code === "NOTHING_RECORDED" || (cause instanceof Error && cause.message === "nothing-recorded")) {
        setPhase("idle");
        return;
      }
      setError(liveVoicePlainError(cause, "Couldn't complete the voice turn."));
      setPhase("error");
    } finally {
      busy.current = false;
    }
  }, [askSupervisor, muted, port, say, status]);

  const tapOrb = () => {
    if (liveMode) {
      if (phase === "speaking" || phase === "thinking" || phase === "listening") {
        void liveChannelRef.current?.bargeIn();
        setPhase("listening");
      }
      return;
    }
    if (!port) return;
    if (phase === "listening") {
      port.stopRecording();
      return;
    }
    if (phase === "speaking") {
      port.stopPlayback();
      setPhase("idle");
      return;
    }
    if (phase === "idle" || phase === "error") void listen();
  };

  const toggleMute = () => {
    setMuted((current) => {
      const next = !current;
      if (liveMode) {
        void liveChannelRef.current?.setMuted(next);
        if (next && phase === "speaking") setPhase("listening");
        return next;
      }
      if (next && port) {
        port.stopRecording();
        port.stopPlayback();
        if (phase === "listening" || phase === "speaking") setPhase("idle");
      }
      return next;
    });
  };

  const sendTyped = async () => {
    const text = draft.trim();
    if (!text || busy.current) return;
    setDraft("");

    if (liveMode && liveChannelRef.current) {
      say("owner", text);
      try {
        const delivered = await liveChannelRef.current.sendTypedText(text);
        if (delivered) return;
      } catch (cause) {
        if (!alive.current) return;
        if (isLiveVoiceConnectionError(cause)) {
          enterReconnecting("live");
          return;
        }
        setError(liveVoicePlainError(cause, "Couldn't send your message."));
        return;
      }
      // Fall through to turn-by-turn supervisor text if the active channel does not support typed_text.
      busy.current = true;
      setPhase("thinking");
      try {
        const replyText = await askSupervisor(text);
        if (!alive.current) return;
        say("supervisor", replyText);
        setPhase("listening");
      } catch (cause) {
        if (!alive.current) return;
        setError(liveVoicePlainError(cause, "Couldn't get a reply."));
      } finally {
        busy.current = false;
      }
      return;
    }

    say("owner", text);
    busy.current = true;
    setPhase("thinking");
    try {
      const replyText = await askSupervisor(text);
      if (!alive.current) return;
      say("supervisor", replyText);
      setPhase(port && status?.available ? "idle" : "unavailable");
    } catch (cause) {
      if (!alive.current) return;
      setError(liveVoicePlainError(cause, "Couldn't get a reply."));
      setPhase("error");
    } finally {
      busy.current = false;
    }
  };

  const orbBusy = liveMode
    ? phase === "opening" || phase === "reconnecting"
    : phase === "opening" || phase === "reconnecting" || phase === "transcribing" || phase === "thinking";
  const orbLabel =
    phase === "reconnecting"
      ? reconnectingText()
      : liveMode
        ? phase === "speaking"
          ? "Interrupt"
          : tr("Listening", "듣는 중")
        : phase === "speaking"
          ? tr("Stop speaking", "말하기 중지")
          : phase === "listening"
            ? tr("Stop listening", "듣기 중지")
            : tr("Start talking", "말하기 시작");
  const hintText =
    phase === "reconnecting"
      ? reconnectingText()
      : liveMode
        ? phase === "speaking"
          ? tr("Tap to interrupt.", "탭하면 끼어들 수 있습니다.")
          : tr("Live voice is on. Speak naturally.", "실시간 음성이 켜졌습니다. 자연스럽게 말하세요.")
        : phase === "listening"
          ? tr("Speak. It stops when you pause.", "말하세요. 말이 멈추면 녹음이 끝납니다.")
          : phase === "speaking"
            ? tr("Tap to interrupt.", "탭하면 끼어들 수 있습니다.")
            : phase === "unavailable"
              ? tr("Speech is not configured here. Type below instead.", "여기에는 음성이 설정되어 있지 않습니다. 아래에 입력하세요.")
              : 'Tap and speak a task, or say "status".';

  const hasStatusTray =
    lines.length > 0 || error !== null || toolStatus !== null || decisionNotices.length > 0 || phase === "reconnecting";

  return (
    <div className="fixed inset-0 z-50 flex items-stretch justify-center bg-[#0000009e] md:items-center md:p-4">
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-label={tr("Supervisor call", "수퍼바이저 통화")}
        data-testid="voice-call"
        data-phase={phase}
        data-mode={liveMode ? "live" : "turn"}
        className="flex h-full w-full flex-col overflow-hidden bg-[#0b0d10] pt-[env(safe-area-inset-top)] text-[#f5f5f5] md:h-auto md:max-h-[720px] md:max-w-[540px] md:rounded-[18px] md:border md:border-[#262a32] md:pt-0 md:shadow-elevation-4"
      >
        <header className="flex shrink-0 items-center gap-2.5 border-b border-[#1b1e24] px-4 py-3">
          <Phone className="size-4 text-status-working" aria-hidden />
          <span className="text-sm font-semibold text-[#fafafa]">{tr("Supervisor call", "수퍼바이저 통화")}</span>
          {liveMode && liveProvider ? (
            <span
              data-testid="voice-call-provider"
              className="inline-flex items-center gap-1 rounded-full border border-[#2a3140] bg-[#161b24] px-2 py-0.5 text-[11px] font-medium text-[#d8e1f0]"
            >
              <Radio className="size-3 text-status-working" aria-hidden />
              {liveVoiceProviderLabel(liveProvider)}
            </span>
          ) : null}
          <span
            data-testid="voice-call-timer"
            className="ml-auto inline-flex items-center gap-1.5 font-mono text-xs tabular-nums text-status-working"
          >
            <span aria-hidden className="size-1.5 bg-current" />
            {formatElapsed(elapsedSeconds)}
          </span>
        </header>

        <div className="relative flex min-h-[230px] flex-1 items-center justify-center bg-[#070809] md:h-[230px] md:flex-none">
          <button
            type="button"
            onClick={tapOrb}
            disabled={orbBusy || phase === "unavailable" || muted}
            aria-label={orbLabel}
            data-testid="voice-call-orb"
            className={cn(
              "relative flex h-full w-full items-center justify-center overflow-hidden bg-[#070809]",
              "focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-ring disabled:cursor-default",
            )}
          >
            <PixelCallCanvas className="h-full w-full" />
          </button>
          <p className="sr-only" data-testid="voice-call-hint">
            {hintText}
          </p>
        </div>

        {hasStatusTray ? (
          <div className="flex max-h-48 shrink-0 flex-col gap-1.5 overflow-y-auto border-t border-[#171a20] bg-[#0b0d10] px-5 py-3 scrollbar-sleek">
            {phase === "reconnecting" ? <SupervisorReconnecting className="text-[#d8e1f0]" /> : null}
            {toolStatus ? (
              <p
                role="status"
                data-testid="voice-call-tool-status"
                className="inline-flex items-center gap-1.5 text-left text-xs font-medium text-status-working"
              >
                <Loader2 className="size-3.5 animate-spin" aria-hidden />
                <span>{toolStatus}</span>
              </p>
            ) : null}
            {decisionNotices.map((notice) => (
              <p
                key={notice.id}
                role="status"
                data-testid="voice-call-decision-notice"
                className="inline-flex items-center gap-1.5 text-left text-xs font-medium text-status-success"
              >
                <CheckCircle2 className="size-3.5 shrink-0" aria-hidden />
                <span>
                  {`Resolved approval for ${notice.sessionRef} (option #${notice.optionIndex + 1})`}
                </span>
              </p>
            ))}
            {error ? (
              <ErrorNote
                error={error}
                data-testid="voice-call-error"
                className="text-left text-xs leading-snug text-destructive"
              />
            ) : null}
            {lines.length > 0 ? (
              <ol data-testid="voice-call-transcript" className="flex flex-col gap-1.5 text-left">
                {lines.map((line) => (
                  <li
                    key={line.id}
                    data-who={line.who}
                    className={cn(
                      "leading-snug",
                      line.who === "owner" ? "text-[13px] text-[#858585]" : "text-sm font-medium text-[#f5f5f5]",
                    )}
                  >
                    {line.who === "owner" ? `“${line.text}”` : line.text}
                  </li>
                ))}
              </ol>
            ) : null}
          </div>
        ) : null}

        <footer className="flex shrink-0 items-center gap-2 border-t border-[#1b1e24] bg-[#101216] px-3 py-2.5 pb-[max(0.75rem,env(safe-area-inset-bottom))] md:px-3.5 md:py-2.5">
          <input
            value={draft}
            onChange={(event) => setDraft(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && !event.nativeEvent.isComposing) {
                event.preventDefault();
                void sendTyped();
              }
            }}
            aria-label={tr("Type instead of speaking", "말하는 대신 입력하기")}
            placeholder={tr("Type instead of speaking…", "말하는 대신 입력하기…")}
            data-testid="voice-call-input"
            className="h-11 min-w-0 flex-1 rounded-[10px] border border-[#2a2f38] bg-[#181b21] px-3 text-[15px] text-[#f5f5f5] placeholder:text-[#8b8f97] focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-[34px] md:rounded-lg md:text-[12.5px]"
          />
          <button
            type="button"
            onClick={() => void sendTyped()}
            disabled={!draft.trim() || orbBusy}
            data-testid="voice-call-send"
            className="inline-flex h-11 shrink-0 items-center justify-center rounded-[10px] bg-primary px-3 text-sm font-semibold text-primary-foreground disabled:opacity-50 md:h-[34px] md:rounded-lg md:px-3 md:text-[12.5px]"
          >
            {tr("Send", "보내기")}
          </button>
          <button
            type="button"
            onClick={toggleMute}
            aria-label={muted ? tr("Unmute", "음소거 해제") : tr("Mute", "음소거")}
            aria-pressed={muted}
            data-testid="voice-call-mute"
            className="inline-flex h-11 w-11 shrink-0 items-center justify-center gap-1.5 rounded-[10px] bg-[#232730] text-[#fafafa] transition-colors hover:bg-[#2d323e] focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-[34px] md:w-auto md:rounded-lg md:px-3 md:text-[12.5px] md:font-semibold"
          >
            {muted ? <Mic className="size-4 md:size-3.5" aria-hidden /> : <MicOff className="size-4 md:size-3.5" aria-hidden />}
            <span className="hidden md:inline">{muted ? tr("Unmute", "음소거 해제") : tr("Mute", "음소거")}</span>
          </button>
          <button
            type="button"
            onClick={onClose}
            aria-label={tr("End the call", "통화 종료")}
            data-testid="voice-call-end"
            className="inline-flex h-11 shrink-0 items-center justify-center gap-1.5 rounded-[10px] bg-[#e5484d] px-3.5 text-[15px] font-semibold text-white transition-colors hover:bg-[#d63e43] focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-[34px] md:rounded-lg md:px-3 md:text-[12.5px]"
          >
            <PhoneOff className="size-4 md:size-3.5" aria-hidden />
            <span>{tr("End", "종료")}</span>
          </button>
        </footer>
      </div>
    </div>
  );
}
