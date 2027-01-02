import { userFacingError } from "../../lib/userFacingError";
import type { ReferencePart } from "./referenceTypes";

/**
 * The agent's own failed requests, told apart from its replies.
 *
 * The wire has no typed error part. When a request fails (`stopReason: "error"`), the omo, omp,
 * gjc and pi history readers record its `errorMessage` as a plain text part `Error: <message>`
 * (`crates/ferryx-remote-chat/src/history_omo.rs`). An agent that retries a dead provider
 * leaves one such part per attempt, and the chat drew each as an assistant paragraph.
 *
 * Only two narrow shapes count, both after the reader's exact `Error: ` prefix:
 * - a transport failure: `transport error`, or a connect-level failure (connection refused, tcp
 *   connect error, ECONNREFUSED, timed out);
 * - a provider status failure: an HTTP status first (`Error: 529 {...}`) or a JSON error body.
 * Anything else, including a reply that starts with "Error: the build failed", stays a reply.
 */
export const AGENT_FAILURE_SOURCE = "agent-failure";

const TRANSPORT_FAILURE =
  /^Error: (?:transport error\b|[^\n]*\b(?:connection refused|tcp connect error|ECONNREFUSED|timed out)\b)/i;
const PROVIDER_STATUS_FAILURE = /^Error: (?:[1-5]\d\d\b|\{\s*"(?:type|error)"\s*:)/;

type AgentFailureKind = "transport" | "provider";

function agentFailureKind(text: string): AgentFailureKind | null {
  const trimmed = text.trim();
  if (TRANSPORT_FAILURE.test(trimmed)) return "transport";
  if (PROVIDER_STATUS_FAILURE.test(trimmed)) return "provider";
  return null;
}

/** Whether a text part is one of the agent's failed requests rather than something it said. */
export function isAgentFailureText(text: string): boolean {
  return agentFailureKind(text) !== null;
}

/**
 * Each run of failed requests becomes one notice part where the last of them was: its unique raw
 * texts (in order) are the details, and `attempts` counts the run. Thinking and tool calls do not
 * end a run: the chat folds them away, which left the failures between them stacked in a row.
 * Every other part is kept as it was.
 */
export function collapseAgentFailures(parts: readonly ReferencePart[]): readonly ReferencePart[] {
  if (!parts.some((part) => part.kind === "text" && isAgentFailureText(part.text))) return parts;
  const out: ReferencePart[] = [];
  let run: { texts: string[]; attempts: number; at: number; id?: string | null } | null = null;
  const flush = () => {
    if (run === null) return;
    out.splice(run.at, 0, {
      kind: "notice",
      text: run.texts.join("\n\n"),
      source: AGENT_FAILURE_SOURCE,
      attempts: run.attempts,
      ...(run.id ? { id: run.id } : {}),
    });
    run = null;
  };
  for (const part of parts) {
    if (part.kind === "text" && isAgentFailureText(part.text)) {
      const text = part.text.trim();
      if (run === null) run = { texts: [], attempts: 0, at: out.length, id: part.id };
      run.attempts += 1;
      run.at = out.length;
      if (!run.texts.includes(text)) run.texts.push(text);
      continue;
    }
    if (part.kind !== "thinking" && part.kind !== "tool") flush();
    out.push(part);
  }
  flush();
  return out;
}

function isFailureNotice(part: ReferencePart): part is Extract<ReferencePart, { kind: "notice" }> {
  return part.kind === "notice" && part.source === AGENT_FAILURE_SOURCE;
}

/**
 * An agent may record every retry as its own turn, with or without the work it did first. A run of
 * assistant turns that ended in nothing but failure becomes the run's first turn: the work of all
 * of them, then one notice counting every attempt.
 */
export function collapseAgentFailureTurns<T extends { readonly role: string; readonly referenceParts?: readonly ReferencePart[] }>(
  turns: readonly T[],
): T[] {
  const out: T[] = [];
  let runParts: readonly ReferencePart[] | null = null;
  for (const turn of turns) {
    const parts = turn.referenceParts ?? [];
    const failed =
      turn.role === "assistant" &&
      parts.some(isFailureNotice) &&
      parts.every((part) => isFailureNotice(part) || part.kind === "thinking" || part.kind === "tool");
    if (!failed || runParts === null) {
      runParts = failed ? parts : null;
      out.push(turn);
      continue;
    }
    runParts = [...runParts, ...parts];
    const notices = runParts.filter(isFailureNotice);
    out[out.length - 1] = {
      ...out[out.length - 1],
      referenceParts: [...runParts.filter((part) => !isFailureNotice(part)), {
        ...notices[0],
        text: [...new Set(notices.flatMap((part) => part.text.split("\n\n")))].join("\n\n"),
        attempts: notices.reduce((total, part) => total + (part.attempts ?? 1), 0),
      }],
    };
  }
  return out;
}

/** The notice's one line: what went wrong in words a phone user reads, and how many times. */
export function agentFailureLabel(text: string, attempts: number | null | undefined): string {
  const transport = text.split("\n\n").some((raw) => agentFailureKind(raw) === "transport");
  const sentence = userFacingError({ code: transport ? "AGENT_PROVIDER_UNREACHABLE" : "AGENT_FAILED" });
  return attempts !== null && attempts !== undefined && attempts > 1 ? `${sentence} · ${attempts} times` : sentence;
}
