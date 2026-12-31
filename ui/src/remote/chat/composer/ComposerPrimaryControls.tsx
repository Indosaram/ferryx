import React, { useCallback, useEffect, useRef, useState } from "react";
import { ArrowUp, CornerDownRight, ListPlus, Loader2, Mic, Square } from "lucide-react";
import { cn } from "../../../lib/cn";
import { chatDensityClasses, type ChatDensity } from "../ChatDensityContext";
import { VoiceConversationButton, type VoiceConversationProps } from "../../../components/supervisor/VoiceConversationButton";
import { conversationAvailability } from "../../../lib/voiceConversation";
import { coarsePointer, STOP_ARM_MS } from "./composerText";
import { CHAT_COPY } from "../chatCopy";

import { tr } from "../../../mail/app/i18n/language";
/** The round icon button classes of the composer toolbar, sized for the chat density. */
export function composerToolButtonClass(density: ChatDensity): string {
  return cn(
    "flex shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground disabled:pointer-events-none disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
    chatDensityClasses(density).composerToolButton,
  );
}

function roundActionClass(density: ChatDensity): string {
  return cn(
    "flex shrink-0 items-center justify-center rounded-full transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
    chatDensityClasses(density).composerActionButton,
  );
}

/** On a touch screen Stop takes two taps: the first arms it, so a slip never ends a turn. */
export function useArmedStop(isRunning: boolean, onStop: (() => void) | undefined) {
  const [stopArmed, setStopArmed] = useState(false);
  const stopTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => () => {
    if (stopTimerRef.current) clearTimeout(stopTimerRef.current);
  }, []);
  useEffect(() => {
    if (!isRunning) setStopArmed(false);
  }, [isRunning]);
  const handleStop = useCallback(() => {
    if (stopTimerRef.current) clearTimeout(stopTimerRef.current);
    if (!coarsePointer() || stopArmed) {
      setStopArmed(false);
      onStop?.();
      return;
    }
    setStopArmed(true);
    stopTimerRef.current = setTimeout(() => setStopArmed(false), STOP_ARM_MS);
  }, [onStop, stopArmed]);
  return { stopArmed, handleStop };
}

/** The round Stop button; the composer draws it at the left edge or in the primary slot. */
export const ComposerStopButton: React.FC<{
  readonly stopArmed: boolean;
  readonly handleStop: () => void;
  readonly density: ChatDensity;
  readonly stopping?: boolean;
  readonly testId?: string;
}> = ({ stopArmed, handleStop, density, stopping = false, testId = "stop-button" }) => {
  const dc = chatDensityClasses(density);
  const roundAction = roundActionClass(density);
  return (
    <button
      type="button"
      data-testid={testId}
      data-armed={stopArmed || undefined}
      aria-label={stopping ? CHAT_COPY.stopping : stopArmed ? CHAT_COPY.stopTurnArmed : CHAT_COPY.stopTurn}
      title={stopping ? CHAT_COPY.stopping : CHAT_COPY.stopTurn}
      disabled={stopping}
      onClick={handleStop}
      className={cn(
        roundAction,
        stopping
          ? "cursor-wait bg-chat-surface-raised text-chat-foreground-secondary opacity-80"
          : stopArmed
            ? "!w-auto gap-1.5 bg-chat-danger px-3 text-chat-screen ring-2 ring-chat-danger/40 ring-offset-1 ring-offset-chat-composer-surface"
            : "bg-chat-foreground text-chat-screen hover:bg-chat-foreground/90",
      )}
    >
      {stopping ? (
        <Loader2 aria-hidden="true" className={cn(dc.composerStopIcon, "animate-spin motion-reduce:animate-none")} />
      ) : (
        <Square aria-hidden="true" className={cn(dc.composerStopIcon, "fill-current")} />
      )}
      {stopArmed && !stopping ? <span className="whitespace-nowrap text-xs font-medium">{tr("Tap again", "한 번 더 탭")}</span> : null}
    </button>
  );
};

export interface ComposerPrimaryControlsProps {
  readonly density: ChatDensity;
  readonly disabled: boolean;
  readonly canSubmit: boolean;
  readonly answersWaitingPrompt: boolean;
  readonly showsSend: boolean;
  readonly showsInterrupt: boolean;
  readonly offersQueue: boolean;
  readonly offersSteer: boolean;
  readonly primaryFollowUp: "queue" | "steer" | null;
  readonly stopInPrimarySlot: boolean;
  readonly stopButton: React.ReactNode;
  readonly handleSend: () => void;
  readonly handleQueue: () => void;
  readonly handleSteer: () => void;
  readonly onInterrupt?: () => void;
  readonly dictationAvailable: boolean;
  readonly dictating: boolean;
  readonly dictationSuspended: boolean;
  readonly toggleDictation: () => void;
  readonly voiceConversation?: VoiceConversationProps;
  readonly sendTestId?: string;
  readonly submitting?: boolean;
  readonly textEmpty?: boolean;
}

/**
 * The right edge of the composer toolbar: voice, then the one primary action the moment calls
 * for (Send, Queue, Steer, Interrupt or Stop).
 */
