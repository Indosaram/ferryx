import React, { useCallback, useEffect, useRef, useState } from "react";
import { ArrowUp, BookA, ChevronDown, CornerDownRight, ListPlus, Loader2, Mic, Square, Users } from "lucide-react";
import { cn } from "../../../lib/cn";
import { chatDensityClasses, type ChatDensity } from "../ChatDensityContext";
import { DESKTOP_CHAT_SEND_CHOICES, type DesktopChatSendChoice } from "../../../lib/desktopChat";
import { VoiceConversationButton, type VoiceConversationProps } from "../../../components/supervisor/VoiceConversationButton";
import { conversationAvailability } from "../../../lib/voiceConversation";
import { coarsePointer, SEND_LONG_PRESS_MS, STOP_ARM_MS } from "./composerText";
import type { ComposerMultiTargetVoice } from "./composerTypes";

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
      aria-label={stopping ? "Stopping…" : stopArmed ? "Tap again to stop the running turn" : "Stop the running turn"}
      title={stopping ? "Stopping…" : "Stop the running turn"}
      disabled={stopping}
      onClick={handleStop}
      className={cn(
        roundAction,
        stopping
          ? "cursor-wait bg-chat-surface-raised text-chat-foreground-secondary opacity-80"
          : stopArmed
            ? "bg-chat-danger text-chat-screen ring-2 ring-chat-danger/40 ring-offset-1 ring-offset-chat-composer-surface"
            : "bg-chat-foreground text-chat-screen hover:bg-chat-foreground/90",
      )}
    >
      {stopping ? (
        <Loader2 aria-hidden="true" className={cn(dc.composerStopIcon, "animate-spin motion-reduce:animate-none")} />
      ) : (
        <Square aria-hidden="true" className={cn(dc.composerStopIcon, "fill-current")} />
      )}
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
  /** Present, Send gains the scheduled-send menu (also opened by a long press). */
  readonly scheduledSend: boolean;
  readonly scheduledSendMinutes: number;
  readonly onScheduledChoice: (choice: DesktopChatSendChoice) => void;
  readonly dictationAvailable: boolean;
  readonly dictating: boolean;
  readonly dictationSuspended: boolean;
  readonly toggleDictation: () => void;
  readonly showDictionaryHints: boolean;
  readonly onOpenHints: () => void;
  readonly multiTargetVoice?: ComposerMultiTargetVoice;
  readonly onOpenVoiceSheet: () => void;
  readonly voiceConversation?: VoiceConversationProps;
  readonly sendTestId?: string;
  readonly submitting?: boolean;
  readonly textEmpty?: boolean;
  readonly emptyPrimaryAction?: React.ReactNode;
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
  scheduledSend,
  scheduledSendMinutes,
  onScheduledChoice,
  dictationAvailable,
  dictating,
  dictationSuspended,
  toggleDictation,
  showDictionaryHints,
  onOpenHints,
  multiTargetVoice,
  onOpenVoiceSheet,
  voiceConversation,
  sendTestId = "send-button",
  submitting = false,
  textEmpty = false,
  emptyPrimaryAction,
}) => {
  const [sendMenuOpen, setSendMenuOpen] = useState(false);
  const sendMenuContainerRef = useRef<HTMLDivElement | null>(null);
  const sendMenuTriggerRef = useRef<HTMLButtonElement | null>(null);
  const sendMenuPopupRef = useRef<HTMLDivElement | null>(null);
  const longPressTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const longPressFiredRef = useRef(false);
  const cancelLongPress = useCallback(() => {
    if (longPressTimerRef.current) clearTimeout(longPressTimerRef.current);
    longPressTimerRef.current = null;
  }, []);
  useEffect(() => cancelLongPress, [cancelLongPress]);
  const beginLongPress = useCallback((event: React.PointerEvent<HTMLButtonElement>) => {
    if (event.pointerType === "mouse") return;
    longPressFiredRef.current = false;
    cancelLongPress();
    longPressTimerRef.current = setTimeout(() => {
      longPressTimerRef.current = null;
      longPressFiredRef.current = true;
      setSendMenuOpen(true);
    }, SEND_LONG_PRESS_MS);
  }, [cancelLongPress]);
  useEffect(() => {
    if (!sendMenuOpen) return;
    sendMenuPopupRef.current?.querySelector<HTMLButtonElement>('[role="menuitem"]:not(:disabled)')?.focus();
    const onPointerDown = (event: PointerEvent) => {
      if (sendMenuContainerRef.current && !sendMenuContainerRef.current.contains(event.target as Node)) {
        setSendMenuOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        setSendMenuOpen(false);
        sendMenuTriggerRef.current?.focus();
      }
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown, true);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [sendMenuOpen]);
  const handleScheduledSend = (choice: DesktopChatSendChoice) => {
    setSendMenuOpen(false);
    onScheduledChoice(choice);
  };

  const dc = chatDensityClasses(density);
  const toolButton = composerToolButtonClass(density);
  const roundAction = roundActionClass(density);
  // Without a scheduled-send menu, Send sits directly in the justify-between row, at the edge
  // opposite Stop.
  const sendButton = submitting ? (
    <button
      type="button"
      data-testid={sendTestId}
      aria-label="Sending"
      title="Sending"
      disabled
      className={cn(roundAction, "bg-chat-primary text-chat-primary-foreground opacity-60")}
    >
      <Loader2 aria-hidden="true" className="size-4 animate-spin motion-reduce:animate-none" />
    </button>
  ) : textEmpty && emptyPrimaryAction && !disabled ? (
    <span
      data-voice="primary"
      className="group/voice flex shrink-0"
      style={{ ["--voice-size" as string]: density === "desktop" ? "2rem" : "2.5rem" }}
    >
      {emptyPrimaryAction}
    </span>
  ) : (
    <button
      type="button"
      data-testid={sendTestId}
      aria-label="Send message"
      title="Send message"
      disabled={!canSubmit}
      onClick={() => {
        if (longPressFiredRef.current) {
          longPressFiredRef.current = false;
          return;
        }
        handleSend();
      }}
      {...(scheduledSend
        ? {
            onPointerDown: beginLongPress,
            onPointerUp: cancelLongPress,
            onPointerLeave: cancelLongPress,
            onPointerCancel: cancelLongPress,
            onContextMenu: (event: React.MouseEvent) => {
              event.preventDefault();
              event.stopPropagation();
              cancelLongPress();
              const pointerType = (event.nativeEvent as { pointerType?: string }).pointerType;
              if (pointerType === "touch") {
                longPressFiredRef.current = true;
                if (canSubmit) setSendMenuOpen(true);
                return;
              }
              if (canSubmit) setSendMenuOpen((open) => !open);
            },
          }
        : {})}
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
                  aria-label={dictating ? "Stop dictation" : "Start dictation"}
                  aria-pressed={dictating}
                  title={dictating ? "Stop dictation" : "Start dictation"}
                  disabled={disabled || dictationSuspended}
                  onClick={toggleDictation}
                  className={toolButton}
                >
                  <Mic aria-hidden="true" className={dc.composerIcon} />
                </button>
              )}
              {showDictionaryHints && dictationAvailable ? (
                <button
                  type="button"
                  data-testid="dictionary-hints-button"
                  aria-label="Dictionary hints"
                  title="Dictionary hints"
                  onClick={onOpenHints}
                  className={toolButton}
                >
                  <BookA aria-hidden="true" className={dc.composerIcon} />
                </button>
              ) : null}
              {multiTargetVoice && multiTargetVoice.sessions.length > 0 ? (
                <button
                  type="button"
                  data-testid="multi-target-voice-button"
                  aria-label="Dictate to several sessions"
                  title="Dictate to several sessions"
                  disabled={disabled || dictationSuspended}
                  onClick={onOpenVoiceSheet}
                  className={toolButton}
                >
                  <Users aria-hidden="true" className={dc.composerIcon} />
                </button>
              ) : null}
              {/* One mic: with dictation on offer, a talk button that cannot run (voice not set up on
                  the hub, or its status still unknown) would only sit beside it as a second, dead one. */}
              {voiceConversation &&
              (!dictationAvailable || conversationAvailability(voiceConversation.status) === null) ? (
                <VoiceConversationButton {...voiceConversation} />
              ) : null}

              {showsInterrupt && (
                <button
                  type="button"
                  data-testid="interrupt-button"
                  aria-label="Interrupt the running turn"
                  title="Interrupt the running turn"
                  onClick={() => onInterrupt?.()}
                  className={cn(dc.composerActionPill, "flex shrink-0 items-center gap-1.5 rounded-full border border-chat-border px-4 font-medium text-chat-foreground hover:bg-chat-surface-hover transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring")}
                >
                  <Square aria-hidden="true" className="size-3.5 fill-current" />
                  <span>Interrupt</span>
                </button>
              )}
              {offersQueue && offersSteer && primaryFollowUp === "queue" && (
                <button
                  type="button"
                  data-testid="steer-button"
                  aria-label="Steer the running turn now"
                  title="Steer the running turn now"
                  disabled={!canSubmit}
                  onClick={handleSteer}
                  className={cn(dc.composerActionPill, "flex shrink-0 items-center rounded-full px-3 font-medium text-chat-foreground hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40")}
                >
                  Steer
                </button>
              )}
              {stopInPrimarySlot ? stopButton : null}
              {showsSend && !scheduledSend ? sendButton : null}
              {showsSend && scheduledSend ? (
                <div ref={sendMenuContainerRef} className="relative flex shrink-0 items-center gap-0.5">
                  <button
                    ref={sendMenuTriggerRef}
                    type="button"
                    data-testid="send-mode-menu"
                    aria-label="Send options"
                    aria-haspopup="menu"
                    aria-expanded={sendMenuOpen}
                    title="Send options"
                    disabled={!canSubmit}
                    onClick={() => setSendMenuOpen((open) => !open)}
                    className={toolButton}
                  >
                    <ChevronDown aria-hidden="true" className="size-4" />
                  </button>
                  {sendMenuOpen && canSubmit ? (
                    <div
                      ref={sendMenuPopupRef}
                      role="menu"
                      aria-label="Send options"
                      data-testid="send-mode-options"
                      onKeyDown={(event) => {
                        if (event.key === "Escape") {
                          event.preventDefault();
                          event.stopPropagation();
                          setSendMenuOpen(false);
                          sendMenuTriggerRef.current?.focus();
                          return;
                        }
                        const items = Array.from(
                          event.currentTarget.querySelectorAll<HTMLButtonElement>('[role="menuitem"]:not(:disabled)'),
                        );
                        if (items.length === 0) return;
                        const current = items.indexOf(document.activeElement as HTMLButtonElement);
                        let next = -1;
                        if (event.key === "ArrowDown") next = current < 0 ? 0 : (current + 1) % items.length;
                        else if (event.key === "ArrowUp") next = current < 0 ? items.length - 1 : (current - 1 + items.length) % items.length;
                        else if (event.key === "Home") next = 0;
                        else if (event.key === "End") next = items.length - 1;
                        if (next >= 0) {
                          event.preventDefault();
                          items[next]?.focus();
                        }
                      }}
                      className="absolute bottom-full right-0 z-20 mb-2 flex min-w-44 flex-col rounded-xl border border-chat-border bg-chat-surface-raised p-1 shadow-lg"
                    >
                      {DESKTOP_CHAT_SEND_CHOICES.map((choice) => (
                        <button
                          key={choice.id}
                          type="button"
                          role="menuitem"
                          data-testid={`send-mode-${choice.id}`}
                          onClick={() => handleScheduledSend(choice.id)}
                          className={cn(
                            "flex items-center rounded-lg px-3 text-left text-chat-foreground hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                            dc.suggestionRow,
                          )}
                        >
                          {choice.id === "inMinutes" ? `In ${scheduledSendMinutes} min` : choice.label}
                        </button>
                      ))}
                    </div>
                  ) : null}
                  {sendButton}
                </div>
              ) : null}
              {primaryFollowUp === "queue" && (
                <button
                  type="button"
                  data-testid="queue-follow-up-button"
                  aria-label="Queue message to send when the turn ends"
                  title="Queue message to send when the turn ends"
                  disabled={!canSubmit}
                  onClick={handleQueue}
                  className={cn(dc.composerActionPill, "flex shrink-0 items-center gap-1.5 rounded-full bg-chat-primary px-4 font-medium text-chat-primary-foreground hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40")}
                >
                  <ListPlus aria-hidden="true" className="size-4" />
                  <span>Queue</span>
                </button>
              )}
              {primaryFollowUp === "steer" && (
                <button
                  type="button"
                  data-testid="steer-button"
                  aria-label="Steer the running turn now"
                  title="Steer the running turn now"
                  disabled={!canSubmit}
                  onClick={handleSteer}
                  className={cn(dc.composerActionPill, "flex shrink-0 items-center gap-1.5 rounded-full bg-chat-primary px-4 font-medium text-chat-primary-foreground hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40")}
                >
                  <CornerDownRight aria-hidden="true" className="size-4" />
                  <span>Steer</span>
                </button>
              )}
            </div>
  );
};
