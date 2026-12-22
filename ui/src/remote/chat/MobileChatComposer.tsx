import React, { useCallback, useImperativeHandle, useState } from "react";
import { Plus } from "lucide-react";
import { cn } from "../../lib/cn";
import { desktopChatSendMode, type DesktopChatSendChoice } from "../../lib/desktopChat";
import type { ChatAttachment } from "./MobileChatComponents";
import { DictionaryHintsPanel, MultiTargetVoiceSheet } from "./MultiTargetVoiceSheet";
import { MobileSheet } from "./MobileSheet";
import { useChatDensity } from "./ChatDensityContext";
import { isImeConfirmingKey } from "./imeKeys";
import { ComposerSessionOptions } from "./composer/ComposerSessionOptions";
import { ComposerCitationChips, ComposerQueueTray, ComposerStashMenu } from "./composer/ComposerQueueTray";
import { ComposerSuggestionMenus } from "./composer/ComposerSuggestionMenus";
import {
  ComposerPrimaryControls,
  ComposerStopButton,
  composerToolButtonClass,
  useArmedStop,
} from "./composer/ComposerPrimaryControls";
import type { CitationInsert, PermissionMode } from "./composer/chipTypes";
import { citationMarkdown } from "./composer/chips";
import { isPromptTooLong } from "./composer/composerLimits";
import { INITIAL_RECALL, stepRecall, type RecallState } from "./composer/recallHistory";
import { coarsePointer, type SurfaceKeyEvent } from "./composer/composerText";
import type { MobileChatComposerHandle, MobileChatComposerProps } from "./composer/composerTypes";
import { useComposerDraft } from "./composer/useComposerDraft";
import {
  useComposerAttach,
  useComposerChips,
  useComposerDictation,
  useComposerSlash,
  useComposerStash,
  useQueuedEdit,
} from "./composer/useComposerAssists";

export type { ChatAttachment };
export type {
  ComposerControlChange,
  ComposerControlNotice,
  ComposerMultiTargetVoice,
  FollowUpDefault,
  MobileChatComposerHandle,
  MobileChatComposerProps,
} from "./composer/composerTypes";

/**
 * The message box of the reference chat. The draft, its assists and the toolbar parts live in
 * `./composer/`; this component wires them to one textarea and one keydown pipeline.
 */
export const MobileChatComposer = React.forwardRef<
  MobileChatComposerHandle,
  MobileChatComposerProps
