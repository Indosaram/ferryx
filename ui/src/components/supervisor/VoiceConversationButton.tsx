import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AudioLines, Loader2, Radio, Square } from "lucide-react";
import { cn } from "../../lib/cn";
import {
  getAttachedLiveVoicePort,
  liveVoiceProviderLabel,
  type LiveVoiceAudioChannel,
  type LiveVoiceCapabilities,
  type LiveVoicePort,
  type LiveVoiceProvider,
  type LiveVoiceServerEvent,
} from "../../lib/liveVoiceClient";
import type { VoiceCallPort, VoiceCallStatus } from "../../lib/voiceCall";
import { conversationAvailability, runConversationTurn, type ConversationTurn, type ConversationHost } from "../../lib/voiceConversation";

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
  /** Optional observer for raw Live Voice V2 server events. */
  readonly onLiveEvent?: (event: LiveVoiceServerEvent) => void;
}

type Phase = "idle" | "recording" | "working" | "playing" | "live";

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
  onLiveEvent,
}: VoiceConversationButtonProps) {
  const resolvedLivePort = useMemo<LiveVoicePort | null>(() => {
    if (livePort === null) return null;
    if (livePort !== undefined) return livePort;
    return getAttachedLiveVoicePort(port);
  }, [livePort, port]);

  const [phase, setPhase] = useState<Phase>("idle");
  const [error, setError] = useState<string | null>(null);
  const [liveCaps, setLiveCaps] = useState<LiveVoiceCapabilities | null>(null);
  const [handsFree, setHandsFree] = useState<boolean>(Boolean(continuous));
  const [liveProvider, setLiveProvider] = useState<LiveVoiceProvider | null>(null);
  const [liveCaption, setLiveCaption] = useState<string | null>(null);

  const busy = useRef(false);
  const mounted = useRef(true);
  const loopActive = useRef(false);
  const liveChannelRef = useRef<LiveVoiceAudioChannel | null>(null);
  const liveSessionIdRef = useRef<string | null>(null);
  const lastUserCaptionRef = useRef<string>("");

  useEffect(() => {
    if (continuous !== undefined) setHandsFree(continuous);
  }, [continuous]);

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
        if (caps.available && continuous === undefined) {
          setHandsFree(true);
        }
      })
      .catch(() => {
        if (active) setLiveCaps(null);
      });
    return () => {
      active = false;
    };
  }, [continuous, resolvedLivePort]);

  const liveAvailable = liveCaps?.available === true && resolvedLivePort !== null;
  const useLiveNow = liveAvailable && handsFree;
  const unavailable = useLiveNow ? null : conversationAvailability(status);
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

  const startLive = useCallback(async () => {
    if (!resolvedLivePort || busy.current || blocked) return;
    busy.current = true;
    setError(null);
    setLiveCaption(null);
    lastUserCaptionRef.current = "";
    setPhase("working");
    try {
      const session = await resolvedLivePort.startSession({
        includePendingDecisions: true,
        ...(threadId ? { threadId } : {}),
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
            setError(event.message || event.code);
          } else if (event.type === "closed") {
            void stopLive();
          }
        },
        onError: (message) => {
          if (mounted.current) setError(message);
        },
        onClose: () => {
          if (mounted.current) {
            liveChannelRef.current = null;
            liveSessionIdRef.current = null;
            busy.current = false;
            setPhase("idle");
          }
        },
      });
      if (!mounted.current) {
        void channel.close("client_stop").catch(() => undefined);
        void resolvedLivePort.stopSession(session.sessionId).catch(() => undefined);
        return;
      }
      liveChannelRef.current = channel;
      setPhase("live");
    } catch (caught) {
      busy.current = false;
      if (mounted.current) {
        setError(caught instanceof Error ? caught.message : tr("Live voice could not start.", "실시간 음성을 시작할 수 없습니다."));
        setPhase("idle");
      }
    }
  }, [blocked, onLiveEvent, onTurn, resolvedLivePort, stopLive, threadId]);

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
      const message = caught instanceof Error ? caught.message : tr("The voice turn failed.", "음성으로 답하지 못했습니다.");
      if (mounted.current && !(message === "nothing-recorded" && !loopActive.current)) {
        setError(message);
      }
    } finally {
      loopActive.current = false;
      busy.current = false;
      if (mounted.current) setPhase("idle");
    }
  }, [blocked, handsFree, host, onTurn, port, speakReplies, startLive, status, useLiveNow]);

  const stop = useCallback(() => {
    loopActive.current = false;
    if (phase === "live" || liveChannelRef.current || liveSessionIdRef.current) {
      void stopLive();
      return;
    }
    port.stopRecording();
    port.stopPlayback();
    setPhase("idle");
  }, [phase, port, stopLive]);

  const active = phase === "recording" || phase === "playing" || phase === "live";
  const label =
    phase === "live"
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
    (phase === "live"
      ? tr("Stop live voice conversation", "실시간 음성 대화 중지")
      : phase === "recording"
        ? tr("Stop and send what you said", "중지하고 말한 내용 보내기")
        : label);

  const showModeToggle = liveAvailable || continuous !== undefined;

  return (
    <div className={cn("flex min-w-0 flex-col items-end gap-1", className)}>
      <div className="flex items-center gap-1.5">
        {showModeToggle ? (
          <button
            type="button"
            data-testid="voice-conversation-live-toggle"
            aria-label={liveAvailable ? tr("Toggle live voice mode", "실시간 음성 켜기/끄기") : tr("Toggle continuous hands-free voice", "연속 핸즈프리 음성 켜기/끄기")}
            aria-pressed={handsFree}
            disabled={disabled || active || phase === "working"}
            onClick={() => setHandsFree((current) => !current)}
            className={cn(
              "inline-flex h-7 shrink-0 items-center gap-1 rounded-full border px-2 text-[11px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
              handsFree
                ? "border-status-working/40 bg-status-working/15 text-status-working"
                : "border-chat-border bg-transparent text-chat-foreground-secondary hover:bg-chat-surface-hover",
            )}
          >
            <Radio aria-hidden="true" className="size-3" />
            <span>{liveAvailable ? tr("Live", "실시간") : tr("Hands-free", "핸즈프리")}</span>
          </button>
        ) : null}
        <button
          type="button"
          data-testid="voice-conversation-button"
          aria-label={label}
          aria-pressed={phase === "recording" || phase === "live"}
          title={title}
          disabled={blocked || phase === "working"}
          onClick={() => (active ? stop() : void start())}
          className={cn(
            "flex size-11 shrink-0 items-center justify-center rounded-full transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
            // A slot marked `group/voice data-voice="primary"` (the supervisor composer) draws it as its round primary Live button.
            "group-data-[voice=primary]/voice:size-[var(--voice-size,2rem)]",
            phase === "recording" || phase === "live"
              ? "bg-chat-danger text-chat-screen"
              : "text-chat-foreground hover:bg-chat-surface-hover group-data-[voice=primary]/voice:bg-chat-primary group-data-[voice=primary]/voice:text-chat-primary-foreground group-data-[voice=primary]/voice:hover:bg-chat-primary/90",
          )}
        >
          {phase === "working" ? (
            <Loader2 aria-hidden="true" className="size-5 animate-spin group-data-[voice=primary]/voice:size-4" />
          ) : phase === "recording" || phase === "live" ? (
            <Square aria-hidden="true" className="size-3.5 fill-current group-data-[voice=primary]/voice:size-3" />
          ) : (
            // Talk, not dictate: the waveform keeps it apart from a composer's dictation mic.
            <AudioLines aria-hidden="true" className="size-5 group-data-[voice=primary]/voice:size-4" />
          )}
        </button>
      </div>
      {phase === "live" ? (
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
        <span data-testid="voice-conversation-error" role="alert" className="max-w-56 text-right text-xs text-chat-danger">
          {error}
        </span>
      )}
    </div>
  );
}
