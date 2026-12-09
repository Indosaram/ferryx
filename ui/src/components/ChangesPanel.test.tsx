import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { clearNotes, formatDiffNotes, getNotes } from "../lib/diffNotes";
import type { TerminalSession } from "../lib/types";
import { clearWorkspaceSnapshot, setWorkspaceSnapshot } from "../state/workspaceSnapshotCache";
import type { WorkspaceState } from "../state/workspaceStore";
import { ChangesPanel, groupChanges } from "./ChangesPanel";

const core = vi.hoisted(() => ({
  invoke: vi.fn(),
  isTauri: vi.fn(() => true),
}));

const renderSpies = vi.hoisted(() => ({
  diffViewRender: vi.fn(),
  cnCall: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => core);

vi.mock("./ui/SegmentedControl", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./ui/SegmentedControl")>();
  return {
    ...actual,
    SegmentedControl: (props: Parameters<typeof actual.SegmentedControl>[0]) => {
      renderSpies.diffViewRender();
      return actual.SegmentedControl(props);
    },
  };
});

vi.mock("../lib/cn", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/cn")>();
  return {
    ...actual,
    cn: (...inputs: Parameters<typeof actual.cn>) => {
      renderSpies.cnCall();
      return actual.cn(...inputs);
    },
  };
});

const worktree = { wsId: "ws-main", slug: "feature" };
const request = { workspaceId: "workspace-main", worktree };

const README_PATCH = [
  "diff --git a/README.md b/README.md",
  "index 1111111..2222222 100644",
  "--- a/README.md",
  "+++ b/README.md",
  "@@ -1,2 +1,2 @@",
  " # demo",
  "-old line",
  "+new line",
  "",
].join("\n");

type Status = { isDirty: boolean; files: Array<{ statusCode: string; path: string }> };

function mockIpc(options: { status: () => Status; commit?: () => Promise<unknown>; push?: () => Promise<unknown> }) {
  core.invoke.mockImplementation(async (command: string, args?: { request?: Record<string, unknown> }) => {
    switch (command) {
      case "cmd_worktree_changes_status":
        return options.status();
      case "cmd_worktree_diff":
        return args?.request?.file === "README.md" ? README_PATCH : "";
      case "cmd_worktree_stage":
      case "cmd_worktree_unstage":
        return undefined;
      case "cmd_worktree_commit":
        return options.commit ? options.commit() : "abcdef0123";
      case "cmd_worktree_push":
        return options.push ? options.push() : { remote: "origin", branch: "feature", setUpstream: false };
      default:
        throw new Error(`unexpected command ${command}`);
    }
  });
}

function renderPanel() {
  return render(<ChangesPanel workspaceId="workspace-main" worktree={worktree} worktreePath="/repo/wt/feature" />);
}

