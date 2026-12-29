// A supervisor holder for UI tests: the chat fake plus pane sessions that take requests, so the
// supervisor chat's ordinary pane chat can send, stop, queue and stage files against it.
import { createFakeChatTransport, type FakeChatTransport } from "./supervisorChatFake";
import type {
  ChatAnswer,
  ChatOp,
  ChatResult,
  SupervisorChatTransport,
  SupervisorPaneFileLimits,
  SupervisorSession,
} from "./supervisorChatTypes";

export type PaneRequestOp = Extract<ChatOp, { readonly op: "supervisorPane" }>;
export type PaneRequest = { readonly kind: string; readonly requestId: string; readonly params?: unknown };
type PaneAnswer = ChatResult<ChatAnswer<PaneRequestOp>>;

export type PaneHolderOptions = {
  /** What `supervisorSessions` lists; the fake's empty list when absent. */
  readonly sessions?: readonly SupervisorSession[];
  /** What the holder takes as files; none (an older holder) when absent. */
  readonly files?: SupervisorPaneFileLimits;
  /** Answers one pane request; the ordinary answer of its kind when it returns undefined. */
  readonly pane?: (session: string, request: PaneRequest) => PaneAnswer | Promise<PaneAnswer> | undefined;
  readonly base?: FakeChatTransport;
};

export const paneAnswer = (data: unknown): PaneAnswer => ({ ok: true, value: { status: 200, body: { ok: true, data } } });

export const paneRefusal = (code: string, message: string): PaneAnswer => ({
  ok: true,
  value: { status: 409, body: { error: { code, message } } },
});

export function paneSession(overrides: Partial<SupervisorSession> = {}): SupervisorSession {
  const choice = { agent: "claude", model: null, effort: null };
  return {
    session: "default",
    kind: "owner",
    address: null,
    title: "Supervisor",
    current: choice,
    wanted: choice,
    state: "live",
    lastError: null,
    activity: "idle",
    waitingOnOwner: false,
    terminalSession: null,
    ...overrides,
  };
}

const ordinary = (kind: string): PaneAnswer =>
  paneAnswer(
    kind === "history"
      ? { source: "claude-transcript", availability: "native", generation: "g", turns: [], hasMore: false }
      : kind === "queue"
        ? { rows: [] }
        : kind === "prompt"
          ? { prompt: null, screenRevision: null }
          : null,
  );

export function paneHolder(options: PaneHolderOptions = {}) {
  const fake = options.base ?? createFakeChatTransport();
  const ops: PaneRequestOp[] = [];
  const transport: SupervisorChatTransport = {
    ...fake,
    async run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> {
      if (op.op === "supervisorSessions" && options.sessions) {
        const value = { sessions: options.sessions, ...(options.files ? { files: options.files } : {}) };
        return { ok: true, value } as ChatResult<ChatAnswer<O>>;
      }
      if (op.op !== "supervisorPane") return fake.run(op);
      const paneOp = op as PaneRequestOp;
      ops.push(paneOp);
      const request = paneOp.request as PaneRequest;
      return (options.pane?.(paneOp.session, request) ?? ordinary(request.kind)) as ChatResult<ChatAnswer<O>>;
    },
  };
  const of = (kind: string) => ops.filter((op) => (op.request as PaneRequest).kind === kind);
  return { transport, fake, ops, of };
}
