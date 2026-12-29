import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { insertAtCaret } from "../referenceDictation";
import { INITIAL_RECALL, type RecallState } from "./recallHistory";

/**
 * The draft text and the one textarea it lives in.
 *
 * The draft belongs to the owner when `value` is passed (owner-scoped draft); otherwise the
 * composer keeps its own copy. Nothing is stored here: an owner that keeps drafts across
 * restarts saves them itself (`draftStorage.ts`).
 *
 * Every insertion (dictation, chips, citations, slash commands) goes through `writeAt`,
 * which keeps the caret where the insertion ended and respects active IME composition.
 */
export function useComposerDraft({
  mentions = [],
  value,
  onValueChange,
  onClearDraft,
}: {
  /** Mentions of the files shown as tiles: the owner's draft keeps them, the box never shows them. */
  readonly mentions?: readonly string[];
  readonly value: string | undefined;
  readonly onValueChange: ((text: string) => void) | undefined;
  readonly onClearDraft: (() => void) | undefined;
}) {
  const isControlled = value !== undefined;
  const [internalText, setInternalText] = useState("");

  const held = isControlled ? value : internalText;
  const shownAsTiles = mentions.filter((mention) => held.includes(mention));
  const text = shownAsTiles.reduce((rest, mention) => rest.split(mention).join(""), held);
  const tilePrefixRef = useRef("");
  tilePrefixRef.current = shownAsTiles.join("");
  const isComposingRef = useRef(false);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const textRef = useRef(text);
  textRef.current = text;
  const partialSpanRef = useRef<{ start: number; end: number } | null>(null);
  const pendingCaretRef = useRef<number | null>(null);
  const recallRef = useRef<RecallState>(INITIAL_RECALL);
  const [caretPos, setCaretPos] = useState(0);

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

  const writeDraft = useCallback(
    (visible: string, prefix: string) => {
      textRef.current = visible;
      const next = prefix + visible;
      if (!isControlled) setInternalText(next);
      onValueChange?.(next);
    },
    [isControlled, onValueChange],
  );

  const setText = useCallback((next: string) => writeDraft(next, tilePrefixRef.current), [writeDraft]);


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
    writeDraft("", "");
    if (textareaRef.current) {
      textareaRef.current.style.height = "36px";
    }
    onClearDraft?.();
  }, [writeDraft, onClearDraft]);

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
    writeDraft("", "");
    if (textareaRef.current) {
      textareaRef.current.style.height = "36px";
    }
  }, [writeDraft]);

  /** The message as it is sent: the box's text behind the mentions its tiles stand for. */
  const message = (shownAsTiles.join("") + text).trim();

  const activeCaret = caretPos;
  const activeCaretRef = useRef(activeCaret);
  activeCaretRef.current = activeCaret;

  return {
    text,
    setText,
    message,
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
