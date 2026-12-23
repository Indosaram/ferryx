import React, { useCallback, useEffect, useImperativeHandle, useRef, useState } from "react";
import { FileText, Loader2, Plus, X } from "lucide-react";
import { cn } from "../../lib/cn";
import { desktopChatSendMode, type DesktopChatSendChoice } from "../../lib/desktopChat";
import {
  ATTACHMENT_MAX_FILES_PER_TURN,
  ATTACHMENT_MAX_FILE_BYTES,
  ATTACHMENT_MAX_TURN_BYTES,
} from "../../lib/scopedContracts";
import { CHAT_ATTACHMENTS_NOT_QUEUEABLE, type AttachmentRef } from "../../lib/supervisorChatTypes";
import type { ChatAttachment } from "./MobileChatComponents";
import { DictionaryHintsPanel, MultiTargetVoiceSheet } from "./MultiTargetVoiceSheet";
import { MobileSheet } from "./MobileSheet";
import { chatDensityClasses, useChatDensity } from "./ChatDensityContext";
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

const ALLOWED_ATTACHMENT_MEDIA_TYPES = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
  "text/plain",
  "application/pdf",
]);

type LocalStagedAttachment = {
  readonly id: string;
  readonly name: string;
  readonly mediaType: string;
  readonly sizeBytes: number;
  readonly status: "uploading" | "ready" | "error";
  readonly progress: number;
  readonly previewUrl: string | null;
  readonly ref?: AttachmentRef;
  readonly error?: string;
  readonly controller?: AbortController;
};

type MobileChatComposerFullProps = MobileChatComposerProps & {
  /** Optional direct upload hook used by `+`, drag-and-drop, and clipboard paste. */
  readonly stageAttachment?: (file: File, signal: AbortSignal) => Promise<AttachmentRef>;
  /** When true, sending with staged attachments is rejected with CHAT_ATTACHMENTS_NOT_QUEUEABLE. */
  readonly offline?: boolean;
};

function safeCreatePreviewUrl(file: File): string | null {
  if (!file.type.startsWith("image/")) return null;
  if (typeof URL === "undefined" || typeof URL.createObjectURL !== "function") return null;
  try {
    return URL.createObjectURL(file);
  } catch {
    return null;
  }
}

function safeRevokePreviewUrl(url: string | null): void {
  if (!url) return;
  if (typeof URL === "undefined" || typeof URL.revokeObjectURL !== "function") return;
  try {
    URL.revokeObjectURL(url);
  } catch {
    // ignore in non-browser test environments
  }
}

/**
 * The message box of the reference chat. The draft, its assists and the toolbar parts live in
 * `./composer/`; this component wires them to one textarea and one keydown pipeline.
 */
