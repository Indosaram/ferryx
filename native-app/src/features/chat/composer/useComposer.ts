import { randomUUID } from "expo-crypto";
import { useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState, useSyncExternalStore } from "react";

import { strings } from "../../../strings";
import { haptic } from "../../../ui";
import { useAccount } from "../../account/AccountProvider";
import { useWorktrees } from "../../worktrees/WorktreesProvider";
import type { Typed } from "../controls/PromptCard";
import { referenceAnswerFromText, referencePromptNeedsConfirmation } from "../controls/shared";
import { useControls } from "../controls/useControls";
import { usePrompt } from "../controls/usePrompt";
import type { ComposerProps, ReferenceTargetRef } from "../transcript/contract";
import { createDelivery, type Origin, type Refusal, type SendResult } from "./delivery";
import { isNamed, removeFile, withoutMention } from "./files";
import type { Notice } from "./Parts";
import { chipMarkdown, citationMarkdown, type ChipItem, type FileReceipt, type HeldMessage, INITIAL_RECALL, isPromptTooLong, LARGE_PASTE_BYTES, promptLengthMessage, type QueuedRow, queuedNothing, type QueueParams, referenceDraftKey, referenceMentionInsertion, referenceMentionPathOf, slashCommandText, stepRecall } from "./shared";
import { saveDraft } from "./saved";
import { storesOf } from "./stores";
import type { Suggestion } from "./suggestions";
import { textFile } from "./picking";
import { useAttachments } from "./useAttachments";
import { useDraft } from "./useDraft";
import { usePlace } from "./usePlace";
import { useQueue } from "./useQueue";
import { stopTurn, useStopping } from "./useStopping";
import { useSuggestions } from "./useSuggestions";

const UNDO_MS = 5_000;
/** After the turn, into the turn, or kept on the phone. */
export type When = "later" | "now" | "hold";

const isLong = (text: string) => new TextEncoder().encode(text).byteLength >= LARGE_PASTE_BYTES;

/** What one change of the text put into it. */
function inserted(before: string, after: string): string {
  let start = 0;
  while (start < before.length && before[start] === after[start]) start += 1;
  let end = 0;
  while (end < before.length - start && before.at(-1 - end) === after.at(-1 - end)) end += 1;
  return after.slice(start, after.length - end);
}

