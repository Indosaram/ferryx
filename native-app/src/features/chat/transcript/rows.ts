// What the transcript draws, one row after the other. A long turn is many rows, so that the list only
// holds the part of it that can be seen.
import type { Preferences } from "../../../../modules/ferryx-migration";
import { answerOf, type Entry, textOf } from "./entries";
import { splitMarkdown } from "./markdown/split";
import { AGENT_FAILURE_SOURCE, type AbandonedBranch, formatWorkedDuration, type ImageRef, parseTimestamp, type Part, planPartMarkdown, referenceSplitStagedFiles, referenceTurnIsOpen, type SkillActivity } from "./shared";
import { type Step, skillsOf, stepsOf, toolStatus, usageLine } from "./work";

export type Row = { readonly key: string; readonly entry: string } & (
  | { readonly kind: "unread" }
  | { readonly kind: "user"; readonly text: string; readonly files: readonly string[]; readonly images: readonly ImageRef[]; readonly at: number | null; readonly pending: boolean; readonly read: boolean }
  /** The agent's own runtime wrote this in the person's place. */
  | { readonly kind: "runtime"; readonly text: string; readonly at: number | null }
  | { readonly kind: "system"; readonly text: string }
  | { readonly kind: "other"; readonly name: string; readonly text: string }
  | { readonly kind: "prose"; readonly text: string; /** More of it may come. */ readonly live: boolean }
  | { readonly kind: "thinking"; readonly text: string; readonly live: boolean }
  | { readonly kind: "plan"; readonly text: string }
  | { readonly kind: "skills"; readonly skills: readonly SkillActivity[] }
  | { readonly kind: "compact"; readonly text: string; readonly at: number | null }
  | { readonly kind: "notice"; readonly text: string; readonly failure: boolean; readonly attempts: number; readonly at: number | null }
  | { readonly kind: "abandoned"; readonly branch: AbandonedBranch }
  | { readonly kind: "work"; readonly steps: readonly Step[]; readonly since: number | null }
  | { readonly kind: "images"; readonly images: readonly ImageRef[] }
  | { readonly kind: "worked"; readonly label: string; readonly open: boolean }
  | { readonly kind: "end"; readonly text: string; readonly usage: string | null; readonly at: number | null }
  | { readonly kind: "activity"; readonly state: Activity; readonly since: number | null }
);
export type RowOf<Kind extends Row["kind"]> = Extract<Row, { kind: Kind }>;
export type Activity = "thinking" | "tool" | "writing" | "waiting";

export type ToolCallVisibility = Preferences["toolCallVisibility"];
export type RowOptions = {
  readonly visibility: ToolCallVisibility;
  /** Turns whose work was unfolded. */
  readonly unfolded: ReadonlySet<string>;
  /** Everything that holds text is there while the person searches it. */
  readonly finding: boolean;
  /** The agent works, or waits for an answer. */
  readonly running: boolean;
  readonly waiting: boolean;
  /** The first message that came while the person was away. */
  readonly unread: string | null;
};

const failed = (part: Part): boolean =>
  part.kind === "tool" ? toolStatus(part) === "failed" : part.kind === "taskResult" ? part.tasks.some(({ status }) => status === "failed") : part.kind === "notice" && part.source === AGENT_FAILURE_SOURCE;
const runs = (part: Part): boolean => (part.kind === "tool" ? part.status === "running" : part.kind === "taskResult" && part.tasks.some(({ status }) => status === "running"));

/** Errors and plans are shown in every mode. `zen` leaves of an answer that is not the last of its turn only those. */
function kept(part: Part, mode: ToolCallVisibility, between: boolean): boolean {
  if (mode === "all" || failed(part) || planOf(part) !== null) return true;
  if (mode === "zen" && (between || part.kind === "thinking")) return false;
  if (part.kind !== "tool" && part.kind !== "taskResult") return true;
  return mode === "hide-successful" && runs(part);
}

/** A plan that the agent proposes, whether its computer sends it as one or as the call that shows it. */
function planOf(part: Part): string | null {
  if (part.kind === "plan") return planPartMarkdown(part);
  if (part.kind !== "tool" || part.name !== "ExitPlanMode") return null;
  try {
    const { plan } = JSON.parse(part.input) as { plan?: unknown };
    return typeof plan === "string" && plan.trim() ? plan : null;
  } catch {
    return null;
  }
}

