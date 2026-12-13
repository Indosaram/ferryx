// The signed-in phone opens on the Supervisor panel (the setup card while no hub runs); "+" opens
// the Worktrees screen. Account transport is faked at the tunnel.
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { remoteHostStore } from "../state/remoteHostStore";
import * as accountAttachModule from "./accountAttach";
import { clearStoredAccountOrigin, clearStoredAccountSessionToken, storeAccountOrigin, storeAccountSessionToken } from "./accountSession";
import * as attachTunnelModule from "./attachTunnel";
import type { FetchLikeInit, TunnelResponse, TunnelTransport, TunnelWebSocket } from "./attachTunnel";
import { RemoteApp } from "./RemoteApp";
import { requireSidebarRow } from "./remoteSidebarTestUtils";

vi.mock("./RemoteTerminal", () => ({ RemoteTerminal: () => <div data-testid="mock-remote-terminal" /> }));

const SESSION = {
  sessionId: "term-1",
  title: "claude",
  workspaceId: "ws-1",
  worktree: { wsId: "ws-1", slug: "main" },
  target: { machineId: "mach-1", sessionId: "term-1", daemonEpoch: "1" },
  running: true,
  agentType: "claude",
};

const WORKSPACE_STATE = {
  projects: [{ workspaceId: "ws-1", repoRoot: "/Users/dev/ferryx", worktrees: [{ slug: "main", label: "main" }] }],
  activeContext: {
    workspaceId: "ws-1",
    worktreeSlug: "main",
    worktreeLabel: "main",
    sessionId: "term-1",
    activeTerminal: { sessionId: "term-1", title: "claude", running: true },
  },
  sessions: [SESSION],
};

const SUPERVISOR = {
  hub: { available: true, running: true },
  lanes: [
    {
      key: "lane-1",
      title: "Ship inbox",
      status: "running",
      sessionId: "term-1",
      cwd: "/Users/dev/ferryx",
      goal: "Land the inbox",
      paused: false,
      lastActivityAt: "2026-10-24T09:00:00Z",
    },
  ],
  watched: [],
  actions: [],
};

function json(value: unknown, status = 200): TunnelResponse {
  return { status, headers: { "Content-Type": "application/json" }, body: new TextEncoder().encode(JSON.stringify(value)) };
}

function fakeSocket(): TunnelWebSocket {
  return { readyState: 1, binaryType: "arraybuffer", onopen: null, onclose: null, onmessage: null, onerror: null, send: vi.fn(), close: vi.fn() };
}

let supervisorCalls: string[] = [];
let sessionCreateBodies: Array<Record<string, unknown>> = [];
let worktreeCreateCalls: Array<Record<string, unknown>> = [];
let hubRunning = true;

