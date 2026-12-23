// The supervisor chat's message box, after GOAT's V1ThreadComposer: one 14px-rounded box with staged
// images as chips above the text, then a footer of attach, access mode, a spacer, the model chip
// with its effort, dictation and one round primary button that morphs Live -> Send -> sending.
// Below 560px of box width the mode and effort controls go icon-only; below 420px the model label
// hides too (GOAT's composer-surface container queries).
import { ArrowUp, Gauge, Infinity as InfinityIcon, Loader2, Mic, Plus, Shield, ShieldAlert, Square, X } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import {
  ATTACHMENT_MAX_FILES_PER_TURN,
  ATTACHMENT_MAX_FILE_BYTES,
  ATTACHMENT_MAX_TURN_BYTES,
} from "../../lib/scopedContracts";
import {
  CHAT_ATTACHMENTS_NOT_QUEUEABLE,
  MAX_TURN_IMAGE_BYTES,
  MAX_TURN_IMAGES,
  type AttachmentRef,
  type HarnessModelView,
  type HarnessView,
  type PermissionMode,
} from "../../lib/supervisorChatTypes";
import { readModelFavorites, writeModelFavorites } from "../../lib/supervisorHarnessSetting";
import { isImageFile } from "../../remote/chat/composer/composerLimits";
import { isImeConfirmingKey } from "../../remote/chat/imeKeys";
import { useMultiDictation } from "../../remote/chat/useMultiDictation";
import { effortLabel, SupervisorModelPicker } from "./SupervisorModelPicker";

const MODE_ICON_ONLY_BELOW_PX = 560;
const MODEL_ICON_ONLY_BELOW_PX = 420;

const ACCESS_MODES: Record<PermissionMode, { readonly label: string; readonly description: string }> = {
  supervised: { label: "Supervised", description: "Ask before commands and file changes." },
  full_access: { label: "Full access", description: "Allow commands and edits without prompts." },
  auto: { label: "Auto", description: "Approve routine actions; ask before others." },
  plan: { label: "Plan", description: "Plan only; change nothing." },
};
const OFFERED_ACCESS_MODES: readonly PermissionMode[] = ["supervised", "full_access"];

/** The models a harness offers; a harness that lists none offers its default model. */
export function harnessModels(harness: HarnessView | null): readonly HarnessModelView[] {
  if (!harness) return [];
  if (harness.models && harness.models.length > 0) return harness.models;
  return harness.defaultModel ? [{ id: harness.defaultModel, name: harness.defaultModel }] : [];
}

/**
 * The effort the next reply runs at: the picked one when the model offers it, else the model's
 * default, else its middle level; null for a model without effort levels. Shown and sent alike.
 */
export function resolveEffort(model: HarnessModelView | null, picked: string | null): string | null {
  const efforts = model?.efforts ?? [];
  if (efforts.length === 0) return null;
  if (picked && efforts.includes(picked)) return picked;
  if (model?.defaultEffort && efforts.includes(model.defaultEffort)) return model.defaultEffort;
  return efforts[Math.floor((efforts.length - 1) / 2)] ?? null;
}

const ALLOWED_ATTACHMENT_MEDIA_TYPES = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
  "text/plain",
  "application/pdf",
]);

/** An image staged in the composer: the file and an object URL for its preview chip. */
export type StagedImage = {
  readonly id: string;
  readonly file: File;
  readonly url: string;
  readonly ref?: AttachmentRef;
  readonly uploading?: boolean;
};

const MAX_IMAGE_MB = MAX_TURN_IMAGE_BYTES / (1024 * 1024);

