// The supervisor chat contract as the UI sees it: TypeScript mirrors of
// crates/ferryx-hub-agent/src/supervisor_chat/ops.rs (ChatOp, answers, outbox entry, chat events) and
// the hub types those answers carry. Frozen by plan task 1 (goat-supervisor-lease-chat-ui rev 4):
// a change here is a contract amendment through the integrator, never a lane edit.

import type { AttachmentMediaType } from "./scopedContracts";

export const SUPERVISOR_CHAT_EVENT = "supervisor_chat_event";
export const SUPERVISOR_CHAT_FRAME = "supervisorChat";

export const SUPERVISOR_STANDBY = "SUPERVISOR_STANDBY";
export const TURN_IN_PROGRESS = "TURN_IN_PROGRESS";
export const CHAT_OUTBOX_FULL = "CHAT_OUTBOX_FULL";
/** A send with images while the holder is unreachable: images are never queued. */
export const CHAT_ATTACHMENTS_NOT_QUEUEABLE = "CHAT_ATTACHMENTS_NOT_QUEUEABLE";
/** The transport threw before any answer arrived. */
export const CHAT_OFFLINE = "OFFLINE";
/** The op has no route on this transport (harness writes on the phone). */
export const CHAT_OP_UNAVAILABLE = "OP_UNAVAILABLE";

export type PermissionMode = "supervised" | "auto" | "plan" | "full_access";
/** A registered harness id, the kind that runs on the supervisor core, or "custom". Older stamps say "claude_code". */
export type HarnessKind = string;
export type MemoryScope = "all_projects" | "project" | "thread";
export type TurnStatus = "running" | "completed" | "error" | "cancelled";
export type ActivityState = "thinking" | "running_tool" | "waiting_for_input" | "idle";

/** Structured recovery action attached to a refusal or tool failure (`ErrorAction`). */
export type ErrorAction =
  | { readonly kind: "link"; readonly url: string; readonly label: string }
  | { readonly kind: "reconnect"; readonly target: string; readonly label: string }
  | { readonly kind: "openSettings"; readonly section: string; readonly label: string };

/** One tool call executed during a supervisor chat turn. */
export type SupervisorToolCall = {
  readonly callId: string;
  readonly name: string;
  readonly status: string;
  readonly summary?: string | null;
  readonly ok?: boolean | null;
};

export type McpAuthScheme = "no_auth" | "api_key" | "dcr_oauth";

export type McpServerView = {
  readonly id: string;
  readonly name: string;
  readonly url: string;
  readonly authScheme: McpAuthScheme;
  readonly byokEnvVar: string | null;
  readonly discoveryUrl: string | null;
  readonly oauthState?: string | null;
  readonly enabled: boolean;
  readonly createdAt: string;
  readonly updatedAt: string;
};

export type UpsertMcpServerInput = {
  readonly id?: string;
  readonly name: string;
  readonly url: string;
  readonly authScheme: McpAuthScheme;
  readonly byokEnvVar?: string | null;
  readonly discoveryUrl?: string | null;
  readonly enabled?: boolean;
};

export type ResumeStreamSnapshot = {
  readonly state: "idle" | "setting_up" | "streaming";
  readonly streamId?: string | null;
  readonly requestId?: string | null;
  readonly turnId?: string | null;
  readonly lastSeq: number;
  readonly frames: readonly { readonly seq: number; readonly event: ChatEvent }[];
  readonly gap: boolean;
};

export type ByokStatus = {
  readonly provider: string | null;
  readonly envVar: string | null;
  readonly configured: boolean;
};

export type RuntimeStamp = {
  readonly stampId: string;
  readonly threadId: string;
  readonly turnId: string;
  readonly harnessId: string;
  readonly harnessKind: HarnessKind;
  readonly cliBinary: string;
  readonly cliVersion: string | null;
  readonly model: string | null;
  /** The lease machine that executed the turn. */
  readonly hostId: string;
  readonly byok: ByokStatus;
  readonly permissionMode: PermissionMode;
  readonly workspacePath: string | null;
  readonly createdAt: string;
};

