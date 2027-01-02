// Types of shared.js. ui/ is checked by its own, looser tsconfig, so its types are written out here.
import type { ReferenceTargetRef } from "../transcript/contract";

// Questions of an agent.
export interface Prompt {
  readonly id: string;
  readonly agent: string;
  readonly kind: "question" | "approval" | "plan" | "menu";
  readonly title: string;
  readonly question: string;
  readonly body?: string | null;
  readonly options: readonly { readonly label: string; readonly description?: string | null }[];
  readonly multiSelect: boolean;
  readonly customOptionIndex?: number | null;
  readonly steps?: readonly { readonly label: string; readonly answered: boolean; readonly current: boolean }[];
  readonly fallback?: boolean | null;
  readonly answerStatus?: "outcomeUnknown" | "terminalOnly";
}
/** Exactly one of the three. */
export interface Answer {
  readonly optionIndex?: number | null;
  readonly optionIndices?: readonly number[] | null;
  readonly customText?: string | null;
}
export declare function referenceAnswerFromText(prompt: Prompt, text: string): Answer | null;
export declare function referenceAnswerIsSingleChoice(answer: Answer): boolean;
export declare function referencePromptNeedsConfirmation(prompt: Prompt, answer: Answer): boolean;
export declare function referenceAnswerTextWithAttachments(text: string, paths: readonly string[]): string | null;
export declare function referenceApprovalRows(prompt: Prompt): { readonly acceptIndex: number; readonly declineIndex: number } | null;
/** The choice also covers later requests. */
export declare function referenceOptionRemembers(label: string): boolean;
export declare function referenceSelectableIndices(prompt: Prompt): readonly number[];
export declare function referencePromptErrorIsStale(error: unknown): boolean;

// Settings of the running agent.
export type Apply = "command" | "agent-picker" | "start-only";
export interface ControlResult {
  readonly status: "applied" | "rejected" | "unknown" | "picker";
  readonly requestId: string;
  readonly code?: string;
  readonly message?: string;
}
export declare const REFERENCE_CONTROL_MODEL_ID: string;
export declare const REFERENCE_CONTROL_EFFORT_ID: string;
export declare function applyReferenceControl(args: {
  readonly sessionId: string;
  readonly body: { readonly requestId: string; readonly target: ReferenceTargetRef["target"]; readonly registryId?: string; readonly controlId: string; readonly valueId: string };
  readonly apply: Apply;
  readonly post: (path: string, init: { readonly method: string; readonly headers: Record<string, string>; readonly body: string }) => Promise<{ readonly status: number; json(): Promise<unknown> }>;
}): Promise<ControlResult>;

// Starting and continuing a chat.
export type PermissionMode = "supervised" | "auto-accept-edits" | "auto" | "full-access";
export interface LaunchCapabilities {
  readonly id: string;
  readonly label: string;
  readonly supportsModel: boolean;
  readonly supportedEfforts: readonly string[];
  readonly supportedPermissionModes: readonly PermissionMode[];
}
export declare const LAUNCHABLE_CHAT_AGENTS: ReadonlySet<string>;
/** The agents that take a model, an effort or an access mode at the start. */
export declare const CHAT_LAUNCH_HARNESS_SPECS: readonly LaunchCapabilities[];
export declare function getChatAgentLaunchCapabilities(agentType: string): LaunchCapabilities | null;
export type Startup = { readonly kind: string };
export declare function buildSessionAgentLaunchStartup(input: {
  readonly agentType: string;
  readonly model?: string | null;
  readonly effort?: string | null;
  readonly permissionMode?: PermissionMode | null;
}): Startup | null;
export declare function buildRemoteSessionCreateRequest(args: {
  readonly requestId: string;
  readonly workspaceId: string;
  readonly worktreeSlug?: string | null;
  readonly worktreePath?: string | null;
  readonly startup: Startup;
  readonly capabilities?: readonly string[];
}): object;
export declare function agentDisplayNameForType(agentType: string): string | null;
export declare const TERMINAL_CONTINUE_V1: string;
export type ContinueMode = "fork" | "resume";
/** The fields of the desktop app's session that the rule reads. */
export interface ContinuationSession {
  readonly id: string;
  readonly workspaceId: string;
  readonly agentType: string | null;
  readonly lifecycle: string;
  readonly backendSessionId: string | null;
  readonly providerSession: unknown;
}
export declare function getContinuationAffordance(
  session: ContinuationSession,
  context: { readonly sessions: readonly ContinuationSession[]; readonly remoteOwner: true; readonly terminalContinueV1: boolean; readonly activityState?: string },
): { readonly availableModes: readonly ContinueMode[]; startup(mode: ContinueMode): Startup | null };
