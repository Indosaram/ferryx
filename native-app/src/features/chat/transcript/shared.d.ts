// Types of shared.js. ui/ is checked by its own, looser tsconfig, so its types are written out here.

export interface ReferenceTargetRef {
  readonly target: { readonly hostId: string; readonly ownerId: string; readonly epoch: string; readonly backendSessionId: string };
  /** Absent means unknown: never read another conversation in its place. */
  readonly providerSessionId?: string | null;
}

export type TaskStatus = "running" | "completed" | "failed" | "cancelled" | "unverifiable";
export interface SkillActivity {
  readonly name: string;
  readonly evidence: "invocation" | "instructions";
  readonly status: "requested" | "loaded" | "failed";
  readonly path?: string | null;
}
export interface TaskResult {
  readonly id: string;
  readonly title: string;
  readonly agent?: string | null;
  readonly model?: string | null;
  readonly status: TaskStatus;
  readonly durationMs?: number | null;
  readonly turns?: number | null;
  readonly toolCalls?: number | null;
  readonly tokens?: number | null;
  readonly result: string;
  readonly resultCut?: boolean | null;
  readonly parentCallId?: string | null;
}
export interface TokenUsage {
  readonly inputTokens?: number | null;
  readonly outputTokens?: number | null;
  readonly cacheReadTokens?: number | null;
  readonly cacheWriteTokens?: number | null;
  readonly contextTokens?: number | null;
}
export interface TurnMeta {
  readonly provider: string;
  readonly model?: string | null;
  readonly usage?: TokenUsage | null;
}
export interface PayloadRef {
  readonly ref: string;
  readonly byteLength: number;
  readonly digest: string;
  readonly truncated: boolean;
}
export interface ImageRef {
  readonly mediaType: string;
  readonly ref: string;
}
export interface ToolPart {
  readonly kind: "tool";
  readonly name: string;
  readonly summary: string;
  readonly input: string;
  readonly output: string;
  readonly error?: boolean | null;
  readonly skill?: SkillActivity | null;
  readonly outputRef?: string | null;
  readonly outputSize?: number | null;
  readonly images?: readonly ImageRef[];
  readonly id?: string | null;
  readonly callId?: string | null;
  readonly status?: TaskStatus | null;
  readonly outputPayload?: PayloadRef | null;
}
export type Part =
  | { readonly kind: "text"; readonly text: string; readonly phase?: "commentary" | "finalAnswer" | null; readonly id?: string | null }
  | { readonly kind: "thinking"; readonly text: string; readonly id?: string | null }
  | { readonly kind: "skill"; readonly skill: SkillActivity; readonly id?: string | null }
  | ToolPart
  | { readonly kind: "image"; readonly mediaType: string; readonly ref: string; readonly id?: string | null }
  | { readonly kind: "compact"; readonly text: string; readonly id?: string | null }
  | { readonly kind: "notice"; readonly text: string; readonly source?: string | null; readonly id?: string | null; readonly attempts?: number }
  | { readonly kind: "taskResult"; readonly tasks: readonly TaskResult[]; readonly id?: string | null }
  /** Not sent by today's computers. */
  | { readonly kind: "plan"; readonly markdown?: string; readonly text?: string; readonly id?: string | null };

export interface AbandonedBranch {
  readonly count: number;
  readonly branches: number;
  readonly summary?: string | null;
}
export interface Turn {
  readonly role: "user" | "assistant";
  readonly startedAt?: string | null;
  readonly endedAt?: string | null;
  /** "runtime": the agent's own runtime wrote this turn in the user's place. */
  readonly source?: "typed" | "runtime" | null;
  readonly parts: readonly Part[];
  readonly abandoned?: AbandonedBranch | null;
  readonly id?: string | null;
  readonly meta?: TurnMeta | null;
}
export interface HistoryCursor {
  readonly streamId: string;
  readonly offset: number;
}

export interface ComposerModelChoice {
  readonly id: string;
  readonly label: string;
  readonly efforts: readonly string[];
  readonly contextTokens?: number;
}
export interface ComposerOption {
  readonly id: string;
  readonly label: string;
  readonly values: readonly string[];
  readonly current: string | null;
  readonly apply: "command" | "agent-picker" | "start-only";
}
/** What the computer says the message box can change. A missing entry hides its control. */
export interface ComposerCapabilities {
  readonly models: { readonly current: string | null; readonly choices: readonly ComposerModelChoice[]; readonly apply: "command" | "agent-picker" } | null;
  readonly options: readonly ComposerOption[];
  readonly slashCommands: readonly { readonly name: string; readonly description: string | null }[];
  readonly followUp: { readonly queue: boolean; readonly steer: boolean };
}
export interface HistoryPage {
  readonly source: string;
  readonly availability: "native" | "scrollback" | "notStarted";
  readonly turns: readonly Turn[];
  readonly cursor?: HistoryCursor | null;
  readonly hasMore: boolean;
  readonly generation: string;
  readonly unavailableReason?: string | null;
  readonly composer?: ComposerCapabilities | null;
}

export declare function referenceTargetKey(target: ReferenceTargetRef): string;

export interface HistoryAnchor {
  readonly streamId: string;
  readonly generation: string;
  readonly anchorTurnId: string;
  readonly previousTurnFingerprint: string | null;
}
export type HistoryAnswer =
  | { readonly kind: "page"; readonly page: HistoryPage }
  | {
      readonly kind: "negotiated";
      readonly response: HistoryDelta | { readonly mode: "reset"; readonly reason: string; readonly page: HistoryPage };
    };
