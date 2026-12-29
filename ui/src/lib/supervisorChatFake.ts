// An in-memory SupervisorChatTransport for UI lanes' tests and the QA devtools: threads, turns,
// harnesses, memories and an outbox, with the same codes and answers the hub gives. A send
// replies `echo: <prompt>` and emits turnUser/turnAssistant; a repeated requestId is replayed.
import {
  type ChatAnswer,
  type ChatError,
  type ChatEvent,
  type ChatOp,
  type ChatResult,
  type HarnessView,
  type McpServerView,
  type OutboxEntry,
  type ResumeStreamSnapshot,
  type SendTurnResult,
  type SupervisorChatTransport,
  type SupervisorThread,
  type SupervisorTurn,
  type MemorySync,
  type SyncedMemory,
  chatEventTouchesThread,
  MAX_TURN_IMAGES,
} from "./supervisorChatTypes";

export type FakeChatState = {
  readonly machineId: string;
  threads: SupervisorThread[];
  turns: SupervisorTurn[];
  harnesses: HarnessView[];
  mcpServers: McpServerView[];
  memories: SyncedMemory[];
  /** Sent with `queryMemories` when set. */
  memorySync?: MemorySync;
  outbox: OutboxEntry[];
  sent: Map<string, SendTurnResult>;
  streamSnapshots: Map<string, ResumeStreamSnapshot>;
};

export type FakeChatTransport = SupervisorChatTransport & {
  readonly state: FakeChatState;
  /** Every op in call order. */
  readonly calls: ChatOp[];
  /** The next call of `op` fails with `error` once. */
  failNext(op: ChatOp["op"], error: Partial<ChatError> & { readonly code: string }): void;
  emit(event: ChatEvent): void;
};

const AT = "2026-12-16T00:00:00Z";

function failure(code: string, message: string): ChatResult<never> {
  return { ok: false, error: { code, message, status: null, holderMachineId: null, holderLabel: null } };
}

