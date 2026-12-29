import React, { useEffect, useId, useRef, useState } from "react";
import { ChevronRight } from "lucide-react";
import { cn } from "../../lib/cn";
import { chatDensityClasses, useChatDensity } from "./ChatDensityContext";
import type { ReferencePart, ReferencePayloadRef, ReferenceTaskResult, ReferenceTurnMeta } from "./referenceTypes";

import { tr } from "../../mail/app/i18n/language";
export interface ReferenceWorkMember {
  readonly part: ReferencePart;
  readonly index: number;
}

export type ReferenceWorkSegment =
  | { readonly kind: "part"; readonly part: ReferencePart; readonly index: number }
  | { readonly kind: "group"; readonly key: string; readonly members: readonly ReferenceWorkMember[] };

export interface ReferenceWorkNesting {
  readonly tasksByCallId: ReadonlyMap<string, readonly ReferenceTaskResult[]>;
  readonly localTasks: ReadonlyMap<number, readonly ReferenceTaskResult[]>;
}

/** Loader for an opaque payload ref. This module does not fetch. */
export interface ReferencePayloadLoadContext {
  onLoadPayload?: (payload: ReferencePayloadRef) => void;
  loadingPayloadRef?: string | null;
}

export function referencePartId(part: { readonly id?: string | null }): string | null {
  const id = part.id;
  if (typeof id !== "string") return null;
  const trimmed = id.trim();
  return trimmed.length > 0 ? trimmed : null;
}

/**
 * Part key. A recorded id wins so an append, a replacement, or a window slide
 * that only changes the index does not remount the part. Index is the fallback
 * when the part has no id (a rev2 part).
 */
export function referencePartKey(part: ReferencePart, index: number): string {
  const id = referencePartId(part);
  return id ? `part:${id}` : `index:${index}`;
}

/**
 * Group key is the first member's part id, prefixed so it cannot collide with a
 * sibling part key. Appends do not change it. Without an id, the key is the
 * first member's index and will move if that index moves.
 */
export function referenceWorkGroupKey(members: readonly ReferenceWorkMember[]): string {
  const first = members[0];
  if (!first) return "group-index:0";
  const id = referencePartId(first.part);
  return id ? `group:${id}` : `group-index:${first.index}`;
}

export function isReferenceWorkPart(part: ReferencePart): boolean {
  return part.kind === "tool" || part.kind === "taskResult";
}

/** Consecutive tool and task parts. Anything else splits the group. */
export function groupReferenceWorkParts(parts: readonly ReferencePart[]): ReferenceWorkSegment[] {
  const segments: ReferenceWorkSegment[] = [];
  let members: ReferenceWorkMember[] = [];
  const flush = () => {
    if (members.length === 0) return;
    segments.push({ kind: "group", key: referenceWorkGroupKey(members), members });
    members = [];
  };
  parts.forEach((part, index) => {
    if (isReferenceWorkPart(part)) {
      members.push({ part, index });
      return;
    }
    flush();
    segments.push({ kind: "part", part, index });
  });
  flush();
  return segments;
}

/**
 * Nest a task under the tool whose callId equals parentCallId. An unknown parent
 * stays in the task part. Tasks are never paired by text or by position.
 */
export function planReferenceWorkNesting(parts: readonly ReferencePart[]): ReferenceWorkNesting {
  const toolIndexByCallId = new Map<string, number>();
  parts.forEach((part, index) => {
    if (part.kind !== "tool") return;
    const callId = part.callId;
    if (typeof callId !== "string" || callId.length === 0) return;
    if (!toolIndexByCallId.has(callId)) toolIndexByCallId.set(callId, index);
  });
  const tasksByCallId = new Map<string, ReferenceTaskResult[]>();
  const localTasks = new Map<number, readonly ReferenceTaskResult[]>();
  parts.forEach((part, index) => {
    if (part.kind !== "taskResult") return;
    const local: ReferenceTaskResult[] = [];
    for (const task of part.tasks) {
      const parent = task.parentCallId;
      if (typeof parent === "string" && parent.length > 0 && toolIndexByCallId.has(parent)) {
        const held = tasksByCallId.get(parent);
        if (held) held.push(task);
        else tasksByCallId.set(parent, [task]);
      } else {
        local.push(task);
      }
    }
    localTasks.set(index, local);
  });
  return { tasksByCallId, localTasks };
}