const KNOWN = new Set<string>(["text", "thinking", "skill", "tool", "image", "compact", "notice", "taskResult", "plan"]);

function userRows(entry: Entry, read: boolean): Row[] {
  const at = parseTimestamp(entry.startedAt);
  const base = { entry: entry.id };
  const words = textOf(entry.parts);
  const rows: Row[] = [];
  if (entry.source === "runtime") rows.push({ ...base, key: `${entry.id}/runtime`, kind: "runtime", text: words, at });
  else {
    const { text, files } = referenceSplitStagedFiles(words);
    const images = entry.parts.flatMap((part) => (part.kind === "image" ? [part] : []));
    if (text || files.length > 0 || images.length > 0) rows.push({ ...base, key: `${entry.id}/user`, kind: "user", text, files: files.map(({ name }) => name), images, at, pending: entry.pending === true, read: read && !entry.pending });
  }
  entry.parts.forEach((part, index) => {
    const key = `${entry.id}/${part.id || index}`;
    if (part.kind === "compact") rows.push({ ...base, key, kind: "compact", text: part.text, at });
    else if (part.kind === "notice") rows.push({ ...base, key, kind: "notice", text: part.text, failure: false, attempts: 1, at });
  });
  const skills = skillsOf(entry.parts);
  if (skills.length > 0) rows.push({ ...base, key: `${entry.id}/skills`, kind: "skills", skills });
  return rows;
}

function agentRows(entry: Entry, options: RowOptions, newest: boolean, last: boolean): Row[] {
  const { visibility, unfolded, finding } = options;
  const live = newest && options.running;
  const from = parseTimestamp(entry.startedAt);
  const at = parseTimestamp(entry.endedAt) ?? from;
  const base = { entry: entry.id };
  const rows: Row[] = [];
  const mode = finding ? "all" : visibility;
  const parts = entry.parts.map((part) => (kept(part, mode, !last) ? part : null));
  const steps = stepsOf(entry.parts);
  const worked = live ? null : (entry.worked ?? (from !== null && at !== null && at > from ? formatWorkedDuration(at - from) : null));
  const folds = worked !== null && parts.some((part) => part && (part.kind === "thinking" || part.kind === "tool" || part.kind === "taskResult") && planOf(part) === null);
  const folded = folds && !finding && !unfolded.has(entry.id);
  if (entry.abandoned) rows.push({ ...base, key: `${entry.id}/abandoned`, kind: "abandoned", branch: entry.abandoned });
  const skills = mode === "all" || last ? skillsOf(entry.parts) : [];
  if (skills.length > 0) rows.push({ ...base, key: `${entry.id}/skills`, kind: "skills", skills });
  if (folds) rows.push({ ...base, key: `${entry.id}/worked`, kind: "worked", label: worked, open: !folded });

  let group: { key: string; steps: Step[]; images: ImageRef[] } | null = null;
  const endGroup = () => {
    if (!group) return;
    if (!folded && group.steps.length > 0) rows.push({ ...base, key: `${group.key}/work`, kind: "work", steps: group.steps, since: live ? from : null });
    // Pictures are results: folding the work leaves them.
    if (group.images.length > 0) rows.push({ ...base, key: `${group.key}/images`, kind: "images", images: group.images });
    group = null;
  };
  const lastIndex = parts.length - 1;
  parts.forEach((part, index) => {
    if (!part) return;
    const key = `${entry.id}/${part.id || index}`;
    const plan = planOf(part);
    if (plan === null && (part.kind === "tool" || part.kind === "taskResult")) {
      group ??= { key, steps: [], images: [] };
      group.steps.push(...(steps.get(index) ?? []));
      if (part.kind === "tool" && part.images) group.images.push(...part.images);
      return;
    }
    endGroup();
    const writing = live && index === lastIndex;
    if (plan !== null) rows.push({ ...base, key, kind: "plan", text: plan });
    else if (part.kind === "text") {
      const pieces = splitMarkdown(part.text);
      pieces.forEach((text, piece) => text.trim() && rows.push({ ...base, key: piece === 0 ? key : `${key}+${piece}`, kind: "prose", text, live: writing && piece === pieces.length - 1 }));
    } else if (part.kind === "thinking") {
      if (!folded && part.text.trim()) rows.push({ ...base, key, kind: "thinking", text: part.text, live: writing });
    } else if (part.kind === "image") rows.push({ ...base, key, kind: "images", images: [part] });
    else if (part.kind === "compact") rows.push({ ...base, key, kind: "compact", text: part.text, at });
    else if (part.kind === "notice") rows.push({ ...base, key, kind: "notice", text: part.text, failure: part.source === AGENT_FAILURE_SOURCE, attempts: part.attempts ?? 1, at });
    else if (!KNOWN.has(part.kind)) {
      const { kind, text } = part as { kind: string; text?: unknown };
      rows.push({ ...base, key, kind: "other", name: kind, text: typeof text === "string" ? text : JSON.stringify(part, null, 2) });
    }
  });
  endGroup();
  const text = answerOf(entry);
  const usage = usageLine(entry.meta);
  if (!live && (text || usage) && (mode !== "zen" || last)) rows.push({ ...base, key: `${entry.id}/end`, kind: "end", text, usage, at });
  return rows;
}

