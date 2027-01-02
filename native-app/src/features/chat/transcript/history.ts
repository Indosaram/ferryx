// What was said in one session: reads the newest page again when it changed, older pages when they are
// wanted, and knows the messages that are on their way.
import { ConnectionError } from "../../../connection/faults";
import type { Link } from "../../../connection/link";
import type { AppStatePort, Clock } from "../../../connection/types";
import type { ChatSession, OutgoingMessage } from "./contract";
import { type Entry, entriesOf, joinOf, legacyEntries, textOf } from "./entries";
import { type ChatRequests, codeOf, createChatRequests, type Identity, parsedJson } from "./requests";
import {
  createReferenceHistorySync, type HistoryCursor, type HistoryPage, type HistoryTicket, type LegacyRecord, mapAgentConversation,
  referenceHistoryErrorIsIdentity, referenceHistoryTurnFingerprints, referenceSentWords, referenceTargetKey, type ReferenceTargetRef,
} from "./shared";

const POLL_MS = 3_000;
/** What older pages may hold. Past it the newest of them are let go, and the end is read again on the way back. */
export const OLDER_TURNS = 3_000;
const OLDER_CHARS = 4_000_000;

/** Why the chat is not current, or not there. */
export type ChatProblem = "refresh" | "load" | "unavailable" | "notStarted" | "noAgent" | "older";

export type ChatState = {
  /** "opening": neither the computer nor the phone's own copy said anything yet. */
  readonly phase: "opening" | "shown";
  readonly entries: readonly Entry[];
  /** The newest page, for what it says besides its turns. */
  readonly page: HistoryPage | null;
  /** From the phone's own copy; nothing was read from the computer since. */
  readonly stored: boolean;
  readonly older: "none" | "more" | "loading";
  /** Older pages were read, so the start of the conversation is worth naming. */
  readonly loadedOlder: boolean;
  /** Turns between the last one shown and the newest were let go. */
  readonly cut: boolean;
  readonly problem: ChatProblem | null;
  readonly identity: Identity | null;
  readonly target: ReferenceTargetRef | null;
};

export type HistoryPorts = {
  readonly link: Pick<Link, "connection" | "subscribe">;
  readonly clock: Clock;
  readonly app: AppStatePort;
  readonly session: ChatSession;
  readonly requests?: ChatRequests;
};

export type ChatHistory = ReturnType<typeof createChatHistory>;

type Pending = { readonly entry: Entry; readonly known: ReadonlySet<string>; readonly count: number };

const sizeOf = (entry: Entry): number => entry.parts.reduce((sum, part) => sum + (part.kind === "tool" ? part.input.length + part.output.length : "text" in part ? (part.text?.length ?? 0) : 0), 0);