export type SupervisorThread = {
  readonly threadId: string;
  readonly parentThreadId: string | null;
  readonly title: string;
  readonly projectBinding: string | null;
  readonly workspacePath: string | null;
  readonly hostId: string;
  readonly harnessId: string;
  readonly modelOverride: string | null;
  /** The harness the owner put the supervisor on for this chat, and the effort; absent when none was picked. */
  readonly coreHarness?: string | null;
  readonly effortOverride?: string | null;
  readonly permissionMode: PermissionMode;
  readonly status: string;
  readonly childCount: number;
  readonly createdAt: string;
  readonly updatedAt: string;
  /** The owner's own chat, which History can continue in a pane; absent from an older hub. */
  readonly continuable?: boolean;
};

/** The ordinary agent pane a History chat was continued in, on the supervisor's computer. */
export type ContinuedPane = {
  readonly sessionId: string;
  readonly agent: string;
  readonly cwd: string;
  /** False when the pane an earlier press opened still runs. */
  readonly opened: boolean;
  /** The oldest messages its seed left out, and the messages it cut short. */
  readonly leftOut: number;
  readonly cut: number;
  readonly images: readonly string[];
  readonly missingImages: readonly string[];
};

export type SupervisorTurnAttachment = {
  readonly name: string;
  readonly mediaType: string;
  readonly url?: string;
};

export type SupervisorTurn = {
  readonly turnId: string;
  readonly threadId: string;
  readonly role: "user" | "assistant";
  readonly content: string;
  readonly status: TurnStatus;
  readonly stampId: string | null;
  readonly stamp: RuntimeStamp | null;
  readonly recalledMemoryIds: readonly string[];
  readonly durationMs: number | null;
  readonly error: string | null;
  readonly createdAt: string;
  /** The send that made this turn, told by thread detail of a current holder. */
  readonly requestId?: string;
  /** Optional attachments associated with this turn (e.g. sent images). */
  readonly attachments?: readonly SupervisorTurnAttachment[];
  /** Tool calls recorded during this turn. */
  readonly toolCalls?: readonly SupervisorToolCall[];
  /** True when the turn failed or was cancelled and should be omitted from future model context. */
  readonly failureNote?: boolean;
};

export type FoldedChildSummary = {
  readonly threadId: string;
  readonly title: string;
  readonly harnessId: string;
  readonly status: string;
  readonly turnCount: number;
  readonly latestReply: string | null;
  readonly updatedAt: string;
};

export type ThreadDetail = {
  readonly thread: SupervisorThread;
  readonly turns: readonly SupervisorTurn[];
  readonly children: readonly FoldedChildSummary[];
};

export type SyncedSessionEvent = {
  readonly eventId: string;
  readonly threadId: string;
  readonly parentThreadId: string | null;
  readonly originHostId: string;
  readonly seq: number;
  readonly role: string;
  readonly content: string;
  readonly runtimeStamp: unknown;
  readonly revision: number;
  readonly createdAt: string;
};

/** One model a harness can run, offered by the composer's model picker (hub `HarnessModel`). */
export type HarnessModelView = {
  /** Sent as `modelOverride`. */
  readonly id: string;
  readonly name: string;
  readonly contextTokens?: number;
  /** Accepts image input: the composer offers attaching images only for such a model. */
  readonly images?: boolean;
  /** Reasoning effort levels, lowest first, spelled as the CLI takes them (sent as `effortOverride`). */
  readonly efforts?: readonly string[];
  /** The level the model runs at when no effort is picked. */
  readonly defaultEffort?: string | null;
};