>(({
  value,
  onValueChange,
  draftUnsaved = false,
  attachments = [],
  onAttachFiles,
  showAttachments = true,
  onRemoveAttachment,
  attachmentPreviewUrl,
  attaching = false,
  attachError = null,
  heldMessages = [],
  heldSendingIds = [],
  heldUnsaved = false,
  onEditHeld,
  onSendHeld,
  onRemoveHeld,
  queuedMessages = [],
  onCancelQueued,
  onQueue,
  onSteer,
  promptOpen = false,
  warning = null,
  warningAction = null,
  onSend,
  voiceConversation,
  onStop,
  onClearDraft,
  isRunning = false,
  disabled = false,
  placeholder = "Ask the agent…",
  className,
  footer,
  composerCapabilities = null,
  onApplyControl,
  controlNotice = null,
  dictationFence = "",
  dictationSuspended = false,
  sentPrompts,
  chipSources,
  permissionControl,
  executionModeControl,
  agentControl,
  thinkingControl,
  fastModeControl,
  additionalDirsControl,
  queueModeControl,
  followUpDefault = "queue",
  onEditQueued,
  onRemoveQueued,
  onSendQueuedNow,
  onInterruptQueued,
  onInterrupt,
  onScheduledSend,
  scheduledSendMinutes = 10,
  hostStt = null,
  multiTargetVoice,
  showDictionaryHints = false,
  harnessTrigger,
  leftControls,
  cardHeader,
  cardNotice,
  cardOverlay,
  attachDisabled = false,
  attachTitle,
  attachAccept,
  submitDisabled = false,
  submitting = false,
  emptyPrimaryAction,
  inputTestId = "chat-composer-textarea",
  sendTestId = "send-button",
  attachTestId = "attach-file-button",
  fileInputTestId = "file-upload-input",
}, ref) => {
  const draft = useComposerDraft({ value, onValueChange, onClearDraft });
  const {
    text,
    setText,
    textareaRef,
    textRef,
    isComposingRef,
    partialSpanRef,
    pendingCaretRef,
    recallRef,
    caretPos,
    activeCaret,
    rememberCaret,
    writeAt,
    clearDraft,
    focus,
    caretAtStart,
    clearSentField,
  } = draft;
  const desktop = useChatDensity() === "desktop";
  const { stopArmed, handleStop } = useArmedStop(isRunning, onStop);
  const fileInputRef = React.useRef<HTMLInputElement>(null);
  const primaryFollowUpRef = React.useRef<"queue" | "steer" | null>(null);

  useImperativeHandle(ref, () => ({
    clearDraft,
    focus,
    insertCitation: (citation: CitationInsert) => {
      const at = textareaRef.current?.selectionStart ?? textRef.current.length;
      partialSpanRef.current = null;
      writeAt(Math.min(at, textRef.current.length), Math.min(at, textRef.current.length), citationMarkdown(citation, ""));
      focus();
    },
  }), [clearDraft, focus, partialSpanRef, textRef, textareaRef, writeAt]);

  const handleQueue = useCallback(() => {
    if (disabled || attaching || isPromptTooLong(textRef.current)) return;
    const trimmed = text.trim();
    if (!trimmed) return;
    const consumed = onQueue?.(trimmed);
    if (consumed === false) return;
    clearSentField();
  }, [attaching, clearSentField, disabled, onQueue, text, textRef]);

  const handleSteer = useCallback(() => {
    if (disabled || attaching || isPromptTooLong(textRef.current)) return;
    const trimmed = text.trim();
    if (!trimmed) return;
    const consumed = onSteer?.(trimmed);
    if (consumed === false) return;
    clearSentField();
  }, [attaching, clearSentField, disabled, onSteer, text, textRef]);

  const { editingQueuedId, editingQueuedRef, beginQueuedEdit, endQueuedEdit, commitQueuedEdit } =
    useQueuedEdit(draft, queuedMessages, onEditQueued);
  const { stashes, stashMenuOpen, restoreStash, toggleStash, forgetStash } = useComposerStash(draft, attachments);
  const { chipMenu, insertChip, chipKey } = useComposerChips(draft, chipSources);
  const { slashOptions, slashIndex, slashVisible, insertSlash, slashKey, resetSlashDismissed } =
    useComposerSlash(draft, composerCapabilities);
  const { pasteChordRef, handlePaste, handleDrop, handleFileChange } = useComposerAttach(draft, {
    disabled: disabled || attachDisabled,
    onAttachFiles,
    fileInputRef,
  });
  const { dictation, toggleDictation } = useComposerDictation(draft, { dictationFence, dictationSuspended, hostStt });
  const [voiceSheetOpen, setVoiceSheetOpen] = useState(false);
  const [hintsSheetOpen, setHintsSheetOpen] = useState(false);

  const replaceCitation = useCallback((start: number, end: number, insertion: string) => {
    partialSpanRef.current = null;
    writeAt(start, end, insertion);
  }, [partialSpanRef, writeAt]);

  const cyclePermission = useCallback(() => {
    if (!permissionControl || permissionControl.modes.length === 0) return;
    const modes = permissionControl.modes;
    const current = modes.indexOf(permissionControl.current ?? modes[0]);
    permissionControl.onChange(modes[(current + 1) % modes.length] as PermissionMode);
  }, [permissionControl]);

  const handleSend = useCallback(() => {
    // A running pane still takes typed text (that is how a TUI is driven), and a prompt waiting
    // on the original pane takes a typed answer: the owner decides what the text means.
    // a file still staging has no mention yet: sending now would leave it behind
    if (disabled || attaching || submitDisabled || submitting || isPromptTooLong(textRef.current)) return;
    const trimmed = text.trim();
    if (!trimmed) return;
    if (editingQueuedRef.current !== null) {
      // Enter while a queued message is open in the composer saves it in place.
      commitQueuedEdit();
      return;
    }
    const consumed = onSend(trimmed);
    if (consumed === false) return;
    // The owner keeps the sent text until the host acknowledges it, so a failed send puts it
    // back; the field itself clears the moment the send goes out.
    recallRef.current = INITIAL_RECALL;
    setText("");
    if (textareaRef.current) {
      textareaRef.current.style.height = "36px";
    }
  }, [commitQueuedEdit, disabled, attaching, submitDisabled, submitting, editingQueuedRef, recallRef, text, textRef, textareaRef, onSend, setText]);

  const handleScheduledSend = useCallback((choice: DesktopChatSendChoice) => {
    if (!onScheduledSend || disabled || attaching || isPromptTooLong(textRef.current)) return;
    const trimmed = textRef.current.trim();
    if (!trimmed) return;
    const consumed = onScheduledSend(trimmed, desktopChatSendMode(choice, Date.now(), scheduledSendMinutes), choice);
    if (consumed === false) return;
    recallRef.current = INITIAL_RECALL;
    clearSentField();
  }, [attaching, clearSentField, disabled, onScheduledSend, recallRef, scheduledSendMinutes, textRef]);

  const applyRecall = useCallback((next: RecallState, direction: "up" | "down") => {
    recallRef.current = next;
    setText(next.recalled);
    pendingCaretRef.current = direction === "up" ? 0 : next.recalled.length;
  }, [pendingCaretRef, recallRef, setText]);

  /** The composer's one keydown pipeline, on the single textarea surface. */
  const surfaceKeyDown = useCallback(
    (event: SurfaceKeyEvent): boolean => {
      const mod = event.metaKey || event.ctrlKey;
      // Read by the paste handler: a paste event itself carries no modifiers. Only the paste
      // chord sets it, so mod+shift+A and the other shortcuts cannot leak into a later paste.
      if (event.key === "v" || event.key === "V") pasteChordRef.current = mod && event.shiftKey;
      if (mod && !event.shiftKey && (event.key === "s" || event.key === "S")) {
        event.preventDefault();
        toggleStash();
        return true;
      }
      if (mod && event.shiftKey && (event.key === "A" || event.key === "a")) {
        event.preventDefault();
        cyclePermission();
        return true;
      }
      if (mod && event.shiftKey && (event.key === "D" || event.key === "d")) {
        event.preventDefault();
        toggleDictation();
        return true;
      }
      if (mod && event.shiftKey && event.key === "Enter") {
        if (isImeConfirmingKey(event as never, Boolean(event.isComposing))) return false;
        event.preventDefault();
        const oldest = queuedMessages.find((message) => message.phase === "queued") ?? queuedMessages[0];
        if (oldest && onSendQueuedNow) onSendQueuedNow(oldest.id);
        return true;
      }
      if (mod && event.key === "Enter") {
        if (isImeConfirmingKey(event as never, Boolean(event.isComposing))) return false;
        event.preventDefault();
        // mod+enter is the opposite of the button's action; no follow-up is a plain send.
        if (primaryFollowUpRef.current === "queue") handleSteer();
        else if (primaryFollowUpRef.current === "steer") handleQueue();
        else handleSend();
        return true;
      }
      if (slashKey(event)) return true;
      if (chipKey(event)) return true;
      if (event.altKey && event.key === "ArrowUp") {
        // At the start of the composer, edit the most recently queued message.
        if (caretAtStart() && queuedMessages.length > 0 && onEditQueued !== undefined) {
          event.preventDefault();
          const newest = queuedMessages[queuedMessages.length - 1];
          beginQueuedEdit(newest.id, newest.text);
          return true;
        }
        return false;
      }
      if (!mod && !event.altKey && (event.key === "ArrowUp" || event.key === "ArrowDown")) {
        const direction = event.key === "ArrowUp" ? "up" : "down";
        const next = stepRecall({
          state: recallRef.current,
          prompts: sentPrompts ?? [],
          direction,
          composerEmpty: textRef.current.length === 0 && attachments.length === 0,
          text: textRef.current,
          caret: activeCaret,
        });
        if (next !== null) {
          event.preventDefault();
          applyRecall(next, direction);
          return true;
        }
        return false;
      }
      if (event.key === "Enter" && !event.shiftKey && !mod) {
        if (isImeConfirmingKey(event as never, Boolean(event.isComposing))) return false;
        // Enter sends, from a list or a quote too (composer.md:31 "Enter sends. In a list or
        // quote, Shift+Enter continues it"). A plain textarea has no code block to protect, so
        // Enter is always the send.
        event.preventDefault();
        if (primaryFollowUpRef.current === "queue") handleQueue();
        else if (primaryFollowUpRef.current === "steer") handleSteer();
        else handleSend();
        return true;
      }
      return false;
    },
    [
      activeCaret,
      applyRecall,
      attachments.length,
      beginQueuedEdit,
      caretAtStart,
      caretPos,
      chipKey,
      cyclePermission,
      handleQueue,
      handleSend,
      handleSteer,
      onEditQueued,
      onSendQueuedNow,
      pasteChordRef,
      queuedMessages,
      recallRef,
      sentPrompts,
      slashKey,
      textRef,
      toggleDictation,
      toggleStash,
    ],
  );

  const handleKeyDown = useCallback(
    (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      // An IME composition owns the keyboard: Enter there confirms a candidate, never a send.
      if (isComposingRef.current) return;
      surfaceKeyDown(e);
    },
    [isComposingRef, surfaceKeyDown],
  );

  const handleCompositionStart = useCallback(() => {
    isComposingRef.current = true;
  }, [isComposingRef]);

  const handleCompositionEnd = useCallback(() => {
    isComposingRef.current = false;
  }, [isComposingRef]);

  const canSubmit = text.trim().length > 0 && !disabled && !attaching && !submitDisabled && !submitting && !isPromptTooLong(text);
  // A prompt waiting on the original pane is a question this box answers, so the box keeps Send
  // beside Stop while one is up. Queue and steer appear only while the agent is working, the
  // draft is nonempty, and that target currently advertises the action.
  const answersWaitingPrompt = promptOpen;
  const followUp = !answersWaitingPrompt && isRunning && canSubmit ? composerCapabilities?.followUp : null;
  const offersQueue = followUp?.queue === true;
  const offersSteer = followUp?.steer === true;
  // With both advertised, the send button takes the user's follow-up default; mod+enter flips it.
  const primaryFollowUp = offersQueue && offersSteer
    ? followUpDefault
    : offersQueue ? "queue" : offersSteer ? "steer" : null;
  primaryFollowUpRef.current = primaryFollowUp;
  const showsSend = primaryFollowUp === null && (!isRunning || answersWaitingPrompt);
  // Never render both Interrupt and Stop side-by-side: when onStop is wired, the primary Stop
  // button owns stopping the running turn; Interrupt only appears when onStop is absent.
  const showsInterrupt = !answersWaitingPrompt && isRunning && onStop === undefined && onInterrupt !== undefined && text.trim().length === 0;
  const textareaLabel = placeholder.replace(/…$/, "");
  // Stop takes the primary slot only when nothing else is there; beside a live Send it moves to
  // the far edge, so a slip never turns an answer into a stop.
  const stopInPrimarySlot = !showsSend && primaryFollowUp === null;

  const toolButton = composerToolButtonClass(desktop);
  const stopButton = isRunning && !showsInterrupt ? <ComposerStopButton stopArmed={stopArmed} handleStop={handleStop} desktop={desktop} /> : null;

  return (
    <div
      data-testid="mobile-chat-composer"
      data-chat-composer-form=""
      className={cn(
        // One framed surface: the message card below carries the border, so the panel around it
        // has none (a bordered panel around a bordered card read as a box in a box).
        "mx-auto mb-2 flex w-[calc(100%-1.5rem)] max-w-[60rem] flex-col rounded-xl bg-chat-composer-panel pb-safe select-none",
        className
      )}
    >
      <ComposerQueueTray
        text={text}
        draftUnsaved={draftUnsaved}
        warning={warning}
        warningAction={warningAction}
        attachError={attachError}
        attachments={attachments}
        attachmentPreviewUrl={attachmentPreviewUrl}
        onRemoveAttachment={onRemoveAttachment}
        heldMessages={heldMessages}
        heldSendingIds={heldSendingIds}
        heldUnsaved={heldUnsaved}
        onEditHeld={onEditHeld}
        onSendHeld={onSendHeld}
        onRemoveHeld={onRemoveHeld}
        queuedMessages={queuedMessages}
        editingQueuedId={editingQueuedId}
        beginQueuedEdit={beginQueuedEdit}
        endQueuedEdit={endQueuedEdit}
        commitQueuedEdit={commitQueuedEdit}
        onCancelQueued={onCancelQueued}
        onEditQueued={onEditQueued}
        onRemoveQueued={onRemoveQueued}
        onSendQueuedNow={onSendQueuedNow}
        onInterruptQueued={onInterruptQueued}
        stashMenuOpen={stashMenuOpen}
      />

      {/* One card, text first under it: single-surface wrapper + control row ported from paseo composer/input/input.tsx (Apache-2.0) and t3code ThreadComposer.tsx (MIT). */}
      <div className={cn("mx-auto flex w-full max-w-[780px] flex-col", desktop ? "px-4 pb-3 pt-1" : "px-3 py-2")}>
        <input
          ref={fileInputRef}
          type="file"
          accept={attachAccept}
          multiple
          aria-label={attachTitle ?? "Attach files"}
          className="hidden"
          onChange={handleFileChange}
          data-testid={fileInputTestId}
        />

        <div
          data-slot="composer-host"
          data-chat-composer-surface=""
          data-chat-composer-main-surface=""
          className={cn(
            "relative composer-tiptap border border-chat-composer-border bg-chat-composer-surface shadow-sm transition-colors focus-within:border-chat-foreground-secondary/70",
            desktop ? "rounded-2xl" : "rounded-[20px]",
          )}
        >
          {cardHeader}
          {controlNotice !== null && (
            <p
              data-testid="composer-control-notice"
              data-status={controlNotice.status}
              role="status"
              aria-live="polite"
              className="px-3 pt-2 text-xs text-chat-foreground-secondary"
            >
              {controlNotice.message}
            </p>
          )}
          <ComposerSuggestionMenus
            slashVisible={slashVisible}
            slashOptions={slashOptions}
            slashIndex={slashIndex}
            insertSlash={insertSlash}
            chipMenu={chipMenu}
            insertChip={insertChip}
          />
          <ComposerStashMenu open={stashMenuOpen} stashes={stashes} onRestore={restoreStash} onForget={forgetStash} />
          <textarea
            ref={textareaRef}
            data-testid={inputTestId}
            rows={1}
            value={text}
            disabled={disabled}
            placeholder={placeholder}
            aria-label={textareaLabel}
            aria-controls={slashVisible ? "composer-slash-list" : undefined}
            aria-expanded={slashVisible || undefined}
            aria-autocomplete={slashVisible ? "list" : undefined}
            enterKeyHint={coarsePointer() ? "enter" : "send"}
            autoComplete="off"
            inputMode="text"
            onChange={(event) => {
              partialSpanRef.current = null;
              resetSlashDismissed();
              recallRef.current = recallRef.current.index >= 0 && event.target.value === recallRef.current.recalled
                ? recallRef.current
                : INITIAL_RECALL;
              setText(event.target.value);
              rememberCaret(event.currentTarget);
            }}
            onSelect={(event) => rememberCaret(event.currentTarget)}
            onKeyUp={(event) => rememberCaret(event.currentTarget)}
            onClick={(event) => rememberCaret(event.currentTarget)}
            onKeyDown={handleKeyDown}
            onPaste={handlePaste}
            onDrop={handleDrop}
            onDragOver={(event) => event.preventDefault()}
            onCompositionStart={handleCompositionStart}
            onCompositionEnd={handleCompositionEnd}
            className={cn(
              "w-full resize-none bg-transparent font-sans text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none focus-visible:outline-none max-h-[220px] overflow-y-auto leading-relaxed scrollbar-sleek",
              desktop ? "min-h-10 px-4 pt-3 text-[13.5px]" : "min-h-11 px-3.5 pt-2.5 text-base",
            )}
          />
          <ComposerCitationChips text={text} onReplace={replaceCitation} />
          {cardNotice}

          <div className={cn("flex items-center justify-between gap-2", desktop ? "px-2 pb-2 pt-1" : "px-2 pb-1.5 pt-0.5")}>
            <div className={cn("flex min-w-0 flex-1 items-center", desktop ? "flex-wrap gap-1.5" : "flex-nowrap gap-1 overflow-x-auto scrollbar-none")}>
              {!stopInPrimarySlot ? stopButton : null}
              {showAttachments ? (
                <button
                  type="button"
                  data-testid={attachTestId}
                  aria-label={attachTitle ?? "Attach file"}
                  title={attachTitle ?? "Attach file"}
                  aria-busy={attaching || undefined}
                  disabled={disabled || attaching || attachDisabled}
                  onClick={() => fileInputRef.current?.click()}
                  className={toolButton}
                >
                  <Plus aria-hidden="true" className={desktop ? "size-4" : "size-5"} />
                </button>
              ) : null}
              {leftControls}
              <ComposerSessionOptions
                composerCapabilities={composerCapabilities}
                onApplyControl={onApplyControl}
                permissionControl={permissionControl}
                executionModeControl={executionModeControl}
                agentControl={agentControl}
                thinkingControl={thinkingControl}
                fastModeControl={fastModeControl}
                additionalDirsControl={additionalDirsControl}
                queueModeControl={queueModeControl}
              />
            </div>

            <div className="flex shrink-0 items-center gap-1">
              {harnessTrigger}
            <ComposerPrimaryControls
              desktop={desktop}
              disabled={disabled}
              canSubmit={canSubmit}
              answersWaitingPrompt={answersWaitingPrompt}
              showsSend={showsSend}
              showsInterrupt={showsInterrupt}
              offersQueue={offersQueue}
              offersSteer={offersSteer}
              primaryFollowUp={primaryFollowUp}
              stopInPrimarySlot={stopInPrimarySlot}
              stopButton={stopButton}
              handleSend={handleSend}
              handleQueue={handleQueue}
              handleSteer={handleSteer}
              onInterrupt={onInterrupt}
              scheduledSend={onScheduledSend !== undefined}
              scheduledSendMinutes={scheduledSendMinutes}
              onScheduledChoice={handleScheduledSend}
              dictationAvailable={dictation.available}
              dictating={dictation.dictating}
              dictationSuspended={dictationSuspended}
              toggleDictation={toggleDictation}
              showDictionaryHints={showDictionaryHints}
              onOpenHints={() => setHintsSheetOpen(true)}
              multiTargetVoice={multiTargetVoice}
              onOpenVoiceSheet={() => {
                dictation.stop();
                setVoiceSheetOpen(true);
              }}
              voiceConversation={voiceConversation}
              sendTestId={sendTestId}
              submitting={submitting}
              textEmpty={text.trim().length === 0 && attachments.length === 0 && !cardHeader}
              emptyPrimaryAction={emptyPrimaryAction}
            />
            </div>
          </div>
          {dictation.error && dictation.error.code !== "unsupported" ? (
            <p role="status" data-testid="dictation-error" className="px-2 pb-1 text-xs text-chat-foreground-secondary">
              {dictation.error.message}
            </p>
          ) : null}
          {cardOverlay}
        </div>
        {footer ? (
          <div data-testid="chat-composer-footer" className="flex min-w-0 items-center justify-between gap-3 px-2 pt-1.5 text-xs text-chat-foreground-tertiary">
            {footer}
          </div>
        ) : null}
      </div>
      {multiTargetVoice && voiceSheetOpen ? (
        <MultiTargetVoiceSheet
          open={voiceSheetOpen}
          onOpenChange={setVoiceSheetOpen}
          sessions={multiTargetVoice.sessions}
          initialSessionIds={multiTargetVoice.currentSessionId ? [multiTargetVoice.currentSessionId] : []}
          submit={multiTargetVoice.submit}
          hostStt={hostStt}
          scheduledSendMinutes={scheduledSendMinutes}
        />
      ) : null}
      {showDictionaryHints ? (
        <MobileSheet
          open={hintsSheetOpen}
          onOpenChange={setHintsSheetOpen}
          title="Dictionary hints"
          ariaLabel="Dictionary hints"
          testId="dictionary-hints-sheet"
        >
          {hintsSheetOpen ? <DictionaryHintsPanel hints={dictation.hints} onSave={dictation.setHints} /> : null}
        </MobileSheet>
      ) : null}
    </div>
  );
});

MobileChatComposer.displayName = "MobileChatComposer";

