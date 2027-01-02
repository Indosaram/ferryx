// A chat on a phone for tests of its message box: the real screens and stores over a computer whose
// agent the test decides. The transcript is a stand-in that only records what it is told.
import { createHash } from "node:crypto";

import { act, fireEvent, screen } from "@testing-library/react-native";
import { createElement, useCallback, useMemo, useRef, useSyncExternalStore } from "react";

import type { ResponseLike } from "../../../connection/types";
import { computer, layOut, openPhone, openRow, SIGNED_IN } from "../../testing/phone";
import { agent } from "../../worktrees/screenTesting";
import type { SessionContentProps } from "../../worktrees/sessionContent";
import { answer, project, refusal, type SessionRow, worktree, worktreeComputer } from "../../worktrees/testing";
import { Composer } from "../composer";
import type { ComposerHandle, ChatLane, OutgoingMessage, TranscriptFacts } from "../transcript/contract";

export const QUEUE = "sendQueueV1";
type Asked = { readonly method: string; readonly path: string; readonly query: URLSearchParams; readonly body: { requestId?: string; params?: Record<string, unknown>; [name: string]: unknown } | undefined };
type Handler = (asked: Asked) => ResponseLike | Promise<ResponseLike>;
type Row = { id: string; text: string; state: string; reason?: string };
const done = (data: unknown = {}) => answer({ ok: true, data });
/** The connection ends before the answer is here. */
export const lost = (): never => {
  throw new Error("The connection ended");
};

let shown: { facts: TranscriptFacts; listeners: Set<() => void>; outgoing: OutgoingMessage[]; handle: { current: ComposerHandle | null }; providerSession: unknown; replacement: string | null; away: boolean; frame: (frame: string) => void };
const fresh = (facts: Partial<TranscriptFacts>): typeof shown => ({
  facts: { empty: false, running: false, composer: null, contextTokens: null, sentPrompts: [], ...facts },
  listeners: new Set(), outgoing: [], handle: { current: null }, providerSession: undefined, replacement: null, away: false, frame: () => {},
});

/** Takes the place of the chat screen, whose own tests are beside it. */
export function TestChat({ target, session, link, computer: { state } }: SessionContentProps) {
  const facts = useSyncExternalStore((listener) => {
    shown.listeners.add(listener);
    return () => void shown.listeners.delete(listener);
  }, () => shown.facts);
  const { capabilities } = state();
  const frames = useRef(new Set<(frame: string) => void>());
  shown.frame = (frame) => frames.current.forEach((listener) => listener(frame));
  const sessionId = shown.replacement ?? session.sessionId;
  // As in the app, both stay the same while the list of sessions is read again.
  const lineOut = useMemo(() => ({ ...link, connection: () => (shown.away ? null : link.connection()) }), [link]);
  const onFrame = useCallback((listener: (frame: string) => void) => {
    frames.current.add(listener);
    return () => void frames.current.delete(listener);
  }, []);
  const lane = useMemo((): ChatLane => ({
    machine: target.machine, session: { ...session, sessionId, providerSession: shown.providerSession }, capabilities,
    link: lineOut,
    target: { target: { hostId: "host-1", ownerId: "owner-1", epoch: "7", backendSessionId: sessionId } },
    onFrame,
    refreshTarget() {},
  }), [target.machine, session, sessionId, lineOut, onFrame, capabilities]);
  const transcript = useMemo(() => ({
    showOutgoing: (message: OutgoingMessage) => void shown.outgoing.push(message),
    withdrawOutgoing: (id: string) => void (shown.outgoing = shown.outgoing.filter((message) => message.id !== id)),
    refresh() {},
    scrollToEnd() {},
  }), []);
  return createElement(Composer, { lane, facts, transcript, ref: shown.handle });
}

type Options = {
  readonly facts?: Partial<TranscriptFacts>;
  readonly capabilities?: string[];
  readonly sessions?: SessionRow[];
  readonly stored?: Record<string, string>;
  readonly pullRequest?: boolean;
  readonly providerSession?: unknown;
  /** What the computer says of its sessions: `{ backendSessionId, state }`. */
  readonly attention?: object[];
  readonly before?: (computer: ReturnType<typeof agentComputer>) => void;
};

/** What the computer knows about the chat "one", and each request it got. */
function agentComputer() {
  const asked: Asked[] = [];
  const has = { prompt: null as object | null, revision: "r1", queue: [] as Row[], turns: [] as object[], routes: {} as Record<string, Handler> };
  const own: Record<string, Handler> = {
    "GET prompt": () => answer({ prompt: has.prompt, screenRevision: has.revision }),
    "GET history": () => answer({ source: "native", availability: "native", turns: has.turns }),
    "POST queue": ({ body }) => {
      const params = body?.params ?? {};
      if (params.action === "enqueue") has.queue = [...has.queue, { id: String(body?.requestId), text: String(params.text), state: "queued" }];
      if (params.action === "edit") has.queue = has.queue.map((row) => (row.id === params.id ? { ...row, text: String(params.text) } : row));
      if (params.action === "remove" || params.action === "sendNow") has.queue = has.queue.filter(({ id }) => id !== params.id);
      return done({ rows: has.queue });
    },
    "POST files": ({ body }) => {
      const { name, mediaType, sizeBytes, contentBase64 } = (body?.params ?? {}) as { name: string; mediaType: string; sizeBytes: number; contentBase64: string };
      const sha256 = createHash("sha256").update(Buffer.from(contentBase64, "base64")).digest("hex");
      return done({ displayName: name, mentionText: `@.ferryx/${name} `, receipt: { hostId: "host-1", attachmentId: `file-${name}`, sha256, sizeBytes, mediaType } });
    },
    "DELETE files/id": () => answer({}),
    "POST submit": () => done(),
    "POST stop": () => done(),
    "POST control": () => done({ status: "applied" }),
    "POST answer": () => {
      has.prompt = null;
      return done();
    },
    "POST prompt/resolve": () => {
      has.prompt = null;
      return done();
    },
    "POST acknowledge-outcome": () => done(),
    "GET workspace-files": () => answer({ files: [] }),
  };
  return {
    has,
    asked,
    of: (name: string) => asked.filter(({ method, path }) => `${method} ${path}` === name),
    handle: (name: string) => has.routes[name] ?? own[name],
  };
}