export function createChatHistory({ link, clock, app, session, requests = createChatRequests(link, session.sessionId, session.agentType ?? "") }: HistoryPorts) {
  const { sessionId } = session;
  const listeners = new Set<() => void>();
  const sync = createReferenceHistorySync();
  const abort = new AbortController();
  let state: ChatState = {
    phase: "opening", entries: [], page: null, stored: false, older: "none", loadedOlder: false, cut: false,
    problem: session.agentType ? null : "noAgent", identity: null, target: null,
  };
  let connection = link.connection();
  let identifying: Promise<void> | null = null;
  let newest: readonly Entry[] = [];
  let older: readonly Entry[] = [];
  let pending: readonly Pending[] = [];
  /** Where the newest page starts; older pages read from here. */
  let start: HistoryCursor | null = null;
  let next: HistoryCursor | null = null;
  let legacy: { records: Map<number, LegacyRecord>; cursor: number | null; reading: Promise<void> | null } | null = null;
  /** Counts what makes an older page that is still out useless. */
  let olderRun = 0;
  let refusedOpening = false;
  let over = false;

  const set = (change: Partial<ChatState>) => {
    if (over) return;
    state = { ...state, ...change };
    for (const listener of [...listeners]) listener();
  };
  const shown = (): readonly Entry[] => {
    const all = [...older, ...(state.cut ? [] : newest), ...pending.map(({ entry }) => entry)];
    return all.length === state.entries.length && all.every((entry, index) => entry === state.entries[index]) ? state.entries : all;
  };

  /** A message on its way goes once a turn that says the same appeared since. Each such turn stands for one. */
  function settlePending(): void {
    const used = new Map<string, number>();
    pending = pending.filter(({ entry, known, count }) => {
      const words = referenceSentWords(textOf(entry.parts));
      const same = newest.filter((turn) => turn.role === "user" && referenceSentWords(textOf(turn.parts)) === words);
      const fresh = Math.max(same.filter(({ id }) => !known.has(id)).length, same.length - count);
      const taken = used.get(words) ?? 0;
      if (fresh <= taken) return true;
      used.set(words, taken + 1);
      return false;
    });
  }

  function dropOlder(): void {
    olderRun += 1;
    older = [];
  }

  function take(page: HistoryPage): void {
    const before = newest;
    newest = entriesOf(page.turns, before);
    const from = page.cursor ?? null;
    const moved = from?.streamId !== start?.streamId || from?.offset !== start?.offset;
    let change: Partial<ChatState> = {};
    if (state.loadedOlder && moved && !state.cut) {
      // The window moved on over the same conversation: what it left behind joins the older turns. Past
      // the end of the old window nobody knows what is missing between, so the older ones go.
      const join = from && start && from.streamId === start.streamId && from.offset > start.offset && newest.length > 0 ? joinOf(before, newest) : -1;
      if (join >= 0) older = [...older, ...before.slice(0, join)];
      else {
        dropOlder();
        change = { loadedOlder: false };
      }
    } else if (state.cut && from?.streamId !== start?.streamId) {
      dropOlder();
      change = { loadedOlder: false, cut: false };
    } else if (moved && !state.cut) olderRun += 1;
    start = from;
    if (!(change.loadedOlder ?? state.loadedOlder)) {
      next = from;
      change = { ...change, older: page.hasMore && from ? "more" : "none" };
    }
    settlePending();
    state = { ...state, ...change };
    set({ phase: "shown", stored: false, problem: null, page, entries: shown() });
  }

  function clear(problem: ChatProblem): void {
    newest = [];
    dropOlder();
    start = next = null;
    pending = problem === "notStarted" ? pending : [];
    set({ phase: "shown", stored: false, page: null, older: "none", loadedOlder: false, cut: false, problem, entries: shown() });
  }

  async function read(ticket: HistoryTicket | null): Promise<void> {
    const { target } = state;
    if (!ticket || !target || over) return;
    let follow: HistoryTicket | null = null;
    try {
      const answer = await requests.history(target, { after: ticket.after }, abort.signal);
      if (over || !state.target || referenceTargetKey(state.target) !== ticket.targetKey) return void sync.settle(ticket, { kind: "dropped" });
      const settled = sync.settle(ticket, answer.kind === "page" ? { kind: "page", page: answer.page, fingerprints: referenceHistoryTurnFingerprints(answer.body, answer.page.turns) } : answer);
      if (settled.kind === "full") follow = settled.ticket;
      else if (settled.kind !== "stale") follow = settled.followUp;
      if (settled.kind === "page") take(settled.page);
    } catch (error) {
      if (over) return;
      const code = codeOf(error);
      const settled = sync.settle(ticket, { kind: ticket.after && code === "MALFORMED_RESPONSE" ? "malformed" : "failed" });
      // Another read or another target took its place, and this answer is about neither.
      if (settled.kind === "stale" || !state.target || referenceTargetKey(state.target) !== ticket.targetKey) return;
      if (settled.kind === "full") follow = settled.ticket;
      else {
        if (referenceHistoryErrorIsIdentity(code)) return refused(code);
        if (settled.kind === "idle") follow = settled.followUp;
        // An agent that is still starting has not named its conversation yet; only a second refusal counts.
        if (code === "CONTROL_CONFLICT" && state.page === null && !refusedOpening) refusedOpening = true;
        else failed(error);
      }
    }
    await read(follow);
  }

  function failed(error: unknown): void {
    // The strip above says that the computer is away.
    if (error instanceof ConnectionError && !link.connection()) return;
    set({ problem: state.entries.length > 0 ? "refresh" : "load" });
  }

  async function refused(code: string): Promise<void> {
    sync.noteCleared();
    if (code === "TARGET_EXPIRED" || code === "FORBIDDEN") {
      await identify();
      if (over) return;
      if (code === "TARGET_EXPIRED") {
        // Another daemon runs the same session now: what was said did not change.
        if (state.target) return;
      }
    }
    if (code === "NOT_FOUND" && state.page === null) set({ phase: "shown", problem: "notStarted" });
    else clear(code === "NOT_FOUND" ? "notStarted" : "unavailable");
  }

  async function readLegacy(cursor: number | null): Promise<void> {
    if (!legacy || legacy.reading) return;
    const mine = legacy;
    await (mine.reading = (async () => {
    try {
      const page = await requests.legacy(cursor, abort.signal);
      if (over || legacy !== mine) return;
      if (cursor !== null || mine.records.size === 0) mine.cursor = page.nextCursor;
      for (const record of page.items) mine.records.set(record.ordinal, record);
      newest = legacyEntries(mapAgentConversation([...mine.records.values()]), newest);
      settlePending();
      set({
        phase: "shown", stored: false, problem: newest.length > 0 ? null : "notStarted", entries: shown(),
        older: mine.cursor === null ? "none" : "more", loadedOlder: state.loadedOlder || cursor !== null,
      });
    } catch (error) {
      if (over || legacy !== mine) return;
      if (cursor !== null) set({ older: "more", problem: "older" });
      else if (codeOf(error) === "TRANSCRIPT_NOT_FOUND") set({ phase: "shown", problem: "notStarted" });
      else failed(error);
    }
    })());
    mine.reading = null;
  }

  /** Asks the computer who it is, and which conversation the agent writes. Without an owner it has only the older kind of history. */
  function identify(): Promise<void> {
    identifying ??= (async () => {
      const [identity, providerSessionId] = await Promise.all([requests.identity(abort.signal), requests.providerSession(abort.signal).catch(() => null)]);
      if (over) return;
      const target = identity.ownerId === null ? null : {
        target: { hostId: identity.hostId, ownerId: identity.ownerId, epoch: identity.epoch, backendSessionId: sessionId },
        // A computer that does not answer now did not say that the conversation ended.
        providerSessionId: providerSessionId ?? state.target?.providerSessionId ?? null,
      };
      if (target && state.target && target.providerSessionId !== state.target.providerSessionId && state.target.providerSessionId) {
        newest = [];
        dropOlder();
        start = next = null;
        state = { ...state, page: null, loadedOlder: false, older: "none", cut: false, entries: shown() };
      }
      sync.setDeltaEnabled(identity.capabilities.includes("referenceHistoryDeltaV1"));
      sync.bind(target);
      if (!target) legacy ??= { records: new Map(), cursor: null, reading: null };
      else legacy = null;
      set({ identity, target });
    })()
      .catch((error: unknown) => {
        if (!over) failed(error);
      })
      .finally(() => {
        identifying = null;
      });
    return identifying;
  }

  async function look(reason: "poll" | "visibility" | "reconnect"): Promise<void> {
    if (over || !session.agentType || !connection || !app.visible()) return;
    if (!state.identity) await identify();
    if (over || !state.identity) return;
    if (legacy) await readLegacy(null);
    else await read(sync.begin(reason));
  }

  const onLink = () => {
    const now = link.connection();
    if (now === connection) return;
    connection = now;
    // A computer that was away may run another daemon by now.
    if (now) void identify().then(() => look("reconnect"));
  };
  const stops = [
    link.subscribe(onLink),
    app.subscribe((visible) => visible && void look("visibility")),
    clock.every(POLL_MS, () => void look("poll")),
  ];
  void look("poll");

  function keepBounds(): void {
    let chars = 0;
    let count = 0;
    while (count < older.length && count < OLDER_TURNS && chars < OLDER_CHARS) chars += sizeOf(older[count++]!);
    if (count === older.length) return;
    older = older.slice(0, count);
    state = { ...state, cut: true };
  }

  return {
    state: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    requests,
    /** A chat that was kept on the phone, until the computer answers. */
    restore(page: HistoryPage): void {
      if (state.phase !== "opening" || over) return;
      newest = entriesOf(page.turns, []);
      set({ phase: "shown", stored: true, page, entries: shown() });
    },
    onFrame(frame: string): void {
      if (over || !state.target || !frame.includes("referenceHistoryChanged")) return;
      const event = parsedJson(frame);
      if (!event) return;
      if (app.visible()) void read(sync.onFrame(event));
      else if (sync.acceptsFrame(event)) sync.noteDeferred();
    },
    refresh: () => void look("visibility"),
    /** The computer refused the target elsewhere. */
    refreshTarget: () => void identify(),
    async loadOlder(): Promise<void> {
      if (state.older !== "more") return;
      set({ older: "loading", problem: state.problem === "older" ? null : state.problem });
      if (legacy) {
        await legacy.reading;
        return readLegacy(legacy?.cursor ?? null);
      }
      const { target } = state;
      const cursor = next;
      const run = olderRun;
      if (!target || !cursor || state.stored) return set({ older: "more" });
      try {
        const answer = await requests.history(target, { cursor }, abort.signal);
        if (over) return;
        // What made it useless also said whether there is more.
        if (run !== olderRun) return;
        if (answer.kind !== "page") return set({ older: "more" });
        const { page } = answer;
        const known = new Set([...older, ...newest].map(({ id }) => id));
        older = [...entriesOf(page.turns, []).filter(({ id }) => !known.has(id)), ...older];
        const from = page.cursor ?? null;
        next = from?.streamId === cursor.streamId ? from : null;
        keepBounds();
        set({ loadedOlder: true, older: page.hasMore && next ? "more" : "none", entries: shown() });
      } catch {
        if (!over && run === olderRun) set({ older: "more", problem: "older" });
      }
    },
    /** Back to the newest turns after `cut`. */
    showNewest(): void {
      if (!state.cut) return;
      dropOlder();
      next = start;
      state = { ...state, cut: false, loadedOlder: false, older: next ? "more" : "none" };
      set({ entries: shown() });
    },
    showOutgoing({ id, text, at }: OutgoingMessage): void {
      if (pending.some(({ entry }) => entry.id === id)) return;
      const words = referenceSentWords(text);
      const same = newest.filter((turn) => turn.role === "user" && referenceSentWords(textOf(turn.parts)) === words);
      const entry: Entry = { id, role: "user", startedAt: new Date(at).toISOString(), parts: [{ kind: "text", text }], pending: true };
      pending = [...pending, { entry, known: new Set(same.map((turn) => turn.id)), count: same.length }];
      set({ phase: "shown", entries: shown() });
    },
    withdrawOutgoing(id: string): void {
      pending = pending.filter(({ entry }) => entry.id !== id);
      set({ entries: shown() });
    },
    dispose(): void {
      over = true;
      abort.abort();
      sync.invalidateFlight();
      for (const stop of stops) stop();
      listeners.clear();
    },
  };
}
