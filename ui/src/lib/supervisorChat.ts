// The supervisor chat client and its two transports (plan goat-supervisor-lease-chat-ui rev 4,
// task 1; frozen). The desktop transport invokes `cmd_supervisor_chat` and hears
// `supervisor_chat_event`; the phone transport calls a paired machine's device routes
// (`/api/v1/supervisor/...`) and hears `supervisorChat` frames on that machine's events socket,
// polling `threadEvents` only while no frame has arrived. Every refusal keeps its stable code.
import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { listen as tauriListen } from "@tauri-apps/api/event";

import { safeExternalUrl } from "./externalLinks";
import type { SupervisorFrameBus } from "../remote/home/machineSupervisorSources";
import type { SupervisorFetch, SupervisorHttpResponse } from "../remote/remoteSupervisor";
import {
  CHAT_OFFLINE,
  CHAT_OP_UNAVAILABLE,
  chatEventTouchesThread,
  parseChatEvent,
  SUPERVISOR_CHAT_EVENT,
  SUPERVISOR_CHAT_FRAME,
  type ChatAnswer,
  type ChatAnswers,
  type ChatError,
  type ChatEvent,
  type ChatOp,
  type ChatResult,
  type CreateThreadInput,
  type ErrorAction,
  type HarnessUpsert,
  type MemoryQuery,
  type PutMemoryInput,
  type SendTurnInput,
  type SupervisorSessionChoice,
  type SupervisorChatTransport,
  type ThreadListQuery,
  type TurnAttachment,
  type UpsertMcpServerInput,
} from "./supervisorChatTypes";

export * from "./supervisorChatTypes";

/** The desktop command every chat op goes through. */
export const SUPERVISOR_CHAT_COMMAND = "cmd_supervisor_chat";
/** How often the phone re-reads a watched thread while its machine sends no chat frames. */
export const PHONE_CHAT_POLL_MS = 5_000;

type Json = Record<string, unknown>;

function objectOf(value: unknown): Json | null {
  return value && typeof value === "object" && !Array.isArray(value) ? (value as Json) : null;
}

function text(value: unknown): string | null {
  return typeof value === "string" && value ? value : null;
}

const CHAT_UNREACHABLE_COPY = "Could not reach the supervisor.";

function parseErrorAction(raw: unknown): ErrorAction | undefined {
  const obj = objectOf(raw);
  if (!obj) return undefined;
  const kind = text(obj.kind);
  const label = text(obj.label);
  if (!kind || !label) return undefined;
  if (kind === "link") {
    const rawUrl = text(obj.url);
    const safeUrl = rawUrl ? safeExternalUrl(rawUrl) : null;
    return safeUrl ? { kind: "link", url: safeUrl, label } : undefined;
  }
  if (kind === "reconnect") {
    const target = text(obj.target);
    return target ? { kind: "reconnect", target, label } : undefined;
  }
  if (kind === "openSettings") {
    const section = text(obj.section);
    return section ? { kind: "openSettings", section, label } : undefined;
  }
  return undefined;
}

function chatError(
  code: string,
  message: string,
  status: number | null,
  details: Json | null,
  envelope?: Json | null,
): ChatError {
  const userMessage =
    text(details?.userMessage) ??
    text(details?.user_message) ??
    text(envelope?.userMessage) ??
    text(envelope?.user_message) ??
    undefined;
  const action = parseErrorAction(details?.action ?? envelope?.action);
  return {
    code,
    message,
    status,
    holderMachineId: text(details?.holderMachineId),
    holderLabel: text(details?.holderLabel),
    ...(userMessage ? { userMessage } : {}),
    ...(action ? { action } : {}),
  };
}

/** A failed desktop invoke: the daemon's structured `{code, message, details}`. */
export function ipcChatError(error: unknown): ChatError {
  const envelope = objectOf(error);
  const details = objectOf(envelope?.details);
  // `details` carries the hub's own code; the IPC code may be a coarser mapping of it.
  const code = text(details?.code) ?? text(envelope?.code) ?? CHAT_OFFLINE;
  // Only the daemon's structured error or a plain string reaches the user; a thrown JS error
  // (a broken bridge, a bug) is logged and shown as unreachable instead of its raw text.
  if (error instanceof Error) console.warn("[supervisorChat] invoke failed", error);
  const message =
    error instanceof Error
      ? CHAT_UNREACHABLE_COPY
      : (text(details?.message) ?? text(envelope?.message) ?? text(error) ?? CHAT_UNREACHABLE_COPY);
  return chatError(code, message, null, details, envelope);
}