/** Everything the message box of one chat does. */
export function useComposer({ lane, facts, transcript, ref }: ComposerProps) {
  const say = strings.chatWriting;
  const { clock } = useWorktrees();
  const { data } = useAccount();
  const stores = storesOf(data, clock);
  useSyncExternalStore(stores.subscribe, stores.version);

  const latest = useRef({ lane, facts, transcript });
  latest.current = { lane, facts, transcript };
  const current = useCallback(() => latest.current.lane, []);
  const place = usePlace(lane, stores);
  const draft = useDraft(place, stores);
  const delivery = useMemo(() => createDelivery({ stores, lane: current, transcript: () => latest.current.transcript, facts: () => latest.current.facts, now: clock.now, newId: randomUUID }), [stores, current, clock]);

  const [notice, setNotice] = useState<Notice | null>(null);
  const dismiss = useCallback(() => setNotice(null), []);
  const problem = useCallback((text: string | null) => setNotice(text === null ? null : { text, problem: true }), []);

  const prompting = usePrompt(lane, current, clock, useCallback(() => {
    // What was typed to answer goes with the answer.
    if (typedText.current !== null && stores.drafts.read(placeNow.current).text === typedText.current) stores.drafts.set(placeNow.current, "");
    typedText.current = null;
    setTyped(null);
    latest.current.transcript.refresh();
  }, [stores]));
  const [typed, setTyped] = useState<Typed | null>(null);
  const typedText = useRef<string | null>(null);
  const placeNow = useRef(place);
  placeNow.current = place;
  /** What took a while belongs to the chat it began in, and another one can be open by now. */
  const isShown = useCallback((at: ReferenceTargetRef) => referenceDraftKey(at) === referenceDraftKey(placeNow.current), []);
  const insertInto = (at: ReferenceTargetRef, text: string) => {
    if (isShown(at)) draftNow.current.draft.insert(text);
    else stores.drafts.set(at, (before) => (before === "" ? text : `${before}\n${text}`));
  };

  const queue = useQueue(lane, current, stores, clock, facts.running);
  const stopping = useStopping(current, facts.running, clock, problem);
  const control = useControls(current, facts, prompting, setNotice);
  const suggestions = useSuggestions(lane, current, facts, clock, draft.body, draft.caret);
  const [editing, setEditing] = useState<string | null>(null);
  const recall = useRef(INITIAL_RECALL);

  const files = stores.files(place);
  const named = files.filter((file) => isNamed(draft.body, file));
  const attachments = useAttachments({
    current,
    files: useCallback(() => stores.files(place), [stores, place]),
    onFiles: useCallback((added: readonly FileReceipt[]) => {
      stores.setFiles(place, [...stores.files(place), ...added]);
      for (const { mentionText } of added) {
        const path = referenceMentionPathOf(mentionText);
        if (!path) continue;
        if (isShown(place)) draftNow.current.mention(path);
        else stores.drafts.set(place, (text) => referenceMentionInsertion(text, path, text.length).text);
      }
    }, [stores, place, isShown]),
    onProblem: problem,
  });
  const mention = useCallback((path: string) => {
    const now = draftNow.current.draft;
    const next = referenceMentionInsertion(now.bodyNow(), path, now.caretNow());
    now.replace(next.text, next.caret);
  }, []);
  const draftNow = useRef({ draft, mention });
  draftNow.current = { draft, mention };

  useEffect(() => delivery.seen(place, facts.sentPrompts), [delivery, place, facts.sentPrompts]);
  useEffect(() => {
    setNotice(null);
    setTyped(null);
    setEditing(null);
    typedText.current = null;
    recall.current = INITIAL_RECALL;
  }, [place]);

  const refusalOf = useCallback((why: Refusal, origin: Origin): string | null => {
    if (why === "empty") return null;
    if (why === "tooLong") return say.tooLong;
    return why === "refused" && origin.from === "held" ? say.refusals.held : say.refusals[why];
  }, [say]);
  const told = useCallback((result: SendResult, origin: Origin): boolean => {
    if (result.state === "refused") {
      haptic("error");
      const text = refusalOf(result.why, origin);
      setNotice(text === null ? null : { text, problem: true, ...(result.why === "noAgent" ? { offer: "newChat" as const } : {}) });
    } else setNotice(null);
    return result.state !== "refused";
  }, [refusalOf]);

  // A chat that was started with a message: its computer types it once the agent is ready.
  const firstTried = useRef<string | null>(null);
  const ready = lane.target !== null;
  useEffect(() => {
    const { machine, session: { sessionId } } = current();
    const first = stores.outbox.first(machine, sessionId);
    const chat = `${machine}|${sessionId}`;
    if (first === null || !ready || firstTried.current === chat) return;
    firstTried.current = chat;
    const origin: Origin = { from: "first" };
    const toBox = () => stores.texts.together(() => {
      stores.outbox.setFirst(machine, sessionId, null);
      stores.drafts.set(place, (below) => (below.trim() === "" ? first : `${first}\n${below}`));
    }).catch(() => undefined);
    void (async () => {
      if (!queue.able) return toBox();
      const result = await delivery.send(first, "queue", origin);
      // Refused before it left: it is still stored as the first message.
      if (!told(result, origin) && stores.outbox.first(machine, sessionId) !== null) await toBox();
    })();
  }, [ready, queue.able, current, delivery, place, stores, told]);

  /** Answers the open question with what was typed. False when it is no answer. */
  async function answerWith(text: string): Promise<boolean> {
    const { asked } = prompting;
    if (!asked || asked.prompt.fallback || asked.prompt.answerStatus) return false;
    const answer = referenceAnswerFromText(asked.prompt, text);
    if (!answer) return false;
    typedText.current = stores.drafts.read(place).text;
    if (referencePromptNeedsConfirmation(asked.prompt, answer)) setTyped({ promptId: asked.prompt.id, answer });
    else {
      const answered = await prompting.answer(asked, answer);
      if (answered !== "busy") problem(answered);
    }
    return true;
  }

  async function hold(why: string | null): Promise<void> {
    const text = stores.drafts.read(place).text;
    if (text.trim() === "") return;
    try {
      await delivery.hold(place, text);
      problem(why);
    } catch {
      problem(say.refusals.notStored);
    }
  }

  async function send(when?: When): Promise<void> {
    const text = stores.drafts.read(place).text;
    if (text.trim() === "") return;
    if (isPromptTooLong(text)) return problem(promptLengthMessage(text));
    recall.current = INITIAL_RECALL;
    if (when === "hold") return hold(null);
    if (prompting.asked) {
      if (!(await answerWith(text))) await hold(say.refusals.promptHeld);
      return;
    }
    const later = facts.running && when !== "now";
    if (later && !queue.able) return problem(say.queue.unsupported);
    haptic("commit");
    const origin: Origin = { from: "box" };
    const sending = delivery.send(text, later ? "queue" : "message", origin);
    transcript.scrollToEnd();
    if (told(await sending, origin) && later) await queue.act({ action: "list" });
  }

  async function sendHeld(row: HeldMessage): Promise<void> {
    if (prompting.asked) return problem(say.refusals.promptHeld);
    const origin: Origin = { from: "held", id: row.id };
    if (facts.running && !queue.able) return problem(say.queue.unsupported);
    haptic("commit");
    told(await delivery.send(row.text, facts.running ? "queue" : "message", origin), origin);
    if (facts.running) await queue.act({ action: "list" });
  }

  function removeHeld(row: HeldMessage): void {
    stores.held.remove(place, row.id);
    const undo: Notice = { text: say.held.removed, problem: false, action: { label: say.undo, onPress: () => {
      stores.held.add(place, row.text);
      setNotice(null);
    } } };
    setNotice(undo);
    clock.after(UNDO_MS, () => setNotice((now) => (now === undo ? null : now)));
  }

  function editHeld(row: HeldMessage): void {
    void stores.texts.together(() => {
      stores.held.remove(place, row.id);
      stores.drafts.set(place, (below) => (below.trim() === "" ? row.text : `${row.text}\n${below}`));
    }).catch(() => problem(say.refusals.notStored));
  }

  async function act(params: QueueParams): Promise<boolean> {
    const reply = await queue.act(params);
    if (reply?.ok && !queuedNothing(reply)) {
      problem(null);
      return true;
    }
    problem(reply === null || (!reply.ok && reply.code === "NO_CONNECTION") ? say.refusals.offline : say.queue.failedAct);
    return false;
  }

  /** The computer sends the message as soon as the turn has ended. */
  async function interrupt(row: QueuedRow): Promise<void> {
    const failed = await stopTurn(current());
    if (failed) return problem(failed);
    await act({ action: "sendNow", id: row.id });
  }

  function type(text: string): void {
    recall.current = INITIAL_RECALL;
    const added = text.length - draft.bodyNow().length >= LARGE_PASTE_BYTES / 4 ? inserted(draft.bodyNow(), text) : "";
    if (added === "" || !isLong(added)) return draft.type(text);
    // The text before it stays. It goes back into the box when it cannot be attached.
    const before = draft.bodyNow();
    draft.replace(before, draft.caretNow());
    void attachments.add([textFile(added)]).then((attached) => {
      if (!attached) insertInto(place, added);
      else if (isShown(place)) setNotice({ text: say.files.pastedText, problem: false });
    });
  }

  function choose(item: Suggestion): void {
    if (!suggestions) return;
    const { wanted: { kind, start, end }, chipOf } = suggestions;
    const body = draft.bodyNow();
    const put = (text: string) => draft.replace(body.slice(0, start) + text + body.slice(end), start + text.length);
    if (kind === "command") return put(slashCommandText(item.id));
    if (kind === "file") {
      const without = body.slice(0, start) + body.slice(end);
      const next = referenceMentionInsertion(without, item.id, start);
      return draft.replace(next.text, next.caret);
    }
    const chip: ChipItem | null = chipOf(item.id);
    if (!chip) return;
    put("");
    draft.name(chipMarkdown(chip));
  }

  async function removeAttachment(file: FileReceipt): Promise<void> {
    if (!(await removeFile(current(), file))) return problem(say.files.removeFailed);
    stores.setFiles(place, stores.files(place).filter((other) => other !== file));
    if (!isShown(place)) return stores.drafts.set(place, (text) => withoutMention(text, file));
    const now = draftNow.current.draft;
    now.replace(withoutMention(now.bodyNow(), file));
  }

  function recallStep(direction: "up" | "down"): boolean {
    const body = draft.bodyNow();
    const next = stepRecall({ state: recall.current, prompts: facts.sentPrompts, direction, composerEmpty: body === "", text: body, caret: draft.caretNow() });
    if (!next) return false;
    recall.current = next;
    draft.replace(next.recalled);
    return true;
  }

  async function save(): Promise<boolean> {
    const text = stores.drafts.read(place).text;
    if (text.trim() === "") return false;
    const saved = await saveDraft(stores, text, named.map(({ displayName }) => displayName), () => stores.drafts.set(place, ""));
    setNotice(saved ? { text: say.saved.done, problem: false } : { text: say.saved.failed, problem: true });
    return saved;
  }

  async function paste(): Promise<void> {
    const text = await attachments.paste(isLong);
    if (text !== null) insertInto(place, text);
  }

  const asking = prompting.asked !== null;
  const sendText = useCallback(async (text: string) => {
    const origin: Origin = { from: "app" };
    const { running } = latest.current.facts;
    if (asking) {
      stores.held.add(placeNow.current, text);
      return problem(say.refusals.promptHeld);
    }
    if (running && !queue.able) return problem(say.queue.unsupported);
    told(await delivery.send(text, running ? "queue" : "message", origin), origin);
  }, [delivery, told, asking, stores, queue.able, problem, say]);
  /** What the agent should do instead goes after the refusal it already took. */
  const sendNote = async (note: string) => {
    const origin: Origin = { from: "app" };
    told(await delivery.send(note, facts.running && queue.able ? "queue" : "message", origin), origin);
  };
  useImperativeHandle(ref, () => ({
    quote: (quote) => draftNow.current.draft.name(citationMarkdown(quote, "").trim()),
    suggest(text) {
      const now = draftNow.current.draft;
      const body = now.bodyNow();
      now.replace(body.trim() === "" ? text : `${body}\n${text}`);
    },
    send: (text) => void sendText(text),
  }), [sendText]);

  return {
    place, stores, draft, delivery, prompting, queue, stopping, control, suggestions, attachments, notice, dismiss, told,
    say: (text: string) => setNotice({ text, problem: false }),
    typed, onTyped: setTyped, editing, setEditing, files: named, held: stores.held.read(place).filter(({ text }) => text !== ""),
    unresolved: delivery.unresolved(place), onTheWay: delivery.onTheWay(place).length > 0, unsaved: stores.texts.unsaved(),
    send, sendHeld, removeHeld, editHeld, act, interrupt, type, choose, removeAttachment, recallStep, save, paste, sendNote, current,
  };
}
export type Composing = ReturnType<typeof useComposer>;
