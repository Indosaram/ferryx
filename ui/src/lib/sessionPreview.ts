import type { TerminalActivity } from "./activity";
import { normalizeTerminalTitle } from "./agentTitle";

/** The longest preview line, in UTF-16 code units, before it is cut with an ellipsis. */
export const SESSION_PREVIEW_MAX_LENGTH = 140;

/**
 * What a session row can preview. `lastAction` is the daemon's own agent-state report, so it is
 * free and present even when the hub is stopped; `summaryText` comes from the opt-in hub
 * summarizer.
 */
export type SessionPreviewSource = Pick<TerminalActivity, "lastAction" | "summaryText" | "summaryUpdatedAtMs"> & {
  summaryStale?: boolean;
};

export type SessionPreview = {
  text: string;
  source: "lastAction" | "summary";
  summaryUpdatedAtMs?: number;
  summaryStale?: boolean;
};

const ANSI_RE = /\u001b(?:\[[0-?]*[ -/]*[@-~]|\][^\u0007\u001b]*(?:\u0007|\u001b\\)?|[@-_])/g;
const CONTROL_RE = /[\u0000-\u001f\u007f-\u009f\u200b-\u200f\u202a-\u202e\u2066-\u2069\ufeff]/g;
const PATH_START_RE = /^(?:~[/\\]|[/\\]|[a-zA-Z]:[/\\]|file:)/;
const PATH_INSIDE_RE = /(?:^|\s)(?:~[/\\]|[/\\](?:Users|Volumes|home|private|tmp|var|opt|etc)\b|[a-zA-Z]:[/\\])/;

/**
 * One safe display line, or `null`. Escapes and control characters are removed, whitespace is
 * collapsed, and text that names a local path is withheld entirely (the phone list's
 * `safeContextText` rule), so a row never shows raw paths.
 */
export function sessionPreviewText(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const text = value.replace(ANSI_RE, "").replace(CONTROL_RE, " ").replace(/\s+/g, " ").trim();
  if (!text || PATH_START_RE.test(text) || PATH_INSIDE_RE.test(text)) return null;
  return text.length > SESSION_PREVIEW_MAX_LENGTH
    ? `${text.slice(0, SESSION_PREVIEW_MAX_LENGTH - 1).trimEnd()}\u2026`
    : text;
}

/** The comparison key that decides whether a preview merely repeats the row title. */
export function sessionPreviewCompareKey(value: string): string {
  return normalizeTerminalTitle(value).replace(/\s+/g, " ").trim().toLowerCase();
}

/**
 * The one-line preview of a session row: the daemon's `lastAction`, else the hub summary when
 * summaries are opted in. A candidate equal to the title (ignoring case and whitespace) is
 * skipped, and `null` means the row shows no preview line.
 */
export function sessionPreview(input: {
  title?: string | null;
  activity?: SessionPreviewSource | null;
  summariesEnabled?: boolean;
}): SessionPreview | null {
  const activity = input.activity;
  if (!activity) return null;
  const title = sessionPreviewCompareKey(input.title ?? "");
  const distinct = (text: string | null) => (text && sessionPreviewCompareKey(text) !== title ? text : null);

  const lastAction = distinct(sessionPreviewText(activity.lastAction));
  if (lastAction) return { text: lastAction, source: "lastAction" };
  if (!input.summariesEnabled) return null;
  const summary = distinct(sessionPreviewText(activity.summaryText));
  if (!summary) return null;
  return {
    text: summary,
    source: "summary",
    ...(activity.summaryUpdatedAtMs !== undefined ? { summaryUpdatedAtMs: activity.summaryUpdatedAtMs } : {}),
    ...(activity.summaryStale ? { summaryStale: true } : {}),
  };
}
