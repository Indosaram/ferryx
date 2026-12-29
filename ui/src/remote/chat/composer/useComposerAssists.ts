import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ReferenceComposerCapabilities, ReferenceFileReceipt } from "../referenceTypes";
import type { ScheduledSendRow } from "../scheduledSendQueue";
import { useMultiDictation, type HostSttOption } from "../useMultiDictation";
import { isImeConfirmingKey } from "../imeKeys";
import type { ChipItem, ChipSources } from "./chipTypes";
import { chipMarkdown, chipTriggerAt, staticChipCandidates, type ChipTrigger } from "./chips";
import { decideTextPaste, isImageFile, pasteTextFile } from "./composerLimits";
import { INITIAL_RECALL } from "./recallHistory";
import { readStashes, removeStash, saveStash, stashableDraft, type StashedPrompt } from "./promptStash";
import {
  keepsPasteEditable,
  slashCommandText,
  slashNameMatches,
  slashTokenAt,
  type SurfaceKeyEvent,
} from "./composerText";
import type { ComposerDraft } from "./useComposerDraft";

/** A queued follow-up opened in the composer for an in-place edit. */
export function useQueuedEdit(
  draft: ComposerDraft,
  queuedMessages: readonly ScheduledSendRow[],
  onEditQueued: ((id: string, text: string) => void) | undefined,
) {
  const { setText, textRef, recallRef, pendingCaretRef } = draft;
  const editingQueuedRef = useRef<string | null>(null);
  const [editingQueuedId, setEditingQueuedId] = useState<string | null>(null);
  const savedDraftRef = useRef("");

  const beginQueuedEdit = useCallback((messageId: string, messageText: string) => {
    savedDraftRef.current = textRef.current;
    editingQueuedRef.current = messageId;
    setEditingQueuedId(messageId);
    recallRef.current = INITIAL_RECALL;
    setText(messageText);
    pendingCaretRef.current = messageText.length;
  }, [pendingCaretRef, recallRef, setText, textRef]);

  const endQueuedEdit = useCallback((restoreDraft: boolean) => {
    const saved = savedDraftRef.current;
    savedDraftRef.current = "";
    editingQueuedRef.current = null;
    setEditingQueuedId(null);
    // While editing, the composer holds the queued text; the previous draft returns after.
    setText(restoreDraft ? saved : textRef.current);
  }, [setText, textRef]);

  const commitQueuedEdit = useCallback(() => {
    const id = editingQueuedRef.current;
    if (id === null) return;
    const current = textRef.current;
    const trimmed = current.trim();
    if (trimmed.length > 0) onEditQueued?.(id, trimmed);
    endQueuedEdit(true);
  }, [endQueuedEdit, onEditQueued, textRef]);

  // The composer holds the queued text only while it is being edited; the owner persists the
  // draft, so a reload or a closed chat mid-edit would otherwise keep the queued text as a draft
  // and a later Send would queue it twice. Leaving the page or the composer puts the draft back.
  useEffect(() => {
    if (editingQueuedId === null) return;
    const restore = () => {
      if (editingQueuedRef.current !== null) setText(savedDraftRef.current);
    };
    window.addEventListener("pagehide", restore);
    return () => window.removeEventListener("pagehide", restore);
  }, [editingQueuedId, setText]);
  const setTextRef = useRef(setText);
  setTextRef.current = setText;
  useEffect(() => () => {
    if (editingQueuedRef.current !== null) setTextRef.current(savedDraftRef.current);
  }, []);

  // If the queued message being edited starts or is removed, the edit ends: changed content
  // moves into the composer when the previous draft was empty, and is discarded otherwise.
  useEffect(() => {
    const id = editingQueuedRef.current;
    if (id === null) return;
    if (queuedMessages.some((message) => message.id === id)) return;
    const previousEmpty = savedDraftRef.current.trim().length === 0;
    endQueuedEdit(!previousEmpty);
  }, [queuedMessages, endQueuedEdit]);

  return { editingQueuedId, editingQueuedRef, beginQueuedEdit, endQueuedEdit, commitQueuedEdit };
}