export type ChatInvoke = (command: string, args: Record<string, unknown>) => Promise<unknown>;
export type ChatListen = (event: string, handler: (event: { readonly payload: unknown }) => void) => Promise<() => void>;

/** A fan-out of parsed chat events with a lazily opened source. */
function eventHub(open: (emit: (event: ChatEvent) => void) => () => void) {
  const handlers = new Set<(event: ChatEvent) => void>();
  let close: (() => void) | null = null;
  const emit = (event: ChatEvent) => {
    for (const handler of [...handlers]) handler(event);
  };
  return (handler: (event: ChatEvent) => void) => {
    handlers.add(handler);
    if (!close) close = open(emit);
    return () => {
      handlers.delete(handler);
      if (handlers.size === 0 && close) {
        close();
        close = null;
      }
    };
  };
}

export function desktopChatTransport(deps: { readonly invoke?: ChatInvoke; readonly listen?: ChatListen } = {}): SupervisorChatTransport {
  const invoke: ChatInvoke = deps.invoke ?? ((command, args) => tauriInvoke(command, args));
  const listen: ChatListen = deps.listen ?? ((event, handler) => tauriListen(event, handler));
  const subscribe = eventHub((emit) => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    // Listening is asynchronous: a close before it resolves unlistens as soon as it does.
    listen(SUPERVISOR_CHAT_EVENT, ({ payload }) => {
      const event = parseChatEvent(payload);
      if (event) emit(event);
    }).then(
      (stop) => {
        if (disposed) stop();
        else unlisten = stop;
      },
      () => {},
    );
    return () => {
      disposed = true;
      unlisten?.();
    };
  });
  return {
    kind: "desktop",
    async run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> {
      try {
        return { ok: true, value: (await invoke(SUPERVISOR_CHAT_COMMAND, { op })) as ChatAnswer<O> };
      } catch (error) {
        return { ok: false, error: ipcChatError(error) };
      }
    },
    subscribe,
    watchThread(threadId, onChange) {
      return subscribe((event) => {
        if (chatEventTouchesThread(event, threadId)) onChange();
      });
    },
  };
}

type PhoneRoute = { readonly method: "GET" | "POST" | "DELETE"; readonly path: string; readonly body?: unknown };

const BASE = "/api/v1/supervisor";

function withQuery(path: string, query: Record<string, string | number | boolean | undefined> | undefined): string {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(query ?? {})) {
    if (value !== undefined) params.set(key, String(value));
  }
  const rest = params.toString();
  return rest ? `${path}?${rest}` : path;
}

const id = encodeURIComponent;