/** One harness the supervisor can run on (hub `CoreHarness`), sent as `coreHarness`. */
export type CoreHarnessView = {
  readonly id: string;
  readonly label: string;
  readonly available: boolean;
  readonly unavailableReason: string | null;
  readonly defaultModel: string | null;
  /** Empty when the harness lists none: it then runs its own default. */
  readonly models: readonly HarnessModelView[];
  readonly permissionModes: readonly PermissionMode[];
  readonly images: boolean;
};

export type HarnessView = {
  readonly id: string;
  readonly name: string;
  /** What the hub's harness host calls the harness; absent from an older hub. */
  readonly label?: string;
  /** The permission modes the harness takes; empty or absent when the hub does not say. */
  readonly permissionModes?: readonly PermissionMode[];
  /** The supervisor itself, which the app's chats run on; absent from an older hub. */
  readonly core?: boolean;
  /** The harnesses a chat can put the supervisor on, best first; absent from an older hub. */
  readonly coreHarnesses?: readonly CoreHarnessView[];
  readonly kind: HarnessKind;
  readonly command: string;
  readonly args: readonly string[];
  readonly defaultModel: string | null;
  /**
   * The models the harness's kind runs, from the hub's per-kind catalog (Claude Code and Codex)
   * or, for the supervisor, from its running engine. Empty
   * (or absent, from an older hub) for a kind it has no catalog for: the picker then offers only
   * `defaultModel`.
   */
  readonly models?: readonly HarnessModelView[];
  readonly byok: ByokStatus;
  readonly permissionMode: PermissionMode;
  readonly enabled: boolean;
  readonly available: boolean;
  readonly createdAt: string;
  readonly updatedAt: string;
};

export type DiscoveredHarness = {
  readonly kind: HarnessKind;
  readonly suggestedId: string;
  readonly displayName: string;
  readonly command: string;
  readonly available: boolean;
  readonly resolvedPath: string | null;
  readonly defaultArgs: readonly string[];
  readonly byok: ByokStatus | null;
};

export type HarnessDiscovery = {
  readonly candidates: readonly DiscoveredHarness[];
  readonly machineId: string;
};

export type SyncedMemory = {
  readonly memoryId: string;
  readonly scope: MemoryScope;
  readonly projectBinding: string | null;
  readonly threadId: string | null;
  readonly content: string;
  readonly originHostId: string;
  readonly editedByUser: boolean;
  readonly deleted: boolean;
  readonly revision: number;
  readonly contentSha256: string;
  readonly updatedAt: string;
};

export type ThreadListQuery = {
  readonly projectBinding?: string;
  readonly parentThreadId?: string;
  readonly topLevelOnly?: boolean;
  readonly limit?: number;
};

export type CreateThreadInput = {
  readonly threadId?: string;
  readonly parentThreadId?: string;
  readonly title?: string;
  readonly projectBinding?: string;
  readonly workspacePath?: string;
  readonly hostId?: string;
  readonly harnessId?: string;
  readonly modelOverride?: string;
  readonly permissionMode?: PermissionMode;
};

export type SendTurnInput = {
  readonly prompt: string;
  /** Idempotency key: the holder runs one requestId at most once; a retry must reuse it. */
  readonly requestId?: string;
  readonly harnessId?: string;
  /** Keeps this harness, `modelOverride` and `effortOverride` as the chat's choice. */
  readonly coreHarness?: string;
  readonly modelOverride?: string;
  /** One of the model's `efforts`. */
  readonly effortOverride?: string;
  readonly permissionOverride?: PermissionMode;
  readonly systemContext?: string;
  readonly timeoutSecs?: number;
  readonly recallMemories?: boolean;
  /** Images for this reply (at most MAX_TURN_IMAGES, each at most MAX_TURN_IMAGE_BYTES, `image/*`). */
  readonly attachments?: readonly TurnAttachment[];
};

/** One image sent with a turn (hub `TurnAttachment`). */
export type TurnAttachment = {
  readonly name: string;
  readonly mime: string;
  /** Standard base64 of the bytes, without a `data:` prefix. */
  readonly data: string;
};

