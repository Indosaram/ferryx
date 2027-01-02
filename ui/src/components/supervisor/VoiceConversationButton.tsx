import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AudioLines, Loader2, Square } from "lucide-react";
import { cn } from "../../lib/cn";
import {
  getAttachedLiveVoicePort,
  isLiveVoiceConnectionError,
  isLiveVoiceNormalCloseReason,
  isLiveVoiceReconnectableClose,
  liveVoiceClosePlainError,
  liveVoicePlainError,
  liveVoiceProviderLabel,
  type LiveVoiceAudioChannel,
  type LiveVoiceCapabilities,
  type LiveVoicePort,
  type LiveVoiceProvider,
  type LiveVoiceServerEvent,
} from "../../lib/liveVoiceClient";
import { useReconnectRetry } from "../../lib/supervisorConnection";
import type { PlainError } from "../../lib/userFacingError";
import type { VoiceCallPort, VoiceCallStatus } from "../../lib/voiceCall";
import { runConversationTurn, type ConversationTurn, type ConversationHost } from "../../lib/voiceConversation";
import { SupervisorReconnecting } from "../supervisorPanel/SupervisorReconnecting";
import { ErrorNote } from "../ui/ErrorNote";

import { tr } from "../../mail/app/i18n/language";
/** The seam the composer needs to draw a talk button; the surface supplies the port and its send. */
export type VoiceConversationProps = VoiceConversationButtonProps;

export interface VoiceConversationButtonProps {
  readonly port: VoiceCallPort;
  readonly host: ConversationHost;
  readonly status: VoiceCallStatus | null;
  readonly speakReplies?: boolean;
  readonly disabled?: boolean;
  readonly className?: string;
  readonly onTurn?: (turn: ConversationTurn) => void;
  /** Enables hands-free continuous conversation (loops turns or opens Live Voice V2 until stopped). */
  readonly continuous?: boolean;
  /** Optional Live Voice V2 port for full-duplex hands-free voice directly from this composer. */
  readonly livePort?: LiveVoicePort | null;
  /** Optional thread id attached to Live Voice V2 sessions opened from this composer. */
  readonly threadId?: string | null;
  /** Optional currently focused terminal/chat session ref forwarded to Live Voice V2. */
  readonly activeSessionRef?: string | null;
  /** Optional currently focused terminal/chat session title forwarded to Live Voice V2. */
  readonly activeSessionTitle?: string | null;
  /** Optional observer for raw Live Voice V2 server events. */
  readonly onLiveEvent?: (event: LiveVoiceServerEvent) => void;
  /** Told when a turn or call starts and ends: unmounting the button before that ends it. */
  readonly onActiveChange?: (active: boolean) => void;
}

type Phase = "idle" | "recording" | "working" | "playing" | "live" | "reconnecting";