/** Prompts stashed on this device (mod+S), restored into the draft one at a time. */
export function useComposerStash(draft: ComposerDraft, attachments: readonly ReferenceFileReceipt[]) {
  const { setText, textRef, recallRef, pendingCaretRef, clearDraft } = draft;
  const storageRef = useRef<Storage | null>(typeof window === "undefined" ? null : window.localStorage);
  const [stashes, setStashes] = useState<readonly StashedPrompt[]>(() => readStashes(storageRef.current));
  const [stashMenuOpen, setStashMenuOpen] = useState(false);

  const restoreStash = useCallback((entry: StashedPrompt) => {
    recallRef.current = INITIAL_RECALL;
    setText(entry.text);
    pendingCaretRef.current = entry.text.length;
    setStashMenuOpen(false);
    // The stash keeps the draft's attachment NAMES (composer.md:210-212 says a stash holds "the
    // current prompt and its attachments"), but neither surface has a name-to-file route: the host
    // stages bytes the picker handed it, so re-attaching by name would have to guess a path. The
    // text comes back, and the card below reports the files the owner could not restore instead of
    // pretending it did. See the lane's CLAIM for this as a stated non-parity.
  }, [pendingCaretRef, recallRef, setText]);

  const toggleStash = useCallback(() => {
    const current = textRef.current;
    const names = attachments.map((att) => att.displayName);
    const stashable = stashableDraft(current, names);
    if (stashable !== null) {
      setStashes(saveStash(storageRef.current, stashable));
      clearDraft();
      setStashMenuOpen(false);
      return;
    }
    const existing = readStashes(storageRef.current);
    setStashes(existing);
    if (existing.length === 1) restoreStash(existing[0]);
    else if (existing.length > 1) setStashMenuOpen((open) => !open);
  }, [attachments, clearDraft, restoreStash, textRef]);

  const forgetStash = useCallback((id: string) => {
    setStashes(removeStash(storageRef.current, id));
  }, []);

  return { stashes, stashMenuOpen, restoreStash, toggleStash, forgetStash };
}

/** The `@` / `#` / `$` chip menu at the caret. */
export function useComposerChips(draft: ComposerDraft, chipSources: ChipSources | undefined) {
  const { text, activeCaret, activeCaretRef, textRef, partialSpanRef, writeAt } = draft;
  const [chipMenu, setChipMenu] = useState<{
    trigger: ChipTrigger;
    query: string;
    items: readonly ChipItem[];
    index: number;
  } | null>(null);

  const chipTrigger = useMemo(() => {
    if (!chipSources) return null;
    for (const trigger of ["@", "#", "$"] as const) {
      const hit = chipTriggerAt(text, activeCaret, trigger);
      if (hit) return hit;
    }
    return null;
  }, [text, activeCaret, chipSources]);

  useEffect(() => {
    if (chipTrigger === null || !chipSources) {
      setChipMenu(null);
      return;
    }
    const MAX_CHIP_ITEMS = 25;
    const { trigger, query } = chipTrigger;
    let cancelled = false;
    const needle = query.toLowerCase();
    const filterItems = (items: readonly ChipItem[]) =>
      items.filter(
        (item) =>
          item.label.toLowerCase().includes(needle) ||
          (item.detail?.toLowerCase().includes(needle) ?? false),
      );
    const mergeUnique = (lists: readonly (readonly ChipItem[])[]) => {
      const seen = new Set<string>();
      const out: ChipItem[] = [];
      for (const list of lists) {
        for (const item of list) {
          const key = `${item.kind}\0${item.id}`;
          if (seen.has(key)) continue;
          seen.add(key);
          out.push(item);
          if (out.length >= MAX_CHIP_ITEMS) return out;
        }
      }
      return out;
    };

    if (trigger === "@") {
      const staticModels = filterItems(staticChipCandidates("@", chipSources));
      const filesQuery = chipSources.files;
      const threadsQuery = chipSources.threads;
      setChipMenu({ trigger, query, items: mergeUnique([staticModels]), index: 0 });
      if (!filesQuery && !threadsQuery) {
        return () => {
          cancelled = true;
        };
      }
      void Promise.all([
        filesQuery ? filesQuery(query).catch(() => [] as readonly ChipItem[]) : Promise.resolve([] as readonly ChipItem[]),
        threadsQuery ? threadsQuery(query).catch(() => [] as readonly ChipItem[]) : Promise.resolve([] as readonly ChipItem[]),
      ]).then(([files, threads]) => {
        if (cancelled) return;
        const merged = mergeUnique([filterItems(files), filterItems(threads), staticModels]);
        setChipMenu({ trigger, query, items: merged, index: 0 });
      });
      return () => {
        cancelled = true;
      };
    }

    const source = trigger === "#" ? chipSources.pullRequests : null;
    if (source) {
      setChipMenu({ trigger, query, items: [], index: 0 });
      void source(query)
        .then((items) => {
          if (cancelled) return;
          setChipMenu({ trigger, query, items: mergeUnique([filterItems(items)]), index: 0 });
        })
        .catch(() => {
          if (cancelled) return;
          setChipMenu({ trigger, query, items: [], index: 0 });
        });
    } else {
      setChipMenu({
        trigger,
        query,
        items: mergeUnique([filterItems(staticChipCandidates(trigger, chipSources))]),
        index: 0,
      });
    }
    return () => {
      cancelled = true;
    };
  }, [chipTrigger, chipSources]);

  const insertChip = useCallback((item: ChipItem) => {
    const menu = chipMenu;
    if (menu === null) return;
    const span = chipTriggerAt(textRef.current, activeCaretRef.current, menu.trigger);
    if (span === null) return;
    partialSpanRef.current = null;
    writeAt(span.start, span.end, `${chipMarkdown(item)} `);
    setChipMenu(null);
  }, [activeCaretRef, chipMenu, partialSpanRef, textRef, writeAt]);

  const chipKey = useCallback((event: SurfaceKeyEvent): boolean => {
    const menu = chipMenu;
    if (menu === null || menu.items.length === 0) return false;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setChipMenu((current) => current === null ? null : { ...current, index: (current.index + 1) % current.items.length });
      return true;
    }
    if (event.key === "ArrowUp") {
      event.preventDefault();
      setChipMenu((current) => current === null ? null : { ...current, index: (current.index - 1 + current.items.length) % current.items.length });
      return true;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      setChipMenu(null);
      return true;
    }
    if (event.key === "Enter" && !event.shiftKey) {
      if (isImeConfirmingKey(event as never, Boolean(event.isComposing))) return false;
      event.preventDefault();
      const chosen = menu.items[menu.index] ?? menu.items[0];
      if (chosen) insertChip(chosen);
      return true;
    }
    return false;
  }, [chipMenu, insertChip]);

  return { chipMenu, insertChip, chipKey };
}