export function activityOf(entry: Entry | undefined, waiting: boolean): Activity {
  if (waiting) return "waiting";
  const part = entry?.role === "assistant" ? entry.parts.at(-1) : undefined;
  if (part && runs(part)) return "tool";
  return part?.kind === "text" ? "writing" : "thinking";
}

type Cached = { readonly key: string; readonly rows: readonly Row[] };

/** Makes the rows; those of a turn that did not change stay the same objects. */
export function createRowMaker() {
  let cache = new WeakMap<Entry, Cached>();
  return (entries: readonly Entry[], options: RowOptions): readonly Row[] => {
    const rows: Row[] = [];
    const lastUser = entries.findLastIndex(({ role, source }) => role === "user" && source !== "runtime");
    const newest = entries.at(-1);
    const next = new WeakMap<Entry, Cached>();
    entries.forEach((entry, index) => {
      if (entry.id === options.unread) rows.push({ key: "unread", entry: entry.id, kind: "unread" });
      const isNewest = entry === newest;
      const after = entries[index + 1];
      /** The last answer before the person speaks again. */
      const last = !after || after.role === "user";
      const live = isNewest && options.running;
      const key = [options.visibility, options.finding, options.unfolded.has(entry.id), isNewest, last, live, index < lastUser || after !== undefined].join();
      const known = cache.get(entry);
      const made = known?.key === key ? known.rows
        : entry.role === "user" ? userRows(entry, after !== undefined)
        : entry.role === "system" ? [{ key: `${entry.id}/system`, entry: entry.id, kind: "system", text: textOf(entry.parts) } satisfies Row]
        : agentRows(entry, options, isNewest, last);
      next.set(entry, { key, rows: made });
      rows.push(...made);
    });
    cache = next;
    if (options.running) {
      const since = lastUser >= 0 ? parseTimestamp(entries[lastUser]!.startedAt) : null;
      rows.push({ key: "activity", entry: newest?.id ?? "", kind: "activity", state: activityOf(newest, options.waiting), since });
    }
    return rows;
  };
}

/** Whether the agent works: its session says so, or its newest turn holds a call without a result. */
export const isRunning = (entries: readonly Entry[], activityState: string | null | undefined): boolean => {
  if (activityState === "working" || activityState === "waiting") return true;
  const newest = entries.at(-1);
  return newest?.role === "assistant" && activityState !== "done" && newest.parts.some((part) => part.kind === "tool" && part.status === "running" && referenceTurnIsOpen({ ...newest, role: "assistant" }, true));
};

/** The text of a row, for the search in the chat. */
export function wordsOf(row: Row): string {
  switch (row.kind) {
    case "user":
    case "runtime":
    case "system":
    case "other":
    case "prose":
    case "thinking":
    case "plan":
    case "compact":
    case "notice":
      return row.text;
    case "work":
      return row.steps.map((step) => (step.kind === "task" ? `${step.task.title}\n${step.task.result}` : `${step.part.summary}\n${step.part.input}\n${step.part.output}`)).join("\n");
    default:
      return "";
  }
}