beforeEach(() => {
  supervisorCalls = [];
  sessionCreateBodies = [];
  worktreeCreateCalls = [];
  hubRunning = true;
  clearStoredAccountSessionToken();
  clearStoredAccountOrigin();
  remoteHostStore.reset();
  window.history.replaceState(null, "", "/");
  const origin = window.location.origin;
  storeAccountOrigin(origin);
  storeAccountSessionToken("session-token-1", origin);

  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.endsWith("/api/account/v1/machines")) {
        return new Response(
          JSON.stringify([
            {
              machineRecordId: "rec-1",
              machineId: "mach-1",
              displayName: "Studio",
              publicKey: "pub",
              attachPublicKey: "attach-pub",
              relayOrigin: origin,
              platform: "darwin",
              online: true,
              enrollmentEpoch: "1",
              lastSeenAt: Date.now(),
            },
          ]),
          { status: 200 },
        );
      }
      if (url.includes("/grants")) {
        return new Response(
          JSON.stringify({
            grantId: "grant-1",
            machineId: "mach-1",
            relayOrigin: origin,
            pairingToken: "pair-1",
            machineAttachPublicKey: "attach-pub",
            grantScope: "machine",
            expiresAt: Date.now() + 600_000,
          }),
          { status: 200 },
        );
      }
      if (url.endsWith("/api/v1/attach/session")) return new Response(JSON.stringify({ sessionId: "alloc-1" }), { status: 200 });
      return new Response("Not Found", { status: 404 });
    }),
  );

  const transport: TunnelTransport = {
    fetchLike: vi.fn(async (path: string, init?: FetchLikeInit): Promise<TunnelResponse> => {
      if (path.startsWith("/api/v1/pair/exchange")) {
        return json({ token: "device-1", device: { id: "dev-1", name: "Phone" }, machineId: "mach-1", displayName: "Studio" });
      }
      if (path.startsWith("/api/v1/supervisor")) {
        supervisorCalls.push(`${init?.method ?? "GET"} ${path}`);
        if (path === "/api/v1/supervisor/start") {
          hubRunning = true;
          return json({ started: true });
        }
        if (path === "/api/v1/supervisor/pause") return json({ laneKey: "lane-1", paused: true, changed: true });
        return json({ ...SUPERVISOR, hub: { available: true, running: hubRunning } });
      }
      if (path.startsWith("/api/v1/workspace/state")) return json(WORKSPACE_STATE);
      if (path === "/api/v1/workspace/projects") {
        return json({
          revision: 1,
          completeness: "complete",
          projects: [{ workspaceId: "ws-1", repoRoot: "/Users/dev/ferryx", availability: "ready", revision: 1 }],
          unavailableWorkspaceIds: [],
        });
      }
      if (path.startsWith("/api/v1/workspace/worktrees?workspaceId=")) {
        return json({
          revision: 1,
          worktrees: [
            {
              workspaceId: "ws-1",
              identity: { wsId: "ws-1", slug: "main" },
              path: "/Users/dev/ferryx",
              head: "h1",
              branch: "refs/heads/main",
              bare: false,
              detached: false,
              locked: null,
              prunable: null,
              managed: false,
            },
          ],
        });
      }
      if (path === "/api/v1/workspace/worktrees" && (init?.method ?? "GET").toUpperCase() === "POST") {
        const parsed = typeof init?.body === "string" ? JSON.parse(init.body) : {};
        worktreeCreateCalls.push(parsed);
        return json({ ok: true });
      }
      if (path.startsWith("/api/v1/sessions")) {
        if ((init?.method ?? "GET").toUpperCase() === "POST") {
          const parsed = typeof init?.body === "string" ? JSON.parse(init.body) : {};
          sessionCreateBodies.push(parsed);
          return json({ ...SESSION, workspaceId: parsed.workspaceId ?? "ws-1", worktree: parsed.worktree ?? SESSION.worktree });
        }
        return json({ revision: "1", completeness: "complete", sessions: [SESSION] });
      }
      if (path.startsWith("/api/v1/workspace/select")) return json({ ok: true });
      return { status: 404, headers: {}, body: new Uint8Array(0) };
    }),
    openWebSocket: vi.fn(async () => fakeSocket()),
    close: vi.fn(),
  };
  vi.spyOn(attachTunnelModule, "openAccountTunnel").mockResolvedValue({ transport, close: vi.fn() });
  vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({ publicKey: "p", privateKey: "k" });
});

afterEach(async () => {
  const hadOverlay = Boolean((window.history.state as Record<string, unknown> | null)?.ferryxOverlay);
  const popped = hadOverlay
    ? new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, 200);
        window.addEventListener(
          "popstate",
          () => {
            clearTimeout(timer);
            resolve();
          },
          { once: true },
        );
      })
    : null;
  cleanup();
  if (popped) await popped;
  vi.unstubAllGlobals();
  clearStoredAccountSessionToken();
  clearStoredAccountOrigin();
  remoteHostStore.reset();
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

