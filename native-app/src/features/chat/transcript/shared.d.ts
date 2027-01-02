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
  | { readonly kind: "taskResult"; readonly tasks: readonly TaskResult[]; readonly id?: string | null };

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