/** The device route of an op, or null for one the phone has no route for (harness writes). */
export function phoneChatRoute(op: ChatOp): PhoneRoute | null {
  switch (op.op) {
    case "listThreads":
      return { method: "GET", path: withQuery(`${BASE}/chat/threads`, op.query) };
    case "createThread":
      return { method: "POST", path: `${BASE}/chat/threads`, body: op.input };
    case "createChildThread":
      return { method: "POST", path: `${BASE}/chat/threads/${id(op.parentThreadId)}/children`, body: op.input };
    case "threadDetail":
      return { method: "GET", path: `${BASE}/chat/threads/${id(op.threadId)}` };
    case "threadEvents":
      return {
        method: "GET",
        path: withQuery(`${BASE}/chat/threads/${id(op.threadId)}/events`, { sinceRevision: op.sinceRevision, limit: op.limit }),
      };
    case "sendTurn":
      return { method: "POST", path: `${BASE}/chat/threads/${id(op.threadId)}/turns`, body: op.input };
    case "listHarnesses":
      return { method: "GET", path: `${BASE}/harnesses` };
    case "discoverHarnesses":
      return { method: "GET", path: `${BASE}/harnesses/discover` };
    case "upsertHarness":
    case "deleteHarness":
      return null;
    case "runtimeStamps":
      return { method: "GET", path: withQuery(`${BASE}/runtime-stamps`, { threadId: op.threadId, limit: op.limit }) };
    case "queryMemories":
      return { method: "GET", path: withQuery(`${BASE}/memories`, op.query) };
    case "putMemory":
      return { method: "POST", path: `${BASE}/memories`, body: op.input };
    case "forgetMemory":
      return { method: "DELETE", path: `${BASE}/memories/${id(op.memoryId)}` };
    case "outboxList":
      return { method: "GET", path: `${BASE}/chat/outbox` };
    case "outboxDiscard":
      return { method: "DELETE", path: `${BASE}/chat/outbox/${id(op.requestId)}` };
    case "cancelTurn":
      return { method: "POST", path: `${BASE}/chat/threads/${id(op.threadId)}/turns/${id(op.requestId)}/cancel` };
    case "resumeStream":
      return {
        method: "GET",
        path: withQuery(`${BASE}/chat/threads/${id(op.threadId)}/stream`, {
          afterSeq: op.afterSeq,
          supervisorId: op.supervisorId,
        }),
      };
    case "listMcpServers":
      return {
        method: "GET",
        path: withQuery(`${BASE}/mcp-servers`, {
          supervisorId: op.supervisorId,
        }),
      };
    case "upsertMcpServer":
    case "deleteMcpServer":
      return null;
    case "supervisorSessions":
    case "supervisorMessages":
    case "supervisorOpenSession":
    case "supervisorChoose":
    case "supervisorPane":
      return { method: "POST", path: `${BASE}/chat/pane`, body: op };
    case "continueThread":
      return { method: "POST", path: `${BASE}/chat/threads/${id(op.threadId)}/continue` };
  }
}

function decode(body: Uint8Array | string): unknown {
  try {
    return JSON.parse(typeof body === "string" ? body : new TextDecoder().decode(body));
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

/** A device-route refusal: `{error: {code, message, details}}` (or a bare `{code, message}`). */
export function httpChatError(response: SupervisorHttpResponse): ChatError {
  const data = objectOf(decode(response.body));
  const envelope = objectOf(data?.error) ?? data;
  const details = objectOf(envelope?.details) ?? envelope;
  const code = text(envelope?.code) ?? `HTTP_${response.status}`;
  // A route that is missing answers its code as the message; a code is not a sentence to show.
  const sent = text(envelope?.message);
  const message = sent && !/^[A-Z][A-Z0-9_]*$/.test(sent) ? sent : "The supervisor couldn't answer that. Try again.";
  return chatError(code, message, response.status, details, envelope);
}

export type PhoneChatTransportOptions = {
  /** The machine's authenticated request function (the holder, or a standby for queue/memory). */
  readonly fetch: SupervisorFetch;
  readonly machineId: string;
  readonly bus: Pick<SupervisorFrameBus, "subscribe">;
  readonly pollIntervalMs?: number;
};

export function phoneChatTransport({ fetch, machineId, bus, pollIntervalMs = PHONE_CHAT_POLL_MS }: PhoneChatTransportOptions): SupervisorChatTransport {
  // Set by the first `supervisorChat` frame: the socket carries chat, so polling stops.
  let framesSeen = false;
  const subscribe = eventHub((emit) =>
    bus.subscribe(machineId, (frame) => {
      const value = objectOf(frame);
      if (value?.type !== SUPERVISOR_CHAT_FRAME) return;
      framesSeen = true;
      const event = parseChatEvent(value.payload);
      if (event) emit(event);
    }),
  );
  const run = async <O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> => {
    const route = phoneChatRoute(op);
    if (!route) {
      return { ok: false, error: chatError(CHAT_OP_UNAVAILABLE, `${op.op} is not available from a paired device`, null, null) };
    }
    let response: SupervisorHttpResponse;
    try {
      response = await fetch(route.path, {
        method: route.method,
        headers: route.body === undefined ? undefined : { "Content-Type": "application/json" },
        body: route.body === undefined ? undefined : JSON.stringify(route.body),
      });
    } catch (error) {
      // The transport's own text ("STREAM_CLOSED: ...") is for the log, never for the screen.
      console.warn("[supervisorChat] request failed", route.path, error);
      return { ok: false, error: chatError(CHAT_OFFLINE, CHAT_UNREACHABLE_COPY, null, null) };
    }
    if (response.status >= 200 && response.status < 300) {
      return { ok: true, value: decode(response.body) as ChatAnswer<O> };
    }
    return { ok: false, error: httpChatError(response) };
  };
  return {
    kind: "phone",
    run,
    subscribe,
    watchThread(threadId, onChange) {
      const unsubscribe = subscribe((event) => {
        if (chatEventTouchesThread(event, threadId)) onChange();
      });
      let baseline: string | null = null;
      let stopped = false;
      const poll = async () => {
        const read = await run({ op: "threadEvents", threadId });
        if (stopped || !read.ok) return;
        const last = read.value.events[read.value.events.length - 1];
        const mark = `${read.value.events.length}:${last?.revision ?? 0}`;
        if (baseline !== null && mark !== baseline) onChange();
        baseline = mark;
      };
      void poll();
      const timer = setInterval(() => {
        if (framesSeen) {
          clearInterval(timer);
          return;
        }
        void poll();
      }, pollIntervalMs);
      return () => {
        stopped = true;
        clearInterval(timer);
        unsubscribe();
      };
    },
  };
}

/** A fresh idempotency key for one send; a retry of that send reuses it. */
export function newRequestId(): string {
  const random = globalThis.crypto?.randomUUID?.() ?? `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
  return `req-${random}`;
}

/** An image file as a send's attachment: its name, type and bytes as standard base64. */
export function encodeTurnAttachment(file: File): Promise<TurnAttachment> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onerror = () => reject(reader.error ?? new Error(`Couldn't read ${file.name}`));
    reader.onload = () => {
      const url = typeof reader.result === "string" ? reader.result : "";
      resolve({ name: file.name, mime: file.type, data: url.slice(url.indexOf(",") + 1) });
    };
    reader.readAsDataURL(file);
  });
}