export function nestedTasksForTool(
  part: Extract<ReferencePart, { kind: "tool" }>,
  nesting: ReferenceWorkNesting,
): readonly ReferenceTaskResult[] {
  const callId = part.callId;
  if (typeof callId !== "string" || callId.length === 0) return [];
  return nesting.tasksByCallId.get(callId) ?? [];
}

export function referenceWorkGroupRunning(members: readonly ReferenceWorkMember[]): boolean {
  for (const { part } of members) {
    if (part.kind === "tool" && part.status === "running") return true;
    if (part.kind === "taskResult" && part.tasks.some((task) => task.status === "running")) return true;
  }
  return false;
}

/** Completed only when every tool and task recorded a completed status. Absent is not completed. */
export function referenceWorkGroupCompleted(members: readonly ReferenceWorkMember[]): boolean {
  if (referenceWorkGroupRunning(members)) return false;
  let saw = false;
  for (const { part } of members) {
    if (part.kind === "tool") {
      if (part.status !== "completed") return false;
      saw = true;
    } else if (part.kind === "taskResult") {
      if (part.tasks.length === 0) return false;
      for (const task of part.tasks) {
        if (task.status !== "completed") return false;
        saw = true;
      }
    }
  }
  return saw;
}

/**
 * Chrome (the collapse control) is for rev3 evidence: ids, lifecycle, payload
 * refs, or a parent call id. A rev2 run of tools has none of these and
 * keeps today's rows.
 */
export function referenceWorkGroupNeedsChrome(members: readonly ReferenceWorkMember[]): boolean {
  for (const { part } of members) {
    if (referencePartId(part) !== null) return true;
    if (part.kind === "tool") {
      if (part.status != null) return true;
      if (part.outputPayload != null) return true;
      if (typeof part.callId === "string" && part.callId.length > 0) return true;
    }
    if (part.kind === "taskResult") {
      for (const task of part.tasks) {
        if (typeof task.parentCallId === "string" && task.parentCallId.length > 0) return true;
        if (task.status === "running" || task.status === "unverifiable") return true;
      }
    }
  }
  return false;
}

export function referenceWorkGroupSharedStatus(members: readonly ReferenceWorkMember[]): string | null {
  const statuses: string[] = [];
  for (const { part } of members) {
    if (part.kind === "tool") {
      if (part.status == null) return null;
      statuses.push(part.status);
    } else if (part.kind === "taskResult") {
      for (const task of part.tasks) statuses.push(task.status);
    }
  }
  if (statuses.length === 0) return null;
  const first = statuses[0];
  return statuses.every((status) => status === first) ? first : null;
}

/**
 * The activity summary the reference's timeline shows (docs/user/activity-log.md):
 * up to two specific action categories and a count of the remaining actions, with
 * commands, file changes, and orchestration changes taking priority over reads and
 * status checks. Null when the members hold nothing countable.
 */
export type ReferenceActionCategory = "commands" | "fileChanges" | "orchestration" | "reads" | "other";

const COMMAND_TOOLS = new Set(["bash", "cmd", "command", "exec", "shell", "eval", "run"]);
const FILE_CHANGE_TOOLS = new Set(["edit", "write", "apply_patch", "applypatch", "patch", "multiedit", "notebookedit", "str_replace"]);
const ORCHESTRATION_TOOLS = new Set(["task", "agent", "agents", "workpool", "subagent", "spawn", "delegate"]);
const READ_TOOLS = new Set(["read", "view", "cat", "look_at", "grep", "glob", "search", "find", "list"]);

export function referenceActionCategoryOfTool(name: string): ReferenceActionCategory {
  const lower = (name || "").toLowerCase();
  if (COMMAND_TOOLS.has(lower) || lower.startsWith("lsp_")) {
    return lower.startsWith("lsp_") ? "reads" : "commands";
  }
  if (FILE_CHANGE_TOOLS.has(lower)) return "fileChanges";
  if (ORCHESTRATION_TOOLS.has(lower)) return "orchestration";
  if (READ_TOOLS.has(lower)) return "reads";
  return "other";
}

const CATEGORY_PHRASES: Record<ReferenceActionCategory, { verb: string; noun: string; ko: string }> = {
  commands: { verb: "Ran", noun: "command", ko: "명령 {n}개 실행" },
  fileChanges: { verb: "Edited", noun: "file", ko: "파일 {n}개 편집" },
  orchestration: { verb: "Ran", noun: "task", ko: "작업 {n}개 실행" },
  reads: { verb: "Read", noun: "file", ko: "파일 {n}개 읽음" },
  other: { verb: "Used", noun: "tool", ko: "도구 {n}개 사용" },
};