describe("ChangesPanel", () => {
  beforeEach(() => {
    core.invoke.mockReset();
    renderSpies.diffViewRender.mockClear();
    renderSpies.cnCall.mockClear();
  });

  afterEach(() => {
    cleanup();
  });

  it("groups porcelain rows into working tree and staged sides", () => {
    expect(
      groupChanges([
        { statusCode: " M", path: "a.txt" },
        { statusCode: "M ", path: "b.txt" },
        { statusCode: "MM", path: "c.txt" },
        { statusCode: "??", path: "new.txt" },
        { statusCode: "R ", path: "old.txt -> renamed.txt" },
      ]),
    ).toEqual({
      workingTree: [
        { path: "a.txt", status: "M" },
        { path: "c.txt", status: "M" },
        { path: "new.txt", status: "?" },
      ],
      staged: [
        { path: "b.txt", status: "M" },
        { path: "c.txt", status: "M" },
        { path: "renamed.txt", status: "R" },
      ],
    });
  });

  it("renders the +/- lines of the selected working-tree file", async () => {
    mockIpc({ status: () => ({ isDirty: true, files: [{ statusCode: " M", path: "README.md" }] }) });
    renderPanel();

    await waitFor(() => {
      const kinds = screen.queryAllByTestId("diff-row").map((row) => row.getAttribute("data-kind"));
      expect(kinds).toContain("add");
      expect(kinds).toContain("del");
    });
    const diff = screen.getByTestId("changes-diff");
    const added = within(diff).getAllByTestId("diff-row").find((row) => row.getAttribute("data-kind") === "add");
    const removed = within(diff).getAllByTestId("diff-row").find((row) => row.getAttribute("data-kind") === "del");
    expect(added?.textContent).toContain("+new line");
    expect(removed?.textContent).toContain("-old line");
    expect(core.invoke).toHaveBeenCalledWith("cmd_worktree_diff", {
      request: { ...request, scope: { kind: "workingTree" }, file: "README.md" },
    });

    fireEvent.click(screen.getByRole("tab", { name: "Split" }));
    expect(screen.getByTestId("changes-diff").getAttribute("data-mode")).toBe("split");
    expect(screen.getAllByTestId("diff-row").some((row) => row.getAttribute("data-kind") === "add")).toBe(true);
  });

  it("previews an untracked file's lines without staging it", async () => {
    const preview = ["diff --git a/notes.txt b/notes.txt", "new file mode 100644", "--- /dev/null", "+++ b/notes.txt", "@@ -0,0 +1,2 @@", "+first note", "+second note", ""].join("\n");
    mockIpc({ status: () => ({ isDirty: true, files: [{ statusCode: "??", path: "notes.txt" }] }) });
    const base = core.invoke.getMockImplementation()!;
    core.invoke.mockImplementation(async (command: string, args?: { request?: Record<string, unknown> }) =>
      command === "cmd_worktree_diff" && args?.request?.file === "notes.txt" ? preview : base(command, args),
    );
    renderPanel();

    await waitFor(() => {
      const added = screen.queryAllByTestId("diff-row").filter((row) => row.getAttribute("data-kind") === "add");
      expect(added.map((row) => row.textContent)).toEqual([expect.stringContaining("+first note"), expect.stringContaining("+second note")]);
    });
    expect(core.invoke).not.toHaveBeenCalledWith("cmd_worktree_stage", expect.anything());
  });

  it("addresses the main checkout by path when it has no managed identity", async () => {
    mockIpc({ status: () => ({ isDirty: true, files: [{ statusCode: " M", path: "README.md" }] }) });
    render(<ChangesPanel workspaceId="workspace-main" worktree={null} worktreePath="/repo" />);

    await waitFor(() => expect(screen.queryAllByTestId("diff-row").length).toBeGreaterThan(0));
    const pathTarget = { workspaceId: "workspace-main", worktreePath: "/repo" };
    expect(core.invoke).toHaveBeenCalledWith("cmd_worktree_changes_status", { request: pathTarget });
    expect(core.invoke).toHaveBeenCalledWith("cmd_worktree_diff", {
      request: { ...pathTarget, scope: { kind: "workingTree" }, file: "README.md" },
    });
  });

  it("stages a working-tree file when its checkbox is ticked and refreshes", async () => {
    let staged = false;
    mockIpc({
      status: () => ({ isDirty: true, files: [{ statusCode: staged ? "M " : " M", path: "README.md" }] }),
    });
    renderPanel();

    const checkbox = await screen.findByRole("checkbox", { name: "Stage README.md" });
    staged = true;
    fireEvent.click(checkbox);

    await waitFor(() => {
      expect(core.invoke).toHaveBeenCalledWith("cmd_worktree_stage", { request: { ...request, paths: ["README.md"] } });
    });
    expect(await screen.findByRole("checkbox", { name: "Unstage README.md" })).toBeChecked();
    expect(within(screen.getByRole("region", { name: "Staged" })).getByText("README.md")).toBeInTheDocument();
  });

  it("disables Commit until the message has text", async () => {
    mockIpc({ status: () => ({ isDirty: true, files: [{ statusCode: "M ", path: "README.md" }] }) });
    renderPanel();
    await screen.findByRole("checkbox", { name: "Unstage README.md" });

    const commit = screen.getByRole("button", { name: "Commit" });
    expect(commit).toBeDisabled();
    fireEvent.change(screen.getByRole("textbox", { name: "Commit message" }), { target: { value: "   " } });
    expect(commit).toBeDisabled();
    fireEvent.change(screen.getByRole("textbox", { name: "Commit message" }), { target: { value: "qa commit" } });
    expect(commit).toBeEnabled();
  });

  it("shows GIT_NOTHING_TO_COMMIT inline", async () => {
    mockIpc({
      status: () => ({ isDirty: true, files: [{ statusCode: " M", path: "README.md" }] }),
      commit: () => Promise.reject({ code: "GIT_NOTHING_TO_COMMIT", message: "Nothing is staged to commit", details: {} }),
    });
    renderPanel();
    await screen.findByRole("checkbox", { name: "Stage README.md" });

    fireEvent.change(screen.getByRole("textbox", { name: "Commit message" }), { target: { value: "qa commit" } });
    fireEvent.click(screen.getByRole("button", { name: "Commit" }));

    const alert = await screen.findByRole("alert");
    expect(alert.getAttribute("data-error-code")).toBe("GIT_NOTHING_TO_COMMIT");
    expect(core.invoke).toHaveBeenCalledWith("cmd_worktree_commit", { request: { ...request, message: "qa commit" } });
  });

  it("sends one commit when Cmd+Enter is pressed twice while the first is in flight", async () => {
    let resolveCommit: (sha: string) => void = () => undefined;
    const pending = new Promise<string>((resolve) => {
      resolveCommit = resolve;
    });
    mockIpc({
      status: () => ({ isDirty: true, files: [{ statusCode: "M ", path: "README.md" }] }),
      commit: () => pending,
    });
    renderPanel();
    await screen.findByRole("checkbox", { name: "Unstage README.md" });

    const box = screen.getByRole("textbox", { name: "Commit message" });
    fireEvent.change(box, { target: { value: "qa commit" } });
    fireEvent.keyDown(box, { key: "Enter", metaKey: true });
    fireEvent.keyDown(box, { key: "Enter", metaKey: true });
    fireEvent.keyDown(box, { key: "Enter", ctrlKey: true });

    const commitCalls = () => core.invoke.mock.calls.filter(([command]) => command === "cmd_worktree_commit").length;
    expect(commitCalls()).toBe(1);
    resolveCommit("abcdef0123");
    await screen.findByText(/abcdef01/);
    expect(commitCalls()).toBe(1);
  });

  it("shows GIT_NO_REMOTE inline when Push has nowhere to go", async () => {
    mockIpc({
      status: () => ({ isDirty: false, files: [] }),
      push: () => Promise.reject({ code: "GIT_NO_REMOTE", message: "no remote", details: {} }),
    });
    renderPanel();
    await screen.findByRole("status");

    fireEvent.click(screen.getByRole("button", { name: "Push" }));
    const alert = await screen.findByRole("alert");
    expect(alert.getAttribute("data-error-code")).toBe("GIT_NO_REMOTE");
  });

  it("does not re-render the file tree or diff view while typing a commit message", async () => {
    mockIpc({ status: () => ({ isDirty: true, files: [{ statusCode: " M", path: "README.md" }] }) });
    renderPanel();
    await waitFor(() => expect(screen.queryAllByTestId("diff-row").length).toBeGreaterThan(0));

    renderSpies.diffViewRender.mockClear();
    renderSpies.cnCall.mockClear();

    const box = screen.getByRole("textbox", { name: "Commit message" });
    fireEvent.change(box, { target: { value: "f" } });
    fireEvent.change(box, { target: { value: "fi" } });
    fireEvent.change(box, { target: { value: "fix: keep typing fast" } });

    expect(renderSpies.diffViewRender).not.toHaveBeenCalled();
    expect(renderSpies.cnCall).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Commit" })).toBeEnabled();
  });

  it("skips re-rendering the memoized diff view on unrelated panel error/busy updates", async () => {
    mockIpc({
      status: () => ({ isDirty: true, files: [{ statusCode: " M", path: "README.md" }] }),
      push: () => Promise.reject({ code: "GIT_NO_REMOTE", message: "no remote", details: {} }),
    });
    renderPanel();
    await waitFor(() => expect(screen.queryAllByTestId("diff-row").length).toBeGreaterThan(0));

    renderSpies.diffViewRender.mockClear();

    fireEvent.click(screen.getByRole("button", { name: "Push" }));
    const alert = await screen.findByRole("alert");
    expect(alert.getAttribute("data-error-code")).toBe("GIT_NO_REMOTE");
    expect(renderSpies.diffViewRender).not.toHaveBeenCalled();
  });
});