export const ComposerPrimaryControls: React.FC<ComposerPrimaryControlsProps> = ({
  density,
  disabled,
  canSubmit,
  answersWaitingPrompt,
  showsSend,
  showsInterrupt,
  offersQueue,
  offersSteer,
  primaryFollowUp,
  stopInPrimarySlot,
  stopButton,
  handleSend,
  handleQueue,
  handleSteer,
  onInterrupt,
  dictationAvailable,
  dictating,
  dictationSuspended,
  toggleDictation,
  voiceConversation,
  sendTestId = "send-button",
  submitting = false,
  textEmpty = false,
}) => {
  const dc = chatDensityClasses(density);
  const toolButton = composerToolButtonClass(density);
  const roundAction = roundActionClass(density);
  const desktop = density === "desktop";
  const [voiceActive, setVoiceActive] = useState(false);
  // A talk button that cannot run (voice not set up, or its status unknown) would only take Send's place.
  const showsVoice =
    voiceConversation !== undefined &&
    (voiceActive || (showsSend && textEmpty && !submitting && conversationAvailability(voiceConversation.status) === null));
  const sendButton = submitting ? (
    <button
      type="button"
      data-testid={sendTestId}
      aria-label={CHAT_COPY.sending}
      title={CHAT_COPY.sending}
      disabled
      className={cn(roundAction, "bg-chat-primary text-chat-primary-foreground opacity-60")}
    >
      <Loader2 aria-hidden="true" className="size-4 animate-spin motion-reduce:animate-none" />
    </button>
  ) : (
    <button
      type="button"
      data-testid={sendTestId}
      aria-label={CHAT_COPY.sendMessage}
      title={CHAT_COPY.sendMessage}
      disabled={!canSubmit}
      onClick={handleSend}
      className={cn(
        roundAction,
        !canSubmit
          ? "cursor-not-allowed bg-chat-surface-raised text-chat-foreground-tertiary"
          : answersWaitingPrompt
            ? "bg-chat-primary text-chat-primary-foreground hover:bg-chat-primary/90"
            : "bg-chat-foreground text-chat-screen hover:bg-chat-foreground/90",
      )}
    >
      <ArrowUp aria-hidden="true" className={cn(dc.composerIcon, "stroke-[2.5]")} />
    </button>
  );

  return (
            <div className="flex shrink-0 items-center gap-1">
              {dictationAvailable && (
                <button
                  type="button"
                  data-testid="dictation-mic-button"
                  aria-label={dictating ? CHAT_COPY.stopDictation : CHAT_COPY.startDictation}
                  aria-pressed={dictating}
                  title={dictating ? CHAT_COPY.stopDictation : CHAT_COPY.startDictation}
                  disabled={disabled || dictationSuspended}
                  onClick={toggleDictation}
                  className={toolButton}
                >
                  <Mic aria-hidden="true" className={dc.composerIcon} />
                </button>
              )}
              {showsInterrupt && (
                <button
                  type="button"
                  data-testid="interrupt-button"
                  aria-label={CHAT_COPY.interruptTurn}
                  title={CHAT_COPY.interruptTurn}
                  onClick={() => onInterrupt?.()}
                  className={cn(dc.composerActionPill, "flex shrink-0 items-center gap-1.5 rounded-full border border-chat-border px-4 font-medium text-chat-foreground hover:bg-chat-surface-hover transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring")}
                >
                  <Square aria-hidden="true" className="size-3.5 fill-current" />
                  <span>{tr("Interrupt", "중단")}</span>
                </button>
              )}
              {offersQueue && offersSteer && primaryFollowUp === "queue" && (
                <button
                  type="button"
                  data-testid="steer-button"
                  aria-label={CHAT_COPY.steerTurn}
                  title={CHAT_COPY.steerTurn}
                  disabled={!canSubmit}
                  onClick={handleSteer}
                  className={cn(dc.composerActionPill, "flex shrink-0 items-center rounded-full px-3 font-medium text-chat-foreground hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40")}
                >
                  {tr("Steer", "끼어들기")}
                </button>
              )}
              {stopInPrimarySlot ? stopButton : null}
              {/* An empty box offers the conversation where Send goes; a started one stays until it ends. */}
              {voiceConversation && showsVoice ? (
                <span
                  data-voice="primary"
                  className="group/voice flex shrink-0"
                  style={{ ["--voice-size" as string]: desktop ? "2rem" : "2.5rem" }}
                >
                  <VoiceConversationButton {...voiceConversation} disabled={voiceConversation.disabled || disabled} onActiveChange={setVoiceActive} />
                </span>
              ) : null}
              {showsSend && (!showsVoice || !textEmpty) ? sendButton : null}
              {primaryFollowUp === "queue" && (
                <button
                  type="button"
                  data-testid="queue-follow-up-button"
                  aria-label={CHAT_COPY.queueMessage}
                  title={CHAT_COPY.queueMessage}
                  disabled={!canSubmit}
                  onClick={handleQueue}
                  className={cn(dc.composerActionPill, "flex shrink-0 items-center gap-1.5 rounded-full bg-chat-primary px-4 font-medium text-chat-primary-foreground hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40")}
                >
                  <ListPlus aria-hidden="true" className="size-4" />
                  <span>{tr("Queue", "대기")}</span>
                </button>
              )}
              {primaryFollowUp === "steer" && (
                <button
                  type="button"
                  data-testid="steer-button"
                  aria-label={CHAT_COPY.steerTurn}
                  title={CHAT_COPY.steerTurn}
                  disabled={!canSubmit}
                  onClick={handleSteer}
                  className={cn(dc.composerActionPill, "flex shrink-0 items-center gap-1.5 rounded-full bg-chat-primary px-4 font-medium text-chat-primary-foreground hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40")}
                >
                  <CornerDownRight aria-hidden="true" className="size-4" />
                  <span>{tr("Steer", "끼어들기")}</span>
                </button>
              )}
            </div>
  );
};