function categoryPhrase(category: ReferenceActionCategory, count: number): string {
  const { verb, noun, ko } = CATEGORY_PHRASES[category];
  return tr(`${verb} ${count} ${noun}${count === 1 ? "" : "s"}`, ko.replace("{n}", String(count)));
}

export function referenceWorkActivitySummary(
  members: readonly ReferenceWorkMember[],
  nesting: ReferenceWorkNesting,
): string | null {
  const counts = new Map<ReferenceActionCategory, number>();
  const bump = (category: ReferenceActionCategory, count: number) => {
    if (count <= 0) return;
    counts.set(category, (counts.get(category) ?? 0) + count);
  };
  for (const { part, index } of members) {
    if (part.kind === "tool") {
      bump(referenceActionCategoryOfTool(part.name), 1);
    } else if (part.kind === "taskResult") {
      bump("orchestration", (nesting.localTasks.get(index) ?? part.tasks).length);
    }
  }
  if (counts.size === 0) return null;
  const priority: ReferenceActionCategory[] = ["commands", "fileChanges", "orchestration", "reads", "other"];
  const named = priority.filter((category) => counts.has(category));
  const shown = named.slice(0, 2);
  const remaining = named.slice(2).reduce((sum, category) => sum + counts.get(category)!, 0);
  const phrases = shown.map((category, position) => {
    const phrase = categoryPhrase(category, counts.get(category)!);
    // Sentence case on the first phrase, lowercase after "and", like the reference copy.
    return position === 0 ? phrase : phrase.charAt(0).toLowerCase() + phrase.slice(1);
  });
  if (remaining > 0) phrases.push(`${remaining} more action${remaining === 1 ? "" : "s"}`);
  return phrases.join(" and ");
}

export function referenceWorkGroupLabel(
  members: readonly ReferenceWorkMember[],
  nesting: ReferenceWorkNesting,
): string {
  let tools = 0;
  let tasks = 0;
  for (const { part, index } of members) {
    if (part.kind === "tool") tools += 1;
    else if (part.kind === "taskResult") tasks += (nesting.localTasks.get(index) ?? part.tasks).length;
  }
  const bits = ["Work"];
  if (tools > 0) bits.push(`${tools} ${tools === 1 ? "tool" : "tools"}`);
  if (tasks > 0) bits.push(`${tasks} ${tasks === 1 ? "task" : "tasks"}`);
  return bits.join(" · ");
}

export function referenceTurnUsageText(meta: ReferenceTurnMeta | null | undefined): string | null {
  if (meta == null) return null;
  const bits: string[] = [];
  // A bracketed model (Claude Code's `<synthetic>`) names a turn the CLI wrote itself, such as a
  // rate-limit notice: it is not a model the reader chose, so it is not shown.
  if (typeof meta.model === "string" && meta.model.length > 0 && !/^<.*>$/.test(meta.model)) {
    bits.push(meta.model);
  }
  const usage = meta.usage;
  if (usage != null) {
    // A zero count says nothing was spent on that side; only counts that were spent are shown.
    const push = (value: number | null | undefined, label: string) => {
      if (typeof value === "number" && value > 0) bits.push(`${value} ${label}`);
    };
    push(usage.inputTokens, "in");
    push(usage.outputTokens, "out");
    push(usage.cacheReadTokens, "cache read");
    push(usage.cacheWriteTokens, "cache write");
  }
  return bits.length === 0 ? null : bits.join(" · ");
}

export interface ReferenceTokenSummary {
  readonly totalTokens: number;
  readonly compactLabel: string;
  readonly detailLabel: string;
}

function formatCompactTokens(tokens: number): string {
  if (tokens >= 1_000_000) return `${(tokens / 1_000_000).toFixed(1).replace(/\.0$/, "")}M tok`;
  if (tokens >= 1_000) return `${(tokens / 1_000).toFixed(1).replace(/\.0$/, "")}k tok`;
  return `${tokens} tok`;
}

/**
 * Latest recorded token usage from transcript metadata (`ReferenceTurnMeta.usage`).
 * Returns null when no turn recorded positive token counts; never guesses a context window.
 */