/** Result of cancelling an in-flight supervisor chat turn (hub `CancelTurnResult`). */
export type CancelTurnResult = {
  readonly cancelled: boolean;
  readonly status: string;
};

/** The hub's limits on a turn's images (supervisor_chat MAX_TURN_IMAGES / MAX_TURN_IMAGE_BYTES). */
export const MAX_TURN_IMAGES = 8;
export const MAX_TURN_IMAGE_BYTES = 10 * 1024 * 1024;

export type HarnessUpsert = {
  readonly id?: string;
  readonly name: string;
  readonly kind: HarnessKind;
  readonly command: string;
  readonly args?: readonly string[];
  readonly defaultModel?: string;
  readonly byokProvider?: string;
  readonly byokEnvVar?: string;
  readonly permissionMode?: PermissionMode;
  readonly enabled?: boolean;
};

export type MemoryQuery = {
  readonly scope?: MemoryScope;
  readonly projectBinding?: string;
  readonly threadId?: string;
  readonly q?: string;
  readonly sinceRevision?: number;
  readonly includeDeleted?: boolean;
  readonly limit?: number;
};

export type PutMemoryInput = {
  readonly memoryId?: string;
  readonly scope: MemoryScope;
  readonly projectBinding?: string;
  readonly threadId?: string;
  readonly content: string;
  /** Defaults to true: a person typed it. */
  readonly editedByUser?: boolean;
};

export type SendTurnResult = {
  readonly threadId: string;
  readonly requestId: string;
  readonly status: "completed" | "error" | "cancelled";
  /** A repeated requestId answered from the stored turn; the harness did not run again. */
  readonly replayed: boolean;
  readonly userTurn: SupervisorTurn;
  readonly assistantTurn: SupervisorTurn | null;
  readonly stamp: RuntimeStamp | null;
  readonly error: string | null;
  readonly recalledMemories: readonly SyncedMemory[];
  readonly sessionEventId: string | null;
};

/** A send a daemon did not run now: queued in a standby's outbox, or still running on the holder. */
export type DeferredTurn =
  | { readonly status: "queued"; readonly requestId: string; readonly holderMachineId?: string; readonly reason: string }
  | { readonly status: "running"; readonly requestId: string };

export type SendTurnAnswer = SendTurnResult | DeferredTurn;

export type OutboxEntry = {
  readonly requestId: string;
  readonly threadId: string;
  readonly prompt: string;
  readonly harnessId?: string;
  readonly modelOverride?: string;
  readonly permissionOverride?: PermissionMode;
  readonly originMachineId: string;
  readonly createdAt: string;
  readonly state: "queued" | "failed";
  readonly lastError?: string;
};

export type OutboxList = { readonly machineId: string; readonly entries: readonly OutboxEntry[] };

/** One agent harness's memory sync on the answering machine; `error` reads `CODE: message`. */
export type MemorySyncHarness = {
  readonly harness: string;
  /** False without an error: not looked at yet. */
  readonly enabled: boolean;
  readonly error: string | null;
  /** The memory identities this machine has; rows of others wait here. */
  readonly identities: readonly string[];
  /** Memory identities that could not be read, exported or applied. */
  readonly identityErrors: Readonly<Record<string, string>>;
  /** Memories per identity that are not shared: secret, malformed or too large. */
  readonly leftOut: Readonly<Record<string, number>>;
};

/** How one memory identity of a harness stands in the bot's group. */
export type MemorySyncIdentity = {
  readonly harness: string;
  readonly identityKey: string;
  readonly memories: number;
  readonly conflicts: number;
  readonly pending: number;
  readonly refused: number;
  readonly withheld: number;
};

/** Memory sync on the answering machine (`hub.memorySync`, `memory_sync::snapshot`). */
export type MemorySync = {
  readonly status: {
    readonly holderOutdated: string | null;
    readonly storeError: { readonly code: string; readonly message: string } | null;
    readonly holderOffline: boolean;
    readonly holderUnsupported: readonly string[];
    readonly harnesses: readonly MemorySyncHarness[];
  };
  /** Absent while no store is open. */
  readonly agentMemory?: readonly MemorySyncIdentity[];
};

