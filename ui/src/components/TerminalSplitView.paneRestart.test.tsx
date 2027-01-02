import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { LayoutState, TerminalSession, TerminalTab } from "../lib/types";
import { TerminalSplitView } from "./TerminalSplitView";
import { Toaster, toast } from "./ui/sonner";

vi.mock("./TerminalPane", () => ({
  TerminalPane: ({ session }: { session: TerminalSession }) => (
    <div data-testid="terminal-pane" data-session-id={session.id}>
      <textarea data-testid="native-terminal-focus-sink" />
    </div>
  ),
}));

afterEach(() => {
  toast.dismiss();
  cleanup();
});

function tab(id: string, sessionId: string): TerminalTab {
  return { id, label: id, sessionId };
}

function session(id: string): TerminalSession {
  return {
    id,
    cwd: "/repo",
    worktreePath: "/repo",
    workspaceId: "ws-main",
    worktree: { wsId: "ws-main", slug: "main" },
    backendSessionId: `backend-${id}`,
    lifecycle: "working",
  };
}

function splitLayout(): LayoutState {
  return {
    tabs: [tab("tab-1", "session-1")],
    activeTabId: "tab-1",
    layoutsByTabId: {
      "tab-1": {
        root: {
          type: "split",
          direction: "horizontal",
          first: { type: "leaf", leafId: "leaf-1" },
          second: { type: "leaf", leafId: "leaf-2" },
          ratio: 0.5,
        },
        activeLeafId: "leaf-1",
        expandedLeafId: null,
        sessionIdsByLeafId: {
          "leaf-1": "session-1",
          "leaf-2": "session-2",
        },
      },
    },
  };
}

const sessions = {
  "session-1": session("session-1"),
  "session-2": session("session-2"),
};

