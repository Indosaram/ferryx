import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import type { NativeTerminalPaneProps } from "../NativeTerminalPane";
import type { TerminalDescribeResult } from "../../lib/tauri";

const attached: NativeTerminalPaneProps[] = [];
vi.mock("../NativeTerminalPane", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../NativeTerminalPane")>()),
  NativeTerminalPane: (props: NativeTerminalPaneProps) => {
    attached.push(props);
    return <div data-testid="native-terminal" />;
  },
}));
vi.mock("../../lib/nativeTerminalLifecycle", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/nativeTerminalLifecycle")>()),
  isNativeRendererUnavailable: () => false,
}));
const describeTerminal = vi.fn<(sessionId: string) => Promise<TerminalDescribeResult | null>>();
vi.mock("../../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/tauri")>()),
  describeTerminal: (sessionId: string) => describeTerminal(sessionId),
}));

const { SupervisorTerminalView } = await import("./SupervisorTerminalView");

const running = (sessionId: string): TerminalDescribeResult => ({
  sessionId, cols: 120, rows: 32, running: true, daemonEpoch: "41", incarnation: "inc-7",
});

afterEach(() => {
  cleanup();
  attached.length = 0;
  describeTerminal.mockReset();
});

it("attaches the supervisor's pane with the daemon's own identity, outside every layout", async () => {
  describeTerminal.mockResolvedValue(running("pty-supervisor"));
  render(<SupervisorTerminalView backendSessionId="pty-supervisor" onClose={vi.fn()} />);
  expect(await screen.findByTestId("native-terminal")).toBeInTheDocument();
  const props = attached.at(-1);
  expect(describeTerminal).toHaveBeenCalledWith("pty-supervisor");
  expect(props?.outsideLayout).toBe(true);
  expect(props?.session).toMatchObject({
    backendSessionId: "pty-supervisor", daemonEpoch: "41", incarnation: "inc-7", workspaceId: "", worktree: null,
  });
});

it("attaches nothing to a pane that no longer runs", async () => {
  describeTerminal.mockResolvedValue({ ...running("pty-supervisor"), running: false });
  render(<SupervisorTerminalView backendSessionId="pty-supervisor" onClose={vi.fn()} />);
  expect(await screen.findByTestId("supervisor-terminal-gone")).toBeInTheDocument();
  expect(attached).toHaveLength(0);
});

it("closing only closes the view", async () => {
  describeTerminal.mockResolvedValue(running("pty-supervisor"));
  const onClose = vi.fn();
  render(<SupervisorTerminalView backendSessionId="pty-supervisor" onClose={onClose} />);
  await screen.findByTestId("native-terminal");
  fireEvent.click(screen.getByTestId("supervisor-terminal-close"));
  expect(onClose).toHaveBeenCalledTimes(1);
});
