import { openRemoteSessionSwitcher, openRemoteTerminalView } from "./testOpenTerminal";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { normalizeRemoteWorkspaceState } from "./RemoteSessionList";
import { RemoteApp } from "./RemoteApp";

vi.mock("./RemoteTerminal", () => ({
  RemoteTerminal: ({ sessionId }: { sessionId: string }) => <div data-testid="session">{sessionId}</div>,
}));

const inventory = {
  activeContext: { workspaceId: "local", sessionId: null, terminalTabs: [] },
  projects: [{ workspaceId: "ssh:build", worktrees: [{ worktreeLabel: "repo" }] }],
  sessions: [
    { workspaceId: "ssh:build", sessionId: "ssh-one", worktreeLabel: "repo", running: true },
    { workspaceId: "ssh:build", sessionId: "ssh-two", worktreeLabel: "repo", running: true },
  ],
};

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  localStorage.clear();
});

it("lists each SSH session separately without treating background sessions as focused", () => {
  const model = normalizeRemoteWorkspaceState(inventory);
  expect(model.context.activeTerminal).toBeNull();
  expect(model.options.filter((option) => option.sessionId).map((option) => option.sessionId))
    .toEqual(["ssh-one", "ssh-two"]);
});

it("names an SSH session by the name a person gave its tab", () => {
  const sessions = [{ ...inventory.sessions[0], title: "zsh", tabName: "Deploy" }, { ...inventory.sessions[1], title: "zsh" }];
  expect(normalizeRemoteWorkspaceState({ ...inventory, sessions }).options.flatMap((option) => (option.sessionId ? [[option.sessionLabel, option.givenName]] : [])))
    .toEqual([["Deploy", "Deploy"], ["zsh", undefined]]);
});

function ticketed(inner: typeof fetch): typeof fetch {
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url.includes("/api/v1/socket-ticket")) {
      return new Response(JSON.stringify({ ticket: "ui-test-ticket", expiresAt: 9999999999 }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }
    return inner(input, init);
  }) as unknown as typeof fetch;
}

it("sends the backend session identity when selecting an SSH session", async () => {
  localStorage.setItem("ferryx_remote_token", "paired");
  vi.stubGlobal("WebSocket", class {
    close() {}
  });
  // The SSH worktree is attached with no focused terminal; its sessions fill the tab strip.
  const attached = { ...inventory, activeContext: { workspaceId: "ssh:build", worktreeLabel: "repo", sessionId: null, terminalTabs: [] } };
  const fetcher = vi.fn(async (_url: RequestInfo | URL, _options?: RequestInit) => new Response(JSON.stringify(attached)));
  vi.stubGlobal("fetch", ticketed(fetcher));
  await act(async () => { render(<RemoteApp />); });
  // The phone keeps the tab strip beside the terminal only (Chat lists sessions in its sheet).
  await act(async () => {});
  await act(async () => { openRemoteTerminalView(); });
  await act(async () => { openRemoteSessionSwitcher(); });
  const sheet = screen.getByTestId("mobile-session-switcher-sheet");
  const rows = within(sheet)
    .getAllByRole("button")
    .filter((row) => row.dataset.testid?.startsWith("session-switcher-tab-"));
  expect(rows.map((row) => /ssh-(?:one|two)/.exec(row.dataset.testid ?? "")?.[0])).toEqual(["ssh-one", "ssh-two"]);
  expect(rows.every((row) => !row.hasAttribute("aria-current"))).toBe(true);
  const option = within(sheet).getByRole("button", { name: "Terminal 2" });
  await act(async () => { fireEvent.click(option); });
  const closingSheet = screen.queryByTestId("mobile-session-switcher-sheet");
  if (closingSheet) expect(closingSheet).toHaveAttribute("aria-hidden", "true");
  expect(screen.queryByRole("dialog", { name: "Sessions" })).toBeNull();
  // Match the selection POST specifically: authenticated GETs now also carry an
  // init argument (the Authorization header), so "has an init" is no longer unique.
  const call = fetcher.mock.calls.find(
    (args) => String(args[0]).includes("/api/v1/workspace/select"),
  );
  expect(JSON.parse(String(call?.[1]?.body))).toEqual({ workspaceId: "ssh:build", worktreeLabel: "repo", sessionId: "ssh-two" });
  // Picking a tab from the terminal keeps the phone in the terminal (the top bar offers the way
  // back to chat), and the mirrored terminal follows the chosen session.
  // Timer-free readiness: flush the mocked state read, then read the view synchronously.
  await act(async () => {});
  expect(screen.getByTestId("remote-view-mode-chat")).toHaveAccessibleName("Back to chat");
  expect(screen.getByTestId("session").textContent).toBe("ssh-two");
});
