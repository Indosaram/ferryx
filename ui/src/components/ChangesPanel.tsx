import { Bot, Columns2, GitCommitHorizontal, MessageSquare, Pencil, Plus, RefreshCw, Rows2, Trash2, Upload } from "lucide-react";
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
  commitWorktree,
  deliverToAgent,
  getWorktreeDiff,
  getChangesStatus,
  pushWorktree,
  spawnAgent,
  stageWorktreePaths,
  toIpcError,
  unstageWorktreePaths,
  type ChangesTarget,
  type GitDiffScope,
} from "../lib/tauri";
import { isTerminalTab, type DirtyFile, type StructuredIpcError, type WorktreeIdentity } from "../lib/types";
import { listWorkspaceSnapshots } from "../state/workspaceSnapshotCache";
import { normalizeWorktreePath } from "./sidebar/sidebarSupervisor";
import { SegmentedControl } from "./ui/SegmentedControl";

export type ChangesPanelProps = {
  workspaceId: string;
  /** `null` for the main checkout or an unmanaged worktree, addressed by `worktreePath`. */
  worktree: WorktreeIdentity | null;
  worktreePath: string;
  /** The tab is on screen; becoming visible refreshes the file list. */
  active?: boolean;
};

type ChangeGroup = "workingTree" | "staged";

export type ChangeEntry = {
  path: string;
  /** One-letter Git status for this side (M, A, D, R, ?, U...). */
  status: string;
};

type Selection = { group: ChangeGroup; path: string };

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