export type SupervisorComposerProps = {
  readonly variant: "desktop" | "mobile";
  readonly draft: string;
  readonly onDraftChange: (draft: string) => void;
  readonly onSend: () => void;
  /** Images staged for the next send; the surface owns them so a send (or its retry) clears them. */
  readonly images: readonly StagedImage[];
  readonly onImagesChange: (images: readonly StagedImage[]) => void;
  /** Optional direct upload hook used by `+`, drag-and-drop, and clipboard paste. */
  readonly stageAttachment?: (file: File, signal: AbortSignal) => Promise<AttachmentRef>;
  /** When true, sending with attachments shows CHAT_ATTACHMENTS_NOT_QUEUEABLE without clearing draft. */
  readonly offline?: boolean;
  /** True while the active thread is streaming a live response turn. */
  readonly isStreaming?: boolean;
  /** True while a cancelTurn request is in flight for the streaming turn. */
  readonly stopping?: boolean;
  /** Called when the user clicks the inline Stop button while streaming. */
  readonly onStop?: () => void;
  readonly sending: boolean;
  /** Read-only view: nothing can be typed or sent. */
  readonly readOnly: boolean;
  /** Other reasons the draft cannot go now (no thread can be started). */
  readonly sendBlocked: boolean;
  readonly accessMode: PermissionMode;
  readonly onAccessModeChange: (mode: PermissionMode) => void;
  /** The harness the thread runs on; the composer only picks its model. */
  readonly harness: HarnessView | null;
  readonly modelId: string | null;
  readonly onModelChange: (modelId: string) => void;
  readonly effort: string | null;
  readonly onEffortChange: (effort: string) => void;
  /** The Live (voice conversation) control, shown in the primary slot while the draft is empty. */
  readonly liveAction?: ReactNode;
  /** A change (another thread) discards dictation in flight. */
  readonly dictationFence: string;
};

