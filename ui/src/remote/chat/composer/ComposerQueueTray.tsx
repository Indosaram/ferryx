import React, { useCallback, useMemo, useState } from "react";
import {
  AlertCircle,
  ArrowUp,
  Check,
  ChevronDown,
  CornerDownRight,
  FileText,
  Loader2,
  Pencil,
  Quote,
  RotateCcw,
  Square,
  Trash2,
  X,
} from "lucide-react";
import { cn } from "../../../lib/cn";
import { chatDensityClasses, useChatDensity } from "../ChatDensityContext";
import type { HeldMessage } from "../referenceQueue";
import type { ScheduledSendRow } from "../scheduledSendQueue";
import { queueReasonHold } from "../../../lib/queueReasons";
import { localized, tr } from "../../../mail/app/i18n/language";
import type { ReferenceFileReceipt } from "../referenceTypes";
import { isImeConfirmingKey } from "../imeKeys";
import { isPromptTooLong, promptLengthMessage } from "./composerLimits";
import { citationMarkdown } from "./chips";
import { unescapeMarkdownText } from "./markdown";
import { formatFileSize, heldName } from "./composerText";
import type { StashedPrompt } from "./promptStash";

export interface ComposerQueueTrayProps {
  readonly text: string;
  readonly draftUnsaved: boolean;
  readonly warning: string | null;
  readonly warningAction: { readonly label: string; readonly onAction: () => void } | null;
  readonly attachError: string | null;
  readonly attachments: readonly ReferenceFileReceipt[];
  readonly attachmentPreviewUrl?: (receipt: ReferenceFileReceipt) => string | null;
  readonly onRemoveAttachment?: (attachmentId: string) => void;
  readonly heldMessages: readonly HeldMessage[];
  readonly heldSendingIds: readonly string[];
  readonly heldUnsaved: boolean;
  readonly onEditHeld?: (id: string, text: string) => void;
  readonly onSendHeld?: (id: string) => void;
  readonly onRemoveHeld?: (id: string) => void;
  readonly queuedMessages: readonly ScheduledSendRow[];
  readonly editingQueuedId: string | null;
  readonly beginQueuedEdit: (messageId: string, messageText: string) => void;
  readonly endQueuedEdit: (restoreDraft: boolean) => void;
  readonly commitQueuedEdit: () => void;
  readonly onCancelQueued?: (id: string) => void;
  readonly onEditQueued?: (id: string, text: string) => void;
  readonly onRemoveQueued?: (id: string) => void;
  readonly onSendQueuedNow?: (id: string) => void;
  readonly onRetryQueued?: (id: string) => void;
  readonly onInterruptQueued?: (id: string) => void;
  /** The stash list is drawn inside the card, but an open one keeps the tray's scroll region. */
  readonly stashMenuOpen: boolean;
}

const TRAY_COPY = localized({
  en: {
    state: { queued: "Queued", sending: "Sending", unknown: "Not confirmed", failed: "Not sent" } as Record<ScheduledSendRow["state"], string>,
    removeStaged: "Remove staged file ",
    saveQueued: "Save queued message ",
    cancelEditQueued: "Cancel editing queued message ",
    retryQueued: "Retry unconfirmed message ",
    sendQueuedNow: "Send queued message now ",
    interruptQueued: "Interrupt for queued message ",
    editQueued: "Edit queued message ",
    removeQueued: "Remove queued message ",
    discardQueued: "Discard queued message ",
    cancelQueued: "Cancel queued message ",
    heldMessages: "Held messages",
    heldUnsaved: "Held here — this device could not save them. Send or remove one yourself.",
    heldSaved: "Held until you send them. Nothing is sent on its own.",
    editHeld: "Edit held message ",
    sendHeld: "Send held message ",
    removeHeld: "Remove held message ",
  },
  ko: {
    state: { queued: "대기 중", sending: "보내는 중", unknown: "확인 안 됨", failed: "보내지 못함" },
    removeStaged: "첨부 파일 제거 ",
    saveQueued: "대기 메시지 저장 ",
    cancelEditQueued: "대기 메시지 편집 취소 ",
    retryQueued: "확인 안 된 메시지 다시 보내기 ",
    sendQueuedNow: "대기 메시지 지금 보내기 ",
    interruptQueued: "중단하고 대기 메시지 보내기 ",
    editQueued: "대기 메시지 편집 ",
    removeQueued: "대기 메시지 삭제 ",
    discardQueued: "대기 메시지 버리기 ",
    cancelQueued: "대기 메시지 취소 ",
    heldMessages: "보관 중인 메시지",
    heldUnsaved: "여기에 보관 중입니다. 이 기기에 저장하지 못했으니 직접 보내거나 삭제하세요.",
    heldSaved: "보낼 때까지 보관합니다. 자동으로 보내지 않습니다.",
    editHeld: "보관 메시지 편집 ",
    sendHeld: "보관 메시지 보내기 ",
    removeHeld: "보관 메시지 삭제 ",
  },
});