export function latestReferenceTokenUsage(
  turns: readonly { readonly referenceMeta?: ReferenceTurnMeta | null }[],
): ReferenceTokenSummary | null {
  for (let index = turns.length - 1; index >= 0; index -= 1) {
    const meta = turns[index]?.referenceMeta;
    const usage = meta?.usage;
    if (!meta || !usage) continue;
    const input = typeof usage.inputTokens === "number" && usage.inputTokens > 0 ? usage.inputTokens : 0;
    const output = typeof usage.outputTokens === "number" && usage.outputTokens > 0 ? usage.outputTokens : 0;
    const cacheRead =
      typeof usage.cacheReadTokens === "number" && usage.cacheReadTokens > 0 ? usage.cacheReadTokens : 0;
    const cacheWrite =
      typeof usage.cacheWriteTokens === "number" && usage.cacheWriteTokens > 0 ? usage.cacheWriteTokens : 0;
    // Codex counts cached input inside its input tokens; the other providers report it apart.
    const totalTokens = input + output + cacheWrite + (meta.provider === "codex" ? 0 : cacheRead);
    if (totalTokens <= 0) continue;
    const detailLabel = referenceTurnUsageText(meta) ?? `${totalTokens} tokens`;
    return {
      totalTokens,
      compactLabel: formatCompactTokens(totalTokens),
      detailLabel,
    };
  }
  return null;
}

export function ReferenceStatusBadge({ status }: { status: string }) {
  return (
    <span
      data-testid="reference-status-badge"
      data-status={status}
      className={cn(
        "shrink-0 text-xs",
        status === "failed"
          ? "text-chat-danger"
          : status === "completed"
            ? "text-status-success"
            : "text-chat-foreground-secondary",
      )}
    >
      {status}
    </span>
  );
}

export function ReferenceTurnUsage({ meta }: { meta?: ReferenceTurnMeta | null }) {
  const text = referenceTurnUsageText(meta);
  if (text === null) return null;
  return (
    // Model and token counts are bookkeeping, not conversation: a reader never sees them as a
    // line in the transcript, and a screen reader still hears them with the turn.
    <p data-testid="reference-turn-usage" className="sr-only">
      {text}
    </p>
  );
}

export function ReferenceWorkGroup({
  groupKey,
  label,
  summary,
  running,
  completed,
  status,
  children,
}: {
  groupKey: string;
  label: string;
  /** The activity-log summary, e.g. "Ran 2 commands and edited 3 files"; label stays as the fallback. */
  summary?: string | null;
  running: boolean;
  completed: boolean;
  status?: string | null;
  children: React.ReactNode;
}) {
  const dc = chatDensityClasses(useChatDensity());
  const [expanded, setExpanded] = useState(() => running || !completed);
  const wasRunning = useRef(running);
  const bodyId = `${useId()}-work-group`;
  useEffect(() => {
    if (running && !wasRunning.current) setExpanded(true);
    wasRunning.current = running;
  }, [running]);
  return (
    <div
      role="group"
      aria-label={label}
      data-testid="reference-work-group"
      data-group-key={groupKey}
      className="w-full"
    >
      <button
        type="button"
        data-testid="reference-work-group-toggle"
        aria-expanded={expanded}
        aria-controls={bodyId}
        onClick={() => setExpanded((prev) => !prev)}
        className={cn(
          "flex w-full items-center gap-2 px-0 text-left text-chat-foreground-secondary transition-colors hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          dc.workGroupToggle,
        )}
      >
        <ChevronRight
          aria-hidden="true"
          className={cn(
            "size-3.5 shrink-0 transition-transform duration-200 ease-out motion-reduce:transition-none",
            expanded && "rotate-90",
          )}
        />
        {running && (
          <>
            <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-working" />
            <span aria-hidden="true" className="work-shimmer-text shrink-0 font-medium !text-status-working">
              {tr("Working…", "작업 중…")}
            </span>
          </>
        )}
        <span className="min-w-0 flex-1 truncate">
          {summary ? (
            <>
              <span data-testid="reference-work-group-summary">{summary}</span>
              <span className="ml-2 text-chat-foreground-tertiary">· {label}</span>
            </>
          ) : (
            <span className={cn(running && "text-chat-foreground-tertiary")}>{running ? `· ${label}` : label}</span>
          )}
        </span>
        {running && <span className="sr-only">{tr("Running", "실행 중")}</span>}
        {status ? <ReferenceStatusBadge status={status} /> : null}
      </button>
      <div
        id={bodyId}
        hidden={!expanded}
        data-testid="reference-work-group-body"
        className={cn("flex flex-col", dc.workGroupBody)}
      >
        {children}
      </div>
    </div>
  );
}
