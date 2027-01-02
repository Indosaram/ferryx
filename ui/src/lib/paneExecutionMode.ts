import { getAgentResumeArgv, providerSessionKeyForAgent } from "./agentResume";
import type { AgentProviderSession, WorktreeIdentity } from "./types";

/**
 * Dual-mode execution contract for user panes (PTY-first default + optional Structured mode).
 * Mirrors `crates/ferryx-reference-chat/src/structured_pane.rs`.
 */
export type PaneExecutionModeKind = "pty" | "structured";

export type PaneExecutionMode =
  | { readonly mode: "pty" }
  | {
      readonly mode: "structured";
      readonly harnessId: string;
      readonly modelId?: string | null;
      readonly effort?: string | null;
      readonly threadId?: string | null;
    };

export interface MidThreadSwitchRequest {
  readonly fromHarness: string;
  readonly toHarness: string;
  readonly toModel?: string | null;
  readonly handoffSummary: string;
}

export interface DropToPtyDescriptor {
  readonly cwd: string;
  readonly worktreeSlug?: string | null;
  readonly agentId: string;
  readonly conversationId?: string | null;
  readonly providerSession?: AgentProviderSession | null;
  readonly resumeCommand?: readonly string[] | null;
  readonly modelId?: string | null;
  readonly effort?: string | null;
  readonly nativeResume: boolean;
  readonly handoffSummary?: string | null;
}

export interface StructuredTurnUsage {
  readonly inputTokens: number;
  readonly outputTokens: number;
  readonly cacheReadTokens?: number;
  readonly cacheWriteTokens?: number;
  readonly totalTokens: number;
  readonly costUsd?: number | null;
}

export interface StructuredTurnSummaryInput {
  readonly role: string;
  readonly text: string;
}

export const DEFAULT_PANE_EXECUTION_MODE: PaneExecutionMode = Object.freeze({ mode: "pty" });

export const DEFAULT_HANDOFF_SUMMARY_MAX_CHARS = 4000;

export function resolvePaneExecutionMode(
  mode?: PaneExecutionMode | PaneExecutionModeKind | null,
): PaneExecutionMode {
  if (!mode || mode === "pty") return DEFAULT_PANE_EXECUTION_MODE;
  if (typeof mode === "string") {
    return DEFAULT_PANE_EXECUTION_MODE;
  }
  if (mode.mode === "structured") {
    const harnessId = mode.harnessId.trim().toLowerCase();
    if (!harnessId) return DEFAULT_PANE_EXECUTION_MODE;
    return {
      mode: "structured",
      harnessId,
      modelId: trimOrNull(mode.modelId),
      effort: trimOrNull(mode.effort),
      threadId: trimOrNull(mode.threadId),
    };
  }
  return DEFAULT_PANE_EXECUTION_MODE;
}

export function paneExecutionModeKind(
  mode?: PaneExecutionMode | PaneExecutionModeKind | null,
): PaneExecutionModeKind {
  return resolvePaneExecutionMode(mode).mode;
}

export function isStructuredExecutionMode(
  mode?: PaneExecutionMode | PaneExecutionModeKind | null,
): mode is Extract<PaneExecutionMode, { mode: "structured" }> {
  return resolvePaneExecutionMode(mode).mode === "structured";
}

export function paneExecutionModesEqual(
  left?: PaneExecutionMode | null,
  right?: PaneExecutionMode | null,
): boolean {
  const a = resolvePaneExecutionMode(left);
  const b = resolvePaneExecutionMode(right);
  if (a.mode !== b.mode) return false;
  if (a.mode === "pty" || b.mode === "pty") return true;
  return (
    a.harnessId === b.harnessId &&
    (a.modelId ?? null) === (b.modelId ?? null) &&
    (a.effort ?? null) === (b.effort ?? null) &&
    (a.threadId ?? null) === (b.threadId ?? null)
  );
}

/**
 * Safely normalizes persisted JSON into an optional `PaneExecutionMode`.
 * Default PTY values return `undefined` so legacy workspaces stay byte-identical on disk.
 */
export function normalizePaneExecutionMode(raw: unknown): PaneExecutionMode | undefined {
  if (raw == null || raw === "pty") return undefined;
  if (typeof raw !== "object") return undefined;
  const candidate = raw as {
    mode?: unknown;
    harnessId?: unknown;
    modelId?: unknown;
    effort?: unknown;
    threadId?: unknown;
  };
  if (candidate.mode !== "structured") return undefined;
  if (typeof candidate.harnessId !== "string" || candidate.harnessId.trim().length === 0) {
    return undefined;
  }
  return {
    mode: "structured",
    harnessId: candidate.harnessId.trim().toLowerCase(),
    ...(typeof candidate.modelId === "string" && candidate.modelId.trim()
      ? { modelId: candidate.modelId.trim() }
      : {}),
    ...(typeof candidate.effort === "string" && candidate.effort.trim()
      ? { effort: candidate.effort.trim() }
      : {}),
    ...(typeof candidate.threadId === "string" && candidate.threadId.trim()
      ? { threadId: candidate.threadId.trim() }
      : {}),
  };
}

/**
 * Builds a bounded handoff context summary of prior turns for mid-thread cross-harness switching.
 */