export const MobileChatComposer = React.forwardRef<
  MobileChatComposerHandle,
  MobileChatComposerFullProps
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
  stageAttachment,
  offline = false,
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
  stopping = false,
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
  stopTestId = "stop-button",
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
  const density = useChatDensity();
  const desktop = density === "desktop";
  const dc = chatDensityClasses(density);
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
  const [stagedItems, setStagedItems] = useState<readonly LocalStagedAttachment[]>([]);
  const [localAttachError, setLocalAttachError] = useState<string | null>(null);
  const [offlineNotice, setOfflineNotice] = useState<string | null>(null);
  const stagedItemsRef = useRef<readonly LocalStagedAttachment[]>([]);
  stagedItemsRef.current = stagedItems;
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      for (const item of stagedItemsRef.current) {
        item.controller?.abort();
        safeRevokePreviewUrl(item.previewUrl);
      }
    };
  }, []);

  const hasUploadingStaged = stagedItems.some((item) => item.status === "uploading");
  const effectiveAttaching = attaching || hasUploadingStaged;
  const effectiveAttachError = localAttachError ?? attachError;

  const removeStagedItem = useCallback((id: string) => {
    setStagedItems((current) => {
      const target = current.find((item) => item.id === id);
      if (target) {
        target.controller?.abort();
        safeRevokePreviewUrl(target.previewUrl);
      }
      return current.filter((item) => item.id !== id);
    });
    setLocalAttachError(null);
    setOfflineNotice(null);
  }, []);

  const enqueueStageFiles = useCallback(
    (incoming: readonly File[]) => {
      if (!stageAttachment || disabled || incoming.length === 0) return;
      setLocalAttachError(null);
      setOfflineNotice(null);
      const current = stagedItemsRef.current;
      let existingCount = current.length;
      let existingBytes = current.reduce((sum, item) => sum + item.sizeBytes, 0);

      for (const file of incoming) {
        const mime = file.type.split(";")[0]?.trim().toLowerCase() ?? "";
        if (!ALLOWED_ATTACHMENT_MEDIA_TYPES.has(mime)) {
          setLocalAttachError(`Unsupported file type "${mime || file.name}". Allowed: PNG, JPEG, WebP, plain text, or PDF.`);
          continue;
        }
        if (file.size > ATTACHMENT_MAX_FILE_BYTES) {
          setLocalAttachError(
            `"${file.name}" exceeds the ${Math.round(ATTACHMENT_MAX_FILE_BYTES / (1024 * 1024))} MB per-file limit.`,
          );
          continue;
        }
        if (existingCount + 1 > ATTACHMENT_MAX_FILES_PER_TURN) {
          setLocalAttachError(`You can attach up to ${ATTACHMENT_MAX_FILES_PER_TURN} files per turn.`);
          break;
        }
        if (existingBytes + file.size > ATTACHMENT_MAX_TURN_BYTES) {
          setLocalAttachError(
            `Total attachments exceed the ${Math.round(ATTACHMENT_MAX_TURN_BYTES / (1024 * 1024))} MB per-turn limit.`,
          );
          continue;
        }
        existingCount += 1;
        existingBytes += file.size;
        const id = `stage-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
        const controller = new AbortController();
        const previewUrl = safeCreatePreviewUrl(file);
        const pending: LocalStagedAttachment = {
          id,
          name: file.name,
          mediaType: mime,
          sizeBytes: file.size,
          status: "uploading",
          progress: 15,
          previewUrl,
          controller,
        };
        setStagedItems((prev) => [...prev, pending]);
        stageAttachment(file, controller.signal).then(
          (receipt) => {
            if (!mountedRef.current || controller.signal.aborted) {
              safeRevokePreviewUrl(previewUrl);
              return;
            }
            setStagedItems((prev) =>
              prev.map((item) =>
                item.id === id
                  ? { ...item, status: "ready", progress: 100, ref: receipt, controller: undefined }
                  : item,
              ),
            );
          },
          (error: unknown) => {
            if (!mountedRef.current || controller.signal.aborted) {
              safeRevokePreviewUrl(previewUrl);
              return;
            }
            const message = error instanceof Error ? error.message : "Failed to stage attachment.";
            setLocalAttachError(message);
            setStagedItems((prev) =>
              prev.map((item) =>
                item.id === id ? { ...item, status: "error", progress: 0, error: message, controller: undefined } : item,
              ),
            );
          },
        );
      }
    },
    [disabled, stageAttachment],
  );

  const onComposerFileChange = useCallback(
    (event: React.ChangeEvent<HTMLInputElement>) => {
      if (stageAttachment) {
        const files = event.target.files ? Array.from(event.target.files) : [];
        if (files.length > 0) enqueueStageFiles(files);
        event.target.value = "";
        return;
      }
      handleFileChange(event);
    },
    [enqueueStageFiles, handleFileChange, stageAttachment],
  );

  const onComposerPaste = useCallback(
    (event: React.ClipboardEvent<HTMLTextAreaElement>) => {
      if (stageAttachment) {
        const files: File[] = [];
        for (const item of Array.from(event.clipboardData?.items ?? [])) {
          if (item.kind === "file") {
            const file = item.getAsFile();
            if (file && file.type.startsWith("image/")) files.push(file);
          }
        }
        if (files.length > 0) {
          event.preventDefault();
          enqueueStageFiles(files);
          return;
        }
      }
      handlePaste(event);
    },
    [enqueueStageFiles, handlePaste, stageAttachment],
  );

  const onComposerDrop = useCallback(
    (event: React.DragEvent<HTMLTextAreaElement>) => {
      if (stageAttachment) {
        const files = Array.from(event.dataTransfer?.files ?? []);
        if (files.length > 0) {
          event.preventDefault();
          enqueueStageFiles(files);
          return;
        }
      }
      handleDrop(event);
    },
    [enqueueStageFiles, handleDrop, stageAttachment],
  );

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
    if (disabled || effectiveAttaching || submitDisabled || submitting || isPromptTooLong(textRef.current)) return;
    const trimmed = text.trim();
    if (!trimmed) return;
    if (offline && (stagedItemsRef.current.length > 0 || attachments.length > 0)) {
      setOfflineNotice(
        `${CHAT_ATTACHMENTS_NOT_QUEUEABLE}: Attachments can't be queued while offline. Your draft and attachments are kept.`,
      );
      return;
    }
    if (editingQueuedRef.current !== null) {
      // Enter while a queued message is open in the composer saves it in place.
      commitQueuedEdit();
      return;
    }
    const readyRefs = stagedItemsRef.current
      .filter((item): item is LocalStagedAttachment & { readonly ref: AttachmentRef } => item.status === "ready" && item.ref !== undefined)
      .map((item) => item.ref);
    const consumed = readyRefs.length > 0 ? onSend(trimmed, readyRefs) : onSend(trimmed);
    if (consumed === false) return;
    // The owner keeps the sent text until the host acknowledges it, so a failed send puts it
    // back; the field itself clears the moment the send goes out.
    setOfflineNotice(null);
    setLocalAttachError(null);
    setStagedItems((current) => {
      for (const item of current) safeRevokePreviewUrl(item.previewUrl);
      return [];
    });
    recallRef.current = INITIAL_RECALL;
    setText("");
    if (textareaRef.current) {
      textareaRef.current.style.height = "36px";
    }
  }, [attachments.length, commitQueuedEdit, disabled, effectiveAttaching, submitDisabled, submitting, editingQueuedRef, offline, recallRef, text, textRef, textareaRef, onSend, setText]);

  const handleScheduledSend = useCallback((choice: DesktopChatSendChoice) => {
    if (!onScheduledSend || disabled || effectiveAttaching || submitDisabled || submitting || isPromptTooLong(textRef.current)) return;
    const trimmed = textRef.current.trim();
    if (!trimmed) return;
    if (offline && (stagedItemsRef.current.length > 0 || attachments.length > 0)) {
      setOfflineNotice(
        `${CHAT_ATTACHMENTS_NOT_QUEUEABLE}: Attachments can't be queued while offline. Your draft and attachments are kept.`,
      );
      return;
    }
    const consumed = onScheduledSend(trimmed, desktopChatSendMode(choice, Date.now(), scheduledSendMinutes), choice);
    if (consumed === false) return;
    setOfflineNotice(null);
    setLocalAttachError(null);
    setStagedItems((current) => {
      for (const item of current) safeRevokePreviewUrl(item.previewUrl);
      return [];
    });
    recallRef.current = INITIAL_RECALL;
    clearSentField();
  }, [attachments.length, clearSentField, disabled, effectiveAttaching, offline, onScheduledSend, recallRef, scheduledSendMinutes, submitDisabled, submitting, textRef]);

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

  const canSubmit = text.trim().length > 0 && !disabled && !effectiveAttaching && !submitDisabled && !submitting && !isPromptTooLong(text);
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

  const toolButton = composerToolButtonClass(density);
  const stopButton = isRunning && !showsInterrupt ? <ComposerStopButton stopArmed={stopArmed} handleStop={handleStop} density={density} stopping={stopping} testId={stopTestId} /> : null;
  const sessionOptions = (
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
  );

  return (
    <div
      data-testid="mobile-chat-composer"
      data-chat-composer-form=""
      className={cn(dc.composerForm, className)}
    >
      <ComposerQueueTray
        text={text}
        draftUnsaved={draftUnsaved}
        warning={warning}
        warningAction={warningAction}
        attachError={effectiveAttachError}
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
      <div className={dc.composerInner}>
        <input
          ref={fileInputRef}
          type="file"
          accept={attachAccept}
          multiple
          aria-label={attachTitle ?? "Attach files"}
          className="hidden"
          onChange={onComposerFileChange}
          data-testid={fileInputTestId}
        />

        {offlineNotice !== null && (
          <div
            data-testid="chat-attachments-not-queueable"
            role="status"
            aria-live="polite"
            className="mb-1.5 rounded-lg border border-chat-border bg-chat-surface-raised px-3 py-1.5 text-xs text-chat-danger"
          >
            {offlineNotice}
          </div>
        )}

        {stagedItems.length > 0 && (
          <ul
            data-testid="staged-attachments-list"
            aria-label="Staged attachments"
            className="mb-1.5 flex flex-wrap gap-2"
          >
            {stagedItems.map((item) => {
              const isImage = item.mediaType.startsWith("image/");
              return (
                <li
                  key={item.id}
                  data-testid={`staged-attachment-${item.id}`}
                  className="flex h-11 max-w-[220px] items-center gap-2 rounded-lg border border-chat-border bg-chat-surface py-1 pl-1 pr-1.5"
                >
                  {isImage && item.previewUrl ? (
                    <img
                      data-testid={`staged-attachment-thumbnail-${item.id}`}
                      src={item.previewUrl}
                      alt={item.name}
                      className="size-8 shrink-0 rounded object-cover"
                    />
                  ) : (
                    <span className="flex size-8 shrink-0 items-center justify-center rounded bg-chat-surface-raised text-chat-foreground-secondary">
                      <FileText aria-hidden="true" className="size-4" />
                    </span>
                  )}
                  <div className="min-w-0 flex-1">
                    <div className="truncate text-xs font-medium text-chat-foreground">{item.name}</div>
                    {item.status === "uploading" ? (
                      <div
                        role="progressbar"
                        aria-label={`Uploading ${item.name}`}
                        aria-valuenow={item.progress}
                        aria-valuemin={0}
                        aria-valuemax={100}
                        data-testid={`staged-attachment-progress-${item.id}`}
                        className="mt-0.5 flex items-center gap-1 text-[11px] text-chat-foreground-secondary"
                      >
                        <Loader2 aria-hidden="true" className="size-3 animate-spin" />
                        <span>{item.progress}%</span>
                      </div>
                    ) : item.status === "error" ? (
                      <div className="truncate text-[11px] text-chat-danger">{item.error ?? "Upload failed"}</div>
                    ) : (
                      <div className="truncate text-[11px] text-chat-foreground-secondary">Ready</div>
                    )}
                  </div>
                  <button
                    type="button"
                    data-testid={
                      item.status === "uploading"
                        ? `cancel-staged-attachment-${item.id}`
                        : `remove-staged-attachment-${item.id}`
                    }
                    aria-label={
                      item.status === "uploading" ? `Cancel upload ${item.name}` : `Remove ${item.name}`
                    }
                    onClick={() => removeStagedItem(item.id)}
                    className="flex size-6 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    <X aria-hidden="true" className="size-3.5" />
                  </button>
                </li>
              );
            })}
          </ul>
        )}

        <div
          data-slot="composer-host"
          data-chat-composer-surface=""
          data-chat-composer-main-surface=""
          className={cn(
            "relative composer-tiptap border border-chat-composer-border bg-chat-composer-surface shadow-sm transition-colors focus-within:border-chat-foreground-secondary/70",
            dc.composerSurface,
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
            onPaste={onComposerPaste}
            onDrop={onComposerDrop}
            onDragOver={(event) => event.preventDefault()}
            onCompositionStart={handleCompositionStart}
            onCompositionEnd={handleCompositionEnd}
            className={cn(
              "w-full resize-none bg-transparent font-sans text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none focus-visible:outline-none max-h-[220px] overflow-y-auto leading-relaxed scrollbar-sleek",
              dc.input,
            )}
          />
          <ComposerCitationChips text={text} onReplace={replaceCitation} />
          {cardNotice}

          <div className={cn("flex items-center justify-between gap-2", dc.composerControlsRow)}>
            <div className={cn("flex", dc.composerLeftGroup)}>
              {!stopInPrimarySlot ? stopButton : null}
              {showAttachments ? (
                <button
                  type="button"
                  data-testid={attachTestId}
                  aria-label={attachTitle ?? "Attach file"}
                  title={attachTitle ?? "Attach file"}
                  aria-busy={effectiveAttaching || undefined}
                  disabled={disabled || effectiveAttaching || attachDisabled}
                  onClick={() => fileInputRef.current?.click()}
                  className={toolButton}
                >
                  <Plus aria-hidden="true" className={dc.composerIcon} />
                </button>
              ) : null}
              {leftControls}
              {!desktop ? sessionOptions : null}
            </div>

            <div className={cn("flex", dc.composerRightGroup)}>
              {desktop ? sessionOptions : null}
              {harnessTrigger}
              <ComposerPrimaryControls
                density={density}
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