/** One supervisor chat operation (`ChatOp`, tagged by `op`). */
export type ChatOp =
  | { readonly op: "listThreads"; readonly query?: ThreadListQuery }
  | { readonly op: "createThread"; readonly input: CreateThreadInput }
  | { readonly op: "createChildThread"; readonly parentThreadId: string; readonly input: CreateThreadInput }
  | { readonly op: "threadDetail"; readonly threadId: string }
  | { readonly op: "threadEvents"; readonly threadId: string; readonly sinceRevision?: number; readonly limit?: number }
  | { readonly op: "sendTurn"; readonly threadId: string; readonly input: SendTurnInput }
  | { readonly op: "listHarnesses" }
  | { readonly op: "discoverHarnesses" }
  | { readonly op: "upsertHarness"; readonly input: HarnessUpsert }
  | { readonly op: "deleteHarness"; readonly harnessId: string }
  | { readonly op: "runtimeStamps"; readonly threadId?: string; readonly limit?: number }
  | { readonly op: "queryMemories"; readonly query?: MemoryQuery }
  | { readonly op: "putMemory"; readonly input: PutMemoryInput }
  | { readonly op: "forgetMemory"; readonly memoryId: string }
  | { readonly op: "outboxList" }
  | { readonly op: "outboxDiscard"; readonly requestId: string }
  | { readonly op: "cancelTurn"; readonly threadId: string; readonly requestId: string }
  | { readonly op: "resumeStream"; readonly threadId: string; readonly afterSeq?: number; readonly supervisorId?: string }
  | { readonly op: "listMcpServers"; readonly supervisorId?: string }
  | { readonly op: "upsertMcpServer"; readonly input: UpsertMcpServerInput }
  | { readonly op: "deleteMcpServer"; readonly id: string }
  | { readonly op: "supervisorSessions" }
  | { readonly op: "supervisorMessages"; readonly session: string }
  | { readonly op: "supervisorOpenSession"; readonly title: string }
  | { readonly op: "supervisorChoose"; readonly session: string; readonly agent: string; readonly model?: string | null; readonly effort?: string | null }
  | { readonly op: "supervisorPane"; readonly session: string; readonly request: unknown }
  | { readonly op: "continueThread"; readonly threadId: string };

export type ChatOpName = ChatOp["op"];

export type SupervisorSessionChoice = {
  readonly agent: string;
  readonly model: string | null;
  readonly effort: string | null;
};

/** The holder's bounds on the files of one pane session message. */
export type SupervisorPaneFileLimits = {
  readonly maxFiles: number;
  readonly maxFileBytes: number;
  readonly maxMessageBytes: number;
  /** The types the holder takes, converting what agents cannot read; absent from an older one. */
  readonly mediaTypes?: readonly AttachmentMediaType[];
};

/** One pane session of the supervisor, as the holder reads it now. */
export type SupervisorSession = {
  readonly session: string;
  readonly kind: "owner" | "channel" | "person" | "webhook";
  readonly address: string | null;
  readonly title: string;
  readonly current: SupervisorSessionChoice;
  readonly wanted: SupervisorSessionChoice;
  readonly state: "idle" | "starting" | "live" | "failing" | "refused" | "stopped" | "retired";
  readonly lastError: string | null;
  readonly activity: "working" | "blocked" | "idle" | "unknown" | null;
  readonly waitingOnOwner: boolean;
  /** The daemon terminal session of its pane, on the holder. */
  readonly terminalSession: string | null;
};

/** One message of a pane session: who sent it from where, and what became of it. */
export type SupervisorMessageRecord = {
  readonly requestId: string;
  readonly text: string;
  readonly origin: { readonly surface: string };
  readonly state: "accepted" | "handed" | "typed" | "finished" | "failed" | "uncertain" | "cancelled";
  readonly detail: string | null;
};

