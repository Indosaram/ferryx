// What an agent did between its answers: the steps that follow each other become one group.
import { strings } from "../../../strings";
import type { Part, SkillActivity, TaskResult, TaskStatus, ToolPart, TurnMeta } from "./shared";

export type WorkPart = ToolPart | Extract<Part, { kind: "taskResult" }>;
export const isWork = (part: Part): part is WorkPart => part.kind === "tool" || part.kind === "taskResult";

export type Step =
  | { readonly kind: "tool"; readonly key: string; readonly part: ToolPart; /** Tasks that this call started. */ readonly tasks: readonly TaskResult[] }
  | { readonly kind: "task"; readonly key: string; readonly task: TaskResult };

/** The steps of a turn by the index of their part. A task stands under the call that started it. */
export function stepsOf(parts: readonly Part[]): ReadonlyMap<number, readonly Step[]> {
  const callers = new Set(parts.flatMap((part) => (part.kind === "tool" && part.callId ? [part.callId] : [])));
  const nested = new Map<string, TaskResult[]>();
  for (const part of parts) {
    if (part.kind !== "taskResult") continue;
    for (const task of part.tasks) if (task.parentCallId && callers.has(task.parentCallId)) nested.set(task.parentCallId, [...(nested.get(task.parentCallId) ?? []), task]);
  }
  const placed = new Set<string>();
  return new Map(
    parts.flatMap((part, index): [number, Step[]][] => {
      if (part.kind === "tool") {
        const own = part.callId && !placed.has(part.callId) ? (nested.get(part.callId) ?? []) : [];
        if (part.callId) placed.add(part.callId);
        return [[index, [{ kind: "tool", key: part.id || String(index), part, tasks: own }]]];
      }
      if (part.kind !== "taskResult") return [];
      const orphan = part.tasks
        .filter(({ parentCallId }) => !parentCallId || !callers.has(parentCallId))
        .map((task): Step => ({ kind: "task", key: `${index}/${task.id}`, task }));
      return orphan.length > 0 ? [[index, orphan]] : [];
    }),
  );
}

export const toolStatus = (part: ToolPart): TaskStatus | null => part.status ?? (part.error ? "failed" : null);
const statusesOf = (steps: readonly Step[]) => steps.flatMap((step) => (step.kind === "task" ? [step.task.status] : [toolStatus(step.part), ...step.tasks.map(({ status }) => status)]));

/** What all steps have in common. One that runs or failed is said for all; nothing is said when one is unknown. */
export function sharedStatus(steps: readonly Step[]): TaskStatus | null {
  const all = statusesOf(steps);
  if (all.includes("running")) return "running";
  if (all.includes("failed")) return "failed";
  const [first = null] = all;
  return all.every((status) => status === first) ? first : null;
}

const KINDS = {
  commands: new Set(["bash", "cmd", "command", "exec", "shell", "eval", "run"]),
  edits: new Set(["edit", "write", "apply_patch", "applypatch", "patch", "multiedit", "notebookedit", "str_replace"]),
  tasks: new Set(["task", "agent", "agents", "workpool", "subagent", "spawn", "delegate"]),
  reads: new Set(["read", "view", "cat", "look_at", "grep", "glob", "search", "find", "list"]),
} as const;
export type WorkKind = keyof typeof KINDS | "other";

export function workKind(name: string): WorkKind {
  const lower = name.toLowerCase();
  if (lower.startsWith("lsp_")) return "reads";
  return (Object.keys(KINDS) as (keyof typeof KINDS)[]).find((kind) => KINDS[kind].has(lower)) ?? "other";
}

/** "Ran 3 commands and edited 1 file": the two most telling kinds, and how many others. */
export function summaryOf(steps: readonly Step[]): string {
  const counts = new Map<WorkKind, number>();
  for (const step of steps) {
    const kind = step.kind === "task" ? "tasks" : workKind(step.part.name);
    counts.set(kind, (counts.get(kind) ?? 0) + 1);
  }
  const say = strings.chat.work;
  const named = ([...Object.keys(KINDS), "other"] as WorkKind[]).filter((kind) => counts.has(kind));
  const rest = named.slice(2).reduce((sum, kind) => sum + counts.get(kind)!, 0);
  const phrases = named.slice(0, 2).map((kind) => say.did[kind](counts.get(kind)!));
  if (rest > 0) phrases.push(say.more(rest));
  return phrases.map((phrase, index) => (index === 0 ? phrase : phrase.charAt(0).toLowerCase() + phrase.slice(1))).join(say.and);
}

/** One line for a call: what the agent called it, or what it did with the first line of its input. */
export function callLine({ name, summary, input }: ToolPart): { readonly verb: string; readonly object: string } {
  if (summary) return { verb: summary, object: "" };
  const first = input.trim().split("\n", 1)[0] ?? "";
  const say = strings.chat.work.verb;
  const lower = name.toLowerCase();
  const verb =
    lower === "todo" ? say.todo
    : lower.startsWith("web") || lower === "fetch" || lower === "browser" ? say.fetched
    : ["grep", "glob", "search", "find", "ast_grep_search"].includes(lower) || lower.startsWith("lsp_") ? say.searched
    : KINDS.reads.has(lower) ? say.read
    : KINDS.edits.has(lower) || lower === "ast_grep_replace" ? say.edited
    : say.ran(name || "tool");
  // Formatted input opens with a lone brace, which says nothing.
  return { verb, object: /[\p{L}\p{N}]/u.test(first) ? first : "" };
}

/** Each skill once, as it was recorded last. */
export function skillsOf(parts: readonly Part[]): readonly SkillActivity[] {
  const skills = new Map<string, SkillActivity>();
  for (const part of parts) {
    const skill = part.kind === "tool" || part.kind === "skill" ? part.skill : null;
    if (skill) skills.set(`${skill.evidence}:${skill.path ?? skill.name}`, skill);
  }
  return [...skills.values()];
}

const compact = (count: number) => (count < 1_000 ? String(count) : count < 999_500 ? `${(count / 1_000).toFixed(count < 99_950 ? 1 : 0)}k` : `${(count / 1_000_000).toFixed(1)}M`);

export function usageLine(meta: TurnMeta | null | undefined): string | null {
  if (!meta) return null;
  const { usage } = meta;
  const say = strings.chat.usage;
  const spent = ([["input", usage?.inputTokens], ["output", usage?.outputTokens], ["cacheRead", usage?.cacheReadTokens], ["cacheWrite", usage?.cacheWriteTokens]] as const)
    .flatMap(([kind, count]) => (count ? [say[kind](compact(count))] : []));
  // A name in brackets stands for a turn that the command line wrote itself, such as a notice of a limit.
  const model = meta.model && !/^<.*>$/.test(meta.model) ? [meta.model] : [];
  return [...model, ...spent].join(" · ") || null;
}

/** The model call that answered last: what the conversation holds now. */
export const contextTokensOf = (turns: readonly { readonly meta?: TurnMeta | null }[]): number | null => {
  for (let i = turns.length - 1; i >= 0; i--) {
    const tokens = turns[i]?.meta?.usage?.contextTokens;
    if (tokens) return tokens;
  }
  return null;
};

export function taskLine({ agent, model, durationMs, turns, toolCalls, tokens }: TaskResult, worked: (ms: number) => string): string {
  const say = strings.chat.task;
  return [
    agent, model,
    durationMs ? worked(durationMs) : null,
    turns ? say.turns(turns) : null,
    toolCalls ? say.calls(toolCalls) : null,
    tokens ? say.tokens(compact(tokens)) : null,
  ].filter(Boolean).join(" · ");
}