/** The `/command` list the target advertises, filtered by the token at the caret. */
export function useComposerSlash(
  draft: ComposerDraft,
  composerCapabilities: ReferenceComposerCapabilities | null,
) {
  const { text, activeCaret, textRef, partialSpanRef, isComposingRef, writeAt } = draft;
  const [slashIndex, setSlashIndex] = useState(0);
  const [slashDismissed, setSlashDismissed] = useState(false);

  const slashSpan = composerCapabilities && composerCapabilities.slashCommands.length > 0
    ? slashTokenAt(text, activeCaret)
    : null;
  const slashOptions = slashSpan === null || composerCapabilities === null
    ? []
    : composerCapabilities.slashCommands.filter((command) => slashNameMatches(command.name, slashSpan.token));
  const slashOpen = slashOptions.length > 0;
  const slashVisible = slashOpen && !slashDismissed;

  const insertSlash = useCallback((name: string) => {
    const span = slashTokenAt(textRef.current, activeCaret);
    if (span === null) return;
    const insertion = slashCommandText(name);
    partialSpanRef.current = null;
    writeAt(span.start, span.start + span.token.length, insertion);
    setSlashIndex(0);
  }, [activeCaret, partialSpanRef, textRef, writeAt]);

  const slashKey = useCallback((event: SurfaceKeyEvent): boolean => {
    if (!slashVisible) return false;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setSlashIndex((index) => (index + 1) % slashOptions.length);
      return true;
    }
    if (event.key === "ArrowUp") {
      event.preventDefault();
      setSlashIndex((index) => (index - 1 + slashOptions.length) % slashOptions.length);
      return true;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      setSlashDismissed(true);
      return true;
    }
    if (event.key === "Enter" && !event.shiftKey) {
      if (isImeConfirmingKey(event as never, isComposingRef.current)) return false;
      event.preventDefault();
      const chosen = slashOptions[slashIndex] ?? slashOptions[0];
      if (chosen) insertSlash(chosen.name);
      return true;
    }
    return false;
  }, [insertSlash, isComposingRef, slashIndex, slashOptions, slashVisible]);

  /** Typing reopens a list Escape closed. */
  const resetSlashDismissed = useCallback(() => setSlashDismissed(false), []);

  return { slashOptions, slashIndex, slashVisible, insertSlash, slashKey, resetSlashDismissed };
}