/** Changed turns of the newest page; the sync applies them. */
export interface HistoryDelta {
  readonly mode: "delta";
  readonly generation: string;
  readonly turns: readonly Turn[];
}
/** Throws an error with a `code` of MALFORMED_RESPONSE for anything that is no page. */
export declare function classifyReferenceHistoryBody(body: unknown): HistoryAnswer;
export declare function encodeReferenceHistoryAfter(anchor: HistoryAnchor): string;
export declare function referenceHistoryErrorIsIdentity(code: string): boolean;
export declare function referenceHistoryTurnFingerprints(body: string, turns: readonly Turn[]): readonly (string | null)[];
/** More may still be written into this turn. */
export declare function referenceTurnIsOpen(turn: Turn, newest: boolean): boolean;

export interface HistoryTicket {
  readonly seq: number;
  readonly targetKey: string;
  readonly after: HistoryAnchor | null;
}
export type HistorySettle =
  | { readonly kind: "page"; readonly page: HistoryPage; readonly fingerprints?: readonly (string | null)[] }
  | { readonly kind: "delta"; readonly delta: HistoryDelta }
  | { readonly kind: "reset" | "malformed" | "failed" | "dropped" };
export type HistorySettled =
  | { readonly kind: "stale" }
  | { readonly kind: "page"; readonly page: HistoryPage; readonly followUp: HistoryTicket | null }
  | { readonly kind: "full"; readonly ticket: HistoryTicket }
  | { readonly kind: "idle"; readonly followUp: HistoryTicket | null };
/** Decides which read comes next, and what an answer changes. */
export interface HistorySync {
  setDeltaEnabled(enabled: boolean): void;
  bind(target: ReferenceTargetRef | null): void;
  invalidateFlight(): void;
  noteCleared(): void;
  noteDeferred(): void;
  acceptsFrame(frame: unknown): boolean;
  begin(reason: "poll" | "frame" | "visibility" | "reconnect" | "full"): HistoryTicket | null;
  onFrame(frame: unknown): HistoryTicket | null;
  settle(ticket: HistoryTicket, answer: HistorySettle): HistorySettled;
}
export declare function createReferenceHistorySync(): HistorySync;

export declare function canonicalReferenceRegistryId(agentType: string): string;
export declare function referenceChatRoute(sessionId: string, suffix?: string): string;
/** Why a page is not the agent's own record; null when it is. */
export declare function referenceHistoryDisclosure(page: HistoryPage): string | null;

export type PayloadResult =
  | { readonly status: "loaded" | "truncated"; readonly body: string; readonly byteLength: number; readonly cap: number }
  | { readonly status: "expired" | "notFound" }
  | { readonly status: "unavailable"; readonly code: string };
export declare function loadReferencePayload(
  sessionId: string,
  target: ReferenceTargetRef,
  ref: string | PayloadRef,
  deps: {
    readonly baseUrl: string;
    readonly token: string;
    readonly registryId: string;
    readonly signal?: AbortSignal;
    readonly fetchImpl: (path: string) => Promise<{ readonly ok: boolean; readonly status: number; json(): Promise<unknown> }>;
  },
): Promise<PayloadResult>;

export declare const AGENT_FAILURE_SOURCE: string;
/** Failed requests of the agent, which arrive as prose, as one notice. */
export declare function collapseAgentFailures(parts: readonly Part[]): readonly Part[];
export declare function agentFailureLabel(text: string, attempts: number | null | undefined): string;
export declare function partExitCode(part: Part): number | null;
export declare function planPartMarkdown(part: unknown): string;
export declare function tailLines(text: string, max?: number): string;
export declare function formatWorkedDuration(ms: number): string;
/** Milliseconds since 1970. */
export declare function parseTimestamp(stamp: unknown): number | null;
/** A person's turn without the lines the hub typed in front of it. */
export declare function turnWithoutHubContext(turn: Turn): Turn;
/** The words two copies of one sent message share. */
export declare function referenceSentWords(text: string): string;
export declare function referenceSplitStagedFiles(text: string): { readonly text: string; readonly files: readonly { readonly name: string }[] };

export interface VisitState {
  readonly lastSeenId: string | null;
  /** The first message that was not seen. */
  readonly watermarkId: string | null;
}
export declare const EMPTY_VISIT: VisitState;
export declare function advanceVisit(before: VisitState, messages: readonly { readonly id: string }[], atBottom: boolean): VisitState;

/** One record of the older kind of history. */
export interface LegacyRecord {
  readonly ordinal: number;
  readonly role: string;
  readonly text: string;
}
export interface LegacyPage {
  readonly items: readonly LegacyRecord[];
  readonly nextCursor: number | null;
  readonly partial: boolean;
  readonly warnings: readonly string[];
}
export type LegacyWork =
  /** `source` "prose": something the agent said between its steps. */
  | { readonly kind: "thinking"; readonly text: string; readonly source?: string }
  | {
      readonly kind?: undefined;
      readonly toolName: string;
      readonly summary?: string;
      readonly command?: string;
      readonly output?: string;
      readonly status?: "running" | "success" | "error";
    };
export interface LegacyMessage {
  readonly id: string;
  readonly role: "user" | "assistant" | "system";
  readonly content: string;
  readonly timestamp?: string | number;
  readonly lastActivityAt?: string | number;
  readonly durationLabel?: string;
  readonly toolCalls?: readonly LegacyWork[];
}
export declare function mapAgentConversation(items: readonly LegacyRecord[], options?: { readonly activeTurnStartedAt?: number | null }): readonly LegacyMessage[];
export declare function readAgentConversation(
  sessionId: string,
  cursor: number | null,
  read: (path: string) => Promise<{ readonly status: number; readonly text: string }>,
  signal?: AbortSignal,
): Promise<LegacyPage>;
