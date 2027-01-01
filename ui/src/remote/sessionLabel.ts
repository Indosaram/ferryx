// One name per session row, shared by the phone home thread rows, the Sessions sheet and the
// terminal tab strip, so a session reads the same wherever it is listed.
import { agentDisplayNameForType, isBareAgentTitle, normalizeTerminalTitle, stripLeadingActivityGlyphs } from "../lib/agentTitle";
import { disambiguateTabTexts } from "../lib/tabTitle";

/** The program a host saw in the pane's foreground (absent from older hosts). */
export type SessionForeground = {
  readonly name: string;
  /** The pane's own shell is at its prompt: the cwd says more than the shell's name. */
  readonly shell: boolean;
};

export type SessionLabelSource = {
  /** The name a person gave the session's tab: it is never replaced by an automatic one. */
  readonly givenName?: string | null;
  /** The automatic name of the session's tab, which every desktop shows while nothing in it has a name of its own. */
  readonly tabLabel?: string | null;
  /** The session's own title: what the agent or shell set (OSC), or a pane's label. */
  readonly title?: string | null;
  /** The agent conversation's first prompt, one line. */
  readonly threadTitle?: string | null;
  readonly foreground?: SessionForeground | null;
  readonly cwd?: string | null;
  readonly agentType?: string | null;
  readonly worktreeLabel?: string | null;
};

/** `user@host:path`, the title most shells set: a local path the phone must not show. */
const SHELL_PROMPT_TITLE = /^[^\s@]+@[^\s:]+:/;
/** A bare path (`~/code/app`, `/srv`, `C:\Users`) names a directory, not what runs there. */
const PATH_TITLE = /^(?:~|\/|[a-zA-Z]:[\\/])/;
/** maho code opens every title with its own name, which the row's icon already says. */
const AGENT_TITLE_PREFIX = /^maho code - (?=\S)/i;
/** A program with nothing but flags (`agy --verbose`) is how it was started, not what it is doing. */
const FLAGS_ONLY_COMMAND = /^[\w./-]+(?:\s+--?[\w-]+(?:=\S+)?)+$/;
/** Ferryx's own wrapper around a command (terminal/shell.rs) is plumbing, not a program. */
const RETURN_SHELL_WRAPPER = /^\S*sh shell="\$1";/;

function basename(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? "";
}

/** The session's own title, or null when it only repeats what the row already shows. */
function explicitTitle(source: SessionLabelSource, contextLabel: string | null | undefined): string | null {
  const raw = normalizeTerminalTitle(source.title ?? "");
  if (!raw || SHELL_PROMPT_TITLE.test(raw) || PATH_TITLE.test(raw) || FLAGS_ONLY_COMMAND.test(raw)) return null;
  const title = stripLeadingActivityGlyphs(raw).replace(AGENT_TITLE_PREFIX, "");
  if (!title || title === "Terminal" || isBareAgentTitle(title)) return null;
  const same = (other: string | null | undefined) => Boolean(other) && title.toLowerCase() === (other ?? "").trim().toLowerCase();
  if (same(source.worktreeLabel) || same(contextLabel) || same(source.agentType)) return null;
  if (same(agentDisplayNameForType(source.agentType ?? undefined)) || same(source.foreground?.name)) return null;
  return title;
}

function foregroundLabel(source: SessionLabelSource, contextLabel: string | null | undefined): string | null {
  const foreground = source.foreground;
  const name = foreground?.name.trim();
  if (!foreground || !name || RETURN_SHELL_WRAPPER.test(name)) return null;
  if (!foreground.shell) return name;
  // A host sends a pane's cwd relative to its worktree (`.` is the worktree itself).
  const cwd = source.cwd?.trim() ?? "";
  const folder = cwd && cwd !== "." ? basename(cwd) : (source.worktreeLabel ?? contextLabel ?? "");
  return folder ? `${name} · ${folder}` : name;
}

/** Whether the session is named by its title or conversation, not by what `sessionLabel` falls back to. */
export function hasOwnName(source: SessionLabelSource, contextLabel?: string | null): boolean {
  return Boolean(source.givenName) || explicitTitle(source, contextLabel) !== null || Boolean(source.threadTitle?.trim());
}

/**
 * A session's name: what a person called its tab, else its own title when it says something, else the agent conversation's first
 * prompt, else the agent's name, else its tab's automatic name, else the program in its foreground
 * (a shell at its prompt by its folder), else "Terminal". `contextLabel` is the worktree the list is shown under.
 */
export function sessionLabel(source: SessionLabelSource, contextLabel?: string | null): string {
  return (
    (source.givenName || null) ??
    explicitTitle(source, contextLabel) ??
    (source.threadTitle?.trim() || null) ??
    // In an agent's pane the foreground is only a program the agent is running.
    agentDisplayNameForType(source.agentType ?? undefined) ??
    (source.tabLabel || null) ??
    foregroundLabel(source, contextLabel) ??
    "Terminal"
  );
}

/** Names for one list: a name that still repeats gets the desktop tab bar's " (2)" ordinal. */
export function sessionLabels(sources: readonly SessionLabelSource[], contextLabel?: string | null): string[] {
  return disambiguateTabTexts(sources.map((source) => sessionLabel(source, contextLabel)));
}