/** Image paste and drop, large-paste attachment, and the hidden file picker. */
export function useComposerAttach(
  draft: ComposerDraft,
  {
    disabled,
    onAttachFiles,
    fileInputRef,
  }: {
    readonly disabled: boolean;
    readonly onAttachFiles: ((files: readonly File[], caret: number) => void) | undefined;
    readonly fileInputRef: React.RefObject<HTMLInputElement>;
  },
) {
  const { activeCaret, caret, textareaRef, textRef, writeAt } = draft;
  /** Whether the keydown right before a paste held the keep-it-editable chord. */
  const pasteChordRef = useRef(false);

  const attachFilesAt = useCallback((files: readonly File[]) => {
    if (files.length === 0 || onAttachFiles === undefined) return false;
    const at = activeCaret;
    onAttachFiles(files, at);
    return true;
  }, [activeCaret, onAttachFiles]);

  const handlePaste = useCallback(
    (event: React.ClipboardEvent<HTMLTextAreaElement>) => {
      if (disabled) return;
      // The keep-editable chord belongs to this one paste: it is spent here whether the paste
      // becomes an attachment, an image, or nothing at all.
      const keepShortcut = keepsPasteEditable(event, pasteChordRef.current);
      pasteChordRef.current = false;
      const data = event.clipboardData;
      const images = Array.from(data?.files ?? []).filter(isImageFile);
      if (images.length > 0) {
        event.preventDefault();
        attachFilesAt(images);
        return;
      }
      const pasted = data?.getData("text/plain") ?? "";
      if (pasted.length === 0) return;
      const at = caret();
      // A paste over a selection replaces it: the draft it leaves is smaller than the sum, so the
      // limit check must count only the text the selection gave back (composer.md:8-13).
      const selection = textareaRef.current;
      const replaced =
        selection !== null && selection.selectionEnd > selection.selectionStart
          ? selection.selectionEnd - selection.selectionStart
          : 0;
      if (decideTextPaste(pasted, textRef.current.length, at, keepShortcut, replaced).attach) {
        event.preventDefault();
        onAttachFiles?.([pasteTextFile(pasted)], at);
        return;
      }
      if (keepShortcut) {
        // Pasting a large text as text: the controlled draft takes it in here, so the box holds
        // exactly the same text whether or not the browser inserts into a mirrored value.
        event.preventDefault();
        writeAt(at, at, pasted);
      }
    },
    [attachFilesAt, caret, disabled, onAttachFiles, textRef, textareaRef, writeAt],
  );

  const handleDrop = useCallback(
    (event: React.DragEvent<HTMLTextAreaElement>) => {
      if (disabled) return;
      const files = Array.from(event.dataTransfer?.files ?? []);
      if (files.length === 0) return;
      event.preventDefault();
      attachFilesAt(files);
    },
    [attachFilesAt, disabled],
  );

  const handleFileChange = useCallback(
    (e: React.ChangeEvent<HTMLInputElement>) => {
      const files = e.target.files;
      if (!files || files.length === 0) return;
      const chosen = Array.from(files);
      // read the caret before the input takes the focus
      const at = caret();
      if (fileInputRef.current) {
        fileInputRef.current.value = "";
      }
      onAttachFiles?.(chosen, at);
    },
    [caret, fileInputRef, onAttachFiles],
  );

  return { pasteChordRef, handlePaste, handleDrop, handleFileChange };
}

/** Dictation into the draft at the caret, fenced to the target that started it. */
export function useComposerDictation(
  draft: ComposerDraft,
  {
    dictationFence,
    dictationSuspended,
    hostStt,
  }: {
    readonly dictationFence: string;
    readonly dictationSuspended: boolean;
    readonly hostStt: HostSttOption | null;
  },
) {
  const { textRef, textareaRef, partialSpanRef, isComposingRef, writeAt } = draft;
  const fenceRef = useRef(dictationFence);
  fenceRef.current = dictationFence;

  const applyDictation = useCallback((transcript: string, fence: string) => {
    if (fenceRef.current !== fence || isComposingRef.current) return;
    const current = textRef.current;
    const el = textareaRef.current;
    const span = partialSpanRef.current;
    const start = span ? span.start : (el?.selectionStart ?? current.length);
    const end = span ? span.end : (el?.selectionEnd ?? start);
    writeAt(start, end, transcript);
  }, [isComposingRef, partialSpanRef, textRef, textareaRef, writeAt]);

  const dictation = useMultiDictation({
    fence: dictationFence,
    suspended: dictationSuspended,
    hostStt,
    onPartial: applyDictation,
    onFinal: (transcript, fence) => {
      applyDictation(transcript, fence);
      partialSpanRef.current = null;
    },
    onSettled: () => {
      partialSpanRef.current = null;
    },
  });
  const dictationToggle = dictation.toggle;
  const dictationAvailable = dictation.available;
  const toggleDictation = useCallback(() => {
    if (!dictationAvailable || dictationSuspended) return;
    dictationToggle();
  }, [dictationAvailable, dictationSuspended, dictationToggle]);

  return { dictation, toggleDictation };
}