export function SupervisorComposer({
  variant,
  draft,
  onDraftChange,
  onSend,
  images,
  onImagesChange,
  stageAttachment,
  offline = false,
  isStreaming = false,
  stopping = false,
  onStop,
  sending,
  readOnly,
  sendBlocked,
  accessMode,
  onAccessModeChange,
  harness,
  modelId,
  onModelChange,
  effort,
  onEffortChange,
  liveAction,
  dictationFence,
}: SupervisorComposerProps) {
  const mobile = variant === "mobile";
  const boxRef = useRef<HTMLDivElement>(null);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  const composingRef = useRef(false);
  const [width, setWidth] = useState<number | null>(null);
  const [menu, setMenu] = useState<"access" | "model" | null>(null);
  const [attachNote, setAttachNote] = useState<string | null>(null);
  const [offlineNotice, setOfflineNotice] = useState<string | null>(null);
  const [favorites, setFavorites] = useState<readonly string[]>(readModelFavorites);
  const uploadControllersRef = useRef<Map<string, AbortController>>(new Map());
  const imagesRef = useRef<readonly StagedImage[]>(images);
  imagesRef.current = images;

  useEffect(() => {
    const controllers = uploadControllersRef.current;
    return () => {
      for (const controller of controllers.values()) controller.abort();
      controllers.clear();
    };
  }, []);

  useLayoutEffect(() => {
    const box = boxRef.current;
    if (!box) return;
    const measure = (next: number) => setWidth(next > 0 ? next : null);
    measure(box.getBoundingClientRect().width);
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(([entry]) => {
      if (entry) measure(entry.contentRect.width);
    });
    observer.observe(box);
    return () => observer.disconnect();
  }, []);

  useLayoutEffect(() => {
    const textarea = textareaRef.current;
    if (!textarea) return;
    textarea.style.height = "auto";
    if (textarea.scrollHeight > 0) textarea.style.height = `${textarea.scrollHeight}px`;
  }, [draft]);

  useEffect(() => {
    if (menu === null) return;
    const onPointer = (event: PointerEvent) => {
      if (!boxRef.current?.contains(event.target as Node)) setMenu(null);
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") setMenu(null);
    };
    document.addEventListener("pointerdown", onPointer);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onPointer);
      document.removeEventListener("keydown", onKey);
    };
  }, [menu]);

  const draftRef = useRef(draft);
  draftRef.current = draft;
  const appendDictation = useCallback(
    (text: string, fence: string) => {
      if (fence !== dictationFence || !text.trim()) return;
      const current = draftRef.current;
      onDraftChange(current && !/\s$/.test(current) ? `${current} ${text.trim()}` : `${current}${text.trim()}`);
    },
    [dictationFence, onDraftChange],
  );
  const dictation = useMultiDictation({
    fence: dictationFence,
    suspended: readOnly,
    onPartial: () => undefined,
    onFinal: appendDictation,
  });

  const models = useMemo(() => harnessModels(harness), [harness]);
  const model = models.find((candidate) => candidate.id === modelId) ?? null;
  const efforts = model?.efforts ?? [];
  const shownEffort = efforts.length > 1 ? resolveEffort(model, effort) : null;
  const modeIconOnly = width !== null ? width < MODE_ICON_ONLY_BELOW_PX : mobile;
  const modelIconOnly = width !== null ? width < MODEL_ICON_ONLY_BELOW_PX : mobile;
  const access = ACCESS_MODES[accessMode];
  const hasText = draft.trim().length > 0;
  const hasImages = images.length > 0;
  const hasUploading = images.some((image) => image.uploading === true);
  const imagesAccepted = model?.images === true;
  const modelName = model?.name ?? modelId ?? "This model";
  const canSend = hasText && (!hasImages || imagesAccepted) && !sending && !hasUploading && !readOnly && !sendBlocked;

  const send = () => {
    if (!canSend) return;
    if (offline && hasImages) {
      setOfflineNotice(
        `${CHAT_ATTACHMENTS_NOT_QUEUEABLE}: Attachments can't be queued while offline. Your draft and attachments are kept.`,
      );
      return;
    }
    setOfflineNotice(null);
    onSend();
  };

  const stageFiles = (files: FileList | File[] | null) => {
    if (!files) return;
    setOfflineNotice(null);
    const list = Array.from(files);
    if (!stageAttachment) {
      const picked = list.filter(isImageFile);
      const fitting = picked.filter((file) => file.size <= MAX_TURN_IMAGE_BYTES);
      const room = Math.max(0, MAX_TURN_IMAGES - images.length);
      const staged = fitting.slice(0, room);
      setAttachNote(staged.length < picked.length ? `Up to ${MAX_TURN_IMAGES} images, ${MAX_IMAGE_MB} MB each.` : null);
      if (staged.length === 0) return;
      onImagesChange([
        ...images,
        ...staged.map((file, index) => ({ id: `${Date.now()}-${index}-${file.name}`, file, url: URL.createObjectURL(file) })),
      ]);
      return;
    }
    let nextCount = imagesRef.current.length;
    let nextBytes = imagesRef.current.reduce((sum, img) => sum + img.file.size, 0);
    const added: StagedImage[] = [];
    for (let index = 0; index < list.length; index += 1) {
      const file = list[index];
      const mime = file.type.split(";")[0]?.trim().toLowerCase() ?? "";
      if (!ALLOWED_ATTACHMENT_MEDIA_TYPES.has(mime)) {
        setAttachNote(`Unsupported file type "${mime || file.name}".`);
        continue;
      }
      if (file.size > ATTACHMENT_MAX_FILE_BYTES) {
        setAttachNote(`"${file.name}" exceeds the ${Math.round(ATTACHMENT_MAX_FILE_BYTES / (1024 * 1024))} MB limit.`);
        continue;
      }
      if (nextCount + 1 > ATTACHMENT_MAX_FILES_PER_TURN) {
        setAttachNote(`Up to ${ATTACHMENT_MAX_FILES_PER_TURN} attachments per turn.`);
        break;
      }
      if (nextBytes + file.size > ATTACHMENT_MAX_TURN_BYTES) {
        setAttachNote(`Total attachments exceed ${Math.round(ATTACHMENT_MAX_TURN_BYTES / (1024 * 1024))} MB.`);
        continue;
      }
      nextCount += 1;
      nextBytes += file.size;
      const id = `${Date.now()}-${index}-${file.name}`;
      const url = typeof URL !== "undefined" && typeof URL.createObjectURL === "function" ? URL.createObjectURL(file) : "";
      const controller = new AbortController();
      uploadControllersRef.current.set(id, controller);
      added.push({ id, file, url, uploading: true });
      stageAttachment(file, controller.signal).then(
        (receipt) => {
          uploadControllersRef.current.delete(id);
          if (controller.signal.aborted) return;
          const next = imagesRef.current.map((entry) =>
            entry.id === id ? { ...entry, uploading: false, ref: receipt } : entry,
          );
          imagesRef.current = next;
          onImagesChange(next);
        },
        (error: unknown) => {
          uploadControllersRef.current.delete(id);
          if (controller.signal.aborted) return;
          setAttachNote(error instanceof Error ? error.message : "Upload failed.");
          const next = imagesRef.current.filter((entry) => entry.id !== id);
          imagesRef.current = next;
          onImagesChange(next);
        },
      );
    }
    if (added.length > 0) {
      setAttachNote(null);
      const next = [...imagesRef.current, ...added];
      imagesRef.current = next;
      onImagesChange(next);
    }
  };

  const removeImage = (id: string) => {
    const controller = uploadControllersRef.current.get(id);
    if (controller) {
      controller.abort();
      uploadControllersRef.current.delete(id);
    }
    setAttachNote(null);
    setOfflineNotice(null);
    onImagesChange(images.filter((image) => image.id !== id));
  };

  const toggleFavorite = (key: string) => {
    setFavorites((current) => {
      const next = current.includes(key) ? current.filter((entry) => entry !== key) : [...current, key];
      writeModelFavorites(next);
      return next;
    });
  };

  const control = mobile ? "h-11 min-w-11" : "h-7 min-w-7";
  const iconButton = cn(
    "flex shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-40",
    mobile ? "size-11" : "size-8",
  );
  const primarySize = mobile ? "size-11" : "size-8";
  const AccessIcon = accessMode === "full_access" ? ShieldAlert : Shield;

  const primary = isStreaming && onStop ? (
    <button
      type="button"
      data-testid="chat-stop"
      aria-label={stopping ? "Stopping" : "Stop"}
      title={stopping ? "Stopping…" : "Stop"}
      disabled={stopping}
      onClick={onStop}
      className={cn(
        "flex shrink-0 items-center justify-center rounded-full border border-chat-border bg-chat-surface-raised text-chat-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
        primarySize,
      )}
    >
      {stopping ? (
        <Loader2 aria-hidden className="size-4 animate-spin motion-reduce:animate-none" />
      ) : (
        <Square aria-hidden className="size-3.5 fill-current" />
      )}
    </button>
  ) : sending ? (
    <button type="button" data-testid="chat-send" aria-label="Sending" title="Sending" disabled className={cn("flex shrink-0 items-center justify-center rounded-full bg-chat-primary text-chat-primary-foreground opacity-60", primarySize)}>
      <Loader2 aria-hidden className="size-4 animate-spin motion-reduce:animate-none" />
    </button>
  ) : !hasText && !hasImages && liveAction && !readOnly ? (
    <span data-voice="primary" className="group/voice flex shrink-0" style={{ ["--voice-size" as string]: mobile ? "2.5rem" : "2rem" }}>
      {liveAction}
    </span>
  ) : (
    <button
      type="submit"
      data-testid="chat-send"
      aria-label="Send"
      title={hasImages && !imagesAccepted ? `${modelName} can't read images` : "Send"}
      disabled={!canSend}
      onClick={(event) => {
        if (offline && hasImages) {
          event.preventDefault();
          send();
        }
      }}
      className={cn(
        "flex shrink-0 items-center justify-center rounded-full bg-chat-primary text-chat-primary-foreground transition-opacity hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
        primarySize,
      )}
    >
      <ArrowUp aria-hidden className="size-4" />
    </button>
  );

  return (
    <div
      ref={boxRef}
      data-testid="chat-composer"
      data-compact={modelIconOnly ? "model" : modeIconOnly ? "mode" : "none"}
      className="relative rounded-[14px] border border-chat-composer-border bg-chat-surface transition-colors focus-within:border-chat-foreground-tertiary"
    >
      <div
        className={cn("cursor-text px-3 pb-1.5 pt-3", !mobile && "px-3.5 pt-3.5")}
        onMouseDown={(event) => {
          if (event.target === event.currentTarget) {
            event.preventDefault();
            textareaRef.current?.focus();
          }
        }}
      >
        {hasImages ? (
          <ul data-testid="chat-composer-attachments" aria-label="Attached images" className="mb-2 flex flex-wrap gap-1.5">
            {images.map((image) => (
              <li
                key={image.id}
                data-testid="chat-composer-attachment"
                className="flex h-9 max-w-[200px] items-center gap-2 rounded-lg border border-chat-border bg-chat-surface-raised py-1 pl-1 pr-1.5"
              >
                <img src={image.url} alt="" className="size-7 shrink-0 rounded-md object-cover" />
                <span className="min-w-0 flex-1 truncate text-xs text-chat-foreground">{image.file.name}</span>
                <button
                  type="button"
                  aria-label={`Remove ${image.file.name}`}
                  onClick={() => removeImage(image.id)}
                  className="flex size-5 shrink-0 items-center justify-center rounded-full text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <X aria-hidden className="size-3" />
                </button>
              </li>
            ))}
          </ul>
        ) : null}
        <textarea
          ref={textareaRef}
          data-testid="chat-composer-input"
          aria-label="Message Supervisor"
          placeholder={readOnly ? "Read-only view" : "Message Supervisor"}
          value={draft}
          rows={1}
          disabled={readOnly || sending}
          onChange={(event) => onDraftChange(event.target.value)}
          onCompositionStart={() => {
            composingRef.current = true;
          }}
          onCompositionEnd={() => {
            composingRef.current = false;
          }}
          onKeyDown={(event) => {
            // An IME confirming a candidate also reports Enter: that is not a send.
            if (isImeConfirmingKey(event, composingRef.current)) return;
            if (event.key === "Enter" && !event.shiftKey) {
              event.preventDefault();
              send();
            }
          }}
          onPaste={(event) => {
            if (!stageAttachment) return;
            const pasted: File[] = [];
            for (const item of Array.from(event.clipboardData?.items ?? [])) {
              if (item.kind === "file") {
                const file = item.getAsFile();
                if (file && file.type.startsWith("image/")) pasted.push(file);
              }
            }
            if (pasted.length > 0) {
              event.preventDefault();
              stageFiles(pasted);
            }
          }}
          onDragOver={(event) => {
            if (stageAttachment) event.preventDefault();
          }}
          onDrop={(event) => {
            if (!stageAttachment) return;
            const dropped = Array.from(event.dataTransfer?.files ?? []);
            if (dropped.length > 0) {
              event.preventDefault();
              stageFiles(dropped);
            }
          }}
          className={cn(
            "block max-h-48 w-full resize-none bg-transparent text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none disabled:opacity-60",
            mobile ? "min-h-11 py-2 text-base" : "min-h-[44px] text-[14px] leading-relaxed",
          )}
        />
        {offlineNotice ? (
          <p role="status" data-testid="chat-attachments-not-queueable" className="pt-1 text-xs text-chat-danger">
            {offlineNotice}
          </p>
        ) : hasImages && !imagesAccepted ? (
          <p role="status" data-testid="chat-composer-attach-note" className="pt-1 text-xs text-chat-foreground-secondary">
            {modelName} can't read images. Remove them or pick another model to send.
          </p>
        ) : attachNote ? (
          <p role="status" data-testid="chat-composer-attach-note" className="pt-1 text-xs text-chat-foreground-secondary">
            {attachNote}
          </p>
        ) : null}
        {dictation.error && dictation.error.code !== "unsupported" ? (
          <p role="status" data-testid="chat-dictation-error" className="pt-1 text-xs text-chat-foreground-secondary">
            {dictation.error.message}
          </p>
        ) : null}
      </div>
      <div data-testid="chat-composer-footer" className={cn("flex min-w-0 flex-nowrap items-center pb-1.5", modelIconOnly ? "pe-1.5 ps-1" : "pe-2 ps-1.5")}>
        <input
          ref={fileInputRef}
          type="file"
          accept={stageAttachment ? "image/png,image/jpeg,image/webp,text/plain,application/pdf" : "image/*"}
          multiple
          hidden
          data-testid="chat-composer-file-input"
          onChange={(event) => {
            stageFiles(event.target.files);
            event.target.value = "";
          }}
        />
        <button
          type="button"
          data-testid="chat-attach"
          aria-label="Attach images"
          title={imagesAccepted ? "Attach images" : `${modelName} can't read images`}
          disabled={readOnly || !imagesAccepted || images.length >= MAX_TURN_IMAGES}
          onClick={() => fileInputRef.current?.click()}
          className={iconButton}
        >
          <Plus aria-hidden className={mobile ? "size-5" : "size-4"} />
        </button>
        <button
          type="button"
          data-testid="chat-access-mode"
          data-mode={accessMode}
          aria-label={`Access: ${access.label}`}
          title={modeIconOnly ? access.label : access.description}
          aria-haspopup="menu"
          aria-expanded={menu === "access"}
          disabled={readOnly}
          onClick={() => setMenu((open) => (open === "access" ? null : "access"))}
          className={cn(
            "flex shrink-0 items-center justify-center gap-1.5 rounded-lg text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
            control,
            modeIconOnly ? "px-0" : "px-2",
            accessMode === "full_access" && "text-chat-foreground",
          )}
        >
          <AccessIcon aria-hidden className="size-4" />
          {modeIconOnly ? null : <span className="whitespace-nowrap text-[13px]">{access.label}</span>}
        </button>
        <span aria-hidden className="min-w-2 flex-1" />
        {harness && models.length > 0 ? (
          <div className="flex min-w-0 shrink items-center">
            <button
              type="button"
              data-testid="chat-model-chip"
              aria-label={`Model for the next reply: ${model?.name ?? modelId ?? "default"}`}
              title={model?.name ?? modelId ?? undefined}
              aria-haspopup="dialog"
              aria-expanded={menu === "model"}
              disabled={readOnly}
              onClick={() => setMenu((open) => (open === "model" ? null : "model"))}
              className={cn(
                "flex min-w-0 shrink items-center gap-[5px] rounded-lg text-chat-foreground transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
                control,
                modelIconOnly ? "justify-center px-0" : "px-1.5",
                menu === "model" && "bg-chat-row-hover",
              )}
            >
              <InfinityIcon aria-hidden className="size-4 shrink-0" />
              {modelIconOnly ? null : (
                <span data-testid="chat-model-label" className="min-w-0 truncate text-[13px] font-medium">
                  {model?.name ?? modelId}
                </span>
              )}
            </button>
            {shownEffort ? (
              <button
                type="button"
                data-testid="chat-effort"
                aria-label={`Effort: ${effortLabel(shownEffort)}`}
                title={`Effort: ${effortLabel(shownEffort)}`}
                aria-haspopup="dialog"
                disabled={readOnly}
                onClick={() => setMenu((open) => (open === "model" ? null : "model"))}
                className={cn(
                  "flex shrink-0 items-center justify-center gap-1 whitespace-nowrap rounded-lg text-[13px] text-chat-foreground-secondary transition-colors hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-40",
                  control,
                  modeIconOnly ? "px-0" : "pl-[3px] pr-1.5",
                )}
              >
                {modeIconOnly ? <Gauge aria-hidden className="size-4" /> : effortLabel(shownEffort)}
              </button>
            ) : null}
          </div>
        ) : null}
        <span className={cn("flex shrink-0 items-center", mobile ? "gap-0" : "gap-0.5")}>
          {dictation.available ? (
            <button
              type="button"
              data-testid="chat-dictation"
              aria-label={dictation.dictating ? "Stop dictation" : "Dictate"}
              aria-pressed={dictation.dictating}
              title={dictation.dictating ? "Stop dictation" : "Dictate"}
              disabled={readOnly || sending}
              onClick={dictation.toggle}
              className={cn(iconButton, dictation.dictating && "text-chat-danger hover:text-chat-danger")}
            >
              <Mic aria-hidden className={mobile ? "size-5" : "size-4"} />
            </button>
          ) : null}
          {primary}
        </span>
      </div>
      {menu === "access" ? (
        <div
          role="menu"
          aria-label="Access mode"
          data-testid="chat-access-menu"
          className="absolute bottom-full left-1 z-30 mb-2 flex w-64 flex-col gap-0.5 rounded-xl border border-chat-border bg-chat-surface p-1 shadow-[0_12px_32px_rgba(0,0,0,0.35)]"
        >
          {OFFERED_ACCESS_MODES.map((mode) => {
            const Icon = mode === "full_access" ? ShieldAlert : Shield;
            const checked = mode === accessMode;
            return (
              <button
                key={mode}
                type="button"
                role="menuitemradio"
                aria-checked={checked}
                data-testid={`chat-access-option-${mode}`}
                onClick={() => {
                  onAccessModeChange(mode);
                  setMenu(null);
                }}
                className={cn(
                  "flex items-start gap-2.5 rounded-lg px-2.5 py-2 text-left transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  checked && "bg-chat-surface-raised",
                  mobile && "min-h-11",
                )}
              >
                <Icon aria-hidden className="mt-0.5 size-4 shrink-0 text-chat-foreground-secondary" />
                <span className="flex min-w-0 flex-col">
                  <span className="text-[13px] font-medium text-chat-foreground">{ACCESS_MODES[mode].label}</span>
                  <span className="text-xs text-chat-foreground-secondary">{ACCESS_MODES[mode].description}</span>
                </span>
              </button>
            );
          })}
        </div>
      ) : null}
      {menu === "model" && harness ? (
        <div className="absolute bottom-full right-0 z-30 mb-2">
          <SupervisorModelPicker
            harness={harness}
            models={models}
            selectedModelId={modelId}
            onSelectModel={(id) => {
              onModelChange(id);
              if (!(models.find((candidate) => candidate.id === id)?.efforts?.length)) setMenu(null);
            }}
            effort={shownEffort}
            onEffortChange={onEffortChange}
            favorites={favorites}
            onToggleFavorite={toggleFavorite}
            mobile={mobile}
          />
        </div>
      ) : null}
    </div>
  );
}
