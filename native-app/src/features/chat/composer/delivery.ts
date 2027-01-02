// How a message gets to the agent at most once. It is stored before it is sent, under the id of its
// request. A refusal puts it back into the message box. Without an answer it is held: looking for it
// only reads, and sending it again is a press of its own that repeats the same id.
import type { ChatLane, ReferenceTargetRef, TranscriptHandle, TranscriptFacts } from "../transcript/contract";
import type { Outgoing } from "./outbox";
import { parseSendQueueRows, REFERENCE_SUBMIT_MAX_CHARS, referenceMentionPathOf, referenceSentWords, type Reply } from "./shared";
import type { Stores } from "./stores";
import { isUnknown, NO_CONNECTION, NO_TARGET, post, read } from "./wire";

export type Refusal = "empty" | "noTarget" | "offline" | "tooLong" | "unresolved" | "busy" | "notStored" | "viewOnly" | "noAgent" | "refused";
export type Origin = { readonly from: "box" } | { readonly from: "held"; readonly id: string }
  /** The transcript or a note: sending it leaves the message box alone. Refused, its text goes there. */
  | { readonly from: "app" }
  /** The first message of a chat that was started with one. */
  | { readonly from: "first" };
export type SendResult = { readonly state: "sent" } | { readonly state: "unknown" } | { readonly state: "refused"; readonly why: Refusal };
export type CheckResult = "arrived" | "notFound" | "offline";

export type DeliveryPorts = {
  readonly stores: Stores;
  readonly lane: () => ChatLane;
  readonly transcript: () => TranscriptHandle;
  readonly facts: () => TranscriptFacts;
  readonly now: () => number;
  readonly newId: () => string;
};
export type Delivery = ReturnType<typeof createDelivery>;

const refused = (why: Refusal): SendResult => ({ state: "refused", why });
export const above = (text: string, below: string): string => (below.trim() === "" ? text : `${text}\n${below}`);
/** How far the clocks of a phone and a computer may be apart. */
const CLOCKS_MS = 5_000;

function whyOf(reply: Extract<Reply, { ok: false }>): Refusal {
  switch (reply.code) {
    case "FORBIDDEN":
      return "viewOnly";
    case "UNSUPPORTED":
    case "AGENT_NOT_RUNNING":
      return "noAgent";
    case NO_CONNECTION:
      return "offline";
    case NO_TARGET:
      return "noTarget";
    default:
      return "refused";
  }
}

