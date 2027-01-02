// What can be completed at the cursor: files of the worktree, sessions, pull requests and commands.
import type { ComposerCapabilities } from "../transcript/contract";
import { type ChipItem, type ChipTrigger, chipTriggerAt, slashNameMatches, slashTokenAt } from "./shared";

const MOST = 25;

export type Wanted = { readonly kind: "file" | "thread" | "pr" | "command"; readonly start: number; readonly end: number; readonly query: string };
export type Suggestion = { readonly id: string; readonly label: string; readonly detail?: string };

const KINDS: readonly (readonly [ChipTrigger, Wanted["kind"]])[] = [["@", "file"], ["#", "thread"], ["$", "pr"]];

export function wantedAt(text: string, caret: number): Wanted | null {
  const slash = slashTokenAt(text, caret);
  if (slash) return { kind: "command", start: slash.start, end: caret, query: slash.token };
  for (const [trigger, kind] of KINDS) {
    const range = chipTriggerAt(text, caret, trigger);
    if (range) return { kind, start: range.start, end: range.end, query: range.query };
  }
  return null;
}

/** Those with the words of the query, in their own order. */
export function matching(items: readonly ChipItem[], query: string): readonly Suggestion[] {
  const words = query.toLowerCase();
  return items.filter(({ label, detail }) => `${label} ${detail ?? ""}`.toLowerCase().includes(words)).slice(0, MOST);
}

export const filesOf = (answer: Record<string, unknown> | null): readonly Suggestion[] =>
  (Array.isArray(answer?.files) ? answer.files : []).filter((path): path is string => typeof path === "string" && path !== "").slice(0, MOST).map((path) => ({ id: path, label: path }));

export const commandsOf = (composer: ComposerCapabilities | null, token: string): readonly Suggestion[] =>
  (composer?.slashCommands ?? []).filter(({ name }) => slashNameMatches(name, token)).slice(0, MOST).map(({ name, description }) => ({ id: name, label: `/${name.replace(/^\/+/, "")}`, ...(description ? { detail: description } : {}) }));