/**
 * Everything waiting around the draft, above the message card: draft and lane warnings, staged
 * files, queued follow-ups and held messages. It scrolls on its own so the card never leaves the
 * screen above the keyboard.
 */
export const ComposerQueueTray: React.FC<ComposerQueueTrayProps> = ({
  text,
  draftUnsaved,
  warning,
  warningAction,
  attachError,
  attachments,
  attachmentPreviewUrl,
  onRemoveAttachment,
  heldMessages,
  heldSendingIds,
  heldUnsaved,
  onEditHeld,
  onSendHeld,
  onRemoveHeld,
  queuedMessages,
  editingQueuedId,
  beginQueuedEdit,
  endQueuedEdit,
  commitQueuedEdit,
  onCancelQueued,
  onEditQueued,
  onRemoveQueued,
  onSendQueuedNow,
  onRetryQueued,
  onInterruptQueued,
  stashMenuOpen,
}) => {
  const dc = chatDensityClasses(useChatDensity());
  const [editingHeldId, setEditingHeldId] = useState<string | null>(null);
  const [editingHeldText, setEditingHeldText] = useState("");
  // Staged files and held rows fold behind count chips so they never push the box off screen.
  const [filesOpen, setFilesOpen] = useState(false);
  const [heldOpen, setHeldOpen] = useState(false);

  const beginHeldEdit = useCallback((message: HeldMessage) => {
    setEditingHeldId(message.id);
    setEditingHeldText(message.text);
  }, []);

  const commitHeldEdit = useCallback(() => {
    if (editingHeldId === null) return;
    const trimmed = editingHeldText.trim();
    if (trimmed.length > 0) onEditHeld?.(editingHeldId, trimmed);
    setEditingHeldId(null);
    setEditingHeldText("");
  }, [editingHeldId, editingHeldText, onEditHeld]);

  const hasExtras =
    draftUnsaved ||
    warning !== null ||
    attachError !== null ||
    isPromptTooLong(text) ||
    stashMenuOpen ||
    attachments.length > 0 ||
    heldMessages.length > 0 ||
    queuedMessages.length > 0;
  if (!hasExtras) return null;
  const fileCountLabel = `${attachments.length} ${attachments.length === 1 ? "file" : "files"}`;
  const heldCountLabel = `${heldMessages.length} held`;

  return (
      <div
        data-testid="chat-composer-extras"
        className="min-h-0 shrink overflow-y-auto overscroll-contain scrollbar-sleek"
      >
      {draftUnsaved && (
        <div
          data-testid="chat-composer-draft-unsaved"
          role="status"
          className="flex items-center gap-2 px-3 pt-2 pb-1 text-xs text-chat-danger"
        >
          <AlertCircle aria-hidden="true" className="size-3.5 shrink-0" />
          <span>{tr("This draft could not be saved on this device. It stays here until you send it.", "이 초안을 이 기기에 저장하지 못했습니다. 보낼 때까지 여기에 남아 있습니다.")}</span>
        </div>
      )}
      {warning !== null && (
        <div
          data-testid="chat-composer-warning"
          role="status"
          aria-live="polite"
          className="flex items-center gap-2 px-3 pt-2 pb-1 text-xs text-chat-foreground-secondary"
        >
          <span className="min-w-0 flex-1">{warning}</span>
          {warningAction !== null && (
            <button
              type="button"
              data-testid="chat-composer-warning-action"
              onClick={warningAction.onAction}
              className={cn(
                "flex shrink-0 items-center rounded-md px-3 font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                dc.trayActionButton,
              )}
            >
              {warningAction.label}
            </button>
          )}
        </div>
      )}
      {attachError !== null && (
        <div
          data-testid="chat-composer-attach-error"
          role="alert"
          className="flex items-center gap-2 px-3 pt-2 pb-1 text-xs text-chat-danger"
        >
          <span>{attachError}</span>
        </div>
      )}
      {isPromptTooLong(text) && (
        <p
          data-testid="chat-composer-length-error"
          role="alert"
          className="px-3 pt-2 pb-1 text-xs text-chat-danger"
        >
          {promptLengthMessage(text)}
        </p>
      )}
      {(attachments.length > 0 || heldMessages.length > 0) && (
        <div className="flex items-center gap-2 px-3 pt-2 pb-1">
          {attachments.length > 0 && (
            <button
              type="button"
              data-testid="chat-composer-files-toggle"
              aria-expanded={filesOpen}
              aria-controls="chat-composer-attachments"
              onClick={() => setFilesOpen((open) => !open)}
              className={cn(
                "flex items-center gap-1.5 rounded-full border border-chat-border bg-chat-surface px-3 text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                dc.trayActionButton,
              )}
            >
              <FileText aria-hidden="true" className="size-4" />
              <span>{fileCountLabel}</span>
              <ChevronDown aria-hidden="true" className={cn("size-4 transition-transform motion-reduce:transition-none", filesOpen && "rotate-180")} />
            </button>
          )}
          {heldMessages.length > 0 && (
            <button
              type="button"
              data-testid="chat-composer-held-toggle"
              aria-expanded={heldOpen || editingHeldId !== null}
              aria-controls="chat-composer-held"
              onClick={() => setHeldOpen((open) => !open)}
              className={cn(
                "flex items-center gap-1.5 rounded-full border border-chat-border bg-chat-surface px-3 transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                dc.trayActionButton,
                heldUnsaved ? "text-chat-danger" : "text-chat-foreground",
              )}
            >
              <span>{heldCountLabel}</span>
              <ChevronDown aria-hidden="true" className={cn("size-4 transition-transform motion-reduce:transition-none", (heldOpen || editingHeldId !== null) && "rotate-180")} />
            </button>
          )}
        </div>
      )}
      {attachments.length > 0 && (
        <div
          id="chat-composer-attachments"
          data-testid="chat-composer-attachments"
          hidden={!filesOpen}
          className={cn("flex items-center gap-2 px-3 pt-2 pb-1 overflow-x-auto scrollbar-none", !filesOpen && "hidden")}
        >
          {attachments.map((att) => {
            const id = att.receipt.attachmentId;
            const url = att.receipt.mediaType.startsWith("image/") ? (attachmentPreviewUrl?.(att) ?? null) : null;
            const isImage = att.receipt.mediaType.startsWith("image/");
            return (
              <div
                key={id}
                data-testid={`attachment-preview-${id}`}
                className={cn(
                  "group relative flex shrink-0",
                  isImage
                    ? "size-16 overflow-hidden rounded-lg border border-chat-border bg-chat-surface"
                    : "max-w-[15rem] items-center gap-2 rounded-lg border border-chat-border bg-chat-surface p-1.5 pr-1",
                )}
              >
                {isImage && url !== null ? (
                  <img
                    data-testid={`attachment-thumbnail-${id}`}
                    src={url}
                    alt={att.displayName}
                    loading="lazy"
                    className="size-full object-cover"
                  />
                ) : isImage ? (
                  // The name sits below the remove button and is cut at its end, never at its start.
                  <div className="flex size-full min-w-0 items-end px-1 pb-1 pt-6 text-[11px] leading-tight text-chat-foreground-secondary">
                    <span className="block w-full truncate" title={att.displayName}>
                      {att.displayName}
                    </span>
                  </div>
                ) : (
                  <>
                    <div className="flex size-8 items-center justify-center rounded bg-chat-surface-raised text-chat-foreground-secondary">
                      <FileText className="size-4" aria-hidden="true" />
                    </div>
                    <div className="flex min-w-0 flex-1 flex-col">
                      <span className="truncate text-xs font-mono font-medium text-chat-foreground">
                        {att.displayName}
                      </span>
                      <span className="truncate text-xs font-mono text-chat-foreground-secondary">
                        {formatFileSize(att.receipt.sizeBytes)} · {att.mentionText.trim()}
                      </span>
                    </div>
                  </>
                )}
                <button
                  type="button"
                  data-testid={`remove-attachment-${id}`}
                  aria-label={TRAY_COPY.removeStaged + att.displayName}
                  onClick={() => onRemoveAttachment?.(id)}
                  className={cn(
                    "flex shrink-0 items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                    dc.trayIconButton,
                    isImage && "absolute right-1 top-1 bg-chat-screen/80",
                  )}
                >
                  <X className="size-4" aria-hidden="true" />
                </button>
              </div>
            );
          })}
        </div>
      )}
      {queuedMessages.length > 0 && (
        <div data-testid="queued-follow-up-list" className="flex flex-col gap-1 px-3 pt-2 pb-1 border-b border-chat-border">
          {queuedMessages.map((message) => {
            const waiting = message.state === "queued";
            // An unconfirmed or failed message stays until the person decides on it.
            const settled = message.state === "unknown" || message.state === "failed";
            const editingThis = editingQueuedId === message.id;
            const rowLabel = heldName(message.text);
            return (
              <div
                key={message.id}
                data-testid={`queued-follow-up-${message.id}`}
                className={cn("flex flex-wrap items-center gap-x-2 gap-y-1 rounded-lg border py-1 pl-2 pr-0.5", editingThis ? "border-chat-foreground-secondary" : "border-transparent")}
              >
                <span className="min-w-[140px] flex-1 truncate text-xs text-chat-foreground">{message.text}</span>
                <span className="shrink-0 text-xs text-chat-foreground-secondary">
                  {(waiting && queueReasonHold(message.reason)) || TRAY_COPY.state[message.state]}
                </span>
                <span className="ml-auto flex shrink-0 items-center gap-0.5">
                  {editingThis ? (
                    <>
                      <button
                        type="button"
                        data-testid={`queued-follow-up-save-${message.id}`}
                        aria-label={TRAY_COPY.saveQueued + rowLabel}
                        disabled={!waiting}
                        onClick={commitQueuedEdit}
                        className={cn("flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                      >
                        <Check aria-hidden="true" className="size-4" />
                      </button>
                      <button
                        type="button"
                        data-testid={`queued-follow-up-cancel-edit-${message.id}`}
                        aria-label={TRAY_COPY.cancelEditQueued + rowLabel}
                        onClick={() => endQueuedEdit(true)}
                        className={cn("flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-danger focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                      >
                        <X aria-hidden="true" className="size-4" />
                      </button>
                    </>
                  ) : (
                    <>
                      {message.state === "unknown" && onRetryQueued && (
                        <button
                          type="button"
                          data-testid={`queued-follow-up-retry-${message.id}`}
                          aria-label={TRAY_COPY.retryQueued + rowLabel}
                          onClick={() => onRetryQueued(message.id)}
                          className={cn("flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                        >
                          <RotateCcw aria-hidden="true" className="size-4" />
                        </button>
                      )}
                      {waiting && onSendQueuedNow && (
                        <button
                          type="button"
                          data-testid={`queued-follow-up-send-now-${message.id}`}
                          aria-label={TRAY_COPY.sendQueuedNow + rowLabel}
                          onClick={() => onSendQueuedNow(message.id)}
                          className={cn("flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                        >
                          <CornerDownRight aria-hidden="true" className="size-4" />
                        </button>
                      )}
                      {waiting && onInterruptQueued && (
                        <button
                          type="button"
                          data-testid={`queued-follow-up-interrupt-${message.id}`}
                          aria-label={TRAY_COPY.interruptQueued + rowLabel}
                          onClick={() => onInterruptQueued(message.id)}
                          className={cn("flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                        >
                          <Square aria-hidden="true" className="size-3.5" />
                        </button>
                      )}
                      {waiting && onEditQueued && (
                        <button
                          type="button"
                          data-testid={`queued-follow-up-edit-${message.id}`}
                          aria-label={TRAY_COPY.editQueued + rowLabel}
                          onClick={() => beginQueuedEdit(message.id, message.text)}
                          className={cn("flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                        >
                          <Pencil aria-hidden="true" className="size-4" />
                        </button>
                      )}
                      {waiting && onRemoveQueued && (
                        <button
                          type="button"
                          data-testid={`queued-follow-up-remove-${message.id}`}
                          aria-label={TRAY_COPY.removeQueued + rowLabel}
                          onClick={() => onRemoveQueued(message.id)}
                          className={cn("flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-danger focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                        >
                          <Trash2 aria-hidden="true" className="size-4" />
                        </button>
                      )}
                    </>
                  )}
                  <button
                    type="button"
                    data-testid={`queued-follow-up-cancel-${message.id}`}
                    aria-label={(settled ? TRAY_COPY.discardQueued : TRAY_COPY.cancelQueued) + rowLabel}
                    disabled={!waiting && !settled}
                    onClick={() => onCancelQueued?.(message.id)}
                    className={cn("ml-2 flex shrink-0 items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-danger disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                  >
                    <X aria-hidden="true" className="size-4" />
                  </button>
                </span>
              </div>
            );
          })}
        </div>
      )}
      {heldMessages.length > 0 && (
        <div
          id="chat-composer-held"
          data-testid="chat-composer-held"
          hidden={!heldOpen && editingHeldId === null}
          role="group"
          aria-label={TRAY_COPY.heldMessages}
          className={cn("flex flex-col gap-1 px-3 pt-2 pb-1 border-b border-chat-border", !heldOpen && editingHeldId === null && "hidden")}
        >
          <span className="text-xs text-chat-foreground-secondary">
            {heldUnsaved
              ? TRAY_COPY.heldUnsaved
              : TRAY_COPY.heldSaved}
          </span>
          {heldMessages.map((message) => {
            const sending = heldSendingIds.includes(message.id);
            return (
              <div
                key={message.id}
                data-testid={`held-message-${message.id}`}
                className="flex items-center gap-2 rounded-lg border border-chat-border bg-chat-surface py-0.5 pl-3 pr-0.5"
              >
                {editingHeldId === message.id ? (
                  <input
                    data-testid={`held-message-input-${message.id}`}
                    aria-label={TRAY_COPY.editHeld + heldName(message.text)}
                    className={cn(
                      "min-w-0 flex-1 rounded-md border border-chat-border bg-chat-screen px-2 py-1 text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                      dc.optionInput,
                    )}
                    value={editingHeldText}
                    disabled={sending}
                    onChange={(event) => setEditingHeldText(event.currentTarget.value)}
                    onKeyDown={(event) => {
                      if (event.key === "Enter" && !isImeConfirmingKey(event, false)) {
                        event.preventDefault();
                        commitHeldEdit();
                      }
                    }}
                  />
                ) : (
                  <span className="min-w-0 flex-1 whitespace-pre-wrap break-words text-sm text-chat-foreground">
                    {message.text}
                  </span>
                )}
                <span className="flex shrink-0 items-center gap-0.5">
                  <button
                    type="button"
                    data-testid={`held-message-send-${message.id}`}
                    aria-label={TRAY_COPY.sendHeld + heldName(message.text)}
                    disabled={sending || editingHeldId === message.id}
                    onClick={() => onSendHeld?.(message.id)}
                    className={cn("flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                  >
                    {sending ? (
                      <Loader2 aria-hidden="true" className="size-4 animate-spin motion-reduce:animate-none" />
                    ) : (
                      <ArrowUp aria-hidden="true" className="size-4" />
                    )}
                  </button>
                  <button
                    type="button"
                    data-testid={`held-message-edit-${message.id}`}
                    aria-label={TRAY_COPY.editHeld + heldName(message.text)}
                    disabled={sending}
                    onClick={() => (editingHeldId === message.id ? commitHeldEdit() : beginHeldEdit(message))}
                    className={cn("flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                  >
                    <Pencil aria-hidden="true" className="size-4" />
                  </button>
                  <button
                    type="button"
                    data-testid={`held-message-remove-${message.id}`}
                    aria-label={TRAY_COPY.removeHeld + heldName(message.text)}
                    disabled={sending}
                    onClick={() => onRemoveHeld?.(message.id)}
                    className={cn("ml-2 flex items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-danger disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", dc.trayIconButton)}
                  >
                    <Trash2 aria-hidden="true" className="size-4" />
                  </button>
                </span>
              </div>
            );
          })}
        </div>
      )}
      </div>
  );
};

/** The stash list (mod+S with more than one stashed prompt), drawn inside the card. */
export const ComposerStashMenu: React.FC<{
  readonly open: boolean;
  readonly stashes: readonly StashedPrompt[];
  readonly onRestore: (entry: StashedPrompt) => void;
  readonly onForget: (id: string) => void;
}> = ({ open, stashes, onRestore, onForget }) => {
  const dc = chatDensityClasses(useChatDensity());
  if (!open || stashes.length === 0) return null;
  return (
            <div
              data-testid="composer-stash-menu"
              role="menu"
              aria-label={tr("Stashed prompts", "임시 저장한 프롬프트")}
              className="flex flex-col gap-1 px-2 pt-2"
            >
              {stashes.map((entry) => (
                <div key={entry.id} role="none" className="flex items-center gap-1">
                  <button
                    type="button"
                    role="menuitem"
                    data-testid={`composer-stash-restore-${entry.id}`}
                    onClick={() => onRestore(entry)}
                    className={cn(
                      "flex min-w-0 flex-1 items-center gap-2 rounded-md px-2 text-left text-chat-foreground hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                      dc.suggestionRow,
                    )}
                  >
                    <span className="min-w-0 flex-1 truncate">{heldName(entry.text)}</span>
                    {entry.attachmentNames.length > 0 && (
                      <span className="shrink-0 text-xs text-chat-foreground-secondary">
                        {entry.attachmentNames.length} {entry.attachmentNames.length === 1 ? "file" : "files"}
                      </span>
                    )}
                  </button>
                  <button
                    type="button"
                    data-testid={`composer-stash-remove-${entry.id}`}
                    aria-label={"Remove stashed prompt " + heldName(entry.text)}
                    onClick={() => onForget(entry.id)}
                    className={cn(
                      "flex shrink-0 items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-danger focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                      dc.trayIconButton,
                    )}
                  >
                    <Trash2 aria-hidden="true" className="size-4" />
                  </button>
                </div>
              ))}
            </div>
  );
};

/** Citation chips in the draft: readable markdown with the comment as the link title. */
export const ComposerCitationChips: React.FC<{
  readonly text: string;
  /** Replace one citation's markdown span in the draft. */
  readonly onReplace: (start: number, end: number, insertion: string) => void;
}> = ({ text, onReplace }) => {
  const dc = chatDensityClasses(useChatDensity());
  const [citationEdit, setCitationEdit] = useState<{ index: number; comment: string } | null>(null);
  const citationSpans = useMemo(() => {
    const spans: { start: number; end: number; label: string; preview: string; text: string; messageId: string; comment: string }[] = [];
    // The label is escape-aware: a quote holding `]` or an encoded line break is still one label.
    const pattern = /\[((?:\\.|[^\\\]\n])*)\]\(ferryx:\/\/cite\/([^)\s]+)(?:\s+"([^"]*)")?\)/g;
    let match = pattern.exec(text);
    while (match !== null) {
      // The whole quote is in the label; the chip row shows its first line only.
      const quoted = unescapeMarkdownText(match[1]);
      spans.push({
        start: match.index,
        end: match.index + match[0].length,
        label: match[1],
        preview: quoted.split("\n")[0] ?? "",
        text: quoted,
        messageId: decodeURIComponent(match[2]),
        comment: match[3] ?? "",
      });
      match = pattern.exec(text);
    }
    return spans;
  }, [text]);

  const saveCitationComment = useCallback(() => {
    if (citationEdit === null) return;
    const span = citationSpans[citationEdit.index];
    if (span) {
      const comment = citationEdit.comment.trim();
      const next = citationMarkdown(
        { messageId: span.messageId, text: span.text },
        comment,
      );
      onReplace(span.start, span.end, next);
    }
    setCitationEdit(null);
  }, [citationEdit, citationSpans, onReplace]);

  if (citationSpans.length === 0) return null;
  return (
            <div data-testid="composer-citations" className="flex flex-col gap-1 px-3 pt-1">
              {citationSpans.map((span, index) => (
                <div
                  key={`${span.start}-${span.messageId}`}
                  data-testid={`composer-citation-${index}`}
                  className="flex items-center gap-1 rounded-lg border border-chat-border bg-chat-surface px-2 py-0.5"
                >
                  <Quote aria-hidden="true" className="size-3.5 shrink-0 text-chat-foreground-secondary" />
                  <span className="min-w-0 flex-1 truncate text-xs text-chat-foreground">
                    {citationEdit !== null && citationEdit.index === index ? citationEdit.comment : span.comment.length > 0 ? span.comment : span.preview}
                  </span>
                  {citationEdit !== null && citationEdit.index === index ? (
                    <input
                      data-testid={`citation-comment-input-${index}`}
                      aria-label={tr("Citation comment", "인용 코멘트")}
                      autoFocus
                      value={citationEdit.comment}
                      onChange={(event) => setCitationEdit({ index, comment: event.currentTarget.value })}
                      onKeyDown={(event) => {
                        if (event.key === "Enter" && !isImeConfirmingKey(event, false)) {
                          event.preventDefault();
                          saveCitationComment();
                        }
                        if (event.key === "Escape") setCitationEdit(null);
                      }}
                      className={cn(
                        "min-w-0 flex-1 rounded-md border border-chat-border bg-chat-screen px-1.5 text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                        dc.optionInput,
                      )}
                    />
                  ) : null}
                  {citationEdit !== null && citationEdit.index === index ? (
                    <button
                      type="button"
                      data-testid={`citation-comment-save-${index}`}
                      aria-label={tr("Save citation comment", "인용 코멘트 저장")}
                      onClick={saveCitationComment}
                      className={cn(
                        "flex shrink-0 items-center justify-center rounded-md text-chat-foreground-secondary hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                        dc.trayIconButton,
                      )}
                    >
                      <Check aria-hidden="true" className="size-3.5" />
                    </button>
                  ) : (
                    <button
                      type="button"
                      data-testid={`citation-comment-edit-${index}`}
                      aria-label={span.comment.length > 0 ? tr("Edit citation comment", "인용 코멘트 편집") : tr("Add citation comment", "인용 코멘트 추가")}
                      onClick={() => setCitationEdit({ index, comment: span.comment })}
                      className={cn(
                        "flex shrink-0 items-center justify-center rounded-md text-chat-foreground-secondary hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                        dc.trayIconButton,
                      )}
                    >
                      <Pencil aria-hidden="true" className="size-3.5" />
                    </button>
                  )}
                </div>
              ))}
            </div>
  );
};
