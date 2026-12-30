import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import type { NativeTerminalPaneProps } from "../NativeTerminalPane";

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

const { SupervisorTerminalView } = await import("./SupervisorTerminalView");

afterEach(() => {
  cleanup();
  attached.length = 0;
});

it("attaches the supervisor's pane by its daemon session, outside any workspace", () => {
  render(<SupervisorTerminalView backendSessionId="pty-supervisor" onClose={vi.fn()} />);
  expect(screen.getByTestId("native-terminal")).toBeInTheDocument();
  const session = attached.at(-1)?.session;
  expect(session?.backendSessionId).toBe("pty-supervisor");
  expect(session?.workspaceId).toBe("");
  expect(session?.worktree).toBeNull();
});

it("closing only closes the view", () => {
  const onClose = vi.fn();
  render(<SupervisorTerminalView backendSessionId="pty-supervisor" onClose={onClose} />);
  fireEvent.click(screen.getByTestId("supervisor-terminal-close"));
  expect(onClose).toHaveBeenCalledTimes(1);
});