/** The typed client every chat surface uses, over either transport. */
export type SupervisorChatClient = {
  readonly transport: SupervisorChatTransport;
  /** The bot this client talks to; absent for the one its computer hosts. Drafts are kept per bot. */
  readonly botId?: string;
  /** The other computer this client's bot runs on; absent for this one. */
  readonly computer?: string;
  listThreads(query?: ThreadListQuery): Promise<ChatResult<ChatAnswers["listThreads"]>>;
  createThread(input: CreateThreadInput): Promise<ChatResult<ChatAnswers["createThread"]>>;
  createChildThread(parentThreadId: string, input: CreateThreadInput): Promise<ChatResult<ChatAnswers["createChildThread"]>>;
  threadDetail(threadId: string): Promise<ChatResult<ChatAnswers["threadDetail"]>>;
  threadEvents(threadId: string, sinceRevision?: number, limit?: number): Promise<ChatResult<ChatAnswers["threadEvents"]>>;
  /** `requestId` is required: create it with `newRequestId()` once per send and reuse it on retry. */
  sendTurn(threadId: string, input: SendTurnInput & { readonly requestId: string }): Promise<ChatResult<ChatAnswers["sendTurn"]>>;
  listHarnesses(): Promise<ChatResult<ChatAnswers["listHarnesses"]>>;
  discoverHarnesses(): Promise<ChatResult<ChatAnswers["discoverHarnesses"]>>;
  upsertHarness(input: HarnessUpsert): Promise<ChatResult<ChatAnswers["upsertHarness"]>>;
  deleteHarness(harnessId: string): Promise<ChatResult<ChatAnswers["deleteHarness"]>>;
  runtimeStamps(threadId?: string, limit?: number): Promise<ChatResult<ChatAnswers["runtimeStamps"]>>;
  queryMemories(query?: MemoryQuery): Promise<ChatResult<ChatAnswers["queryMemories"]>>;
  putMemory(input: PutMemoryInput): Promise<ChatResult<ChatAnswers["putMemory"]>>;
  forgetMemory(memoryId: string): Promise<ChatResult<ChatAnswers["forgetMemory"]>>;
  outboxList(): Promise<ChatResult<ChatAnswers["outboxList"]>>;
  outboxDiscard(requestId: string): Promise<ChatResult<ChatAnswers["outboxDiscard"]>>;
  cancelTurn(threadId: string, requestId: string): Promise<ChatResult<ChatAnswers["cancelTurn"]>>;
  resumeStream(threadId: string, afterSeq?: number, supervisorId?: string): Promise<ChatResult<ChatAnswers["resumeStream"]>>;
  listMcpServers(supervisorId?: string): Promise<ChatResult<ChatAnswers["listMcpServers"]>>;
  upsertMcpServer(input: UpsertMcpServerInput): Promise<ChatResult<ChatAnswers["upsertMcpServer"]>>;
  deleteMcpServer(id: string): Promise<ChatResult<ChatAnswers["deleteMcpServer"]>>;
  supervisorSessions(): Promise<ChatResult<ChatAnswers["supervisorSessions"]>>;
  supervisorMessages(session: string): Promise<ChatResult<ChatAnswers["supervisorMessages"]>>;
  supervisorOpenSession(title: string): Promise<ChatResult<ChatAnswers["supervisorOpenSession"]>>;
  supervisorChoose(session: string, choice: SupervisorSessionChoice): Promise<ChatResult<ChatAnswers["supervisorChoose"]>>;
  supervisorPane(session: string, request: unknown): Promise<ChatResult<ChatAnswers["supervisorPane"]>>;
  continueThread(threadId: string): Promise<ChatResult<ChatAnswers["continueThread"]>>;
  subscribe(handler: (event: ChatEvent) => void): () => void;
  watchThread(threadId: string, onChange: () => void): () => void;
};