describe("RemoteApp phone home", () => {
  it("opens on the Supervisor tab with the bottom Supervisor | Worktrees tab bar and no retired Inbox", async () => {
    render(<RemoteApp />);
    const home = await screen.findByTestId("mobile-home");
    expect(home).toHaveAttribute("data-home", "panel");
    expect(screen.queryByTestId("mobile-top-bar")).toBeNull();
    expect(screen.getByTestId("phone-home-nav")).toBeInTheDocument();
    expect(screen.queryByTestId("inbox-home")).toBeNull();
    expect(screen.queryByTestId("supervisor-lane-card")).toBeNull();
    expect(screen.queryByTestId("supervisor-home")).toBeNull();
  });

  it("shows the one setup card, not the previous home, while no computer runs the supervisor", async () => {
    render(<RemoteApp />);
    // This machine's snapshot names no supervisor identity and serves no panel route (404).
    const card = await screen.findByTestId("setup-card", undefined, { timeout: 3000 });
    expect(card).toHaveTextContent(/Turn on the supervisor on /);
    for (const section of ["Needs you", "Handling", "Sessions"]) expect(screen.queryByRole("region", { name: section })).toBeNull();
    // The setup card can render from the machine snapshot before the panel fetch is recorded,
    // so this waits for the call instead of asserting on whatever the first paint captured.
    await waitFor(() => expect(supervisorCalls).toContain("GET /api/v1/supervisor"));
  });

  it("turns the supervisor on through the hub start route on the one computer that can run it", async () => {
    // The machine reports a hub that is available but not running.
    hubRunning = false;
    render(<RemoteApp />);
    const card = await screen.findByTestId("setup-card", undefined, { timeout: 3000 });
    await waitFor(() => expect(supervisorCalls).toContain("GET /api/v1/supervisor"));
    await act(async () => fireEvent.click(within(card).getByRole("button", { name: "Turn on" })));
    await waitFor(() => expect(supervisorCalls).toContain("POST /api/v1/supervisor/start"));
  });

  it("opens a discovered worktree from the Worktrees tab into the existing session screen and navigates back", async () => {
    render(<RemoteApp />);
    const wtTab = await screen.findByTestId("phone-panel-start-session");
    act(() => fireEvent.click(wtTab));
    const inline = await screen.findByTestId("remote-worktrees-inline");
    const mainRow = await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });
    expect(within(inline).getByRole("button", { name: "New terminal" })).toBeInTheDocument();
    await act(async () => {
      fireEvent.click(mainRow);
    });
    expect(await screen.findByTestId("phone-session-screen")).toBeInTheDocument();
    expect(screen.getByTestId("mobile-top-bar")).toBeInTheDocument();
    act(() => fireEvent.click(screen.getByTestId("mobile-session-back")));
    const returned = await screen.findByTestId("mobile-home");
    expect(returned).toHaveAttribute("data-destination", "worktrees");
    expect(screen.getByTestId("phone-home-nav")).toBeInTheDocument();
  });

  it("opens the Fleet tab and reads every account computer over its own tunnel", async () => {
    render(<RemoteApp />);
    const fleetTab = await screen.findByTestId("phone-home-nav-fleet");
    act(() => fireEvent.click(fleetTab));
    const home = await screen.findByTestId("mobile-home");
    expect(home).toHaveAttribute("data-destination", "fleet");
    expect(home).toHaveAttribute("data-home", "fleet");
    const host = await screen.findByRole("region", { name: "Studio" });
    // The tunnel serves no resources route here: the computer is never shown as idle.
    await waitFor(() => expect(["update-required", "offline"]).toContain(host.getAttribute("data-host-state")), { timeout: 3000 });
    act(() => fireEvent.click(screen.getByTestId("phone-home-nav-supervisor")));
    expect(await screen.findByTestId("phone-supervisor-home")).toBeInTheDocument();
  });

  it("opens the dev-server preview from the session's actions, showing the companion card on the web", async () => {
    render(<RemoteApp />);
    const wtTab = await screen.findByTestId("phone-panel-start-session");
    act(() => fireEvent.click(wtTab));
    const inline = await screen.findByTestId("remote-worktrees-inline");
    const mainRow = await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });
    await act(async () => {
      fireEvent.click(mainRow);
    });
    await screen.findByTestId("phone-session-screen");
    act(() => fireEvent.click(screen.getByRole("button", { name: "More actions" })));
    const previewAction = await screen.findByTestId("overflow-action-preview");
    act(() => fireEvent.click(previewAction));
    const sheet = await screen.findByTestId("mobile-dev-preview-sheet");
    expect(within(sheet).getByTestId("preview-requires-native")).toHaveAttribute("data-code", "PREVIEW_REQUIRES_NATIVE_COMPANION");
    expect(await within(sheet).findByTestId("preview-cli-command")).toHaveTextContent("ferryx-cli tunnel --host mach-1");
  });

  it("switches to the Worktrees tab and back to Supervisor via the bottom tab bar", async () => {
    render(<RemoteApp />);
    const wtTab = await screen.findByTestId("phone-panel-start-session");
    act(() => fireEvent.click(wtTab));
    const start = await screen.findByTestId("mobile-home");
    expect(start).toHaveAttribute("data-destination", "worktrees");
    act(() => fireEvent.click(screen.getByTestId("phone-home-nav-supervisor")));
    expect(await screen.findByTestId("phone-supervisor-home")).toBeInTheDocument();
    act(() => fireEvent.click(screen.getByTestId("phone-profile-menu")));
    act(() => fireEvent.click(screen.getByTestId("account-open")));
    expect(await screen.findByTestId("account-delete-open")).toBeInTheDocument();
  });

  it("enables New terminal and New worktree on Worktrees home before opening a session", async () => {
    render(<RemoteApp />);
    const wtTab = await screen.findByTestId("phone-panel-start-session");
    act(() => fireEvent.click(wtTab));
    const inline = await screen.findByTestId("remote-worktrees-inline");
    await waitFor(() => requireSidebarRow("ws-1", "main", inline), { timeout: 3000 });

    const newWorktreeBtn = screen.getByRole("button", { name: "New worktree" });
    const newTerminalBtn = within(inline).getByRole("button", { name: "New terminal" });
    expect(newWorktreeBtn).not.toBeDisabled();
    expect(newTerminalBtn).not.toBeDisabled();

    await act(async () => {
      fireEvent.click(newWorktreeBtn);
    });
    const sheet = await screen.findByTestId("new-worktree-sheet");
    fireEvent.change(within(sheet).getByLabelText("Worktree name"), { target: { value: "feat-remote" } });
    await act(async () => {
      fireEvent.click(within(sheet).getByRole("button", { name: "Create worktree" }));
    });
    await waitFor(() => expect(worktreeCreateCalls).toHaveLength(1));
    expect(worktreeCreateCalls[0]).toMatchObject({ workspaceId: "ws-1", worktree: { wsId: "ws-1", slug: "feat-remote" } });

    const backBtn = await screen.findByTestId("mobile-session-back");
    act(() => fireEvent.click(backBtn));
    const returnedInline = await screen.findByTestId("remote-worktrees-inline");
    await act(async () => {
      fireEvent.click(within(returnedInline).getByRole("button", { name: "New terminal" }));
    });
    await waitFor(() => expect(sessionCreateBodies.some((b) => b.workspaceId === "ws-1")).toBe(true));
  });

  it("targets the filtered second computer when creating a worktree or terminal", async () => {
    const origin = window.location.origin;
    const mach2Worktrees: Array<Record<string, unknown>> = [];
    const mach2Sessions: Array<Record<string, unknown>> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.endsWith("/api/account/v1/machines")) {
          return new Response(
            JSON.stringify([
              { machineRecordId: "rec-1", machineId: "mach-1", displayName: "Studio", publicKey: "pub1", attachPublicKey: "ap1", relayOrigin: origin, platform: "darwin", online: true, enrollmentEpoch: "1", lastSeenAt: Date.now() },
              { machineRecordId: "rec-2", machineId: "mach-2", displayName: "Linux Box", publicKey: "pub2", attachPublicKey: "ap2", relayOrigin: origin, platform: "linux", online: true, enrollmentEpoch: "1", lastSeenAt: Date.now() },
            ]),
            { status: 200 },
          );
        }
        if (url.includes("/grants")) {
          const machineId = url.includes("mach-2") ? "mach-2" : "mach-1";
          return new Response(
            JSON.stringify({ grantId: `grant-${machineId}`, machineId, relayOrigin: origin, pairingToken: `pair-${machineId}`, machineAttachPublicKey: "ap", grantScope: "machine", expiresAt: Date.now() + 600_000 }),
            { status: 200 },
          );
        }
        if (url.endsWith("/api/v1/attach/session")) return new Response(JSON.stringify({ sessionId: "alloc-2" }), { status: 200 });
        return new Response("Not Found", { status: 404 });
      }),
    );

    const makeTransport = (machineId: string, wsId: string, label: string): TunnelTransport => ({
      fetchLike: vi.fn(async (path: string, init?: FetchLikeInit): Promise<TunnelResponse> => {
        if (path.startsWith("/api/v1/pair/exchange")) return json({ token: `dev-${machineId}`, device: { id: "dev-1", name: "Phone" }, machineId, displayName: label });
        if (path.startsWith("/api/v1/supervisor")) return json({ ...SUPERVISOR, hub: { available: true, running: machineId === "mach-1" } });
        if (path.startsWith("/api/v1/workspace/projects")) {
          return json({ revision: 1, completeness: "complete", projects: [{ workspaceId: wsId, repoRoot: `/Users/dev/${wsId}`, availability: "ready", revision: 1 }], unavailableWorkspaceIds: [] });
        }
        if (path.startsWith("/api/v1/workspace/worktrees?workspaceId=")) {
          return json({ revision: 1, worktrees: [{ workspaceId: wsId, identity: { wsId, slug: "main" }, path: `/Users/dev/${wsId}`, head: "h1", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null, managed: false }] });
        }
        if (path === "/api/v1/workspace/worktrees" && (init?.method ?? "GET").toUpperCase() === "POST") {
          const parsed = typeof init?.body === "string" ? JSON.parse(init.body) : {};
          if (machineId === "mach-2") mach2Worktrees.push(parsed);
          return json({ ok: true });
        }
        if (path.startsWith("/api/v1/workspace/state")) return json({ projects: [{ workspaceId: wsId, repoRoot: `/Users/dev/${wsId}`, worktrees: [{ slug: "main", label: "main" }] }], activeContext: { workspaceId: wsId, worktreeSlug: "main", worktreeLabel: "main", sessionId: `term-${machineId}`, activeTerminal: { sessionId: `term-${machineId}`, title: "claude", running: true } }, sessions: [{ ...SESSION, sessionId: `term-${machineId}`, workspaceId: wsId, target: { machineId, sessionId: `term-${machineId}`, daemonEpoch: "1" } }] });
        if (path.startsWith("/api/v1/sessions")) {
          if ((init?.method ?? "GET").toUpperCase() === "POST") {
            const parsed = typeof init?.body === "string" ? JSON.parse(init.body) : {};
            if (machineId === "mach-2") mach2Sessions.push(parsed);
            return json({ ...SESSION, sessionId: `new-${machineId}`, workspaceId: parsed.workspaceId ?? wsId, worktree: parsed.worktree ?? { wsId, slug: "main" }, target: { machineId, sessionId: `new-${machineId}`, daemonEpoch: "1" } });
          }
          return json({ revision: "1", completeness: "complete", sessions: [{ ...SESSION, sessionId: `term-${machineId}`, workspaceId: wsId, target: { machineId, sessionId: `term-${machineId}`, daemonEpoch: "1" } }] });
        }
        return { status: 404, headers: {}, body: new Uint8Array(0) };
      }),
      openWebSocket: vi.fn(async () => fakeSocket()),
      close: vi.fn(),
    });

    vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async (opts) => {
      const isMach2 = opts.machineId === "mach-2";
      return { transport: makeTransport(opts.machineId, isMach2 ? "ws-2" : "ws-1", isMach2 ? "Linux Box" : "Studio"), close: vi.fn() };
    });

    render(<RemoteApp />);
    const wtTab = await screen.findByTestId("phone-panel-start-session");
    act(() => fireEvent.click(wtTab));
    const inline = await screen.findByTestId("remote-worktrees-inline");
    await waitFor(() => requireSidebarRow("ws-2", "main", inline), { timeout: 3000 });

    const linuxChip = await within(inline).findByRole("tab", { name: /Linux Box/ });
    act(() => fireEvent.click(linuxChip));

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "New worktree" }));
    });
    const sheet = await screen.findByTestId("new-worktree-sheet");
    fireEvent.change(within(sheet).getByLabelText("Worktree name"), { target: { value: "feat-linux" } });
    await act(async () => {
      fireEvent.click(within(sheet).getByRole("button", { name: "Create worktree" }));
    });
    await waitFor(() => expect(mach2Worktrees).toHaveLength(1));
    expect(mach2Worktrees[0]).toMatchObject({ workspaceId: "ws-2", worktree: { wsId: "ws-2", slug: "feat-linux" } });

    const backBtn = await screen.findByTestId("mobile-session-back");
    act(() => fireEvent.click(backBtn));
    const returnedInline = await screen.findByTestId("remote-worktrees-inline");
    const linuxChip2 = await within(returnedInline).findByRole("tab", { name: /Linux Box/ });
    act(() => fireEvent.click(linuxChip2));
    await act(async () => {
      fireEvent.click(within(returnedInline).getByRole("button", { name: "New terminal" }));
    });
    await waitFor(() => expect(mach2Sessions.some((b) => b.workspaceId === "ws-2")).toBe(true));
  });
});