export function createFakeChatTransport(options: { readonly kind?: "desktop" | "phone"; readonly machineId?: string } = {}): FakeChatTransport {
  const state: FakeChatState = {
    machineId: options.machineId ?? "mach-fake",
    threads: [],
    turns: [],
    harnesses: [],
    mcpServers: [],
    memories: [],
    outbox: [],
    sent: new Map(),
    streamSnapshots: new Map(),
  };
  const calls: ChatOp[] = [];
  const failures = new Map<string, ChatError>();
  const handlers = new Set<(event: ChatEvent) => void>();
  let counter = 0;
  const next = (prefix: string) => `${prefix}-${++counter}`;
  const emit = (event: ChatEvent) => {
    for (const handler of [...handlers]) handler(event);
  };

  const answer = (op: ChatOp): ChatResult<unknown> => {
    switch (op.op) {
      case "listThreads": {
        const threads = state.threads.filter((thread) =>
          op.query?.parentThreadId ? thread.parentThreadId === op.query.parentThreadId : op.query?.topLevelOnly ? thread.parentThreadId === null : true,
        );
        return { ok: true, value: { threads } };
      }
      case "createThread":
      case "createChildThread": {
        const parentThreadId = op.op === "createChildThread" ? op.parentThreadId : (op.input.parentThreadId ?? null);
        const thread: SupervisorThread = {
          threadId: op.input.threadId ?? next("thr"),
          parentThreadId,
          title: op.input.title ?? "New thread",
          projectBinding: op.input.projectBinding ?? null,
          workspacePath: op.input.workspacePath ?? null,
          hostId: state.machineId,
          harnessId: op.input.harnessId ?? "mhc",
          modelOverride: op.input.modelOverride ?? null,
          permissionMode: op.input.permissionMode ?? "supervised",
          status: "active",
          childCount: 0,
          createdAt: AT,
          updatedAt: AT,
        };
        state.threads.push(thread);
        return { ok: true, value: thread };
      }
      case "threadDetail": {
        const thread = state.threads.find((t) => t.threadId === op.threadId);
        if (!thread) return failure("NOT_FOUND", `thread not found: ${op.threadId}`);
        const children = state.threads
          .filter((t) => t.parentThreadId === op.threadId)
          .map((child) => {
            const childTurns = state.turns.filter((turn) => turn.threadId === child.threadId);
            const reply = [...childTurns].reverse().find((turn) => turn.role === "assistant");
            return {
              threadId: child.threadId,
              title: child.title,
              harnessId: child.harnessId,
              status: child.status,
              turnCount: childTurns.length,
              latestReply: reply?.content ?? null,
              updatedAt: child.updatedAt,
            };
          });
        return { ok: true, value: { thread, turns: state.turns.filter((turn) => turn.threadId === op.threadId), children } };
      }
      case "threadEvents":
        return { ok: true, value: { events: [] } };
      case "sendTurn": {
        const requestId = op.input.requestId ?? next("req");
        const stored = state.sent.get(requestId);
        if (stored) return { ok: true, value: { ...stored, replayed: true } };
        if (!state.threads.some((t) => t.threadId === op.threadId)) return failure("NOT_FOUND", `thread not found: ${op.threadId}`);
        if (op.input.coreHarness) {
          const { coreHarness, modelOverride = null, effortOverride = null } = op.input;
          state.threads = state.threads.map((t) => (t.threadId === op.threadId ? { ...t, coreHarness, modelOverride, effortOverride } : t));
        }
        const attachments = op.input.attachments ?? [];
        if (attachments.length > MAX_TURN_IMAGES) {
          return failure("INVALID_REQUEST", `a turn carries at most ${MAX_TURN_IMAGES} images, not ${attachments.length}`);
        }
        const notImage = attachments.find((attachment) => !attachment.mime.toLowerCase().startsWith("image/"));
        if (notImage) return failure("INVALID_REQUEST", `image '${notImage.name}' is ${notImage.mime}, not an image`);
        const turn = (role: "user" | "assistant", content: string): SupervisorTurn => ({
          turnId: next("turn"),
          threadId: op.threadId,
          role,
          content,
          status: "completed",
          stampId: null,
          stamp: null,
          recalledMemoryIds: [],
          durationMs: role === "assistant" ? 1 : null,
          error: null,
          createdAt: AT,
          requestId,
        });
        const userTurn = turn("user", op.input.prompt);
        const assistantTurn = turn("assistant", `echo: ${op.input.prompt}`);
        state.turns.push(userTurn, assistantTurn);
        const result: SendTurnResult = {
          threadId: op.threadId,
          requestId,
          status: "completed",
          replayed: false,
          userTurn,
          assistantTurn,
          stamp: null,
          error: null,
          recalledMemories: [],
          sessionEventId: null,
        };
        state.sent.set(requestId, result);
        emit({ kind: "turnUser", threadId: op.threadId, turnId: userTurn.turnId, requestId, content: userTurn.content, originMachineId: state.machineId, createdAt: AT });
        emit({ kind: "turnAssistant", threadId: op.threadId, turnId: assistantTurn.turnId, requestId, content: assistantTurn.content, createdAt: AT });
        return { ok: true, value: result };
      }
      case "listHarnesses":
        return { ok: true, value: { harnesses: state.harnesses } };
      case "discoverHarnesses":
        return { ok: true, value: { candidates: [], machineId: state.machineId } };
      case "upsertHarness": {
        const harness: HarnessView = {
          id: op.input.id ?? next("harness"),
          name: op.input.name,
          kind: op.input.kind,
          command: op.input.command,
          args: op.input.args ?? [],
          defaultModel: op.input.defaultModel ?? null,
          byok: { provider: op.input.byokProvider ?? null, envVar: op.input.byokEnvVar ?? null, configured: false },
          permissionMode: op.input.permissionMode ?? "supervised",
          enabled: op.input.enabled ?? true,
          available: true,
          createdAt: AT,
          updatedAt: AT,
        };
        state.harnesses = [...state.harnesses.filter((h) => h.id !== harness.id), harness];
        return { ok: true, value: { harness } };
      }
      case "deleteHarness": {
        const before = state.harnesses.length;
        state.harnesses = state.harnesses.filter((h) => h.id !== op.harnessId);
        return { ok: true, value: { deleted: state.harnesses.length < before, harnessId: op.harnessId } };
      }
      case "runtimeStamps":
        return { ok: true, value: { stamps: [] } };
      case "queryMemories": {
        const q = op.query?.q?.toLowerCase();
        const memories = state.memories.filter((m) => !m.deleted && (!q || m.content.toLowerCase().includes(q)));
        return { ok: true, value: { memories, ...(state.memorySync ? { sync: state.memorySync } : {}) } };
      }
      case "putMemory": {
        const memory: SyncedMemory = {
          memoryId: op.input.memoryId ?? next("mem"),
          scope: op.input.scope,
          projectBinding: op.input.projectBinding ?? null,
          threadId: op.input.threadId ?? null,
          content: op.input.content,
          originHostId: state.machineId,
          editedByUser: op.input.editedByUser ?? true,
          deleted: false,
          revision: ++counter,
          contentSha256: "",
          updatedAt: AT,
        };
        state.memories = [...state.memories.filter((m) => m.memoryId !== memory.memoryId), memory];
        return { ok: true, value: { memory } };
      }
      case "forgetMemory": {
        const found = state.memories.find((m) => m.memoryId === op.memoryId && !m.deleted);
        if (!found) return failure("NOT_FOUND", `memory not found: ${op.memoryId}`);
        state.memories = state.memories.map((m) => (m.memoryId === op.memoryId ? { ...m, deleted: true } : m));
        return { ok: true, value: { forgotten: true, memoryId: op.memoryId } };
      }
      case "outboxList":
        return { ok: true, value: { machineId: state.machineId, entries: state.outbox } };
      case "outboxDiscard": {
        const before = state.outbox.length;
        state.outbox = state.outbox.filter((entry) => entry.requestId !== op.requestId);
        return { ok: true, value: { discarded: state.outbox.length < before, requestId: op.requestId } };
      }
      case "cancelTurn":
        return { ok: true, value: { cancelled: false, status: "not_running" } };
      case "resumeStream": {
        const snap = state.streamSnapshots.get(op.threadId);
        if (snap) {
          const afterSeq = op.afterSeq;
          const frames = afterSeq !== undefined ? snap.frames.filter((f) => f.seq > afterSeq) : snap.frames;
          return { ok: true, value: { ...snap, frames } };
        }
        return {
          ok: true,
          value: {
            state: "idle",
            streamId: null,
            requestId: null,
            turnId: null,
            lastSeq: op.afterSeq ?? 0,
            frames: [],
            gap: false,
          } satisfies ResumeStreamSnapshot,
        };
      }
      case "listMcpServers":
        return { ok: true, value: { servers: state.mcpServers } };
      case "upsertMcpServer": {
        const server: McpServerView = {
          id: op.input.id ?? next("mcp"),
          name: op.input.name,
          url: op.input.url,
          authScheme: op.input.authScheme,
          byokEnvVar: op.input.byokEnvVar ?? null,
          discoveryUrl: op.input.discoveryUrl ?? null,
          enabled: op.input.enabled ?? true,
          createdAt: AT,
          updatedAt: AT,
        };
        state.mcpServers = [...state.mcpServers.filter((s) => s.id !== server.id), server];
        return { ok: true, value: { server } };
      }
      case "supervisorSessions":
        return { ok: true, value: { sessions: [] } };
      case "supervisorMessages":
        return { ok: true, value: { messages: [] } };
      case "supervisorOpenSession":
        return { ok: true, value: { session: next("session") } };
      case "supervisorChoose":
        return { ok: true, value: {} };
      // No pane runs behind the fake.
      case "supervisorPane":
        return { ok: false, error: { code: "TARGET_EXPIRED", message: "No pane runs here.", status: null, holderMachineId: null, holderLabel: null } };
      case "continueThread":
        return { ok: false, error: { code: "SUPERVISOR_UNAVAILABLE", message: "No pane opens here.", status: null, holderMachineId: null, holderLabel: null } };
      case "deleteMcpServer": {
        const before = state.mcpServers.length;
        state.mcpServers = state.mcpServers.filter((s) => s.id !== op.id);
        return { ok: true, value: { deleted: state.mcpServers.length < before, id: op.id } };
      }
    }
  };

  const subscribe = (handler: (event: ChatEvent) => void) => {
    handlers.add(handler);
    return () => {
      handlers.delete(handler);
    };
  };

  return {
    kind: options.kind ?? "desktop",
    state,
    calls,
    async run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> {
      calls.push(op);
      const failed = failures.get(op.op);
      if (failed) {
        failures.delete(op.op);
        return { ok: false, error: failed };
      }
      return answer(op) as ChatResult<ChatAnswer<O>>;
    },
    subscribe,
    watchThread(threadId, onChange) {
      return subscribe((event) => {
        if (chatEventTouchesThread(event, threadId)) onChange();
      });
    },
    failNext(op, error) {
      failures.set(op, {
        code: error.code,
        message: error.message ?? error.code,
        status: error.status ?? null,
        holderMachineId: error.holderMachineId ?? null,
        holderLabel: error.holderLabel ?? null,
        ...(error.userMessage ? { userMessage: error.userMessage } : {}),
        ...(error.action ? { action: error.action } : {}),
      });
    },
    emit,
  };
}
