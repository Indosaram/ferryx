// Phone worktree delete: a managed row's Delete opens a confirm sheet that reads the worktree's
// status, sends DELETE /api/v1/workspace/worktrees through the machine's link, and refetches the
// list. The computer refuses dirty or busy worktrees, so the sheet never sends a delete it knows
// will be refused and keeps the row when the computer says no.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { RemoteApp } from "./RemoteApp";
import { openWorkspacePicker } from "./home/phoneHomeTestUtils";
import { querySidebarRow, requireSidebarRow, sidebarBody, SIDEBAR_PATH, type FixtureWorktree } from "./remoteSidebarTestUtils";
import { clearStoredAccountSessionToken, storeAccountSessionToken } from "./accountSession";
import * as accountSessionModule from "./accountSession";
import * as attachTunnelModule from "./attachTunnel";
import * as accountAttachModule from "./accountAttach";
import type { FetchLikeInit, TunnelResponse, TunnelTransport, TunnelWebSocket } from "./attachTunnel";
import { remoteHostStore } from "../state/remoteHostStore";

vi.mock("./RemoteTerminal", () => ({
  RemoteTerminal: () => <div data-testid="remote-terminal" />,
}));

const MACHINE = "mach-a";
const WS = "ws-a";
const ROOT: FixtureWorktree = { workspaceId: WS, slug: null, label: "ferryx" };
const FEATURE: FixtureWorktree = { workspaceId: WS, slug: "feat", label: "feat" };
const READY = { revision: "7", dirtyFiles: [], dirtyCount: 0, branchDeletion: { merged: true }, locked: null, prunable: null, liveSessionIds: [] };

type Reply = { status: number; body: unknown };
type Request = { method: string; path: string; body: string | null };

function respond(value: unknown, status = 200): TunnelResponse {
  return { status, headers: { "content-type": "application/json" }, body: new TextEncoder().encode(JSON.stringify(value)) };
}

class IdleSocket implements TunnelWebSocket {
  readyState = 1;
  binaryType = "arraybuffer";
  onopen = null;
  onmessage = null;
  onerror = null;
  onclose = null;
  send() {}
  close() {
    this.readyState = 3;
  }
}

