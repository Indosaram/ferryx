import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { insertAtCaret } from "../referenceDictation";
import {
  draftKey,
  loadDraft,
  revokeDrafts,
  saveDraft,
  type ChatDraftTarget,
  type DraftAttachment,
} from "./draftStorage";
import { INITIAL_RECALL, type RecallState } from "./recallHistory";

export type DraftSaveError = "quota_exceeded" | "storage_error" | null;

function resolveStorage(
  storage: Storage | null | undefined,
  target: ChatDraftTarget | null | undefined,
): Storage | null {
  if (storage !== undefined) return storage;
  if (!target) return null;
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/**
 * The draft text and the one textarea it lives in.
 *
 * The draft belongs to the owner when `value` is passed (owner-scoped draft); otherwise the
 * composer keeps its own copy. When `target` is supplied, draft text and staged attachment
 * metadata are persisted per `(hostId, supervisorId | sessionId, threadId)` (or legacy
 * `TargetRef`). Passing `revoked: true` immediately clears all `ferryx.chatDraft.*` keys.
 *
 * Every insertion (dictation, chips, citations, slash commands) goes through `writeAt`,
 * which keeps the caret where the insertion ended and respects active IME composition.
 */
export function useComposerDraft({
  value,
  onValueChange,
  onClearDraft,
  target,
  storage,
  attachments: controlledAttachments,
  onAttachmentsChange,
  revoked = false,
}: {
  readonly value: string | undefined;
  readonly onValueChange: ((text: string) => void) | undefined;
  readonly onClearDraft: (() => void) | undefined;
  readonly target?: ChatDraftTarget | null;
  readonly storage?: Storage | null;
  readonly attachments?: readonly DraftAttachment[];
  readonly onAttachmentsChange?: ((attachments: readonly DraftAttachment[]) => void) | undefined;
  readonly revoked?: boolean;
}) {
  const isControlled = value !== undefined;
  const areAttachmentsControlled = controlledAttachments !== undefined;
  const resolvedStorage = resolveStorage(storage, target);
  const storageKey = target ? draftKey(target) : null;

  const [internalText, setInternalText] = useState(() => {
    if (isControlled || revoked || !resolvedStorage || !target) return "";
    return loadDraft(resolvedStorage, target).text;
  });
  const [internalAttachments, setInternalAttachments] = useState<readonly DraftAttachment[]>(() => {
    if (areAttachmentsControlled || revoked || !resolvedStorage || !target) return [];
    return loadDraft(resolvedStorage, target).attachments;
  });
  const [draftSaveError, setDraftSaveError] = useState<DraftSaveError>(null);

  const text = isControlled ? value : internalText;
  const attachments = areAttachmentsControlled ? controlledAttachments : internalAttachments;
  const isComposingRef = useRef(false);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const textRef = useRef(text);
  textRef.current = text;
  const attachmentsRef = useRef(attachments);
  attachmentsRef.current = attachments;
  const targetRef = useRef(target);
  targetRef.current = target;
  const storageRef = useRef(resolvedStorage);
  storageRef.current = resolvedStorage;
  const revokedRef = useRef(revoked);
  revokedRef.current = revoked;
  const hydratedKeyRef = useRef<string | null>(storageKey);

  const partialSpanRef = useRef<{ start: number; end: number } | null>(null);
  const pendingCaretRef = useRef<number | null>(null);
  const recallRef = useRef<RecallState>(INITIAL_RECALL);
  const [caretPos, setCaretPos] = useState(0);

  const persist = useCallback(
    (nextText: string, nextAttachments: readonly DraftAttachment[]) => {
      if (revokedRef.current) return;
      const store = storageRef.current;
      const currentTarget = targetRef.current;
      if (!store || !currentTarget) return;
      const result = saveDraft(store, currentTarget, {
        text: nextText,
        attachments: nextAttachments,
      });
      if (result.ok) {
        setDraftSaveError(null);
      } else {
        setDraftSaveError(result.quotaExceeded ? "quota_exceeded" : "storage_error");
      }
    },
    [],
  );

  useEffect(() => {
    if (!revoked) return;
    const store = storageRef.current;
    if (store) revokeDrafts(store);
    setDraftSaveError(null);
    if (!isControlled) setInternalText("");
    else if (value !== "") onValueChange?.("");
    if (!areAttachmentsControlled) setInternalAttachments([]);
    else if (controlledAttachments.length > 0) onAttachmentsChange?.([]);
    textRef.current = "";
    attachmentsRef.current = [];
  }, [
    revoked,
    resolvedStorage,
    isControlled,
    value,
    onValueChange,
    areAttachmentsControlled,
    controlledAttachments,
    onAttachmentsChange,
  ]);

  useEffect(() => {
    if (hydratedKeyRef.current === storageKey) return;
    hydratedKeyRef.current = storageKey;
    if (revoked || !resolvedStorage || !target) {
      if (!isControlled) setInternalText("");
      if (!areAttachmentsControlled) setInternalAttachments([]);
      return;
    }
    const loaded = loadDraft(resolvedStorage, target);
    setDraftSaveError(null);
    if (!isControlled) setInternalText(loaded.text);
    if (!areAttachmentsControlled) setInternalAttachments(loaded.attachments);
    textRef.current = isControlled ? value : loaded.text;
    attachmentsRef.current = areAttachmentsControlled ? controlledAttachments : loaded.attachments;
  }, [
    storageKey,
    revoked,
    resolvedStorage,
    target,
    isControlled,
    value,
    areAttachmentsControlled,
    controlledAttachments,
  ]);

  useLayoutEffect(() => {
    const next = pendingCaretRef.current;
    if (next === null) return;
    pendingCaretRef.current = null;
    const el = textareaRef.current;
    if (!el) return;
    el.setSelectionRange(Math.min(Math.max(0, next), el.value.length), Math.min(Math.max(0, next), el.value.length));
  }, [text]);

  const rememberCaret = useCallback((node: HTMLTextAreaElement | null = textareaRef.current) => {
    if (node === null || typeof node.selectionStart !== "number") return;
    setCaretPos(node.selectionStart);
  }, []);

  const setText = useCallback(
    (next: string) => {
      textRef.current = next;
      if (!isControlled) setInternalText(next);
      onValueChange?.(next);
      persist(next, attachmentsRef.current);
    },
    [isControlled, onValueChange, persist],
  );

  const setAttachments = useCallback(
    (next: readonly DraftAttachment[]) => {
      attachmentsRef.current = next;
      if (!areAttachmentsControlled) setInternalAttachments(next);
      onAttachmentsChange?.(next);
      persist(textRef.current, next);
    },
    [areAttachmentsControlled, onAttachmentsChange, persist],
  );

  const writeAt = useCallback((start: number, end: number, insertion: string) => {
    if (isComposingRef.current) return;
    const current = textRef.current;
    const next = insertAtCaret(current, start, end, insertion);
    pendingCaretRef.current = next.caret;
    partialSpanRef.current = insertion.length === 0 ? null : { start: Math.min(start, end), end: next.caret };
    setText(next.value);
    setCaretPos(next.caret);
  }, [setText]);

  const adjustHeight = useCallback(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = "auto";
    const nextHeight = Math.min(el.scrollHeight, 220);
    el.style.height = `${Math.max(nextHeight, 36)}px`;
  }, []);

  useEffect(() => {
    adjustHeight();
  }, [text, adjustHeight]);

  const clearDraft = useCallback(() => {
    attachmentsRef.current = [];
    if (!areAttachmentsControlled) setInternalAttachments([]);
    onAttachmentsChange?.([]);
    setText("");
    if (textareaRef.current) {
      textareaRef.current.style.height = "36px";
    }
    onClearDraft?.();
  }, [areAttachmentsControlled, onAttachmentsChange, setText, onClearDraft]);

  const focus = useCallback(() => {
    textareaRef.current?.focus();
  }, []);

  /** Where a mention goes: the caret the single input surface reports. */
  const caret = useCallback((): number => {
    const el = textareaRef.current;
    // The element's own selection is authoritative; the tracked position is the fallback for
    // a textarea that is not in the DOM yet.
    return el !== null && typeof el.selectionStart === "number" ? el.selectionStart : caretPos;
  }, [caretPos]);

  const caretAtStart = useCallback((): boolean => {
    const el = textareaRef.current;
    return (el !== null && typeof el.selectionStart === "number" ? el.selectionStart : caretPos) === 0;
  }, [caretPos]);

  const clearSentField = useCallback(() => {
    attachmentsRef.current = [];
    if (!areAttachmentsControlled) setInternalAttachments([]);
    onAttachmentsChange?.([]);
    setText("");
    if (textareaRef.current) {
      textareaRef.current.style.height = "36px";
    }
  }, [areAttachmentsControlled, onAttachmentsChange, setText]);

  const activeCaret = caretPos;
  const activeCaretRef = useRef(activeCaret);
  activeCaretRef.current = activeCaret;

  return {
    text,
    setText,
    attachments,
    setAttachments,
    draftSaveError,
    textareaRef,
    textRef,
    isComposingRef,
    partialSpanRef,
    pendingCaretRef,
    recallRef,
    caretPos,
    activeCaret,
    activeCaretRef,
    rememberCaret,
    writeAt,
    clearDraft,
    focus,
    caret,
    caretAtStart,
    clearSentField,
  };
}

export type ComposerDraft = ReturnType<typeof useComposerDraft>;