export function createDelivery({ stores, lane, transcript, facts, now, newId }: DeliveryPorts) {
  const { texts, drafts, held, outbox } = stores;
  const same = (a: string, b: string) => {
    const [words, others] = [referenceSentWords(a), referenceSentWords(b)];
    // Two messages that are only files are not the same message.
    return words === "" && others === "" ? a.trim() === b.trim() : words === others;
  };
  const mentions = (text: string, mention: string) => {
    const path = referenceMentionPathOf(mention);
    return path !== null && text.includes(`@${path}`);
  };

  const unresolved = (target: ReferenceTargetRef) => outbox.read(target).filter(({ id }) => !stores.isFlying(id));

  function restore(target: ReferenceTargetRef, text: string, origin: Origin): void {
    if (origin.from === "held") held.add(target, text);
    else drafts.set(target, (below) => above(text, below));
  }

  async function carry(at: ChatLane, target: ReferenceTargetRef, message: Outgoing, origin: Origin, again: boolean): Promise<SendResult> {
    const { id, text, kind } = message;
    const files = stores.files(target);
    const view = transcript();
    if (kind === "message") view.showOutgoing({ id, text, at: message.at });
    let reply: Reply;
    try {
      reply = kind === "message"
        ? await post(at, "submit", { requestId: id, params: { text, attachmentIds: [], origin: "chat" } })
        : await post(at, "queue", { requestId: id, params: { action: "enqueue", text } });
      // The first request with this id is still being worked on.
      if (again && !reply.ok && reply.code === "REQUEST_CONFLICT") reply = { ok: false, code: "OPERATION_OUTCOME_UNKNOWN", message: "" };
      if (reply.ok || !isUnknown(reply)) {
        const ok = reply.ok;
        const waiting = outbox.read(target).some((row) => row.id === id);
        await texts.together(() => {
          outbox.remove(target, id);
          // Not when the person signed out meanwhile: then it is gone from the outbox too.
          if (!ok && waiting) restore(target, text, origin);
        }).catch(() => console.warn("The end of a send could not be stored"));
      }
    } finally {
      stores.setFlying(id, false);
    }
    if (reply.ok) {
      const sent = files.filter(({ mentionText }) => mentions(text, mentionText));
      if (sent.length > 0) stores.setFiles(target, stores.files(target).filter((file) => !sent.includes(file)));
      view.refresh();
      return { state: "sent" };
    }
    if (kind === "message") view.withdrawOutgoing(id);
    view.refresh();
    if (isUnknown(reply)) return { state: "unknown" };
    console.warn("A message was refused", reply.code);
    return refused(whyOf(reply));
  }

  return {
    /** Without an answer so far, and no longer waited for: the person decides. */
    unresolved,
    onTheWay: (target: ReferenceTargetRef) => outbox.read(target).filter(({ id }) => stores.isFlying(id)),

    /** Resolves once the computer answered, or did not. What is refused stays where it was. */
    async send(raw: string, kind: Outgoing["kind"], origin: Origin): Promise<SendResult> {
      const at = lane();
      const { target } = at;
      const text = raw.trim();
      if (text === "") return refused("empty");
      if (!target) return refused("noTarget");
      if (!at.link.connection()) return refused("offline");
      if (text.length > REFERENCE_SUBMIT_MAX_CHARS) return refused("tooLong");
      const before = outbox.read(target);
      if (before.length > 0) return refused(before.some(({ id }) => stores.isFlying(id)) ? "busy" : "unresolved");
      const message: Outgoing = { id: newId(), text, at: now(), kind, repeated: facts().sentPrompts.some((earlier) => same(earlier, text)) };
      stores.setFlying(message.id, true);
      try {
        await texts.together(() => {
          outbox.add(target, message);
          if (origin.from === "box") drafts.set(target, "");
          if (origin.from === "held") held.remove(target, origin.id);
          if (origin.from === "first") outbox.setFirst(at.machine, at.session.sessionId, null);
          // The same words held earlier are this message.
          const twin = held.read(target).find((row) => row.text.trim() === text);
          if (twin && origin.from === "box") held.remove(target, twin.id);
        });
      } catch {
        outbox.remove(target, message.id);
        restore(target, raw, origin);
        stores.setFlying(message.id, false);
        return refused("notStored");
      }
      return carry(at, target, message, origin, false);
    },

    /** Looks for a message without an answer. Sends nothing. */
    async check(message: Outgoing): Promise<CheckResult> {
      const at = lane();
      const { target } = at;
      if (!target || !at.link.connection()) return "offline";
      const arrived = async (): Promise<CheckResult> => {
        await texts.together(() => outbox.remove(target, message.id)).catch(() => console.warn("The end of a send could not be stored"));
        stores.changed();
        transcript().refresh();
        return "arrived";
      };
      if (message.kind === "queue") {
        const reply = await post(at, "queue", { requestId: newId(), params: { action: "list" } });
        if (!reply.ok) return "offline";
        if (parseSendQueueRows(reply.data)?.some(({ id }) => id === message.id)) return arrived();
      }
      const page = await read(at, "history", { limit: "40" });
      if (!Array.isArray(page?.turns)) return "offline";
      const said = (page.turns as readonly { role?: unknown; startedAt?: unknown; parts?: unknown }[]).some(({ role, startedAt, parts }) => {
        if (role !== "user" || !Array.isArray(parts)) return false;
        const words = parts.flatMap((part: { kind?: unknown; text?: unknown }) => (part?.kind === "text" && typeof part.text === "string" ? [part.text] : [])).join("\n");
        if (!same(words, message.text)) return false;
        const started = typeof startedAt === "string" ? Date.parse(startedAt) : Number.NaN;
        return Number.isNaN(started) ? !message.repeated : started >= message.at - CLOCKS_MS;
      });
      return said ? arrived() : "notFound";
    },

    /** The person sends it once more, knowingly. The computer answers a known id without typing it again. */
    async again(message: Outgoing): Promise<SendResult> {
      const at = lane();
      const { target } = at;
      if (!target) return refused("noTarget");
      if (!at.link.connection()) return refused("offline");
      if (stores.isFlying(message.id)) return refused("busy");
      // While the person was asked it was found after all, or another chat was opened.
      if (!outbox.read(target).some(({ id }) => id === message.id)) return { state: "sent" };
      stores.setFlying(message.id, true);
      return carry(at, target, message, { from: "box" }, true);
    },

    /** Gives the text back to the message box. */
    async edit(target: ReferenceTargetRef, message: Outgoing): Promise<void> {
      await texts.together(() => {
        outbox.remove(target, message.id);
        drafts.set(target, (below) => above(message.text, below));
      }).catch(() => undefined);
    },

    async discard(target: ReferenceTargetRef, message: Outgoing): Promise<void> {
      await texts.together(() => outbox.remove(target, message.id)).catch(() => undefined);
      stores.changed();
    },

    /** The transcript shows a message whose answer got lost. */
    seen(target: ReferenceTargetRef, sentPrompts: readonly string[]): void {
      const found = unresolved(target).filter(({ text, repeated }) => !repeated && sentPrompts.some((said) => same(said, text)));
      if (found.length === 0) return;
      void texts.together(() => found.forEach(({ id }) => outbox.remove(target, id))).catch(() => undefined);
      stores.changed();
    },

    /** Keeps a message on the phone until the person sends it. */
    hold(target: ReferenceTargetRef, text: string): Promise<void> {
      return texts.together(() => {
        held.add(target, text);
        drafts.set(target, "");
      });
    },
  };
}