const APP_PATCH = [
  "diff --git a/src/app.ts b/src/app.ts",
  "index 3333333..4444444 100644",
  "--- a/src/app.ts",
  "+++ b/src/app.ts",
  "@@ -10,3 +10,4 @@",
  " const a = 1;",
  "+const b = 2;",
  "+const c = 3;",
  " export { a };",
  "",
].join("\n");

describe("ChangesPanel line notes", () => {
  const WT_PATH = "/repo/wt/feature";

  beforeEach(() => {
    core.invoke.mockReset();
    clearNotes(WT_PATH);
    core.invoke.mockImplementation(async (command: string, args?: { request?: Record<string, unknown> }) => {
      switch (command) {
        case "cmd_worktree_changes_status":
          return { isDirty: true, files: [{ statusCode: " M", path: "README.md" }, { statusCode: " M", path: "src/app.ts" }] };
        case "cmd_worktree_diff":
          return args?.request?.file === "README.md" ? README_PATCH : APP_PATCH;
        default:
          throw new Error(`unexpected command ${command}`);
      }
    });
  });

  afterEach(() => {
    cleanup();
    clearNotes(WT_PATH);
  });

  const selectFile = async (path: string, marker: string) => {
    fireEvent.click(screen.getByTitle(path));
    await waitFor(() => expect(screen.getByTestId("changes-diff").textContent).toContain(marker));
  };

  const writeNote = (body: string) => {
    fireEvent.change(screen.getByRole("textbox", { name: "Note" }), { target: { value: body } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
  };

  it("adds a single-row note and a shift-click range note, then formats both", async () => {
    renderPanel();
    await screen.findByRole("button", { name: "Add note on old line 2" });

    fireEvent.click(screen.getByRole("button", { name: "Add note on old line 2" }));
    writeNote("why drop this?");
    expect(screen.getByRole("region", { name: "Notes" })).toHaveTextContent("Notes (1)");
    expect(screen.getAllByTestId("diff-row").find((row) => row.getAttribute("data-kind") === "del")?.getAttribute("data-noted")).toBe("true");

    await selectFile("src/app.ts", "+const c = 3;");
    fireEvent.click(screen.getByRole("button", { name: "Add note on new line 11" }));
    fireEvent.click(screen.getByRole("button", { name: "Add note on new line 12" }), { shiftKey: true });
    writeNote('use "const" here\nand there');

    expect(screen.getByRole("region", { name: "Notes" })).toHaveTextContent("Notes (2)");
    expect(formatDiffNotes(getNotes(WT_PATH))).toBe(
      [
        "File: README.md",
        "Line: 2",
        "Side: old",
        "Excerpt:",
        "> -old line",
        'User comment: "why drop this?"',
        "",
        "File: src/app.ts",
        "Lines: 11-12",
        "Side: new",
        "Excerpt:",
        "> +const b = 2;",
        "> +const c = 3;",
        'User comment: "use \\"const\\" here\\nand there"',
      ].join("\n"),
    );
  });

  it("refuses a whitespace-only note", async () => {
    renderPanel();
    fireEvent.click(await screen.findByRole("button", { name: "Add note on new line 2" }));
    const save = screen.getByRole("button", { name: "Save" });
    expect(save).toBeDisabled();
    fireEvent.change(screen.getByRole("textbox", { name: "Note" }), { target: { value: "   \n " } });
    expect(save).toBeDisabled();
    expect(getNotes(WT_PATH)).toEqual([]);
  });

  it("refuses a range across two files with an inline message", async () => {
    renderPanel();
    fireEvent.click(await screen.findByRole("button", { name: "Add note on new line 2" }));
    await selectFile("src/app.ts", "+const c = 3;");
    fireEvent.click(screen.getByRole("button", { name: "Add note on new line 12" }), { shiftKey: true });

    expect(screen.getByTestId("diff-note-error")).toHaveTextContent("within one file");
    expect(screen.queryByRole("textbox", { name: "Note" })).toBeNull();
  });

  it("edits and deletes a note from the Notes bar", async () => {
    renderPanel();
    fireEvent.click(await screen.findByRole("button", { name: "Add note on new line 2" }));
    writeNote("first");

    fireEvent.click(screen.getByRole("button", { name: "Edit note on README.md:2 (new)" }));
    fireEvent.change(screen.getByRole("textbox", { name: "Note" }), { target: { value: "edited" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(screen.getByRole("region", { name: "Notes" })).toHaveTextContent("edited");
    expect(getNotes(WT_PATH).map((n) => n.body)).toEqual(["edited"]);

    fireEvent.click(screen.getByRole("button", { name: "Delete note on README.md:2 (new)" }));
    expect(screen.queryByRole("region", { name: "Notes" })).toBeNull();
    expect(getNotes(WT_PATH)).toEqual([]);
  });

  it("keeps notes across file switches and a remount", async () => {
    const { unmount } = renderPanel();
    fireEvent.click(await screen.findByRole("button", { name: "Add note on new line 2" }));
    writeNote("keep me");

    await selectFile("src/app.ts", "+const c = 3;");
    expect(screen.getByRole("region", { name: "Notes" })).toHaveTextContent("keep me");
    await selectFile("README.md", "+new line");
    expect(screen.getAllByTestId("diff-row").find((row) => row.getAttribute("data-kind") === "add")?.getAttribute("data-noted")).toBe("true");

    unmount();
    renderPanel();
    expect(await screen.findByRole("region", { name: "Notes" })).toHaveTextContent("keep me");
  });

  it("opens a note from a split-view cell", async () => {
    renderPanel();
    await screen.findByRole("button", { name: "Add note on new line 2" });
    fireEvent.click(screen.getByRole("tab", { name: "Split" }));
    fireEvent.click(screen.getByRole("button", { name: "Add note on old line 2" }));
    writeNote("split note");
    expect(getNotes(WT_PATH)).toMatchObject([{ filePath: "README.md", side: "old", startLine: 2, endLine: 2, lineText: "-old line" }]);
  });
});

describe("ChangesPanel send notes to agent", () => {
  const WT_PATH = "/repo/wt/feature";
  const PREFIX = "Review notes on this worktree's diff:\n\n";
  let agentReply: (command: string) => Promise<unknown>;
  const started = { delivery: { stage: "started", requestId: "r", sessionId: "s", runId: "run-1" } };
  const reply = async (command: string) =>
    command === "cmd_agent_deliver" ? started : { session: { sessionId: "spawned", agent: "claude", parent: null, depth: 0, name: null } };

  const agentSession = (id: string, backendSessionId: string | null, overrides: Partial<TerminalSession> = {}): TerminalSession => ({
    id,
    cwd: WT_PATH,
    worktreePath: WT_PATH,
    workspaceId: "workspace-main",
    worktree,
    backendSessionId,
    lifecycle: "running",
    agentType: "claude",
    ...overrides,
  });

  const seedSessions = (sessions: TerminalSession[], workspaceId = "workspace-main") => {
    setWorkspaceSnapshot(workspaceId, {
      workspaceId,
      worktrees: [],
      activeWorktreePath: WT_PATH,
      sessions: Object.fromEntries(sessions.map((session) => [session.id, session])),
      layout: { tabs: [], activeTabId: null, layoutsByTabId: {} },
      unreadTabIds: {},
      unreadWorktreePaths: {},
    } as WorkspaceState);
  };

  beforeEach(() => {
    core.invoke.mockReset();
    clearNotes(WT_PATH);
    clearWorkspaceSnapshot();
    agentReply = reply;
    core.invoke.mockImplementation(async (command: string, args?: { request?: Record<string, unknown> }) => {
      switch (command) {
        case "cmd_worktree_changes_status":
          return { isDirty: true, files: [{ statusCode: " M", path: "README.md" }] };
        case "cmd_worktree_diff":
          return README_PATCH;
        case "cmd_agent_deliver":
        case "cmd_agent_spawn":
          return agentReply(command);
        default:
          throw new Error(`unexpected command ${command} ${JSON.stringify(args)}`);
      }
    });
  });

  afterEach(() => {
    cleanup();
    clearNotes(WT_PATH);
    clearWorkspaceSnapshot();
  });

  const addOneNote = async () => {
    renderPanel();
    fireEvent.click(await screen.findByRole("button", { name: "Add note on new line 2" }));
    fireEvent.change(screen.getByRole("textbox", { name: "Note" }), { target: { value: "rename this" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    return PREFIX + formatDiffNotes(getNotes(WT_PATH));
  };

  const agentCalls = () => core.invoke.mock.calls.filter(([command]) => command === "cmd_agent_deliver" || command === "cmd_agent_spawn");

  it("delivers to the one live local agent in the worktree and clears the notes", async () => {
    seedSessions([
      // The same worktree written with a trailing slash and a doubled separator still matches.
      agentSession("pane-agent", "backend-agent", { worktreePath: "/repo//wt/feature/" }),
      agentSession("pane-shell", "backend-shell", { agentType: null }),
      agentSession("pane-other", "backend-other", { worktreePath: "/repo/wt/other" }),
      agentSession("pane-exited", "backend-exited", { lifecycle: "exited" }),
    ]);
    // Same path on an SSH host and on a paired computer: not this machine's panes.
    seedSessions([agentSession("pane-ssh", "backend-ssh")], "ssh:devbox");
    seedSessions([agentSession("pane-paired", "backend-paired")], "daemon:laptop");
    const text = await addOneNote();

    fireEvent.click(screen.getByRole("button", { name: "Send to agent" }));

    await waitFor(() => expect(screen.queryByRole("region", { name: "Notes" })).toBeNull());
    expect(agentCalls()).toEqual([
      ["cmd_agent_deliver", { sessionId: "backend-agent", text, requestId: expect.any(String) }],
    ]);
    expect(text).toContain("File: README.md");
    expect(text).toContain('User comment: "rename this"');
    expect(getNotes(WT_PATH)).toEqual([]);
  });

  it("spawns the hand-off agent in the worktree with the notes as its prompt when no agent runs", async () => {
    seedSessions([agentSession("pane-gone", null)]);
    const text = await addOneNote();

    fireEvent.click(screen.getByRole("button", { name: "Send to agent" }));

    await waitFor(() => expect(getNotes(WT_PATH)).toEqual([]));
    expect(agentCalls()).toEqual([
      ["cmd_agent_spawn", { args: { agent: "claude", cwd: WT_PATH, prompt: text, requestId: expect.any(String) } }],
    ]);
  });

  it("keeps the notes and shows the error code when the send is refused, and retries with the same request id", async () => {
    seedSessions([agentSession("pane-agent", "backend-agent")]);
    agentReply = () => Promise.reject({ code: "FORBIDDEN", message: "agent control is off", details: {} });
    await addOneNote();

    fireEvent.click(screen.getByRole("button", { name: "Send to agent" }));

    const alert = await screen.findByTestId("diff-notes-send-error");
    expect(alert.getAttribute("data-error-code")).toBe("FORBIDDEN");
    expect(alert).toHaveTextContent("agent control is off");
    expect(getNotes(WT_PATH)).toHaveLength(1);
    expect(screen.getByRole("region", { name: "Notes" })).toHaveTextContent("Notes (1)");

    agentReply = reply;
    fireEvent.click(screen.getByRole("button", { name: "Send to agent" }));
    await waitFor(() => expect(getNotes(WT_PATH)).toEqual([]));
    const [first, second] = agentCalls().map(([, args]) => (args as { requestId: string }).requestId);
    expect(second).toBe(first);
  });

  it("keeps the notes and shows PANE_NOT_READY when the agent is busy, then retries with the same request id", async () => {
    seedSessions([agentSession("pane-agent", "backend-agent")]);
    agentReply = async () => ({ delivery: { stage: "notReady", requestId: "r", sessionId: "backend-agent", code: "PANE_NOT_READY" } });
    await addOneNote();

    fireEvent.click(screen.getByRole("button", { name: "Send to agent" }));

    const alert = await screen.findByTestId("diff-notes-send-error");
    expect(alert.getAttribute("data-error-code")).toBe("PANE_NOT_READY");
    expect(alert).toHaveTextContent("busy, try again");
    expect(getNotes(WT_PATH)).toHaveLength(1);
    expect(screen.getByRole("button", { name: "Send to agent" })).toBeEnabled();

    agentReply = reply;
    fireEvent.click(screen.getByRole("button", { name: "Send to agent" }));
    await waitFor(() => expect(getNotes(WT_PATH)).toEqual([]));
    const ids = agentCalls().map(([, args]) => (args as { requestId: string }).requestId);
    expect(ids).toHaveLength(2);
    expect(ids[1]).toBe(ids[0]);
  });

  it("asks which agent to use when several run in the worktree", async () => {
    seedSessions([
      agentSession("pane-a", "backend-a"),
      agentSession("pane-b", "backend-b", { agentType: "codex" }),
    ]);
    await addOneNote();

    fireEvent.click(screen.getByRole("button", { name: "Send to agent" }));
    const picker = screen.getByRole("group", { name: "Choose an agent" });
    expect(agentCalls()).toEqual([]);
    fireEvent.click(within(picker).getByRole("button", { name: "Codex" }));

    await waitFor(() => expect(getNotes(WT_PATH)).toEqual([]));
    expect(agentCalls()).toEqual([["cmd_agent_deliver", expect.objectContaining({ sessionId: "backend-b" })]]);
  });
});
