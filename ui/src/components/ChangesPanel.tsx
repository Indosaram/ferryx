import { invoke } from "@tauri-apps/api/core";
import {
  Bot,
  Columns2,
  GitCommitHorizontal,
  GitMerge,
  GitPullRequest,
  MessageSquare,
  Pencil,
  PlaneLanding,
  Plus,
  RefreshCw,
  Rows2,
  Trash2,
  Upload,
} from "lucide-react";
import { Fragment, memo, useCallback, useEffect, useMemo, useRef, useState } from "react";

import { cn } from "../lib/cn";
import { agentDisplayNameForType, normalizeTerminalTitle } from "../lib/agentTitle";
import {
  addNote,
  clearNotes,
  deleteNote,
  formatDiffNotes,
  MAX_NOTE_EXCERPT_LINES,
  updateNoteBody,
  useDiffNotes,
  type DiffNote,
  type DiffNoteDraft,
} from "../lib/diffNotes";
import { highlightLines } from "../lib/previewHighlight";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "../lib/remoteProject";
import { isStandbyBackendSessionId } from "../lib/sessionLifecycle";
import { HAND_OFF_AGENT } from "../lib/supervisorPanel/prLane";
import { staticTabLabel } from "../lib/tabTitle";
import {
  deliverToAgent,
  getWorktreeDiff,
  getChangesStatus,
  getWorktreeTurnSources,
  spawnAgent,
  stageWorktreePaths,
  toIpcError,
  unstageWorktreePaths,
  type ChangesTarget,
  type GitDiffScope,
} from "../lib/tauri";
import { isTerminalTab, type DirtyFile, type StructuredIpcError, type WorktreeIdentity } from "../lib/types";
import { listWorkspaceSnapshots } from "../state/workspaceSnapshotCache";
import { AgentHistoryDialog, type AgentHistoryDialogProps } from "./AgentHistoryDialog";
import { GIT_ACTION_LABEL, GitLandingConfirmModal, shortSha, type GitLandingAction, type GitWriteOutcome } from "./GitLandingConfirmModal";
import { normalizeWorktreePath } from "./sidebar/sidebarSupervisor";
import { SegmentedControl } from "./ui/SegmentedControl";

/** Wire reason of a session that reported no turn boundaries (`turn_snapshots.rs`). */
export const NO_TURN_BOUNDARY_SIGNAL = "NO_TURN_BOUNDARY_SIGNAL";

/** Mirrors `TurnSnapshot` in `src-tauri/src/worktree/turn_snapshots.rs`. */
export type TurnSnapshot = {
  turnId: string;
  beforeTreeOid: string;
  afterTreeOid?: string | null;
  capturedAtMs: number;
};

/** Mirrors `TurnDiffAvailability` (`tag = "state"`): never an empty list. */
export type TurnDiffAvailability =
  | { state: "available"; turns: TurnSnapshot[] }
  | { state: "unavailable"; reason: string };

/** One session's turn snapshots: the structured chat's, or a terminal (PTY) agent's. */
export type TurnDiffSource = { label: string; availability: TurnDiffAvailability };

export type ChangesPanelProps = {
  workspaceId: string;
  /** `null` for the main checkout or an unmanaged worktree, addressed by `worktreePath`. */
  worktree: WorktreeIdentity | null;
  worktreePath: string;
  /** The tab is on screen; becoming visible refreshes the file list. */
  active?: boolean;
  /** The branch Branch scope, pull requests and Land compare against. */
  baseBranch?: string;
  /** Turn snapshots of the sessions in this worktree; none reads as no turn boundary signal. */
  turnSources?: readonly TurnDiffSource[];
  /** The open pull request of this branch, prefilled into Squash merge. */
  pullRequestNumber?: number | null;
  /** Focuses a live session's pane; without it a commit's session opens in history. */
  onOpenSession?: (backendSessionId: string) => void;
  onResumeHistory?: AgentHistoryDialogProps["onResume"];
};

type ChangeGroup = "workingTree" | "staged";

export type ChangeEntry = {
  path: string;
  /** One-letter Git status for this side (M, A, D, R, ?, U...). */
  status: string;
};

type Selection = { group: ChangeGroup; path: string };

/** What the Changes panel compares. Uncommitted holds staged and unstaged edits alike. */
export type ReviewScope = "uncommitted" | "staged" | "branch" | "turn" | "commit";

const SCOPE_LABEL: Record<ReviewScope, string> = {
  uncommitted: "Uncommitted",
  staged: "Staged",
  branch: "Branch (vs base)",
  turn: "Turn",
  commit: "Commit",
};

/** Every `GitDiffScope` the backend accepts, including branch and turn (tree) diffs. */
type ReviewDiffScope = GitDiffScope | { kind: "branch"; base: string } | { kind: "tree"; from: string; to?: string };

type PatchFile = { path: string; patch: string };

type DiffRowKind = "add" | "del" | "ctx" | "hunk" | "meta";

type DiffRow = {
  kind: DiffRowKind;
  /** Index into the patch lines, for the highlighted HTML. */
  index: number;
  text: string;
  oldLine: number | null;
  newLine: number | null;
};

type DiffViewMode = "unified" | "split";

function isNoteable(row: DiffRow): boolean {
  return row.kind === "add" || row.kind === "del" || row.kind === "ctx";
}

function rowSide(row: DiffRow): DiffNote["side"] {
  return row.kind === "del" ? "old" : "new";
}

function rowLine(row: DiffRow): number | null {
  return rowSide(row) === "old" ? row.oldLine : row.newLine;
}

/** A note draft for the selected rows: old side only when every row is a removal. */
function noteDraftForRows(filePath: string, picked: readonly DiffRow[]): DiffNoteDraft {
  const side: DiffNote["side"] = picked.every((row) => row.kind === "del") ? "old" : "new";
  const lines = picked
    .map((row) => (side === "old" ? row.oldLine : row.newLine))
    .filter((line): line is number => line !== null);
  return {
    filePath,
    side,
    startLine: Math.min(...lines),
    endLine: Math.max(...lines),
    lineText: picked.slice(0, MAX_NOTE_EXCERPT_LINES).map((row) => row.text).join("\n"),
    body: "",
  };
}

const CROSS_FILE_RANGE_MESSAGE = "A note range must stay within one file. Click a row in this file to start a new note.";
const NO_TURN_SIGNAL_TEXT = "Unavailable \u2014 no turn boundary signal for this session";

/** Splits `git status --porcelain` rows into the unstaged and staged sides. */
export function groupChanges(files: readonly DirtyFile[]): Record<ChangeGroup, ChangeEntry[]> {
  const workingTree: ChangeEntry[] = [];
  const staged: ChangeEntry[] = [];
  for (const file of files) {
    const code = file.statusCode.padEnd(2, " ");
    const path = statusPath(file.path);
    if (!path) continue;
    if (code === "??" || code.trim() === "?") {
      workingTree.push({ path, status: "?" });
      continue;
    }
    const index = code[0];
    const tree = code[1];
    if (index !== " " && index !== "?" && index !== "!") staged.push({ path, status: index });
    if (tree !== " " && tree !== "!") workingTree.push({ path, status: tree });
  }
  return { workingTree, staged };
}