export function buildMidThreadHandoffSummary(
  turns: readonly StructuredTurnSummaryInput[],
  options: {
    readonly fromHarness: string;
    readonly toHarness: string;
    readonly worktreePath?: string | null;
    readonly maxChars?: number;
  },
): string {
  const maxChars = Math.max(128, options.maxChars ?? DEFAULT_HANDOFF_SUMMARY_MAX_CHARS);
  const from = options.fromHarness.trim() || "agent";
  const to = options.toHarness.trim() || "agent";
  const worktreeClause = options.worktreePath?.trim() ? ` in worktree ${options.worktreePath.trim()}` : "";
  const cleaned = turns
    .map((turn) => ({ role: turn.role, text: turn.text.trim() }))
    .filter((turn) => turn.text.length > 0);
  const header = `Handoff from ${from} to ${to}${worktreeClause} (${cleaned.length} prior ${cleaned.length === 1 ? "message" : "messages"}):`;
  if (cleaned.length === 0) {
    return clampText(header, maxChars);
  }

  const lines = cleaned.map((turn, index) => {
    const speaker = turn.role === "user" ? "User" : "Assistant";
    return `\n[${index + 1}] ${speaker}: ${clampText(turn.text, 480)}`;
  });

  const keptRev: string[] = [];
  let used = header.length;
  const omissionReserve = 56;
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    const line = lines[i]!;
    const overhead = i > 0 ? omissionReserve : 0;
    if (used + line.length + overhead <= maxChars) {
      keptRev.push(line);
      used += line.length;
    } else {
      break;
    }
  }

  const omitted = lines.length - keptRev.length;
  let output = header;
  if (omitted > 0) {
    output += `\n[... ${omitted} earlier ${omitted === 1 ? "message" : "messages"} omitted ...]`;
  }
  if (keptRev.length === 0) {
    output += lines[lines.length - 1]!;
  } else {
    for (let i = keptRev.length - 1; i >= 0; i -= 1) {
      output += keptRev[i]!;
    }
  }
  return clampText(output, maxChars);
}

/**
 * Computes a `DropToPtyDescriptor` for dropping a pane straight into a live `libghostty-vt` PTY.
 * Includes the native `--resume` / conversation argv when staying on the same harness.
 */
export function buildDropToPtyDescriptor(
  session: {
    readonly cwd: string;
    readonly worktree?: WorktreeIdentity | null;
    readonly agentType?: string | null;
    readonly providerSession?: AgentProviderSession | null;
    readonly executionMode?: PaneExecutionMode;
  },
  options?: {
    readonly targetHarness?: string | null;
    readonly recentTurns?: readonly StructuredTurnSummaryInput[];
  },
): DropToPtyDescriptor {
  const mode = resolvePaneExecutionMode(session.executionMode);
  const activeHarness =
    mode.mode === "structured"
      ? mode.harnessId
      : (session.agentType?.trim().toLowerCase() || "claude");
  const targetHarness = options?.targetHarness?.trim().toLowerCase() || activeHarness;
  const sameHarness = targetHarness === activeHarness;

  const conversationId = sameHarness
    ? (mode.mode === "structured" ? mode.threadId : null) ?? session.providerSession?.id ?? null
    : null;

  let providerSession: AgentProviderSession | null = null;
  let resumeCommand: readonly string[] | null = null;
  if (sameHarness && conversationId) {
    if (session.providerSession && session.providerSession.id === conversationId) {
      providerSession = session.providerSession;
    } else {
      const key = providerSessionKeyForAgent(targetHarness) ?? "session_id";
      providerSession = { key, id: conversationId };
    }
    resumeCommand = getAgentResumeArgv(targetHarness, providerSession);
  }

  const nativeResume = Boolean(resumeCommand && resumeCommand.length > 0);
  const handoffSummary =
    !nativeResume && options?.recentTurns && options.recentTurns.length > 0
      ? buildMidThreadHandoffSummary(options.recentTurns, {
          fromHarness: activeHarness,
          toHarness: targetHarness,
          worktreePath: session.cwd,
        })
      : null;

  return {
    cwd: session.cwd,
    worktreeSlug: session.worktree?.slug ?? null,
    agentId: targetHarness,
    conversationId,
    providerSession,
    resumeCommand,
    modelId: sameHarness && mode.mode === "structured" ? (mode.modelId ?? null) : null,
    effort: sameHarness && mode.mode === "structured" ? (mode.effort ?? null) : null,
    nativeResume,
    handoffSummary,
  };
}

export function formatStructuredUsageSummary(usage: StructuredTurnUsage): string {
  const total =
    usage.totalTokens > 0
      ? usage.totalTokens
      : usage.inputTokens +
        usage.outputTokens +
        (usage.cacheReadTokens ?? 0) +
        (usage.cacheWriteTokens ?? 0);
  const formattedTokens =
    total >= 1_000_000
      ? `${(total / 1_000_000).toFixed(1)}M tok`
      : total >= 1_000
        ? `${(total / 1_000).toFixed(1)}k tok`
        : `${total} tok`;
  if (typeof usage.costUsd === "number" && Number.isFinite(usage.costUsd) && usage.costUsd >= 0) {
    const cost = usage.costUsd < 0.01 ? `$${usage.costUsd.toFixed(4)}` : `$${usage.costUsd.toFixed(2)}`;
    return `${formattedTokens} · ${cost}`;
  }
  return formattedTokens;
}

function trimOrNull(value?: string | null): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function clampText(text: string, maxChars: number): string {
  if (text.length <= maxChars) return text;
  if (maxChars <= 1) return text.slice(0, maxChars);
  return `${text.slice(0, maxChars - 1)}…`;
}