/** The answer each op resolves to (see the table in ops.rs). */
export type ChatAnswers = {
  readonly supervisorSessions: {
    readonly sessions: readonly SupervisorSession[];
    /** What the holder takes as files; absent from a holder too old to take any. */
    readonly files?: SupervisorPaneFileLimits;
  };
  readonly supervisorMessages: { readonly messages: readonly SupervisorMessageRecord[] };
  readonly supervisorOpenSession: { readonly session: string };
  readonly supervisorChoose: Record<string, never>;
  /** A pane chat reply in the desktop bridge's own shape. */
  readonly supervisorPane: { readonly status: number; readonly body: unknown };
  readonly continueThread: ContinuedPane;
  readonly listThreads: { readonly threads: readonly SupervisorThread[] };
  readonly createThread: SupervisorThread;
  readonly createChildThread: SupervisorThread;
  readonly threadDetail: ThreadDetail;
  readonly threadEvents: { readonly events: readonly SyncedSessionEvent[] };
  readonly sendTurn: SendTurnAnswer;
  readonly listHarnesses: { readonly harnesses: readonly HarnessView[] };
  readonly discoverHarnesses: HarnessDiscovery;
  readonly upsertHarness: { readonly harness: HarnessView };
  readonly deleteHarness: { readonly deleted: boolean; readonly harnessId: string };
  readonly runtimeStamps: { readonly stamps: readonly RuntimeStamp[] };
  /** `sync` is absent from an older daemon. */
  /** `answeredOn`: the label of the computer that answered, added by a client that asks more than one. */
  readonly queryMemories: { readonly memories: readonly SyncedMemory[]; readonly sync?: MemorySync; readonly answeredOn?: string };
  readonly putMemory: { readonly memory: SyncedMemory };
  readonly forgetMemory: { readonly forgotten: true; readonly memoryId: string };
  readonly outboxList: OutboxList;
  readonly outboxDiscard: { readonly discarded: boolean; readonly requestId: string };
  readonly cancelTurn: CancelTurnResult;
  readonly resumeStream: ResumeStreamSnapshot;
  readonly listMcpServers: { readonly servers: readonly McpServerView[] };
  readonly upsertMcpServer: { readonly server: McpServerView };
  readonly deleteMcpServer: { readonly deleted: boolean; readonly id: string };
};

export type ChatAnswer<O extends ChatOp> = ChatAnswers[O["op"]];

/** Incremental text delta for an in-flight assistant turn. */
export type TurnDelta = {
  readonly kind: "turnDelta";
  readonly threadId: string;
  readonly turnId: string;
  readonly requestId: string;
  readonly delta: string;
  readonly seq: number;
};

/** Live activity state update for an in-flight supervisor chat turn. */
export type ActivityChanged = {
  readonly kind: "activityChanged";
  readonly threadId: string;
  readonly turnId: string;
  readonly state: ActivityState;
  readonly label?: string;
};

/** Terminal cancellation event for a stopped supervisor chat turn. */
export type TurnCancelled = {
  readonly kind: "turnCancelled";
  readonly threadId: string;
  readonly parentThreadId?: string;
  readonly turnId?: string;
  readonly assistantTurnId?: string;
  readonly requestId?: string;
  readonly partialContent?: string;
  readonly createdAt: string;
};

/** Live tool-call lifecycle update for an in-flight supervisor chat turn. */
export type ToolCallUpdated = {
  readonly kind: "toolCallUpdated";
  readonly threadId: string;
  readonly turnId: string;
  readonly requestId: string;
  readonly callId: string;
  readonly name: string;
  readonly status: string;
  readonly summary?: string | null;
  readonly ok?: boolean | null;
  readonly seq: number;
};