export function VoiceConversationButton({
  port,
  host,
  status,
  speakReplies = true,
  disabled = false,
  className,
  onTurn,
  continuous,
  livePort,
  threadId,
  activeSessionRef,
  activeSessionTitle,
  onLiveEvent,
  onActiveChange,
}: VoiceConversationButtonProps) {
  const resolvedLivePort = useMemo<LiveVoicePort | null>(() => {
    if (livePort === null) return null;
    if (livePort !== undefined) return livePort;
    return getAttachedLiveVoicePort(port);
  }, [livePort, port]);

  const [phase, setPhase] = useState<Phase>("idle");
  const [error, setError] = useState<PlainError | string | null>(null);
  const [liveCaps, setLiveCaps] = useState<LiveVoiceCapabilities | null>(null);
  const [liveProvider, setLiveProvider] = useState<LiveVoiceProvider | null>(null);
  const [liveCaption, setLiveCaption] = useState<string | null>(null);

  const busy = useRef(false);
  const mounted = useRef(true);
  const loopActive = useRef(false);
  const liveChannelRef = useRef<LiveVoiceAudioChannel | null>(null);
  const liveSessionIdRef = useRef<string | null>(null);
  const lastUserCaptionRef = useRef<string>("");

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      loopActive.current = false;
      const channel = liveChannelRef.current;
      const sessionId = liveSessionIdRef.current;
      liveChannelRef.current = null;
      liveSessionIdRef.current = null;
      if (channel) void channel.close("client_stop").catch(() => undefined);
      if (sessionId && resolvedLivePort) void resolvedLivePort.stopSession(sessionId).catch(() => undefined);
      port.stopRecording();
      port.stopPlayback();
    };
  }, [port, resolvedLivePort]);

  useEffect(() => {
    if (!resolvedLivePort) {
      setLiveCaps(null);
      return;
    }
    let active = true;
    void resolvedLivePort
      .capabilities()
      .then((caps) => {
        if (!active) return;
        setLiveCaps(caps);
      })
      .catch(() => {
        if (active) setLiveCaps(null);
      });
    return () => {
      active = false;
    };
  }, [resolvedLivePort]);

  const liveAvailable = liveCaps?.available === true && resolvedLivePort !== null;
  const handsFree = continuous ?? liveAvailable;
  const useLiveNow = liveAvailable && handsFree;
  const unavailable = useLiveNow
    ? null
    : !status
      ? "Checking whether this device can record…"
      : !status.available
        ? "Voice isn't configured on that computer."
        : null;
  const blocked = disabled || unavailable !== null;

  const stopLive = useCallback(async () => {
    const channel = liveChannelRef.current;
    const sessionId = liveSessionIdRef.current;
    liveChannelRef.current = null;
    liveSessionIdRef.current = null;
    if (channel) await channel.close("client_stop").catch(() => undefined);
    if (sessionId && resolvedLivePort) await resolvedLivePort.stopSession(sessionId).catch(() => undefined);
    busy.current = false;
    if (mounted.current) {
      setPhase("idle");
      setLiveProvider(null);
      setLiveCaption(null);
    }
  }, [resolvedLivePort]);

  const enterReconnecting = useCallback(() => {
    const channel = liveChannelRef.current;
    const sessionId = liveSessionIdRef.current;
    liveChannelRef.current = null;
    liveSessionIdRef.current = null;
    busy.current = false;
    if (channel) void channel.close("client_stop").catch(() => undefined);
    if (sessionId && resolvedLivePort) void resolvedLivePort.stopSession(sessionId).catch(() => undefined);
    if (mounted.current) {
      setError(null);
      setLiveCaption(null);
      setPhase("reconnecting");
    }
  }, [resolvedLivePort]);

  const startLive = useCallback(async () => {
    if (!resolvedLivePort || busy.current || blocked) return;
    busy.current = true;
    setError(null);
    setLiveCaption(null);
    lastUserCaptionRef.current = "";
    setPhase((current) => (current === "reconnecting" ? current : "working"));
    try {
      const session = await resolvedLivePort.startSession({
        includePendingDecisions: true,
        ...(threadId ? { threadId } : {}),
        ...(activeSessionRef ? { activeSessionRef } : {}),
        ...(activeSessionTitle ? { activeSessionTitle } : {}),
      });
      if (!mounted.current) {
        void resolvedLivePort.stopSession(session.sessionId).catch(() => undefined);
        return;
      }
      liveSessionIdRef.current = session.sessionId;
      setLiveProvider(session.provider);
      const channel = await resolvedLivePort.openAudioChannel(session, {
        onEvent: (event) => {
          if (!mounted.current) return;
          onLiveEvent?.(event);
          if (event.type === "ready") {
            setLiveProvider(event.provider);
            setError(null);
            setPhase("live");
          } else if (event.type === "caption_delta") {
            setLiveCaption((current) => `${current ?? ""}${event.delta}`.slice(-140));
          } else if (event.type === "caption_done") {
            setLiveCaption(event.text.slice(-140));
            if (event.role === "user") {
              lastUserCaptionRef.current = event.text;
            } else if (event.role === "assistant") {
              onTurn?.({ transcript: lastUserCaptionRef.current, reply: event.text, audio: null });
            }
          } else if (event.type === "error") {
            if (isLiveVoiceConnectionError({ code: event.code })) {
              enterReconnecting();
            } else {
              setError(
                liveVoicePlainError(
                  { code: event.code, message: event.message },
                  "Live voice ran into a problem.",
                ),
              );
            }
          } else if (event.type === "closed") {
            if (isLiveVoiceNormalCloseReason(event.reason)) {
              void stopLive();
            } else if (isLiveVoiceReconnectableClose(event.reason)) {
              enterReconnecting();
            } else {
              void stopLive().then(() => {
                if (mounted.current) setError(liveVoiceClosePlainError(event.reason));
              });
            }
          }
        },
        onError: (message, code) => {
          if (!mounted.current) return;
          if (isLiveVoiceConnectionError({ code })) {
            enterReconnecting();
            return;
          }
          setError(
            liveVoicePlainError(
              { code, message },
              "Live voice ran into a problem.",
            ),
          );
        },
        onClose: (reason) => {
          if (!mounted.current) return;
          if (isLiveVoiceNormalCloseReason(reason)) {
            liveChannelRef.current = null;
            liveSessionIdRef.current = null;
            busy.current = false;
            setPhase("idle");
            return;
          }
          if (isLiveVoiceReconnectableClose(reason)) {
            enterReconnecting();
            return;
          }
          liveChannelRef.current = null;
          liveSessionIdRef.current = null;
          busy.current = false;
          setError(liveVoiceClosePlainError(reason));
          setPhase("idle");
        },
      });
      if (!mounted.current || liveSessionIdRef.current !== session.sessionId) {
        void channel.close("client_stop").catch(() => undefined);
        void resolvedLivePort.stopSession(session.sessionId).catch(() => undefined);
        return;
      }
      liveChannelRef.current = channel;
      setPhase("live");
    } catch (caught) {
      busy.current = false;
      if (!mounted.current) return;
      if (isLiveVoiceConnectionError(caught)) {
        setError(null);
        setPhase("reconnecting");
        return;
      }
      setError(liveVoicePlainError(caught, "Couldn't start live voice."));
      setPhase("idle");
    }
  }, [activeSessionRef, activeSessionTitle, blocked, enterReconnecting, onLiveEvent, onTurn, resolvedLivePort, stopLive, threadId]);

  useReconnectRetry(phase === "reconnecting", startLive);

  const start = useCallback(async () => {
    if (useLiveNow) {
      await startLive();
      return;
    }
    if (!status || busy.current || blocked) return;
    busy.current = true;
    loopActive.current = handsFree;
    setError(null);
    try {
      do {
        if (!mounted.current) break;
        setPhase("recording");
        const result = await runConversationTurn({ port, status, host, speak: speakReplies });
        if (!mounted.current) break;
        if (result.error) {
          if (loopActive.current || !handsFree) {
            setError(result.error);
          }
          break;
        }
        if (result.turn) onTurn?.(result.turn);
      } while (loopActive.current && mounted.current);
    } catch (caught) {
      const code =
        caught && typeof caught === "object" && typeof (caught as { code?: unknown }).code === "string"
          ? (caught as { code: string }).code
          : null;
      const isNothingRecorded =
        code === "NOTHING_RECORDED" || (caught instanceof Error && caught.message === "nothing-recorded");
      if (mounted.current && !(isNothingRecorded && !loopActive.current)) {
        setError(liveVoicePlainError(caught, "Couldn't complete the voice turn."));
      }
    } finally {
      loopActive.current = false;
      busy.current = false;
      if (mounted.current) setPhase("idle");
    }
  }, [blocked, handsFree, host, onTurn, port, speakReplies, startLive, status, useLiveNow]);

  const stop = useCallback(() => {
    loopActive.current = false;
    if (phase === "live" || phase === "reconnecting" || liveChannelRef.current || liveSessionIdRef.current) {
      void stopLive();
      return;
    }
    port.stopRecording();
    port.stopPlayback();
    setPhase("idle");
  }, [phase, port, stopLive]);

  const active = phase === "recording" || phase === "playing" || phase === "live" || phase === "reconnecting";
  const inUse = phase !== "idle";
  useEffect(() => onActiveChange?.(inUse), [inUse, onActiveChange]);
  const label =
    phase === "reconnecting"
      ? "Stop reconnecting"
      : phase === "live"
        ? tr("Stop live voice", "실시간 음성 중지")
        : phase === "recording"
          ? tr("Stop recording", "녹음 중지")
          : phase === "playing"
            ? tr("Stop playback", "재생 중지")
            : useLiveNow
              ? tr("Start live voice conversation", "실시간 음성 대화 시작")
              : handsFree
                ? tr("Start hands-free voice conversation", "핸즈프리 음성 대화 시작")
                : tr("Talk to this conversation", "이 대화에 음성으로 입력");
  const title =
    unavailable ??
    (phase === "reconnecting"
      ? "Stop reconnecting"
      : phase === "live"
        ? tr("Stop live voice conversation", "실시간 음성 대화 중지")
        : phase === "recording"
          ? tr("Stop and send what you said", "중지하고 말한 내용 보내기")
          : label);

  return (
    <div className={cn("flex min-w-0 flex-col items-end gap-1", className)}>
      <div className="flex items-center gap-1.5">
        <button
          type="button"
          data-testid="voice-conversation-button"
          aria-label={label}
          aria-pressed={phase === "recording" || phase === "live" || phase === "reconnecting"}
          title={title}
          disabled={blocked || phase === "working"}
          onClick={() => (active ? stop() : void start())}
          className={cn(
            "flex size-11 shrink-0 items-center justify-center rounded-full transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
            // A slot marked `group/voice data-voice="primary"` (the supervisor composer) draws it as its round primary Live button.
            "group-data-[voice=primary]/voice:size-[var(--voice-size,2rem)]",
            phase === "recording" || phase === "live" || phase === "reconnecting"
              ? "bg-chat-danger text-chat-screen"
              : "text-chat-foreground hover:bg-chat-surface-hover group-data-[voice=primary]/voice:bg-chat-foreground group-data-[voice=primary]/voice:text-chat-screen group-data-[voice=primary]/voice:hover:bg-chat-foreground/90",
          )}
        >
          {phase === "working" ? (
            <Loader2 aria-hidden="true" className="size-5 animate-spin group-data-[voice=primary]/voice:size-4" />
          ) : phase === "recording" || phase === "live" || phase === "reconnecting" ? (
            <Square aria-hidden="true" className="size-3.5 fill-current group-data-[voice=primary]/voice:size-3" />
          ) : (
            // Talk, not dictate: the waveform keeps it apart from a composer's dictation mic.
            <AudioLines aria-hidden="true" className="size-5 group-data-[voice=primary]/voice:size-4" />
          )}
        </button>
      </div>
      {phase === "reconnecting" ? (
        <SupervisorReconnecting className="max-w-56 justify-end text-right text-[11px]" />
      ) : phase === "live" ? (
        <span
          data-testid="voice-conversation-live-status"
          role="status"
          className="max-w-56 truncate text-right text-[11px] text-status-working"
        >
          {liveCaption
            ? liveCaption
            : liveProvider
              ? `${liveVoiceProviderLabel(liveProvider)} listening…`
              : tr("Live listening…", "실시간으로 듣는 중…")}
        </span>
      ) : null}
      {error !== null && (
        <ErrorNote
          error={error}
          data-testid="voice-conversation-error"
          className="max-w-56 text-right text-xs text-chat-danger"
        />
      )}
    </div>
  );
}