/** Porcelain v1 shows renames as `old -> new` and quotes unusual names. */
function statusPath(raw: string): string {
  const arrow = raw.lastIndexOf(" -> ");
  const target = arrow >= 0 ? raw.slice(arrow + 4) : raw;
  if (target.length >= 2 && target.startsWith('"') && target.endsWith('"')) {
    return target.slice(1, -1).replace(/\\(["\\])/g, "$1").replace(/\\t/g, "\t");
  }
  return target;
}

export function parseUnifiedDiff(patch: string): DiffRow[] {
  const rows: DiffRow[] = [];
  const lines = patch.split(/\r\n|\r|\n/);
  if (lines.length > 0 && lines[lines.length - 1] === "") lines.pop();
  let oldLine = 0;
  let newLine = 0;
  let inHunk = false;
  lines.forEach((text, index) => {
    const hunk = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(text);
    if (hunk) {
      oldLine = Number(hunk[1]);
      newLine = Number(hunk[2]);
      inHunk = true;
      rows.push({ kind: "hunk", index, text, oldLine: null, newLine: null });
      return;
    }
    if (!inHunk || text.startsWith("diff --git ")) {
      inHunk = false;
      rows.push({ kind: "meta", index, text, oldLine: null, newLine: null });
      return;
    }
    if (text.startsWith("+")) {
      rows.push({ kind: "add", index, text, oldLine: null, newLine: newLine++ });
    } else if (text.startsWith("-")) {
      rows.push({ kind: "del", index, text, oldLine: oldLine++, newLine: null });
    } else if (text.startsWith("\\")) {
      rows.push({ kind: "meta", index, text, oldLine: null, newLine: null });
    } else {
      rows.push({ kind: "ctx", index, text, oldLine: oldLine++, newLine: newLine++ });
    }
  });
  return rows;
}

/** One multi-file patch as one patch per file, in patch order. */
export function splitPatchByFile(patch: string): PatchFile[] {
  const files: PatchFile[] = [];
  let current: { path: string; lines: string[] } | null = null;
  const flush = () => {
    if (current) files.push({ path: current.path, patch: `${current.lines.join("\n")}\n` });
  };
  for (const line of patch.split(/\r\n|\r|\n/)) {
    const header = /^diff --git a\/.* b\/(.*)$/.exec(line);
    if (header) {
      flush();
      current = { path: header[1], lines: [line] };
      continue;
    }
    if (!current) continue;
    if (line.startsWith("+++ b/")) current.path = line.slice("+++ b/".length);
    current.lines.push(line);
  }
  flush();
  return files;
}

/**
 * The prompt that asks an agent about one hunk: the file (absolute, normalized), its line range
 * and the hunk itself in a fence longer than any backtick run inside it.
 */
export function formatHunkPrompt(worktreePath: string, filePath: string, hunk: readonly DiffRow[]): string {
  const location = normalizeWorktreePath(`${worktreePath}/${filePath}`, false);
  const newLines = hunk.filter((row) => row.kind === "add" || row.kind === "ctx").map((row) => row.newLine as number);
  const oldLines = hunk.filter((row) => row.kind === "del").map((row) => row.oldLine as number);
  const onNewSide = newLines.length > 0;
  const lines = onNewSide ? newLines : oldLines;
  const low = Math.min(...lines);
  const high = Math.max(...lines);
  const prefix = onNewSide ? "" : "old ";
  const range = lines.length === 0 ? "hunk" : low === high ? `${prefix}line ${low}` : `${prefix}lines ${low}-${high}`;
  const body = hunk.map((row) => row.text).join("\n");
  const longestRun = Math.max(0, ...(body.match(/`+/g) ?? []).map((run) => run.length));
  const fence = "`".repeat(Math.max(3, longestRun + 1));
  return `Look at this diff hunk in ${location} (${range}) and explain or fix any problem you see:\n\n${fence}diff\n${body}\n${fence}`;
}

/** The rows of the hunk whose header row sits at `start` in `rows`. */
function hunkRows(rows: readonly DiffRow[], start: number): DiffRow[] {
  const picked = [rows[start]];
  for (let i = start + 1; i < rows.length; i++) {
    const row = rows[i];
    if (row.kind === "hunk" || (row.kind === "meta" && !row.text.startsWith("\\"))) break;
    picked.push(row);
  }
  return picked;
}

type SplitRow = { left: DiffRow | null; right: DiffRow | null; full?: DiffRow };

function splitRows(rows: readonly DiffRow[]): SplitRow[] {
  const result: SplitRow[] = [];
  let dels: DiffRow[] = [];
  let adds: DiffRow[] = [];
  const flush = () => {
    const count = Math.max(dels.length, adds.length);
    for (let i = 0; i < count; i++) result.push({ left: dels[i] ?? null, right: adds[i] ?? null });
    dels = [];
    adds = [];
  };
  for (const row of rows) {
    if (row.kind === "del") {
      if (adds.length > 0) flush();
      dels.push(row);
    } else if (row.kind === "add") {
      adds.push(row);
    } else {
      flush();
      if (row.kind === "ctx") result.push({ left: row, right: row });
      else result.push({ left: null, right: null, full: row });
    }
  }
  flush();
  return result;
}

const ROW_TONE: Record<DiffRowKind, string> = {
  add: "bg-emerald-500/15",
  del: "bg-red-500/15",
  ctx: "",
  hunk: "bg-sky-500/10 text-muted-foreground",
  meta: "text-muted-foreground",
};

const GUTTER_TONE: Record<DiffRowKind, string> = {
  add: "border-l-2 border-emerald-500",
  del: "border-l-2 border-red-500",
  ctx: "border-l-2 border-transparent",
  hunk: "border-l-2 border-transparent",
  meta: "border-l-2 border-transparent",
};

/** A whole-patch diff of a non-file scope (branch, turn tree, commit). */
async function loadReviewDiff(target: ChangesTarget, scope: ReviewDiffScope): Promise<string> {
  try {
    return await invoke<string>("cmd_worktree_diff", { request: { ...target, scope, file: null } });
  } catch (error) {
    throw toIpcError(error);
  }
}

type ScopeResult = { files: PatchFile[]; error: StructuredIpcError | null; loaded: boolean };
const EMPTY_SCOPE_RESULT: ScopeResult = { files: [], error: null, loaded: false };

type TurnPick = { source: number; turnId: string };

const NO_TURN_SOURCES: readonly TurnDiffSource[] = [];

/**
 * The turn snapshots of the sessions in `worktreePath`, read again each time the panel becomes
 * active. Outside the desktop shell or on a failed read there are none, which the Turn scope
 * shows as no turn boundary signal.
 */
export function useWorktreeTurnSources(
  worktreePath: string,
  sessionId: string | null,
  active: boolean,
  load: (worktreePath: string, sessionId: string | null) => Promise<readonly TurnDiffSource[]> = getWorktreeTurnSources,
): readonly TurnDiffSource[] {
  const [sources, setSources] = useState<readonly TurnDiffSource[]>(NO_TURN_SOURCES);
  const loadRef = useRef(load);
  loadRef.current = load;
  useEffect(() => {
    if (!active) return;
    let live = true;
    loadRef.current(worktreePath, sessionId).then(
      (next) => {
        if (live) setSources(Array.isArray(next) ? next : NO_TURN_SOURCES);
      },
      () => {
        if (live) setSources(NO_TURN_SOURCES);
      },
    );
    return () => {
      live = false;
    };
  }, [active, sessionId, worktreePath]);
  return sources;
}

/** The picked turn, else the newest turn of the first source that has any. */
function effectiveTurn(sources: readonly TurnDiffSource[], pick: TurnPick | null): { source: number; turn: TurnSnapshot } | null {
  if (pick) {
    const availability = sources[pick.source]?.availability;
    const turn = availability?.state === "available" ? availability.turns.find((candidate) => candidate.turnId === pick.turnId) : undefined;
    if (turn) return { source: pick.source, turn };
  }
  for (let source = 0; source < sources.length; source++) {
    const availability = sources[source].availability;
    if (availability.state === "available" && availability.turns.length > 0) {
      return { source, turn: availability.turns[availability.turns.length - 1] };
    }
  }
  return null;
}

export function ChangesPanel({
  workspaceId,
  worktree,
  worktreePath,
  active = true,
  baseBranch = "main",
  turnSources = [],
  pullRequestNumber = null,
  onOpenSession,
  onResumeHistory,
}: ChangesPanelProps) {
  const [groups, setGroups] = useState<Record<ChangeGroup, ChangeEntry[]>>({ workingTree: [], staged: [] });
  const [loaded, setLoaded] = useState(false);
  const [selection, setSelection] = useState<Selection | null>(null);
  const [patch, setPatch] = useState<string | null>(null);
  const [diffError, setDiffError] = useState<StructuredIpcError | null>(null);
  const [mode, setMode] = useState<DiffViewMode>("unified");
  const [busy, setBusy] = useState(false);
  const [actionError, setActionError] = useState<StructuredIpcError | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [scope, setScope] = useState<ReviewScope>("uncommitted");
  const [branchBase, setBranchBase] = useState(baseBranch);
  const [commitSha, setCommitSha] = useState("");
  const [turnPick, setTurnPick] = useState<TurnPick | null>(null);
  const [scopeResult, setScopeResult] = useState<ScopeResult>(EMPTY_SCOPE_RESULT);
  const [scopePath, setScopePath] = useState<string | null>(null);
  const [write, setWrite] = useState<{ action: GitLandingAction; message: string; candidate: AgentTarget | null } | null>(null);
  const [composerKey, setComposerKey] = useState(0);
  const wsId = worktree?.wsId;
  const slug = worktree?.slug;
  const request = useMemo<ChangesTarget>(
    () => (wsId !== undefined && slug !== undefined ? { workspaceId, worktree: { wsId, slug } } : { workspaceId, worktreePath }),
    [workspaceId, wsId, slug, worktreePath],
  );
  const refreshSeq = useRef(0);
  const diffSeq = useRef(0);
  const scopeSeq = useRef(0);
  // `busy` state lags a render behind; this ref stops a second stage toggle from starting while
  // one is still in flight.
  const inFlight = useRef(false);
  const listScope = scope === "uncommitted" || scope === "staged";

  const refresh = useCallback(async () => {
    const seq = ++refreshSeq.current;
    try {
      const status = await getChangesStatus(request);
      if (seq !== refreshSeq.current) return;
      const next = groupChanges(status.files);
      setGroups(next);
      setLoaded(true);
      setSelection((current) => {
        if (current && next[current.group].some((entry) => entry.path === current.path)) return current;
        const first = next.workingTree[0] ? { group: "workingTree" as const, path: next.workingTree[0].path }
          : next.staged[0] ? { group: "staged" as const, path: next.staged[0].path }
            : null;
        return first;
      });
    } catch (error) {
      if (seq !== refreshSeq.current) return;
      setActionError(toIpcError(error));
      setLoaded(true);
    }
  }, [request]);

  // Staged scope shows only the index side; its selection falls back to the first staged file.
  const listSelection = useMemo<Selection | null>(() => {
    if (scope !== "staged" || selection?.group === "staged") return selection;
    return groups.staged[0] ? { group: "staged", path: groups.staged[0].path } : null;
  }, [groups, scope, selection]);

  const loadDiff = useCallback(async (target: Selection | null) => {
    const seq = ++diffSeq.current;
    if (!target) {
      setPatch(null);
      setDiffError(null);
      return;
    }
    const diffScope: GitDiffScope = { kind: target.group };
    try {
      const text = await getWorktreeDiff({ ...request, scope: diffScope, file: target.path });
      if (seq !== diffSeq.current) return;
      setPatch(text);
      setDiffError(null);
    } catch (error) {
      if (seq !== diffSeq.current) return;
      setPatch(null);
      setDiffError(toIpcError(error));
    }
  }, [request]);

  useEffect(() => {
    if (active) void refresh();
  }, [active, refresh]);

  useEffect(() => {
    if (!active) return;
    // Each refresh costs two git processes. Focus events that arrive while a focus refresh is
    // running collapse into one trailing refresh; explicit refreshes are never deferred.
    let running = false;
    let pending = false;
    let disposed = false;
    const run = () => {
      running = true;
      void refresh().finally(() => {
        running = false;
        if (pending && !disposed) {
          pending = false;
          run();
        }
      });
    };
    const onFocus = () => {
      if (running) {
        pending = true;
        return;
      }
      run();
    };
    window.addEventListener("focus", onFocus);
    return () => {
      disposed = true;
      window.removeEventListener("focus", onFocus);
    };
  }, [active, refresh]);

  // Reload the diff whenever the selection or the file list changes while active.
  useEffect(() => {
    if (!active || !listScope) return;
    void loadDiff(listSelection);
  }, [active, groups, listScope, listSelection, loadDiff]);

  const pickedTurn = useMemo(() => effectiveTurn(turnSources, turnPick), [turnPick, turnSources]);
  const turnFrom = pickedTurn?.turn.beforeTreeOid ?? null;
  const turnTo = pickedTurn?.turn.afterTreeOid ?? null;
  const scopeDiff = useMemo<ReviewDiffScope | null>(() => {
    if (scope === "branch") return branchBase.trim() ? { kind: "branch", base: branchBase.trim() } : null;
    if (scope === "commit") return commitSha ? { kind: "commit", sha: commitSha } : null;
    if (scope === "turn" && turnFrom) return turnTo ? { kind: "tree", from: turnFrom, to: turnTo } : { kind: "tree", from: turnFrom };
    return null;
  }, [branchBase, commitSha, scope, turnFrom, turnTo]);

  useEffect(() => {
    if (!active) return;
    const seq = ++scopeSeq.current;
    if (!scopeDiff) {
      setScopeResult(EMPTY_SCOPE_RESULT);
      return;
    }
    loadReviewDiff(request, scopeDiff).then(
      (text) => {
        if (seq === scopeSeq.current) setScopeResult({ files: splitPatchByFile(text), error: null, loaded: true });
      },
      (error: unknown) => {
        if (seq === scopeSeq.current) setScopeResult({ files: [], error: toIpcError(error), loaded: true });
      },
    );
  }, [active, request, scopeDiff]);

  const toggleStage = async (group: ChangeGroup, path: string) => {
    if (inFlight.current) return;
    inFlight.current = true;
    setBusy(true);
    setActionError(null);
    setNotice(null);
    try {
      if (group === "workingTree") await stageWorktreePaths({ ...request, paths: [path] });
      else await unstageWorktreePaths({ ...request, paths: [path] });
    } catch (error) {
      setActionError(toIpcError(error));
    } finally {
      inFlight.current = false;
      setBusy(false);
      await refresh();
    }
  };

  const requestWrite = useCallback((action: GitLandingAction, message = "") => {
    setActionError(null);
    setNotice(null);
    setWrite({ action, message, candidate: liveAgentTargets(worktreePath)[0] ?? null });
  }, [worktreePath]);

  const writeCompleted = useCallback((outcome: GitWriteOutcome) => {
    if (outcome.kind === "commit") {
      setComposerKey((key) => key + 1);
      setNotice(`Committed ${shortSha(outcome.sha)}`);
    } else if (outcome.kind === "push") {
      setNotice(`Pushed ${outcome.branch} to ${outcome.remote || "its upstream"}`);
    }
    void refresh();
  }, [refresh]);

  const empty = loaded && groups.workingTree.length === 0 && groups.staged.length === 0;
  const selectionUntracked = Boolean(listSelection && listSelection.group === "workingTree" && isUntracked(groups, listSelection.path));
  const scopeFile = scopeResult.files.find((file) => file.path === scopePath) ?? scopeResult.files[0] ?? null;
  const viewPath = listScope ? listSelection?.path ?? null : scopeFile?.path ?? null;
  const viewLabel = listScope ? (listSelection?.group === "staged" ? "Staged" : "Working tree") : SCOPE_LABEL[scope];
  const file = useMemo(() => (viewPath === null ? null : { path: viewPath, label: viewLabel }), [viewLabel, viewPath]);
  const turnUnavailableReason = scope === "turn" && !pickedTurn ? turnUnavailableReasonOf(turnSources) : null;
  const visibleGroups: readonly ChangeGroup[] = scope === "staged" ? ["staged"] : ["staged", "workingTree"];

  return (
    <div data-testid="changes-panel" data-worktree-path={worktreePath} className="flex h-full min-h-0 w-full flex-col bg-background text-foreground">
      <div className="flex min-h-0 flex-1">
        <div className="flex w-64 shrink-0 flex-col border-r border-border">
          <div className="flex h-8 items-center justify-between border-b border-border px-2">
            <span className="text-[11px] font-semibold uppercase tracking-wider text-muted-foreground">Changes</span>
            <button
              type="button"
              aria-label="Refresh changes"
              onClick={() => void refresh()}
              className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              <RefreshCw className="size-3" />
            </button>
          </div>
          <ScopeSelect value={scope} onChange={setScope} />
          <div className="min-h-0 flex-1 overflow-y-auto py-1 scrollbar-sleek">
            {listScope ? (
              <>
                {empty ? (
                  <div role="status" className="px-3 py-4 text-xs text-muted-foreground">No changes in this worktree.</div>
                ) : scope === "staged" && loaded && groups.staged.length === 0 ? (
                  <div role="status" className="px-3 py-4 text-xs text-muted-foreground">Nothing is staged.</div>
                ) : null}
                {visibleGroups.map((group) =>
                  groups[group].length > 0 ? (
                    <section key={group} aria-label={group === "staged" ? "Staged" : "Working tree"} className="mb-1">
                      <h3 className="flex items-center justify-between px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                        <span>{group === "staged" ? "Staged" : "Working tree"}</span>
                        <span className="tabular-nums">{groups[group].length}</span>
                      </h3>
                      <ul className="m-0 list-none p-0">
                        {groups[group].map((entry) => {
                          const selected = listSelection?.group === group && listSelection.path === entry.path;
                          return (
                            <li
                              key={`${group}:${entry.path}`}
                              className={cn(
                                "flex items-center gap-1.5 px-2 text-xs",
                                selected ? "bg-accent text-foreground" : "text-muted-foreground hover:bg-accent/50",
                              )}
                            >
                              <input
                                type="checkbox"
                                checked={group === "staged"}
                                disabled={busy}
                                aria-label={group === "staged" ? `Unstage ${entry.path}` : `Stage ${entry.path}`}
                                onChange={() => void toggleStage(group, entry.path)}
                                className="size-3 shrink-0 accent-primary"
                              />
                              <button
                                type="button"
                                aria-pressed={selected}
                                onClick={() => setSelection({ group, path: entry.path })}
                                title={entry.path}
                                className="flex h-6 min-w-0 flex-1 items-center gap-1.5 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                              >
                                <span className="min-w-0 flex-1 truncate font-mono">{entry.path}</span>
                                <span className={cn("shrink-0 font-mono text-[10px]", statusTone(entry.status))}>{entry.status}</span>
                              </button>
                            </li>
                          );
                        })}
                      </ul>
                    </section>
                  ) : null,
                )}
              </>
            ) : (
              <ScopeColumn
                scope={scope}
                workspaceId={workspaceId}
                worktreePath={worktreePath}
                branchBase={branchBase}
                onBranchBase={setBranchBase}
                commitSha={commitSha}
                onCommitSha={setCommitSha}
                turnSources={turnSources}
                pickedTurn={pickedTurn}
                onPickTurn={setTurnPick}
                result={scopeResult}
                selectedPath={scopeFile?.path ?? null}
                onSelectPath={setScopePath}
                onOpenSession={onOpenSession}
                onResumeHistory={onResumeHistory}
              />
            )}
          </div>
        </div>

        <ChangesDiffView
          worktreePath={worktreePath}
          file={file}
          mode={mode}
          onModeChange={setMode}
          patch={listScope ? patch : scopeFile?.patch ?? null}
          diffError={listScope ? diffError : scopeResult.error}
          emptyText={listScope && selectionUntracked ? "New untracked file with no text preview (empty, binary or too large)." : "No textual diff for this file."}
          unavailableReason={turnUnavailableReason}
        />
      </div>

      <CommitComposer
        key={composerKey}
        disabled={busy}
        managed={worktree !== null}
        actionError={actionError}
        notice={notice}
        onRequestWrite={requestWrite}
      />

      {write ? (
        <GitLandingConfirmModal
          action={write.action}
          workspaceId={workspaceId}
          worktree={worktree}
          worktreePath={worktreePath}
          target={request}
          baseBranch={branchBase}
          commitMessage={write.message}
          prNumber={pullRequestNumber}
          attributionCandidate={write.candidate}
          onClose={() => setWrite(null)}
          onCompleted={writeCompleted}
        />
      ) : null}
    </div>
  );
}

function turnUnavailableReasonOf(sources: readonly TurnDiffSource[]): string {
  for (const source of sources) {
    if (source.availability.state === "unavailable") return source.availability.reason;
  }
  return NO_TURN_BOUNDARY_SIGNAL;
}

const ScopeSelect = memo(function ScopeSelect({ value, onChange }: { value: ReviewScope; onChange: (scope: ReviewScope) => void }) {
  return (
    <div className="border-b border-border px-2 py-1.5">
      <select
        aria-label="Diff scope"
        value={value}
        onChange={(event) => onChange(event.target.value as ReviewScope)}
        className="h-6 w-full rounded-md border border-input bg-background px-1.5 text-xs text-foreground outline-none focus-visible:ring-1 focus-visible:ring-ring"
      >
        {(Object.keys(SCOPE_LABEL) as ReviewScope[]).map((scope) => (
          <option key={scope} value={scope}>{SCOPE_LABEL[scope]}</option>
        ))}
      </select>
    </div>
  );
});

type ScopeColumnProps = {
  scope: ReviewScope;
  workspaceId: string;
  worktreePath: string;
  branchBase: string;
  onBranchBase: (base: string) => void;
  commitSha: string;
  onCommitSha: (sha: string) => void;
  turnSources: readonly TurnDiffSource[];
  pickedTurn: { source: number; turn: TurnSnapshot } | null;
  onPickTurn: (pick: TurnPick) => void;
  result: ScopeResult;
  selectedPath: string | null;
  onSelectPath: (path: string) => void;
  onOpenSession?: (backendSessionId: string) => void;
  onResumeHistory?: AgentHistoryDialogProps["onResume"];
};

/** The left column of a non-file scope: its controls, then the files of its patch. */
function ScopeColumn(props: ScopeColumnProps) {
  const { scope, result, selectedPath, onSelectPath } = props;
  return (
    <div className="flex flex-col gap-1">
      {scope === "branch" ? (
        <RefForm
          label="Base branch"
          initial={props.branchBase}
          submitLabel="Compare"
          onSubmit={props.onBranchBase}
        />
      ) : null}
      {scope === "commit" ? (
        <>
          <RefForm label="Commit" initial={props.commitSha} submitLabel="Show" placeholder="sha" onSubmit={props.onCommitSha} />
          {props.commitSha ? (
            <CommitAttribution
              key={props.commitSha}
              workspaceId={props.workspaceId}
              worktreePath={props.worktreePath}
              sha={props.commitSha}
              onOpenSession={props.onOpenSession}
              onResumeHistory={props.onResumeHistory}
            />
          ) : null}
        </>
      ) : null}
      {scope === "turn" ? <TurnList sources={props.turnSources} picked={props.pickedTurn} onPick={props.onPickTurn} /> : null}
      {result.error ? (
        <div role="alert" data-error-code={result.error.code} className="px-3 py-1 text-xs text-destructive">{result.error.message}</div>
      ) : result.loaded && result.files.length === 0 ? (
        <div role="status" className="px-3 py-2 text-xs text-muted-foreground">No changes in this scope.</div>
      ) : null}
      {result.files.length > 0 ? (
        <ul aria-label={`${SCOPE_LABEL[scope]} files`} className="m-0 list-none p-0">
          {result.files.map((file) => {
            const selected = file.path === selectedPath;
            return (
              <li key={file.path}>
                <button
                  type="button"
                  aria-pressed={selected}
                  title={file.path}
                  onClick={() => onSelectPath(file.path)}
                  className={cn(
                    "flex h-6 w-full items-center px-2 text-left font-mono text-xs focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                    selected ? "bg-accent text-foreground" : "text-muted-foreground hover:bg-accent/50",
                  )}
                >
                  <span className="min-w-0 flex-1 truncate">{file.path}</span>
                </button>
              </li>
            );
          })}
        </ul>
      ) : null}
    </div>
  );
}

function RefForm({
  label,
  initial,
  submitLabel,
  placeholder,
  onSubmit,
}: {
  label: string;
  initial: string;
  submitLabel: string;
  placeholder?: string;
  onSubmit: (value: string) => void;
}) {
  const [draft, setDraft] = useState(initial);
  return (
    <form
      className="flex items-center gap-1 px-2 py-1"
      onSubmit={(event) => {
        event.preventDefault();
        const value = draft.trim();
        if (value) onSubmit(value);
      }}
    >
      <input
        aria-label={label}
        value={draft}
        placeholder={placeholder ?? label}
        onChange={(event) => setDraft(event.target.value)}
        className="h-6 min-w-0 flex-1 rounded-md border border-input bg-transparent px-1.5 font-mono text-xs outline-none placeholder:text-muted-foreground focus-visible:ring-1 focus-visible:ring-ring"
      />
      <button type="submit" disabled={draft.trim().length === 0} className="h-6 rounded-md border border-input px-2 text-xs hover:bg-accent disabled:pointer-events-none disabled:opacity-50">
        {submitLabel}
      </button>
    </form>
  );
}

function TurnList({
  sources,
  picked,
  onPick,
}: {
  sources: readonly TurnDiffSource[];
  picked: { source: number; turn: TurnSnapshot } | null;
  onPick: (pick: TurnPick) => void;
}) {
  if (sources.length === 0) {
    return (
      <div role="status" data-testid="turn-diff-unavailable" data-reason={NO_TURN_BOUNDARY_SIGNAL} className="px-3 py-2 text-xs text-muted-foreground">
        {NO_TURN_SIGNAL_TEXT}
      </div>
    );
  }
  return (
    <div className="flex flex-col gap-1">
      {sources.map((source, sourceIndex) => (
        <section key={`${source.label}:${sourceIndex}`} aria-label={`${source.label} turns`}>
          <h3 className="px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">{source.label}</h3>
          {source.availability.state === "unavailable" ? (
            <div role="status" data-testid="turn-diff-unavailable" data-reason={source.availability.reason} className="px-3 pb-1 text-xs text-muted-foreground">
              {NO_TURN_SIGNAL_TEXT}
            </div>
          ) : (
            <ul className="m-0 list-none p-0">
              {source.availability.turns.map((turn, turnIndex) => {
                const selected = picked?.source === sourceIndex && picked.turn.turnId === turn.turnId;
                return (
                  <li key={turn.turnId}>
                    <button
                      type="button"
                      aria-pressed={selected}
                      onClick={() => onPick({ source: sourceIndex, turnId: turn.turnId })}
                      className={cn(
                        "flex h-6 w-full items-center gap-1.5 px-2 text-left text-xs focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                        selected ? "bg-accent text-foreground" : "text-muted-foreground hover:bg-accent/50",
                      )}
                    >
                      <span className="flex-1">Turn {turnIndex + 1}</span>
                      <span className="text-[10px] tabular-nums">
                        {turn.afterTreeOid ? new Date(turn.capturedAtMs).toLocaleTimeString() : "running"}
                      </span>
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </section>
      ))}
    </div>
  );
}

/** Mirrors `WhyReport` in `src-tauri/src/attribution.rs` (serialized with Rust field names). */
type AttributionSource = "trailer" | "note" | "file_overlap";
type AttributionCandidate = {
  session_id: string | null;
  agent: string | null;
  confidence: number;
  source: AttributionSource;
  evidence: { matched_files: string[]; session_alive: boolean | null };
};
type WhyReport = { sha: string; committed_at_ms: number; files: string[]; candidates: AttributionCandidate[] };

const ATTRIBUTION_SOURCE_LABEL: Record<AttributionSource, string> = {
  trailer: "Trailer",
  note: "Note",
  file_overlap: "File overlap",
};

export function attributionPillText(candidate: Pick<AttributionCandidate, "source" | "confidence">): string {
  const percent = candidate.source === "trailer" ? 100 : Math.round(Math.min(1, Math.max(0, candidate.confidence)) * 100);
  return `${ATTRIBUTION_SOURCE_LABEL[candidate.source]} \u00b7 ${percent}%`;
}

/** The commit header: which session made it (`ferryx why`), with a jump to that session. */
function CommitAttribution({
  workspaceId,
  worktreePath,
  sha,
  onOpenSession,
  onResumeHistory,
}: {
  workspaceId: string;
  worktreePath: string;
  sha: string;
  onOpenSession?: (backendSessionId: string) => void;
  onResumeHistory?: AgentHistoryDialogProps["onResume"];
}) {
  const [report, setReport] = useState<WhyReport | null>(null);
  const [error, setError] = useState<StructuredIpcError | null>(null);
  const [historyOpen, setHistoryOpen] = useState(false);

  useEffect(() => {
    let live = true;
    invoke<WhyReport>("cmd_attribution_why", { repo: worktreePath, sha }).then(
      (next) => {
        if (live) setReport(next);
      },
      (raw: unknown) => {
        if (live) setError(toIpcError(raw));
      },
    );
    return () => {
      live = false;
    };
  }, [sha, worktreePath]);

  if (error) {
    return <div role="alert" data-testid="commit-attribution-error" data-error-code={error.code} className="px-3 py-1 text-xs text-destructive">{error.message}</div>;
  }
  if (!report) return <div role="status" className="px-3 py-1 text-xs text-muted-foreground">Reading attribution...</div>;
  const best = report.candidates.reduce<AttributionCandidate | null>(
    (top, candidate) => (top === null || candidate.confidence > top.confidence ? candidate : top),
    null,
  );
  if (!best) {
    return <div data-testid="commit-attribution" data-source="none" className="px-3 py-1 text-xs text-muted-foreground">No session is attributed to {shortSha(report.sha)}.</div>;
  }
  const sessionId = best.session_id;
  const live = sessionId !== null && (best.evidence.session_alive === true || liveAgentTargets(worktreePath).some((target) => target.backendSessionId === sessionId));
  const projectName = worktreePath.replace(/[\\/]+$/, "").split(/[\\/]/).pop() || worktreePath;
  return (
    <div data-testid="commit-attribution" data-source={best.source} className="flex flex-wrap items-center gap-1.5 px-2 py-1 text-xs">
      <span
        data-testid="attribution-pill"
        title={best.evidence.matched_files.length > 0 ? best.evidence.matched_files.join("\n") : undefined}
        className="rounded-full border border-border bg-muted/40 px-2 py-0.5 text-[11px] text-foreground"
      >
        {attributionPillText(best)}
      </span>
      {best.agent ? <span className="text-muted-foreground">{agentDisplayNameForType(best.agent) || best.agent}</span> : null}
      {live && onOpenSession && sessionId ? (
        <button type="button" onClick={() => onOpenSession(sessionId)} className="h-6 rounded-md border border-input px-2 hover:bg-accent">
          Open session
        </button>
      ) : (
        <button type="button" onClick={() => setHistoryOpen(true)} className="h-6 rounded-md border border-input px-2 hover:bg-accent">
          {"Exited \u2014 open in history"}
        </button>
      )}
      {historyOpen ? (
        <AgentHistoryDialog
          workspaceId={workspaceId}
          projectName={projectName}
          cwd={worktreePath}
          onClose={() => setHistoryOpen(false)}
          onResume={(entry) => {
            setHistoryOpen(false);
            onResumeHistory?.(entry);
          }}
        />
      ) : null}
    </div>
  );
}

type ChangesDiffViewProps = {
  worktreePath: string;
  file: { path: string; label: string } | null;
  mode: DiffViewMode;
  onModeChange: (mode: DiffViewMode) => void;
  patch: string | null;
  diffError: StructuredIpcError | null;
  emptyText: string;
  /** A turn scope with no snapshot: its reason is shown instead of a blank diff. */
  unavailableReason: string | null;
};

const ChangesDiffView = memo(function ChangesDiffView({
  worktreePath,
  file,
  mode,
  onModeChange,
  patch,
  diffError,
  emptyText,
  unavailableReason,
}: ChangesDiffViewProps) {
  const rows = useMemo(() => (patch ? parseUnifiedDiff(patch) : []), [patch]);
  const split = useMemo(() => (mode === "split" ? splitRows(rows) : []), [mode, rows]);
  const highlighted = useMemo(() => (patch ? highlightLines(patch, "diff") : null), [patch]);
  const notes = useDiffNotes(worktreePath);
  const delivery = useAgentDelivery(worktreePath);
  const filePath = file?.path ?? null;
  // The shift-click anchor outlives file switches so a range across two files can be refused.
  const [anchor, setAnchor] = useState<{ filePath: string; index: number } | null>(null);
  const [composer, setComposer] = useState<{ draft: DiffNoteDraft; afterIndex: number } | null>(null);
  const [noteError, setNoteError] = useState<string | null>(null);
  const [sentNotice, setSentNotice] = useState<string | null>(null);
  const notedLines = useMemo(() => {
    const keys = new Set<string>();
    for (const note of notes) {
      if (note.filePath !== filePath) continue;
      for (let line = note.startLine; line <= note.endLine; line++) keys.add(`${note.side}:${line}`);
    }
    return keys;
  }, [filePath, notes]);
  const isNoted = (row: DiffRow) => isNoteable(row) && notedLines.has(`${rowSide(row)}:${rowLine(row)}`);

  const startNote = (row: DiffRow, extend: boolean) => {
    if (!filePath) return;
    setNoteError(null);
    if (extend && anchor) {
      if (anchor.filePath !== filePath) {
        setComposer(null);
        setNoteError(CROSS_FILE_RANGE_MESSAGE);
        return;
      }
      const low = Math.min(anchor.index, row.index);
      const high = Math.max(anchor.index, row.index);
      const picked = rows.filter((candidate) => isNoteable(candidate) && candidate.index >= low && candidate.index <= high);
      setComposer({ draft: noteDraftForRows(filePath, picked), afterIndex: high });
      return;
    }
    setAnchor({ filePath, index: row.index });
    setComposer({ draft: noteDraftForRows(filePath, [row]), afterIndex: row.index });
  };

  const askAboutHunk = (row: DiffRow) => {
    if (!filePath) return;
    const start = rows.indexOf(row);
    if (start < 0) return;
    setSentNotice(null);
    delivery.request(formatHunkPrompt(worktreePath, filePath, hunkRows(rows, start)), (title) => setSentNotice(`Sent to ${title}`));
  };

  const hunkAction = (row: DiffRow) =>
    row.kind === "hunk" ? (
      <button
        type="button"
        aria-label={`Ask agent about hunk at line ${hunkStartLine(row.text)}`}
        onClick={() => askAboutHunk(row)}
        disabled={delivery.sending}
        className="sticky right-0 ml-auto mr-2 inline-flex h-5 shrink-0 items-center gap-1 rounded-md border border-border bg-background px-1.5 font-sans text-[11px] text-foreground hover:bg-accent disabled:pointer-events-none disabled:opacity-50"
      >
        <Bot className="size-3" />
        Ask agent
      </button>
    ) : null;

  const composerFor = (index: number | undefined) =>
    composer && composer.draft.filePath === filePath && composer.afterIndex === index ? (
      <div className="border-y border-border bg-muted/30 px-3 py-2 font-sans">
        <NoteEditor
          label={`Note on ${noteLocation(composer.draft)}`}
          initialBody=""
          onSave={(body) => {
            addNote(worktreePath, { ...composer.draft, body });
            setComposer(null);
          }}
          onCancel={() => setComposer(null)}
        />
      </div>
    ) : null;

  return (
    <div className="flex min-w-0 flex-1 flex-col">
      <div className="flex h-8 shrink-0 items-center gap-2 border-b border-border px-3">
        <span className="min-w-0 flex-1 truncate font-mono text-xs">
          {file ? file.path : ""}
          {file ? <span className="ml-2 font-sans text-[10px] text-muted-foreground">{file.label}</span> : null}
        </span>
        <SegmentedControl<DiffViewMode>
          label="Diff layout"
          value={mode}
          onChange={onModeChange}
          className="w-40"
          options={[
            { value: "unified", label: <span className="inline-flex items-center gap-1"><Rows2 className="size-3" />Unified</span>, ariaLabel: "Unified" },
            { value: "split", label: <span className="inline-flex items-center gap-1"><Columns2 className="size-3" />Split</span>, ariaLabel: "Split" },
          ]}
        />
      </div>
      <DiffNotesBar worktreePath={worktreePath} notes={notes} delivery={delivery} />
      <AgentDeliveryStatus delivery={delivery} sentNotice={sentNotice} />
      <div data-testid="changes-diff" data-mode={mode} className="min-h-0 flex-1 overflow-auto font-mono text-xs leading-5 scrollbar-sleek">
        {noteError ? (
          <div role="alert" data-testid="diff-note-error" className="px-3 py-1.5 font-sans text-destructive">{noteError}</div>
        ) : null}
        {unavailableReason ? (
          <div role="status" data-testid="turn-diff-unavailable-view" data-reason={unavailableReason} className="px-3 py-4 font-sans text-muted-foreground">
            {NO_TURN_SIGNAL_TEXT}
          </div>
        ) : diffError ? (
          <div role="alert" data-error-code={diffError.code} className="px-3 py-2 text-destructive">{diffError.message}</div>
        ) : !file ? null : rows.length === 0 && patch !== null ? (
          <div role="status" className="px-3 py-4 font-sans text-muted-foreground">{emptyText}</div>
        ) : mode === "unified" ? (
          <div className="min-w-max py-1">
            {rows.map((row) => (
              <Fragment key={row.index}>
                <div data-testid="diff-row" data-kind={row.kind} data-noted={isNoted(row) || undefined} className={cn("group flex", ROW_TONE[row.kind], GUTTER_TONE[row.kind])}>
                  <NoteGutter row={row} noted={isNoted(row)} onAdd={startNote} />
                  <span aria-hidden className="w-10 shrink-0 select-none pr-1 text-right text-muted-foreground/70 tabular-nums">{row.oldLine ?? ""}</span>
                  <span aria-hidden className="w-10 shrink-0 select-none pr-2 text-right text-muted-foreground/70 tabular-nums">{row.newLine ?? ""}</span>
                  <DiffText row={row} html={highlighted?.[row.index]} />
                  {hunkAction(row)}
                </div>
                {composerFor(row.index)}
              </Fragment>
            ))}
          </div>
        ) : (
          <div className="py-1">
            {split.map((pair, i) => (
              <Fragment key={i}>
                {pair.full ? (
                  <div data-testid="diff-row" data-kind={pair.full.kind} className={cn("flex", ROW_TONE[pair.full.kind])}>
                    <span className="w-14 shrink-0" />
                    <DiffText row={pair.full} html={highlighted?.[pair.full.index]} />
                    {hunkAction(pair.full)}
                  </div>
                ) : (
                  <div className="grid grid-cols-2">
                    <SplitCell row={pair.left} line={pair.left?.oldLine ?? null} html={pair.left ? highlighted?.[pair.left.index] : undefined} noted={pair.left ? isNoted(pair.left) : false} onAdd={startNote} />
                    <SplitCell row={pair.right} line={pair.right?.newLine ?? null} html={pair.right ? highlighted?.[pair.right.index] : undefined} noted={pair.right ? isNoted(pair.right) : false} onAdd={startNote} />
                  </div>
                )}
                {composerFor(pair.right?.index ?? pair.left?.index ?? pair.full?.index)}
                {pair.left && pair.right && pair.left !== pair.right ? composerFor(pair.left.index) : null}
              </Fragment>
            ))}
          </div>
        )}
      </div>
    </div>
  );
});

function hunkStartLine(header: string): number {
  const match = /^@@ -(\d+)(?:,\d+)? \+(\d+)/.exec(header);
  return match ? Number(match[2]) : 0;
}

type CommitComposerProps = {
  disabled: boolean;
  /** A managed worktree can also open, merge and land a pull request. */
  managed: boolean;
  actionError: StructuredIpcError | null;
  notice: string | null;
  onRequestWrite: (action: GitLandingAction, message?: string) => void;
};

const CommitComposer = memo(function CommitComposer({
  disabled,
  managed,
  actionError,
  notice,
  onRequestWrite,
}: CommitComposerProps) {
  const [message, setMessage] = useState("");
  const submitCommit = () => {
    if (message.trim().length === 0) return;
    onRequestWrite("commit", message);
  };
  const secondary = "inline-flex h-7 items-center gap-1 rounded-md border border-input px-2.5 text-xs hover:bg-accent disabled:pointer-events-none disabled:opacity-50";

  return (
    <div className="shrink-0 border-t border-border p-2">
      {actionError ? (
        <div role="alert" data-error-code={actionError.code} className="mb-2 rounded border border-destructive/40 bg-destructive/10 px-2 py-1.5 text-xs text-destructive">
          {actionError.message}
        </div>
      ) : notice ? (
        <div role="status" className="mb-2 px-1 text-xs text-muted-foreground">{notice}</div>
      ) : null}
      <div className="flex items-end gap-2">
        <textarea
          value={message}
          onChange={(event) => setMessage(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
              event.preventDefault();
              submitCommit();
            }
          }}
          aria-label="Commit message"
          placeholder="Commit message"
          rows={2}
          className="min-h-[2.5rem] min-w-0 flex-1 resize-y rounded-md border border-input bg-transparent px-2 py-1 text-xs outline-none placeholder:text-muted-foreground focus-visible:ring-1 focus-visible:ring-ring"
        />
        <div className="flex shrink-0 flex-col gap-1">
          <button
            type="button"
            onClick={submitCommit}
            disabled={disabled || message.trim().length === 0}
            className="inline-flex h-7 items-center gap-1 rounded-md bg-primary px-3 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:pointer-events-none disabled:opacity-50"
          >
            <GitCommitHorizontal className="size-3.5" />
            Commit
          </button>
          <button type="button" onClick={() => onRequestWrite("push")} disabled={disabled} className={secondary}>
            <Upload className="size-3.5" />
            Push
          </button>
        </div>
      </div>
      {managed ? (
        <div className="mt-1.5 flex flex-wrap justify-end gap-1">
          <button type="button" onClick={() => onRequestWrite("prCreate")} disabled={disabled} className={secondary}>
            <GitPullRequest className="size-3.5" />
            {GIT_ACTION_LABEL.prCreate}
          </button>
          <button type="button" onClick={() => onRequestWrite("prMergeSquash")} disabled={disabled} className={secondary}>
            <GitMerge className="size-3.5" />
            {GIT_ACTION_LABEL.prMergeSquash}
          </button>
          <button type="button" onClick={() => onRequestWrite("land")} disabled={disabled} className={secondary}>
            <PlaneLanding className="size-3.5" />
            {GIT_ACTION_LABEL.land}
          </button>
        </div>
      ) : null}
    </div>
  );
});

function isUntracked(groups: Record<ChangeGroup, ChangeEntry[]>, path: string): boolean {
  return groups.workingTree.some((entry) => entry.path === path && entry.status === "?");
}

function statusTone(status: string): string {
  if (status === "A" || status === "?") return "text-emerald-500";
  if (status === "D") return "text-red-500";
  if (status === "U") return "text-amber-500";
  return "text-sky-500";
}

function DiffText({ row, html }: { row: DiffRow; html: string | undefined }) {
  // Safe only because highlight.js escapes every source character and highlightLines adds
  // nothing but its own <span class> tags (same contract as FilePreviewText).
  return html !== undefined ? (
    <span className="whitespace-pre pr-4 hljs-line" dangerouslySetInnerHTML={{ __html: html }} />
  ) : (
    <span className="whitespace-pre pr-4">{row.text}</span>
  );
}

type SplitCellProps = {
  row: DiffRow | null;
  line: number | null;
  html: string | undefined;
  noted: boolean;
  onAdd: (row: DiffRow, extend: boolean) => void;
};

function SplitCell({ row, line, html, noted, onAdd }: SplitCellProps) {
  if (!row) return <div className="min-w-0 bg-muted/20" />;
  return (
    <div data-testid="diff-row" data-kind={row.kind} data-noted={noted || undefined} className={cn("group flex min-w-0 overflow-hidden", ROW_TONE[row.kind], GUTTER_TONE[row.kind])}>
      <NoteGutter row={row} noted={noted} onAdd={onAdd} />
      <span aria-hidden className="w-10 shrink-0 select-none pr-2 text-right text-muted-foreground/70 tabular-nums">{line ?? ""}</span>
      <DiffText row={row} html={html} />
    </div>
  );
}

function noteLocation(note: Pick<DiffNote, "filePath" | "side" | "startLine" | "endLine">): string {
  const lines = note.startLine === note.endLine ? `${note.startLine}` : `${note.startLine}-${note.endLine}`;
  return `${note.filePath}:${lines} (${note.side})`;
}

/** The "+" that opens a note on a row (shift-click extends from the last clicked row) and the saved-note marker. */
function NoteGutter({ row, noted, onAdd }: { row: DiffRow; noted: boolean; onAdd: (row: DiffRow, extend: boolean) => void }) {
  if (!isNoteable(row)) return <span className="w-4 shrink-0" />;
  return (
    <span className="relative flex w-4 shrink-0 items-center justify-center">
      {noted ? <MessageSquare data-testid="diff-note-marker" aria-label="Has note" className="size-3 text-amber-500 group-hover:invisible" /> : null}
      <button
        type="button"
        aria-label={`Add note on ${rowSide(row)} line ${rowLine(row)}`}
        title="Add note (shift-click to extend a range)"
        onClick={(event) => onAdd(row, event.shiftKey)}
        className="absolute inset-0 flex items-center justify-center rounded-sm bg-primary text-primary-foreground opacity-0 group-hover:opacity-100 focus-visible:opacity-100 focus-visible:outline-none"
      >
        <Plus className="size-3" />
      </button>
    </span>
  );
}

function NoteEditor({
  label,
  initialBody,
  onSave,
  onCancel,
}: {
  label: string;
  initialBody: string;
  onSave: (body: string) => void;
  onCancel: () => void;
}) {
  const [body, setBody] = useState(initialBody);
  const blank = body.trim().length === 0;
  const save = () => {
    if (!blank) onSave(body.trim());
  };
  return (
    <div className="flex flex-col gap-1.5">
      <span className="font-mono text-[10px] text-muted-foreground">{label}</span>
      <textarea
        autoFocus
        value={body}
        onChange={(event) => setBody(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
            event.preventDefault();
            save();
          } else if (event.key === "Escape") {
            event.preventDefault();
            onCancel();
          }
        }}
        aria-label="Note"
        placeholder="Leave a note for the agent"
        rows={2}
        className="min-h-[2.5rem] w-full resize-y rounded-md border border-input bg-background px-2 py-1 text-xs outline-none placeholder:text-muted-foreground focus-visible:ring-1 focus-visible:ring-ring"
      />
      <div className="flex justify-end gap-1">
        <button type="button" onClick={onCancel} className="h-6 rounded-md border border-input px-2 text-xs hover:bg-accent">
          Cancel
        </button>
        <button
          type="button"
          onClick={save}
          disabled={blank}
          className="h-6 rounded-md bg-primary px-2 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:pointer-events-none disabled:opacity-50"
        >
          Save
        </button>
      </div>
    </div>
  );
}

const AGENT_NOTES_PREFIX = "Review notes on this worktree's diff:\n\n";

type AgentTarget = { backendSessionId: string; title: string };

/**
 * Live agent panes in this worktree, read from every local workspace store snapshot at send
 * time: a session with a real (non-standby) backend id and a detected agent type. SSH and paired
 * workspaces are skipped, because a delivery goes to this machine's daemon. Titles are the pane's
 * live terminal title, else its tab label, else the agent's name.
 */
function liveAgentTargets(worktreePath: string): AgentTarget[] {
  const targets: AgentTarget[] = [];
  const wanted = normalizeWorktreePath(worktreePath);
  for (const [workspaceId, state] of listWorkspaceSnapshots()) {
    if (isRemoteWorkspaceId(workspaceId) || isPairedWorkspaceId(workspaceId)) continue;
    const tabLabels = new Map<string, string>();
    for (const tab of state.layout.tabs) {
      if (!isTerminalTab(tab)) continue;
      const leafSessions = Object.values(state.layout.layoutsByTabId[tab.id]?.sessionIdsByLeafId ?? {});
      for (const sessionId of [tab.sessionId, ...leafSessions]) {
        if (!tabLabels.has(sessionId)) tabLabels.set(sessionId, staticTabLabel(tab));
      }
    }
    for (const [sessionId, session] of Object.entries(state.sessions)) {
      const backendSessionId = session.backendSessionId;
      if (!session.worktreePath || normalizeWorktreePath(session.worktreePath) !== wanted) continue;
      if (!backendSessionId || isStandbyBackendSessionId(backendSessionId)) continue;
      if (!session.agentType || session.lifecycle === "exited" || session.lifecycle === "failed") continue;
      const liveTitle = normalizeTerminalTitle(state.activityBySessionId?.[sessionId]?.title ?? "");
      const title = liveTitle || tabLabels.get(sessionId) || agentDisplayNameForType(session.agentType) || session.agentType;
      targets.push({ backendSessionId, title });
    }
  }
  return targets;
}

type AgentDelivery = ReturnType<typeof useAgentDelivery>;

/**
 * The one send path of the Changes panel (review notes and per-hunk questions): a live agent in
 * this worktree through `cmd_agent_deliver`, else a new hand-off agent. One request id per
 * (target, text): a retry of the same send reuses it so the daemon deduplicates it; a changed
 * text or another target is a new send.
 */
function useAgentDelivery(worktreePath: string) {
  const [sending, setSending] = useState(false);
  const [picker, setPicker] = useState<{ targets: AgentTarget[]; text: string; onSent: (title: string) => void } | null>(null);
  const [sendError, setSendError] = useState<StructuredIpcError | null>(null);
  const attempt = useRef<{ key: string; requestId: string } | null>(null);

  const deliver = async (target: AgentTarget | null, text: string, onSent: (title: string) => void) => {
    if (sending) return;
    const key = `${target?.backendSessionId ?? "spawn"}\u0000${text}`;
    if (attempt.current?.key !== key) attempt.current = { key, requestId: crypto.randomUUID() };
    const { requestId } = attempt.current;
    setPicker(null);
    setSending(true);
    setSendError(null);
    try {
      if (target) {
        const { delivery } = await deliverToAgent({ sessionId: target.backendSessionId, text, requestId });
        // `notReady` typed nothing: keep the text and the request id so the send can be retried.
        if (delivery.stage === "notReady") {
          setSendError({ code: delivery.code, message: "The agent is busy, try again when it is idle.", details: {} });
          return;
        }
      } else {
        // A spawn reply names the new pane and has no stage: resolving means the pane opened.
        await spawnAgent({ agent: HAND_OFF_AGENT, cwd: worktreePath, prompt: text, requestId });
      }
      attempt.current = null;
      onSent(target?.title ?? `a new ${agentDisplayNameForType(HAND_OFF_AGENT) || HAND_OFF_AGENT} pane`);
    } catch (error) {
      setSendError(toIpcError(error));
    } finally {
      setSending(false);
    }
  };

  const request = (text: string, onSent: (title: string) => void) => {
    const targets = liveAgentTargets(worktreePath);
    if (targets.length > 1) {
      setSendError(null);
      setPicker({ targets, text, onSent });
      return;
    }
    void deliver(targets[0] ?? null, text, onSent);
  };

  return { sending, picker, sendError, deliver, request, cancelPicker: () => setPicker(null) };
}

/** The agent picker when several agents run here, and the last refused send. */
function AgentDeliveryStatus({ delivery, sentNotice }: { delivery: AgentDelivery; sentNotice: string | null }) {
  const { picker, sendError } = delivery;
  if (!picker && !sendError && !sentNotice) return null;
  return (
    <div className="shrink-0 border-b border-border px-3 py-1 text-xs">
      {picker ? (
        <div role="group" aria-label="Choose an agent" className="mb-1 flex flex-wrap items-center gap-1 rounded border border-border bg-background px-2 py-1">
          <span className="text-[11px] text-muted-foreground">Several agents run in this worktree:</span>
          {picker.targets.map((target) => (
            <button
              key={target.backendSessionId}
              type="button"
              onClick={() => void delivery.deliver(target, picker.text, picker.onSent)}
              className="h-6 max-w-56 truncate rounded-md border border-input px-2 text-xs hover:bg-accent"
            >
              {target.title}
            </button>
          ))}
          <button type="button" onClick={delivery.cancelPicker} className="h-6 rounded-md px-2 text-xs text-muted-foreground hover:bg-accent">
            Cancel
          </button>
        </div>
      ) : null}
      {sendError ? (
        <div role="alert" data-testid="diff-notes-send-error" data-error-code={sendError.code} className="mb-1 rounded border border-destructive/40 bg-destructive/10 px-2 py-1 text-destructive">
          Not sent ({sendError.code}): {sendError.message}
        </div>
      ) : sentNotice ? (
        <div role="status" data-testid="agent-delivery-sent" className="text-muted-foreground">{sentNotice}</div>
      ) : null}
    </div>
  );
}

/** Every note on this worktree, across files, with edit and delete. The header row holds the bar's actions. */
function DiffNotesBar({ worktreePath, notes, delivery }: { worktreePath: string; notes: readonly DiffNote[]; delivery: AgentDelivery }) {
  const [editingId, setEditingId] = useState<string | null>(null);

  const sendToAgent = () => {
    delivery.request(AGENT_NOTES_PREFIX + formatDiffNotes(notes), () => clearNotes(worktreePath));
  };

  if (notes.length === 0) return null;
  return (
    <section aria-label="Notes" data-testid="diff-notes-bar" className="max-h-48 shrink-0 overflow-y-auto border-b border-border bg-muted/20 px-3 py-1.5 text-xs scrollbar-sleek">
      <div className="flex h-6 items-center gap-2">
        <h3 className="flex-1 text-[11px] font-semibold uppercase tracking-wider text-muted-foreground">Notes ({notes.length})</h3>
        <button
          type="button"
          onClick={sendToAgent}
          disabled={delivery.sending}
          className="inline-flex h-6 items-center gap-1 rounded-md bg-primary px-2 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:pointer-events-none disabled:opacity-50"
        >
          <Bot className="size-3.5" />
          {delivery.sending ? "Sending..." : "Send to agent"}
        </button>
      </div>
      <ul className="m-0 list-none p-0">
        {notes.map((note) => (
          <li key={note.id} data-testid="diff-note" className="py-1">
            {editingId === note.id ? (
              <NoteEditor
                label={`Note on ${noteLocation(note)}`}
                initialBody={note.body}
                onSave={(body) => {
                  updateNoteBody(worktreePath, note.id, body);
                  setEditingId(null);
                }}
                onCancel={() => setEditingId(null)}
              />
            ) : (
              <div className="flex items-start gap-2">
                <span className="shrink-0 font-mono text-[10px] text-muted-foreground">{noteLocation(note)}</span>
                <span className="min-w-0 flex-1 whitespace-pre-wrap break-words">{note.body}</span>
                <button
                  type="button"
                  aria-label={`Edit note on ${noteLocation(note)}`}
                  onClick={() => setEditingId(note.id)}
                  className="rounded p-0.5 text-muted-foreground hover:bg-accent hover:text-foreground"
                >
                  <Pencil className="size-3" />
                </button>
                <button
                  type="button"
                  aria-label={`Delete note on ${noteLocation(note)}`}
                  onClick={() => deleteNote(worktreePath, note.id)}
                  className="rounded p-0.5 text-muted-foreground hover:bg-accent hover:text-destructive"
                >
                  <Trash2 className="size-3" />
                </button>
              </div>
            )}
          </li>
        ))}
      </ul>
    </section>
  );
}