/** One chat change (`supervisor_chat_event` / the `supervisorChat` frame payload). */
export type ChatEvent =
  | {
      readonly kind: "turnUser";
      readonly threadId: string;
      readonly parentThreadId?: string;
      readonly turnId: string;
      readonly requestId?: string;
      readonly content?: string;
      readonly originMachineId?: string;
      readonly createdAt: string;
    }
  | {
      readonly kind: "turnAssistant";
      readonly threadId: string;
      readonly parentThreadId?: string;
      readonly turnId: string;
      readonly requestId?: string;
      readonly content?: string;
      readonly stampId?: string;
      readonly createdAt: string;
    }
  | {
      readonly kind: "turnError";
      readonly threadId: string;
      readonly parentThreadId?: string;
      readonly turnId?: string;
      readonly requestId?: string;
      readonly error: string;
      readonly createdAt: string;
    }
  | { readonly kind: "outboxChanged"; readonly machineId: string; readonly queued: number; readonly failed: number }
  | { readonly kind: "memoryChanged"; readonly applied: number }
  | TurnDelta
  | ActivityChanged
  | TurnCancelled
  | ToolCallUpdated;

/** A refusal with its stable code (never matched on message text). */
export type ChatError = {
  readonly code: string;
  readonly message: string;
  /** The HTTP status on the phone; null on the desktop and for a transport failure. */
  readonly status: number | null;
  /** SUPERVISOR_STANDBY names the holder. */
  readonly holderMachineId: string | null;
  readonly holderLabel: string | null;
  /** Optional user-friendly error message supplied by the supervisor. */
  readonly userMessage?: string;
  /** Optional structured recovery action button for the UI. */
  readonly action?: ErrorAction;
};

export type ChatResult<T> = { readonly ok: true; readonly value: T } | { readonly ok: false; readonly error: ChatError };

/** How a surface reaches supervisor chat: the desktop daemon, or a paired machine's device routes. */
export interface SupervisorChatTransport {
  readonly kind: "desktop" | "phone";
  run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>>;
  /** Every chat event this transport hears; returns the unsubscribe. */
  subscribe(handler: (event: ChatEvent) => void): () => void;
  /**
   * Calls `onChange` when `threadId` may have changed: a chat event naming it (or its parent), or
   * on the phone a changed `threadEvents` read while no `supervisorChat` frame has arrived yet.
   */
  watchThread(threadId: string, onChange: () => void): () => void;
}

const CHAT_EVENT_KINDS = new Set([
  "turnUser",
  "turnAssistant",
  "turnError",
  "turnCancelled",
  "outboxChanged",
  "memoryChanged",
  "turnDelta",
  "activityChanged",
  "toolCallUpdated",
]);

/** A chat event payload, or null for anything else. */
export function parseChatEvent(value: unknown): ChatEvent | null {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  const kind = (value as { kind?: unknown }).kind;
  return typeof kind === "string" && CHAT_EVENT_KINDS.has(kind) ? (value as ChatEvent) : null;
}

/**
 * Whether the event is a post of its own, such as a question shown again, that ends no turn. The
 * host gives only such a post its own id as its request id.
 */
export function isStandalonePost(event: ChatEvent): boolean {
  return event.kind === "turnAssistant" && event.requestId === event.turnId;
}

/** Whether an event may change what `threadId` shows: its own turn, a child folded under it, or
 * the outbox (queued sends render in the thread). Memory changes never do. */
export function chatEventTouchesThread(event: ChatEvent, threadId: string): boolean {
  switch (event.kind) {
    case "outboxChanged":
      return true;
    case "memoryChanged":
      return false;
    case "turnDelta":
    case "activityChanged":
    case "toolCallUpdated":
      return event.threadId === threadId;
    default:
      return event.threadId === threadId || event.parentThreadId === threadId;
  }
}

export function isDeferredTurn(answer: SendTurnAnswer): answer is DeferredTurn {
  return answer.status === "queued" || answer.status === "running";
}