/** One machine whose worktree routes answer from `status` and `remove`; a 2xx delete drops the row. */
function mountMachine(options: { status: Reply; remove?: Reply; feature?: FixtureWorktree; capabilities?: readonly string[] }) {
  const feature = options.feature ?? FEATURE;
  let rows: FixtureWorktree[] = [ROOT, feature];
  const requests: Request[] = [];
  const decode = (body: FetchLikeInit["body"]) =>
    body === undefined ? null : typeof body === "string" ? body : new TextDecoder().decode(body);
  const transport = (): TunnelTransport => ({
    fetchLike: vi.fn(async (path: string, init?: FetchLikeInit): Promise<TunnelResponse> => {
      const method = init?.method ?? "GET";
      requests.push({ method, path, body: decode(init?.body) });
      if (path.startsWith("/api/v1/pair/exchange")) {
        return respond({ token: "token-a", device: { id: "dev", name: "Phone" }, machineId: MACHINE });
      }
      if (path === SIDEBAR_PATH) {
        return { status: 200, headers: { "content-type": "application/json" }, body: new TextEncoder().encode(sidebarBody(rows)) };
      }
      if (path === "/api/v1/capabilities" && options.capabilities) return respond({ capabilities: options.capabilities });
      if (path === "/api/v1/workspace/worktrees/lane" && method === "POST") {
        return respond({ row: { worktreeKey: `w:${WS}/feat`, effectiveState: "settled", revision: 1, pinnedTabs: [] }, stale: false });
      }
      if (path.startsWith("/api/v1/workspace/worktrees/status?")) return respond(options.status.body, options.status.status);
      if (path === "/api/v1/workspace/worktrees" && method === "DELETE") {
        const reply = options.remove ?? { status: 204, body: null };
        if (reply.status >= 200 && reply.status < 300) rows = rows.filter((row) => row !== feature);
        return reply.body === null ? { status: reply.status, headers: {}, body: new Uint8Array(0) } : respond(reply.body, reply.status);
      }
      if (path === "/api/v1/workspace/projects") {
        return respond({
          revision: "1", completeness: "complete", unavailableWorkspaceIds: [],
          projects: [{ workspaceId: WS, repoRoot: `/srv/${WS}`, availability: "ready", revision: "1" }],
        });
      }
      if (path === "/api/v1/sessions" && method === "GET") return respond({ revision: "1", completeness: "complete", sessions: [] });
      return { status: 404, headers: {}, body: new Uint8Array(0) };
    }),
    openWebSocket: vi.fn(async () => new IdleSocket()),
    close: () => {},
  }) as unknown as TunnelTransport;
  const open = () => {
    const link = transport();
    return { transport: link, close: link.close };
  };

  storeAccountSessionToken("delete-account-token", window.location.origin);
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
    const url = typeof input === "string" ? input : input.toString();
    if (url.endsWith("/api/account/v1/machines")) {
      return new Response(JSON.stringify([{
        machineRecordId: `rec-${MACHINE}`, machineId: MACHINE, displayName: "Home Mac",
        publicKey: "pk", attachPublicKey: "apk", relayOrigin: window.location.origin, platform: "macos",
        online: true, enrollmentEpoch: "1", lastSeenAt: Date.now(),
      }]), { status: 200 });
    }
    if (url.includes(`/machines/rec-${MACHINE}/grants`)) {
      return new Response(JSON.stringify({
        grantId: "grant-a", machineId: MACHINE, relayOrigin: window.location.origin, pairingToken: "pairing-token",
        machineAttachPublicKey: "machine-attach-key", grantScope: "machine", expiresAt: Date.now() + 600_000,
      }), { status: 200 });
    }
    if (url.endsWith("/api/v1/attach/session")) return new Response(JSON.stringify({ sessionId: "alloc" }), { status: 200 });
    return new Response("Not Found", { status: 404 });
  }));
  vi.stubGlobal("WebSocket", IdleSocket);
  vi.spyOn(accountAttachModule, "getOrCreateAttachKey").mockResolvedValue({ publicKey: "initiator-pk", privateKey: "initiator-sk" });
  vi.spyOn(accountSessionModule, "openTunnel").mockImplementation(async () => open());
  vi.spyOn(attachTunnelModule, "openAccountTunnel").mockImplementation(async () => open());
  render(<RemoteApp />);
  return {
    requests,
    deletes: () => requests.filter((request) => request.method === "DELETE"),
    sidebarReads: () => requests.filter((request) => request.path === SIDEBAR_PATH).length,
    listReads: () => requests.filter((request) => request.method === "GET" && request.path.startsWith("/api/v1/workspace/worktrees?")).length,
  };
}

function rowElement(slug: string | null): HTMLElement {
  const select = requireSidebarRow(WS, slug);
  const row = select.closest<HTMLElement>('[data-testid="remote-sidebar-row"]');
  if (!row) throw new Error("row container missing");
  return row;
}

async function openDeleteSheet(): Promise<HTMLElement> {
  const picker = await openWorkspacePicker({ timeout: 5000 });
  await waitFor(() => requireSidebarRow(WS, "feat", picker), { timeout: 5000 });
  await act(async () => {
    // The phone list keeps rows free of inline actions: delete is the row's long-press (context) menu.
    fireEvent.contextMenu(rowElement("feat"));
  });
  fireEvent.click(await screen.findByTestId("remote-worktree-action-delete"));
  return screen.findByTestId("delete-worktree-sheet");
}