export function createSupervisorChatClient(transport: SupervisorChatTransport): SupervisorChatClient {
  return {
    transport,
    listThreads: (query) => transport.run({ op: "listThreads", query }),
    createThread: (input) => transport.run({ op: "createThread", input }),
    createChildThread: (parentThreadId, input) => transport.run({ op: "createChildThread", parentThreadId, input }),
    threadDetail: (threadId) => transport.run({ op: "threadDetail", threadId }),
    threadEvents: (threadId, sinceRevision, limit) => transport.run({ op: "threadEvents", threadId, sinceRevision, limit }),
    sendTurn: (threadId, input) => transport.run({ op: "sendTurn", threadId, input }),
    listHarnesses: () => transport.run({ op: "listHarnesses" }),
    discoverHarnesses: () => transport.run({ op: "discoverHarnesses" }),
    upsertHarness: (input) => transport.run({ op: "upsertHarness", input }),
    deleteHarness: (harnessId) => transport.run({ op: "deleteHarness", harnessId }),
    runtimeStamps: (threadId, limit) => transport.run({ op: "runtimeStamps", threadId, limit }),
    queryMemories: (query) => transport.run({ op: "queryMemories", query }),
    putMemory: (input) => transport.run({ op: "putMemory", input }),
    forgetMemory: (memoryId) => transport.run({ op: "forgetMemory", memoryId }),
    outboxList: () => transport.run({ op: "outboxList" }),
    outboxDiscard: (requestId) => transport.run({ op: "outboxDiscard", requestId }),
    cancelTurn: (threadId, requestId) => transport.run({ op: "cancelTurn", threadId, requestId }),
    resumeStream: (threadId, afterSeq, supervisorId) =>
      transport.run({ op: "resumeStream", threadId, ...(afterSeq !== undefined ? { afterSeq } : {}), ...(supervisorId !== undefined ? { supervisorId } : {}) }),
    listMcpServers: (supervisorId) =>
      transport.run({ op: "listMcpServers", ...(supervisorId !== undefined ? { supervisorId } : {}) }),
    upsertMcpServer: (input) => transport.run({ op: "upsertMcpServer", input }),
    deleteMcpServer: (serverId) => transport.run({ op: "deleteMcpServer", id: serverId }),
    supervisorSessions: () => transport.run({ op: "supervisorSessions" }),
    supervisorMessages: (session) => transport.run({ op: "supervisorMessages", session }),
    supervisorOpenSession: (title) => transport.run({ op: "supervisorOpenSession", title }),
    supervisorChoose: (session, choice) => transport.run({ op: "supervisorChoose", session, ...choice }),
    supervisorPane: (session, request) => transport.run({ op: "supervisorPane", session, request }),
    continueThread: (threadId) => transport.run({ op: "continueThread", threadId }),
    subscribe: (handler) => transport.subscribe(handler),
    watchThread: (threadId, onChange) => transport.watchThread(threadId, onChange),
  };
}
