import { Mic, MicOff, Phone, PhoneOff } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";

import { cn } from "../../lib/cn";
import type { UnifiedSupervisorClient, UnifiedSupervisorView } from "../../lib/unifiedSupervisor";
import { answerVoiceTurn, type VoiceCallPort, type VoiceCallStatus } from "../../lib/voiceCall";
import { useModalDialog } from "../useModalDialog";
import { PixelCallCanvas } from "./PixelCallCanvas";

type Phase = "opening" | "unavailable" | "idle" | "listening" | "transcribing" | "thinking" | "speaking" | "error";

type Line = { id: number; who: "owner" | "supervisor"; text: string };

function formatElapsed(seconds: number): string {
  const mins = Math.floor(seconds / 60);
  const secs = seconds % 60;
  return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
}

export function VoiceCallSurface({
  view,
  client,
  projectId,
  port,
  onConverse,
  onClose,
}: {
  view: UnifiedSupervisorView | null;
  client: UnifiedSupervisorClient | null;
  projectId: string | null;
  port: VoiceCallPort | null;
  onConverse?: (text: string) => Promise<string>;
  onClose: () => void;
}) {
  const [phase, setPhase] = useState<Phase>(port ? "opening" : "unavailable");
  const [status, setStatus] = useState<VoiceCallStatus | null>(null);
  const [lines, setLines] = useState<Line[]>([]);
  const [error, setError] = useState<string | null>(port ? null : "Voice is not configured here. Type below instead.");
  const [draft, setDraft] = useState("");
  const [muted, setMuted] = useState(false);
  const [elapsedSeconds, setElapsedSeconds] = useState(0);
  const nextId = useRef(1);
  const alive = useRef(true);
  const busy = useRef(false);
  const { dialogRef } = useModalDialog({ onEscape: onClose });

  const say = useCallback((who: Line["who"], text: string) => {
    if (!text.trim()) return;
    setLines((current) => [...current, { id: nextId.current++, who, text }]);
  }, []);

  useEffect(() => {
    const startedAt = Date.now();
    const timer = window.setInterval(() => {
      setElapsedSeconds(Math.max(0, Math.floor((Date.now() - startedAt) / 1000)));
    }, 1000);
    return () => window.clearInterval(timer);
  }, []);

  useEffect(() => {
    alive.current = true;
    if (!port) {
      setPhase("unavailable");
      return () => {
        alive.current = false;
      };
    }
    void port
      .status()
      .then((next) => {
        if (!alive.current) return;
        setStatus(next);
        setPhase(next.available ? "idle" : "unavailable");
        if (!next.available) setError(next.reason ?? "Voice is not available on this computer.");
      })
      .catch((cause: unknown) => {
        if (!alive.current) return;
        setPhase("unavailable");
        setError(cause instanceof Error ? cause.message : String(cause));
      });
    return () => {
      alive.current = false;
      port.stopRecording();
      port.stopPlayback();
    };
  }, [port]);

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
      const message = cause instanceof Error ? cause.message : String(cause);
      if (message === "nothing-recorded") {
        setPhase("idle");
        return;
      }
      setError(message);
      setPhase("error");
    } finally {
      busy.current = false;
    }
  }, [askSupervisor, muted, port, say, status]);

  const tapOrb = () => {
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
      setError(cause instanceof Error ? cause.message : String(cause));
      setPhase("error");
    } finally {
      busy.current = false;
    }
  };

  const orbBusy = phase === "opening" || phase === "transcribing" || phase === "thinking";
  const orbLabel =
    phase === "speaking" ? "Stop speaking" : phase === "listening" ? "Stop listening" : "Start talking";
  const hintText =
    phase === "listening"
      ? "Speak. It stops when you pause."
      : phase === "speaking"
        ? "Tap to interrupt."
        : phase === "unavailable"
          ? "Speech is not configured here. Type below instead."
          : 'Tap and speak a task, or say "status".';

  return (
    <div className="fixed inset-0 z-50 flex items-stretch justify-center bg-[#0000009e] md:items-center md:p-4">
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-label="Supervisor call"
        data-testid="voice-call"
        data-phase={phase}
        className="flex h-full w-full flex-col overflow-hidden bg-[#0b0d10] pt-[env(safe-area-inset-top)] text-[#f5f5f5] md:h-auto md:max-h-[720px] md:max-w-[540px] md:rounded-[18px] md:border md:border-[#262a32] md:pt-0 md:shadow-elevation-4"
      >
        <header className="flex shrink-0 items-center gap-2.5 border-b border-[#1b1e24] px-4 py-3">
          <Phone className="size-4 text-status-working" aria-hidden />
          <span className="text-sm font-semibold text-[#fafafa]">Supervisor call</span>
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

        {lines.length > 0 || error ? (
          <div className="flex max-h-48 shrink-0 flex-col gap-1.5 overflow-y-auto border-t border-[#171a20] bg-[#0b0d10] px-5 py-3 scrollbar-sleek">
            {error ? (
              <p role="alert" data-testid="voice-call-error" className="text-left text-xs leading-snug text-destructive">
                {error}
              </p>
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
            aria-label="Type instead of speaking"
            placeholder="Type instead of speaking…"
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
            Send
          </button>
          <button
            type="button"
            onClick={toggleMute}
            aria-label={muted ? "Unmute" : "Mute"}
            aria-pressed={muted}
            data-testid="voice-call-mute"
            className="inline-flex h-11 w-11 shrink-0 items-center justify-center gap-1.5 rounded-[10px] bg-[#232730] text-[#fafafa] transition-colors hover:bg-[#2d323e] focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-[34px] md:w-auto md:rounded-lg md:px-3 md:text-[12.5px] md:font-semibold"
          >
            {muted ? <Mic className="size-4 md:size-3.5" aria-hidden /> : <MicOff className="size-4 md:size-3.5" aria-hidden />}
            <span className="hidden md:inline">{muted ? "Unmute" : "Mute"}</span>
          </button>
          <button
            type="button"
            onClick={onClose}
            aria-label="End the call"
            data-testid="voice-call-end"
            className="inline-flex h-11 shrink-0 items-center justify-center gap-1.5 rounded-[10px] bg-[#e5484d] px-3.5 text-[15px] font-semibold text-white transition-colors hover:bg-[#d63e43] focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-[34px] md:rounded-lg md:px-3 md:text-[12.5px]"
          >
            <PhoneOff className="size-4 md:size-3.5" aria-hidden />
            <span>End</span>
          </button>
        </footer>
      </div>
    </div>
  );
}