describe("phone worktree delete", () => {
  beforeEach(() => {
    clearStoredAccountSessionToken();
    localStorage.clear();
    sessionStorage.clear();
    remoteHostStore.reset();
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    clearStoredAccountSessionToken();
    localStorage.clear();
    remoteHostStore.reset();
  });

  it("offers Delete only on managed worktrees, never the main checkout", async () => {
    mountMachine({ status: { status: 200, body: READY } });
    const picker = await openWorkspacePicker({ timeout: 5000 });
    await waitFor(() => requireSidebarRow(WS, "feat", picker), { timeout: 5000 });
    await act(async () => {
      fireEvent.contextMenu(rowElement(null));
    });
    const main = await screen.findByTestId("remote-worktree-actions-sheet");
    expect(within(main).queryByTestId("remote-worktree-action-delete")).toBeNull();
    cleanup();
    mountMachine({ status: { status: 200, body: READY } });
    expect(await openDeleteSheet()).toBeInTheDocument();
  }, 20000);

  it("offers no lane or reset actions on a computer that does not advertise them", async () => {
    mountMachine({ status: { status: 200, body: READY } });
    const picker = await openWorkspacePicker({ timeout: 5000 });
    await waitFor(() => requireSidebarRow(WS, "feat", picker), { timeout: 5000 });
    await act(async () => {
      fireEvent.contextMenu(rowElement("feat"));
    });
    const actions = await screen.findByTestId("remote-worktree-actions-sheet");
    expect(within(actions).queryByTestId("remote-worktree-action-lane-settle")).toBeNull();
    expect(within(actions).queryByTestId("remote-worktree-action-reset-agent-state")).toBeNull();
  }, 20000);

  it("settles a row through the lane route and hides it from the list", async () => {
    const machine = mountMachine({ status: { status: 200, body: READY }, capabilities: ["worktreeLaneActionsV1"] });
    const picker = await openWorkspacePicker({ timeout: 5000 });
    await waitFor(() => requireSidebarRow(WS, "feat", picker), { timeout: 5000 });
    await act(async () => {
      fireEvent.contextMenu(rowElement("feat"));
    });
    fireEvent.click(await screen.findByTestId("remote-worktree-action-lane-settle"));
    await waitFor(() => expect(querySidebarRow(WS, "feat")).toBeNull());
    expect(machine.requests.some((request) => request.path === "/api/v1/workspace/worktrees/lane")).toBe(false);
    // A backgrounded phone writes what is waiting instead of trusting its timer.
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    fireEvent(document, new Event("visibilitychange"));
    await waitFor(() => expect(machine.requests.some((request) => request.path === "/api/v1/workspace/worktrees/lane")).toBe(true));
    const write = machine.requests.find((request) => request.path === "/api/v1/workspace/worktrees/lane");
    expect(JSON.parse(write?.body ?? "null")).toMatchObject({ worktreeKey: `w:${WS}/feat`, workspaceId: WS, action: "settle" });
  }, 20000);

  it("deletes a clean worktree with the branch kept by default and refreshes the list", async () => {
    const machine = mountMachine({ status: { status: 200, body: READY } });
    const sheet = await openDeleteSheet();
    const confirm = within(sheet).getByTestId("delete-worktree-confirm");
    await waitFor(() => expect(confirm).toBeEnabled());
    expect(within(sheet).getByRole("checkbox", { name: /Also delete its branch/ })).not.toBeChecked();
    const statusRead = machine.requests.find((request) => request.path.startsWith("/api/v1/workspace/worktrees/status?"));
    expect(new URLSearchParams(statusRead?.path.split("?")[1])).toEqual(new URLSearchParams({ workspaceId: WS, wsId: WS, slug: "feat" }));
    const readsBefore = machine.sidebarReads();
    const listReadsBefore = machine.listReads();

    await act(async () => {
      fireEvent.click(confirm);
    });

    await waitFor(() => expect(machine.deletes()).toHaveLength(1));
    const body = JSON.parse(machine.deletes()[0].body ?? "null") as Record<string, unknown>;
    expect(body).toEqual({
      requestId: expect.stringMatching(/^[0-9a-f-]{36}$/),
      workspaceId: WS,
      worktree: { wsId: WS, slug: "feat" },
      deleteBranch: false,
      expectedRevision: "7",
    });
    await waitFor(() => expect(machine.sidebarReads()).toBeGreaterThan(readsBefore));
    // The account computer's own listing is re-read too, so its row does not wait for a reload.
    await waitFor(() => expect(machine.listReads()).toBeGreaterThan(listReadsBefore));
    await waitFor(() => expect(querySidebarRow(WS, "feat")).toBeNull());
    expect(querySidebarRow(WS, null)).not.toBeNull();
  }, 20000);

  it("deletes by the plain wsId when the row's lifecycle key names its machine", async () => {
    // Key format 2 publishes `w:<machineId>~<wsId>/<slug>`; the computer deletes by its own wsId.
    const machine = mountMachine({ status: { status: 200, body: READY }, feature: { ...FEATURE, machineId: MACHINE } });
    const sheet = await openDeleteSheet();
    const confirm = within(sheet).getByTestId("delete-worktree-confirm");
    await waitFor(() => expect(confirm).toBeEnabled());
    const statusRead = machine.requests.find((request) => request.path.startsWith("/api/v1/workspace/worktrees/status?"));
    expect(new URLSearchParams(statusRead?.path.split("?")[1])).toEqual(new URLSearchParams({ workspaceId: WS, wsId: WS, slug: "feat" }));
    await act(async () => {
      fireEvent.click(confirm);
    });
    await waitFor(() => expect(machine.deletes()).toHaveLength(1));
    expect(JSON.parse(machine.deletes()[0].body ?? "null")).toMatchObject({ workspaceId: WS, worktree: { wsId: WS, slug: "feat" } });
  }, 20000);

  it("sends deleteBranch only when the person opts in", async () => {
    const machine = mountMachine({ status: { status: 200, body: READY } });
    const sheet = await openDeleteSheet();
    const confirm = within(sheet).getByTestId("delete-worktree-confirm");
    await waitFor(() => expect(confirm).toBeEnabled());
    fireEvent.click(within(sheet).getByRole("checkbox", { name: /Also delete its branch/ }));
    await act(async () => {
      fireEvent.click(confirm);
    });
    await waitFor(() => expect(machine.deletes()).toHaveLength(1));
    expect(JSON.parse(machine.deletes()[0].body ?? "null")).toMatchObject({ deleteBranch: true });
  }, 20000);

  it("does not send a delete for a worktree with uncommitted changes", async () => {
    const machine = mountMachine({ status: { status: 200, body: { ...READY, dirtyCount: 2 } } });
    const sheet = await openDeleteSheet();
    expect(await within(sheet).findByTestId("delete-worktree-dirty")).toHaveTextContent("2 files have uncommitted changes");
    const confirm = within(sheet).getByTestId("delete-worktree-confirm");
    expect(confirm).toBeDisabled();
    fireEvent.click(confirm);
    expect(machine.deletes()).toHaveLength(0);
    expect(querySidebarRow(WS, "feat")).not.toBeNull();
  }, 20000);

  it("keeps the branch option off when the branch has unmerged commits", async () => {
    mountMachine({ status: { status: 200, body: { ...READY, branchDeletion: { merged: false } } } });
    const sheet = await openDeleteSheet();
    const branch = await within(sheet).findByRole("checkbox", { name: /Also delete its branch/ });
    await waitFor(() => expect(branch).toBeDisabled());
    expect(sheet).toHaveTextContent("The branch has unmerged commits, so it is kept.");
  }, 20000);

  it("shows readable copy for WORKTREE_BUSY and leaves the row in place", async () => {
    const machine = mountMachine({
      // A phone-paired device is refused the status read; the delete still goes to the computer.
      status: { status: 403, body: { error: { code: "MACHINE_ACCESS_REQUIRED", message: "", details: {} } } },
      remove: { status: 409, body: { error: { code: "WORKTREE_BUSY", message: "busy", details: {} } } },
    });
    const sheet = await openDeleteSheet();
    const confirm = within(sheet).getByTestId("delete-worktree-confirm");
    await waitFor(() => expect(confirm).toBeEnabled());
    await act(async () => {
      fireEvent.click(confirm);
    });

    expect(await within(sheet).findByRole("alert")).toHaveTextContent(
      "A terminal is still open in this worktree. Close its terminals, then try again.",
    );
    const body = JSON.parse(machine.deletes()[0].body ?? "null") as Record<string, unknown>;
    expect(body).not.toHaveProperty("expectedRevision");
    expect(screen.getByTestId("delete-worktree-sheet")).toBeInTheDocument();
    expect(querySidebarRow(WS, "feat")).not.toBeNull();
  }, 20000);
});