export async function chatPhone({ facts = {}, capabilities = [QUEUE], sessions = [agent("one"), agent("two")], pullRequest = false, providerSession, attention = [], before, stored = SIGNED_IN }: Options = {}) {
  shown = fresh(facts);
  shown.providerSession = providerSession;
  const chat = agentComputer();
  before?.(chat);
  const login = worktree("app", "login", pullRequest ? { pullRequest: { prNumber: 12, state: "open", repo: "me/app", url: "https://github.com/me/app/pull/12" } as never } : {});
  const studio = worktreeComputer({ projects: [project("app", [login])], sessions, capabilities });
  studio.has.attention = attention;
  studio.has.routes["GET /api/v1/capabilities"] = () => answer({ daemonEpoch: "7", referenceHostId: "host-1", referenceOwnerId: "owner-1", capabilities: studio.has.capabilities });
  const { connection } = studio;
  const plain = connection.fetch.bind(connection);
  connection.fetch = async (path, init) => {
    const match = /^\/api\/v1\/reference-chat\/[^/]+\/([^?]+)(?:\?(.*))?$/.exec(path);
    if (!match?.[1]) return plain(path, init);
    const { method = "GET", body } = init ?? {};
    const one: Asked = { method, path: match[1], query: new URLSearchParams(match[2]), body: typeof body === "string" ? JSON.parse(body) : undefined };
    chat.asked.push(one);
    const route = match[1].startsWith("files/") ? `${method} files/id` : `${method} ${match[1]}`;
    return (await chat.handle(route)?.(one)) ?? refusal("NOT_FOUND", 404);
  };
  const phone = await openPhone({ stored, computers: [computer("studio")], open: async () => connection });
  await act(async () => studio.subscribed());
  await phone.settled();
  await layOut("home");
  await openRow("session:one");
  await screen.findByTestId("message");
  await phone.settled();
  return {
    phone,
    studio,
    chat,
    handle: () => shown.handle.current!,
    outgoing: () => shown.outgoing,
    async say(more: Partial<TranscriptFacts>) {
      await act(async () => {
        shown.facts = { ...shown.facts, ...more };
        for (const listener of [...shown.listeners]) listener();
      });
      await phone.settled();
    },
    /** The message box finds no connection, until it is back. */
    away: (on: boolean) => void (shown.away = on),
    /** The screen goes on with another session, without closing the message box. */
    async replaceSession(sessionId: string) {
      await act(async () => {
        shown.replacement = sessionId;
        shown.facts = { ...shown.facts };
        for (const listener of [...shown.listeners]) listener();
      });
      await phone.settled();
    },
    /** The agent asks, or has got its answer. */
    async ask(prompt: object | null, revision = "r1") {
      chat.has.prompt = prompt;
      chat.has.revision = revision;
      await act(async () => shown.frame(JSON.stringify({ type: "agentPromptChanged", sessionId: "one" })));
      await phone.settled();
    },
    text: () => screen.getByTestId("message").props.value as string,
    async type(text: string) {
      await fireEvent.changeText(screen.getByTestId("message"), text);
      await fireEvent(screen.getByTestId("message"), "selectionChange", { nativeEvent: { selection: { start: text.length, end: text.length } } });
      await phone.settled();
    },
    async press(testID: string) {
      await fireEvent.press(screen.getByTestId(testID));
      await phone.settled();
    },
    async pressText(text: string) {
      await fireEvent.press(screen.getByText(text));
      await phone.settled();
    },
    async open(row: string) {
      await openRow(row);
      await phone.settled();
    },
  };
}
export type ChatPhone = Awaited<ReturnType<typeof chatPhone>>;

export const question = (more: object = {}) => ({ promptId: "p1", agent: "claude", kind: "question", title: "Colour", question: "Which colour?", options: [{ label: "Red" }, { label: "Blue" }], multiSelect: false, customOptionIndex: 2, ...more });
export const approval = (more: object = {}) => ({ promptId: "p2", agent: "claude", kind: "approval", title: "Bash", question: "Run this command?", body: "rm -rf build", options: [{ label: "Yes" }, { label: "Yes, and don't ask again for rm" }, { label: "No" }], multiSelect: false, customOptionIndex: null, ...more });
export const MODELS = {
  apply: "command", current: "opus",
  choices: [{ id: "opus", label: "Opus", efforts: ["low", "high"], contextTokens: 200_000 }, { id: "haiku", label: "Haiku", efforts: [], contextTokens: 200_000 }],
};
export const composerOf = (more: object = {}) => ({ models: MODELS, options: [], slashCommands: [], followUp: { queue: true, steer: true }, ...more }) as unknown as NonNullable<TranscriptFacts["composer"]>;