describe("TerminalSplitView pane restart", () => {
  it("restarts only the pane whose toolbar button was pressed", () => {
    const onRestartPane = vi.fn().mockResolvedValue(undefined);
    render(<TerminalSplitView layout={splitLayout()} sessions={sessions} onRestartPane={onRestartPane} />);

    const buttons = screen.getAllByTestId("pane-restart");
    expect(buttons).toHaveLength(2);

    fireEvent.click(buttons[1]);

    expect(onRestartPane).toHaveBeenCalledTimes(1);
    expect(onRestartPane).toHaveBeenCalledWith("session-2");
  });

  it("ignores repeat presses while the pane restart is still in flight", async () => {
    let finish: () => void = () => {};
    const onRestartPane = vi.fn().mockImplementation(
      () => new Promise<void>((resolve) => { finish = resolve; }),
    );
    render(<TerminalSplitView layout={splitLayout()} sessions={sessions} onRestartPane={onRestartPane} />);

    const button = screen.getAllByTestId("pane-restart")[0];
    fireEvent.click(button);
    fireEvent.click(button);

    expect(onRestartPane).toHaveBeenCalledTimes(1);
    await act(async () => { finish(); });
    await waitFor(() => expect(screen.getAllByTestId("pane-restart")[0].hasAttribute("disabled")).toBe(false));
  });

  it("keeps the pane mounted and surfaces restart failure in a Retry toast without a top banner", async () => {
    const onRestartPane = vi.fn()
      .mockRejectedValueOnce(new Error("daemon unreachable"))
      .mockResolvedValueOnce(undefined);
    render(
      <>
        <TerminalSplitView layout={splitLayout()} sessions={sessions} onRestartPane={onRestartPane} />
        <Toaster />
      </>,
    );

    fireEvent.click(screen.getAllByTestId("pane-restart")[0]);

    expect(await screen.findByText("Couldn't restart the terminal. Something went wrong. Try again.")).toBeInTheDocument();
    expect(screen.queryByText("daemon unreachable")).toBeNull();
    expect(screen.queryByTestId("pane-restart-error")).toBeNull();
    expect(screen.getAllByTestId("pane-leaf")).toHaveLength(2);
    expect(screen.getByRole("button", { name: "Copy details" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));

    expect(onRestartPane).toHaveBeenCalledTimes(2);
    await waitFor(() => expect(screen.queryByText(/Couldn't restart the terminal\./)).toBeNull());
  });

  it("leaves a failed start to the pane's own status bar when no process exists", async () => {
    const onRestartPane = vi.fn().mockRejectedValue(new Error("install failed"));
    const unstarted = { ...sessions, "session-1": { ...session("session-1"), backendSessionId: null } };
    render(
      <>
        <TerminalSplitView layout={splitLayout()} sessions={unstarted} onRestartPane={onRestartPane} />
        <Toaster />
      </>,
    );

    fireEvent.click(screen.getAllByTestId("pane-restart")[0]);

    await waitFor(() => expect(screen.getAllByTestId("pane-restart")[0].hasAttribute("disabled")).toBe(false));
    expect(onRestartPane).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("pane-restart-error")).toBeNull();
    expect(screen.queryByText("install failed")).toBeNull();
    expect(screen.queryByText(/Couldn't restart the terminal\./)).toBeNull();
  });

  it("shows a plain error in the toast for a structured rejection instead of [object Object] or raw message", async () => {
    const onRestartPane = vi.fn().mockRejectedValue({
      code: "AGENT_RESUME_INVALID",
      message: "Terminal session cannot be restarted",
    });
    render(
      <>
        <TerminalSplitView layout={splitLayout()} sessions={sessions} onRestartPane={onRestartPane} />
        <Toaster />
      </>,
    );

    fireEvent.click(screen.getAllByTestId("pane-restart")[0]);

    expect(await screen.findByText("Couldn't restart the terminal. Something went wrong. Try again.")).toBeInTheDocument();
    expect(screen.queryByText("Terminal session cannot be restarted")).toBeNull();
    expect(screen.getByRole("button", { name: "Copy details" })).toBeInTheDocument();
    expect(screen.queryByTestId("pane-restart-error")).toBeNull();
    expect(screen.queryByText(/\[object Object\]/)).toBeNull();
  });

  it("invokes the latest onRestartPane handler from Retry and drops late rejections after unmount", async () => {
    const firstRestart = vi.fn().mockRejectedValueOnce(new Error("first failure"));
    const secondRestart = vi.fn().mockResolvedValueOnce(undefined);
    const { rerender, unmount } = render(
      <>
        <TerminalSplitView layout={splitLayout()} sessions={sessions} onRestartPane={firstRestart} />
        <Toaster />
      </>,
    );

    fireEvent.click(screen.getAllByTestId("pane-restart")[0]);
    expect(await screen.findByText("Couldn't restart the terminal. Something went wrong. Try again.")).toBeInTheDocument();

    rerender(
      <>
        <TerminalSplitView layout={splitLayout()} sessions={sessions} onRestartPane={secondRestart} />
        <Toaster />
      </>,
    );

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(firstRestart).toHaveBeenCalledTimes(1);
    expect(secondRestart).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(screen.queryByText(/Couldn't restart the terminal\./)).toBeNull());

    let rejectPending!: (error: Error) => void;
    const pendingRestart = vi.fn().mockImplementation(
      () => new Promise<void>((_resolve, reject) => { rejectPending = reject; }),
    );
    rerender(
      <>
        <TerminalSplitView layout={splitLayout()} sessions={sessions} onRestartPane={pendingRestart} />
        <Toaster />
      </>,
    );
    fireEvent.click(screen.getAllByTestId("pane-restart")[0]);
    unmount();

    render(<Toaster />);
    await act(async () => {
      rejectPending(new Error("late failure after unmount"));
    });
    expect(screen.queryByText("late failure after unmount")).toBeNull();
    expect(screen.queryByText(/Couldn't restart the terminal\./)).toBeNull();
  });
});
