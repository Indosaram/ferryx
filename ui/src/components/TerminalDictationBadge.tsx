import type { ReactElement } from "react";
import { AlertCircle, Loader2, Mic, Settings2, Square, X } from "lucide-react";
import type { TerminalDictationPhase } from "../lib/useTerminalDictation";

export interface TerminalDictationBadgeProps {
  readonly phase: TerminalDictationPhase;
  readonly error: string | null;
  readonly onStop: () => void;
  readonly onCancel: () => void;
  readonly onDismissError: () => void;
  readonly onOpenVoiceSettings: () => void;
}

export function TerminalDictationBadge({
  phase,
  error,
  onStop,
  onCancel,
  onDismissError,
  onOpenVoiceSettings,
}: TerminalDictationBadgeProps): ReactElement | null {
  if (phase === "idle") return null;

  return (
    <div
      data-testid="terminal-dictation-badge"
      data-phase={phase}
      role="status"
      aria-live="polite"
      className="flex shrink-0 items-center justify-center gap-2 border-b border-border bg-card/95 px-3 py-1.5 text-xs text-foreground"
    >
      {phase === "recording" ? (
        <>
          <span className="relative flex size-2.5 shrink-0 items-center justify-center" aria-hidden="true">
            <span className="absolute inline-flex size-full animate-ping rounded-full bg-destructive/75 motion-reduce:animate-none" />
            <span className="relative inline-flex size-2 rounded-full bg-destructive" />
          </span>
          <Mic aria-hidden="true" className="size-3.5 shrink-0 text-destructive" />
          <span className="font-medium whitespace-nowrap">Listening…</span>
          <button
            type="button"
            data-testid="terminal-dictation-stop"
            onClick={onStop}
            className="inline-flex items-center gap-1 rounded-full bg-primary px-2.5 py-0.5 text-[11px] font-medium text-primary-foreground transition-colors hover:bg-primary/90"
          >
            <Square aria-hidden="true" className="size-2.5 fill-current" />
            <span>Stop &amp; insert</span>
          </button>
          <button
            type="button"
            data-testid="terminal-dictation-cancel"
            onClick={onCancel}
            className="inline-flex items-center gap-1 rounded-full border border-border px-2 py-0.5 text-[11px] font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            <span>Cancel (Esc)</span>
          </button>
        </>
      ) : phase === "transcribing" ? (
        <>
          <Loader2
            aria-hidden="true"
            className="size-3.5 shrink-0 animate-spin text-primary motion-reduce:animate-none"
          />
          <span className="font-medium whitespace-nowrap">Transcribing…</span>
          <button
            type="button"
            data-testid="terminal-dictation-cancel"
            onClick={onCancel}
            className="inline-flex items-center gap-1 rounded-full border border-border px-2 py-0.5 text-[11px] font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            <span>Cancel (Esc)</span>
          </button>
        </>
      ) : (
        <>
          <AlertCircle aria-hidden="true" className="size-3.5 shrink-0 text-destructive" />
          <span className="truncate text-foreground" title={error ?? undefined}>
            {error || "Voice dictation unavailable."}
          </span>
          <button
            type="button"
            data-testid="terminal-dictation-open-settings"
            onClick={() => {
              onDismissError();
              onOpenVoiceSettings();
            }}
            className="inline-flex shrink-0 items-center gap-1 rounded-full bg-primary px-2.5 py-0.5 text-[11px] font-medium text-primary-foreground transition-colors hover:bg-primary/90"
          >
            <Settings2 aria-hidden="true" className="size-3" />
            <span>Open Voice settings</span>
          </button>
          <button
            type="button"
            data-testid="terminal-dictation-dismiss"
            onClick={onDismissError}
            aria-label="Dismiss"
            className="inline-flex shrink-0 items-center gap-1 rounded-full border border-border px-2 py-0.5 text-[11px] font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            <X aria-hidden="true" className="size-3" />
            <span>Dismiss</span>
          </button>
        </>
      )}
    </div>
  );
}