/** Friendly inline text for the structured codes todo 12 returns; anything else keeps its message. */
function errorText(error: StructuredIpcError): string {
  switch (error.code) {
    case "GIT_NOTHING_TO_COMMIT":
      return "Nothing is staged. Tick files under Working tree to stage them, then commit.";
    case "GIT_NO_REMOTE":
      return "This branch has no upstream and the repository has no 'origin' remote to push to.";
    case "GIT_PUSH_REJECTED":
      return "The remote rejected the push. Pull or rebase onto the remote branch, then push again.";
    default:
      return error.message;
  }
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

export function ChangesPanel({ workspaceId, worktree, worktreePath, active = true }: ChangesPanelProps) {
  const [groups, setGroups] = useState<Record<ChangeGroup, ChangeEntry[]>>({ workingTree: [], staged: [] });
  const [loaded, setLoaded] = useState(false);
  const [selection, setSelection] = useState<Selection | null>(null);
  const [patch, setPatch] = useState<string | null>(null);
  const [diffError, setDiffError] = useState<StructuredIpcError | null>(null);
  const [mode, setMode] = useState<DiffViewMode>("unified");
  const [busy, setBusy] = useState<null | "stage" | "commit" | "push">(null);
  const [actionError, setActionError] = useState<StructuredIpcError | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const wsId = worktree?.wsId;
  const slug = worktree?.slug;
  const request = useMemo<ChangesTarget>(
    () => (wsId !== undefined && slug !== undefined ? { workspaceId, worktree: { wsId, slug } } : { workspaceId, worktreePath }),
    [workspaceId, wsId, slug, worktreePath],
  );
  const refreshSeq = useRef(0);
  const diffSeq = useRef(0);
  // `busy` state lags a render behind; this ref stops a second action (e.g. a repeated
  // Cmd+Enter) from starting while one is still in flight.
  const inFlight = useRef(false);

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

  const loadDiff = useCallback(async (target: Selection | null) => {
    const seq = ++diffSeq.current;
    if (!target) {
      setPatch(null);
      setDiffError(null);
      return;
    }
    const scope: GitDiffScope = { kind: target.group };
    try {
      const text = await getWorktreeDiff({ ...request, scope, file: target.path });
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
    const onFocus = () => void refresh();
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [active, refresh]);

  // Reload the diff whenever the selection or the file list changes while active.
  useEffect(() => {
    if (!active) return;
    void loadDiff(selection);
  }, [active, groups, loadDiff, selection]);

  const toggleStage = async (group: ChangeGroup, path: string) => {
    if (inFlight.current) return;
    inFlight.current = true;
    setBusy("stage");
    setActionError(null);
    setNotice(null);
    try {
      if (group === "workingTree") await stageWorktreePaths({ ...request, paths: [path] });
      else await unstageWorktreePaths({ ...request, paths: [path] });
    } catch (error) {
      setActionError(toIpcError(error));
    } finally {
      inFlight.current = false;
      setBusy(null);
      await refresh();
    }
  };

  const commit = useCallback(async (message: string, onSuccess: () => void) => {
    const trimmed = message.trim();
    if (!trimmed || inFlight.current) return;
    inFlight.current = true;
    setBusy("commit");
    setActionError(null);
    setNotice(null);
    try {
      const sha = await commitWorktree({ ...request, message });
      onSuccess();
      setNotice(`Committed ${sha.slice(0, 8)}`);
    } catch (error) {
      setActionError(toIpcError(error));
    } finally {
      inFlight.current = false;
      setBusy(null);
      await refresh();
    }
  }, [refresh, request]);

  const push = useCallback(async () => {
    if (inFlight.current) return;
    inFlight.current = true;
    setBusy("push");
    setActionError(null);
    setNotice(null);
    try {
      const result = await pushWorktree(request);
      setNotice(`Pushed ${result.branch} to ${result.remote}`);
    } catch (error) {
      setActionError(toIpcError(error));
    } finally {
      inFlight.current = false;
      setBusy(null);
      await refresh();
    }
  }, [refresh, request]);

  const empty = loaded && groups.workingTree.length === 0 && groups.staged.length === 0;
  const selectionUntracked = Boolean(selection && selection.group === "workingTree" && isUntracked(groups, selection.path));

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
          <div className="min-h-0 flex-1 overflow-y-auto py-1 scrollbar-sleek">
            {empty ? (
              <div role="status" className="px-3 py-4 text-xs text-muted-foreground">No changes in this worktree.</div>
            ) : null}
            {(["staged", "workingTree"] as const).map((group) =>
              groups[group].length > 0 ? (
                <section key={group} aria-label={group === "staged" ? "Staged" : "Working tree"} className="mb-1">
                  <h3 className="flex items-center justify-between px-2 py-1 text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">
                    <span>{group === "staged" ? "Staged" : "Working tree"}</span>
                    <span className="tabular-nums">{groups[group].length}</span>
                  </h3>
                  <ul className="m-0 list-none p-0">
                    {groups[group].map((entry) => {
                      const selected = selection?.group === group && selection.path === entry.path;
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
                            disabled={busy !== null}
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
          </div>
        </div>

        <ChangesDiffView
          worktreePath={worktreePath}
          selection={selection}
          mode={mode}
          onModeChange={setMode}
          patch={patch}
          diffError={diffError}
          selectionUntracked={selectionUntracked}
        />
      </div>

      <CommitComposer
        disabled={busy !== null}
        actionError={actionError}
        notice={notice}
        onCommit={commit}
        onPush={push}
      />
    </div>
  );
}

type ChangesDiffViewProps = {
  worktreePath: string;
  selection: Selection | null;
  mode: DiffViewMode;
  onModeChange: (mode: DiffViewMode) => void;
  patch: string | null;
  diffError: StructuredIpcError | null;
  selectionUntracked: boolean;
};

const ChangesDiffView = memo(function ChangesDiffView({
  worktreePath,
  selection,
  mode,
  onModeChange,
  patch,
  diffError,
  selectionUntracked,
}: ChangesDiffViewProps) {
  const rows = useMemo(() => (patch ? parseUnifiedDiff(patch) : []), [patch]);
  const split = useMemo(() => (mode === "split" ? splitRows(rows) : []), [mode, rows]);
  const highlighted = useMemo(() => (patch ? highlightLines(patch, "diff") : null), [patch]);
  const notes = useDiffNotes(worktreePath);
  const filePath = selection?.path ?? null;
  // The shift-click anchor outlives file switches so a range across two files can be refused.
  const [anchor, setAnchor] = useState<{ filePath: string; index: number } | null>(null);
  const [composer, setComposer] = useState<{ draft: DiffNoteDraft; afterIndex: number } | null>(null);
  const [noteError, setNoteError] = useState<string | null>(null);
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
          {selection ? selection.path : ""}
          {selection ? (
            <span className="ml-2 font-sans text-[10px] text-muted-foreground">
              {selection.group === "staged" ? "Staged" : "Working tree"}
            </span>
          ) : null}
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
      <DiffNotesBar worktreePath={worktreePath} notes={notes} />
      <div data-testid="changes-diff" data-mode={mode} className="min-h-0 flex-1 overflow-auto font-mono text-xs leading-5 scrollbar-sleek">
        {noteError ? (
          <div role="alert" data-testid="diff-note-error" className="px-3 py-1.5 font-sans text-destructive">{noteError}</div>
        ) : null}
        {diffError ? (
          <div role="alert" data-error-code={diffError.code} className="px-3 py-2 text-destructive">{errorText(diffError)}</div>
        ) : !selection ? null : rows.length === 0 && patch !== null ? (
          <div role="status" className="px-3 py-4 font-sans text-muted-foreground">
            {selectionUntracked
              ? "New untracked file with no text preview (empty, binary or too large)."
              : "No textual diff for this file."}
          </div>
        ) : mode === "unified" ? (
          <div className="min-w-max py-1">
            {rows.map((row) => (
              <Fragment key={row.index}>
                <div data-testid="diff-row" data-kind={row.kind} data-noted={isNoted(row) || undefined} className={cn("group flex", ROW_TONE[row.kind], GUTTER_TONE[row.kind])}>
                  <NoteGutter row={row} noted={isNoted(row)} onAdd={startNote} />
                  <span aria-hidden className="w-10 shrink-0 select-none pr-1 text-right text-muted-foreground/70 tabular-nums">{row.oldLine ?? ""}</span>
                  <span aria-hidden className="w-10 shrink-0 select-none pr-2 text-right text-muted-foreground/70 tabular-nums">{row.newLine ?? ""}</span>
                  <DiffText row={row} html={highlighted?.[row.index]} />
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

type CommitComposerProps = {
  disabled: boolean;
  actionError: StructuredIpcError | null;
  notice: string | null;
  onCommit: (message: string, onSuccess: () => void) => Promise<void>;
  onPush: () => Promise<void>;
};

const CommitComposer = memo(function CommitComposer({
  disabled,
  actionError,
  notice,
  onCommit,
  onPush,
}: CommitComposerProps) {
  const [message, setMessage] = useState("");
  const submitCommit = () => {
    if (message.trim().length === 0) return;
    void onCommit(message, () => setMessage(""));
  };

  return (
    <div className="shrink-0 border-t border-border p-2">
      {actionError ? (
        <div role="alert" data-error-code={actionError.code} className="mb-2 rounded border border-destructive/40 bg-destructive/10 px-2 py-1.5 text-xs text-destructive">
          {errorText(actionError)}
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
          <button
            type="button"
            onClick={() => void onPush()}
            disabled={disabled}
            className="inline-flex h-7 items-center gap-1 rounded-md border border-input px-3 text-xs hover:bg-accent disabled:pointer-events-none disabled:opacity-50"
          >
            <Upload className="size-3.5" />
            Push
          </button>
        </div>
      </div>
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

/** Every note on this worktree, across files, with edit and delete. The header row holds the bar's actions. */
function DiffNotesBar({ worktreePath, notes }: { worktreePath: string; notes: readonly DiffNote[] }) {
  const [editingId, setEditingId] = useState<string | null>(null);
  const [sending, setSending] = useState(false);
  const [picker, setPicker] = useState<AgentTarget[] | null>(null);
  const [sendError, setSendError] = useState<StructuredIpcError | null>(null);
  // One request id per (target, text): a retry of the same send reuses it so the daemon
  // deduplicates it; a changed note or another target is a new send.
  const attempt = useRef<{ key: string; requestId: string } | null>(null);

  const send = async (target: AgentTarget | null) => {
    if (sending) return;
    const text = AGENT_NOTES_PREFIX + formatDiffNotes(notes);
    const key = `${target?.backendSessionId ?? "spawn"}\u0000${text}`;
    if (attempt.current?.key !== key) attempt.current = { key, requestId: crypto.randomUUID() };
    const { requestId } = attempt.current;
    setPicker(null);
    setSending(true);
    setSendError(null);
    try {
      if (target) {
        const { delivery } = await deliverToAgent({ sessionId: target.backendSessionId, text, requestId });
        // `notReady` typed nothing: keep the notes and the request id so "Send" can be retried.
        if (delivery.stage === "notReady") {
          setSendError({ code: delivery.code, message: "The agent is busy, try again when it is idle.", details: {} });
          return;
        }
      } else {
        // A spawn reply names the new pane and has no stage: resolving means the pane opened.
        await spawnAgent({ agent: HAND_OFF_AGENT, cwd: worktreePath, prompt: text, requestId });
      }
      attempt.current = null;
      clearNotes(worktreePath);
    } catch (error) {
      setSendError(toIpcError(error));
    } finally {
      setSending(false);
    }
  };

  const sendToAgent = () => {
    const targets = liveAgentTargets(worktreePath);
    if (targets.length > 1) {
      setSendError(null);
      setPicker(targets);
      return;
    }
    void send(targets[0] ?? null);
  };

  if (notes.length === 0) return null;
  return (
    <section aria-label="Notes" data-testid="diff-notes-bar" className="max-h-48 shrink-0 overflow-y-auto border-b border-border bg-muted/20 px-3 py-1.5 text-xs scrollbar-sleek">
      <div className="flex h-6 items-center gap-2">
        <h3 className="flex-1 text-[11px] font-semibold uppercase tracking-wider text-muted-foreground">Notes ({notes.length})</h3>
        <button
          type="button"
          onClick={sendToAgent}
          disabled={sending}
          className="inline-flex h-6 items-center gap-1 rounded-md bg-primary px-2 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:pointer-events-none disabled:opacity-50"
        >
          <Bot className="size-3.5" />
          {sending ? "Sending..." : "Send to agent"}
        </button>
      </div>
      {picker ? (
        <div role="group" aria-label="Choose an agent" className="mb-1 flex flex-wrap items-center gap-1 rounded border border-border bg-background px-2 py-1">
          <span className="text-[11px] text-muted-foreground">Several agents run in this worktree:</span>
          {picker.map((target) => (
            <button
              key={target.backendSessionId}
              type="button"
              onClick={() => void send(target)}
              className="h-6 max-w-56 truncate rounded-md border border-input px-2 text-xs hover:bg-accent"
            >
              {target.title}
            </button>
          ))}
          <button type="button" onClick={() => setPicker(null)} className="h-6 rounded-md px-2 text-xs text-muted-foreground hover:bg-accent">
            Cancel
          </button>
        </div>
      ) : null}
      {sendError ? (
        <div role="alert" data-testid="diff-notes-send-error" data-error-code={sendError.code} className="mb-1 rounded border border-destructive/40 bg-destructive/10 px-2 py-1 text-destructive">
          Not sent ({sendError.code}): {sendError.message}
        </div>
      ) : null}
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
