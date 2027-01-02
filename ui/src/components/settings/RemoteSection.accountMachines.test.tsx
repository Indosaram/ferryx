import "@testing-library/jest-dom/vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { RemoteSection } from "./RemoteSection";
import { createRemoteHostStore, remoteHostKey } from "../../state/remoteHostStore";
import { createPairedHostInventory, DEFAULT_RELAY_ORIGIN, type HostView, type PairedHostCommands } from "../../lib/pairedHostInventory";
import { resetSshHostsCache, type SshHost } from "../../lib/sshHosts";
import { resetTailscaleDiscoveryForTests } from "../../lib/tailscaleDiscovery";
import type { AccountMachineView } from "../../remote/accountSession";

const { isTauriMock, invokeMock } = vi.hoisted(() => ({
  isTauriMock: vi.fn(() => true),
  invokeMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  isTauri: () => isTauriMock(),
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));

vi.mock("../../lib/accountPairing", () => ({
  adoptAccountSession: vi.fn(async () => undefined),
  adoptAccountSessionWithReport: vi.fn(async () => null),
}));

vi.mock("./RemoteAccessSection", () => ({
  RemoteAccessSection: () => <div data-testid="remote-access-section" />,
}));

const DAY_SECS = 24 * 60 * 60;
const nowSecs = () => Math.floor(Date.now() / 1000);

function accountMachine(machineId: string, displayName: string, online: boolean, lastSeenAt: number): AccountMachineView {
  return {
    machineRecordId: `rec-${machineId}`,
    machineId,
    displayName,
    publicKey: "pub",
    attachPublicKey: "att",
    relayOrigin: DEFAULT_RELAY_ORIGIN,
    platform: "linux",
    online,
    enrollmentEpoch: "1",
    lastSeenAt,
  };
}

function hostView(machineId: string, displayLabel: string, online: boolean): HostView {
  return {
    hostId: remoteHostKey(DEFAULT_RELAY_ORIGIN, machineId),
    machineId,
    relayOrigin: DEFAULT_RELAY_ORIGIN,
    displayLabel,
    grantScope: "machine",
    generation: "1",
    authStatus: "paired",
    online,
  };
}

function sshAlias(id: string, label: string): SshHost {
  return { id, label, hostname: "100.64.0.5", username: id, port: 22, source: "manual", authMethod: "agent", disabled: false };
}

/** The real account shape: one computer reached as three SSH logins plus its paired entry. */
const aliases = [sshAlias("ssh-win", "maho-win"), sshAlias("ssh-scalper", "maho-scalper"), sshAlias("ssh-steam", "maho-steam")];
const oldBoxHostId = remoteHostKey(DEFAULT_RELAY_ORIGIN, "old-box");

function fixtureMachines(): AccountMachineView[] {
  return [
    accountMachine("maho-win", "maho-win", true, nowSecs()),
    accountMachine("old-box", "old-box", false, nowSecs() - 20 * DAY_SECS),
    accountMachine("this-box", "this-box", false, nowSecs() - 60),
    accountMachine("live-box", "live-box", true, nowSecs()),
  ];
}

function createInventory() {
  const store = createRemoteHostStore();
  let views = [hostView("maho-win", "maho-win", true), hostView("old-box", "old-box", false)];
  const commands: PairedHostCommands = {
    list: vi.fn(async () => views),
    capabilities: vi.fn().mockResolvedValue({ pairedHostInventoryV1: true, pairedDaemonProxyV1: true }),
    forget: vi.fn(async ({ hostId }: { hostId: string }) => {
      views = views.filter((view) => view.hostId !== hostId);
    }),
    migrate: vi.fn(),
    read: vi.fn(),
  };
  return { store, commands, inventory: createPairedHostInventory(store, commands) };
}

const jsonResponse = (payload: unknown, status = 200) =>
  new Response(JSON.stringify(payload), { status, headers: { "Content-Type": "application/json" } });

/** Account server fake: serves the machine list and records every revoke. */
function stubAccount(revokeResponse: () => Response) {
  let machines = fixtureMachines();
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    const revoke = url.match(/\/api\/account\/v1\/machines\/([^/]+)\/revoke$/);
    if (revoke && init?.method === "POST") {
      const response = revokeResponse();
      if (response.ok) machines = machines.filter((m) => m.machineRecordId !== decodeURIComponent(revoke[1]));
      return response;
    }
    if (url.endsWith("/api/account/v1/machines")) return jsonResponse(machines);
    if (url.endsWith("/api/account/v1/machine-requests")) return jsonResponse([]);
    return jsonResponse({ code: "NOT_FOUND", message: url }, 404);
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

function mockIpc(enrollment: () => Promise<unknown>) {
  invokeMock.mockImplementation(async (command: string) => {
    if (command === "cmd_ssh_list_hosts") return aliases;
    if (command === "cmd_agent_integration_get") return { enabled: true };
    if (command === "cmd_ssh_sync_tailscale") return { hosts: [], targets: [] };
    if (command === "cmd_account_enrollment_status") return enrollment();
    return undefined;
  });
}

const enrolledAsThisBox = async () => ({
  enrolled: true,
  accountOrigin: DEFAULT_RELAY_ORIGIN,
  enrolledAt: 1,
  machineRecordId: "rec-this-box",
});

async function renderSection() {
  const setup = createInventory();
  await setup.inventory.refresh();
  await act(async () => {
    render(<RemoteSection store={setup.store} inventory={setup.inventory} accountOrigin={DEFAULT_RELAY_ORIGIN} accountSessionToken="tok" />);
  });
  await screen.findByText("live-box");
  return setup;
}

async function menuItems(label: string): Promise<string[]> {
  const trigger = screen.getByRole("button", { name: `More actions for ${label}` });
  trigger.focus();
  fireEvent.keyDown(trigger, { key: "Enter" });
  const items = (await screen.findAllByRole("menuitem")).map((item) => item.textContent ?? "");
  fireEvent.keyDown(document.activeElement ?? document.body, { key: "Escape" });
  await waitFor(() => expect(screen.queryByRole("menu")).toBeNull());
  return items;
}

async function chooseMenuItem(label: string, item: string) {
  const trigger = screen.getByRole("button", { name: `More actions for ${label}` });
  trigger.focus();
  fireEvent.keyDown(trigger, { key: "Enter" });
  const menuItem = await screen.findByRole("menuitem", { name: item });
  await act(async () => { fireEvent.click(menuItem); });
}

function expandStaleGroup() {
  fireEvent.click(screen.getByRole("button", { name: /Offline 14\+ days \(1\)/ }));
}

function revokeCalls(fetchMock: ReturnType<typeof stubAccount>) {
  return fetchMock.mock.calls.filter(([input]) => String(input).endsWith("/revoke"));
}

describe("RemoteSection account machines", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resetSshHostsCache();
    resetTailscaleDiscoveryForTests();
    localStorage.clear();
    isTauriMock.mockReturnValue(true);
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    resetTailscaleDiscoveryForTests();
  });

  it("lists one row per computer with its SSH logins nested and long-offline machines collapsed", async () => {
    mockIpc(enrolledAsThisBox);
    stubAccount(() => new Response(null, { status: 204 }));
    await renderSection();

    const machines = screen.getByRole("list", { name: "Remote machines" });
    const nested = within(machines).getByRole("list", { name: "SSH logins for maho-win" });
    expect(within(nested).getAllByRole("listitem").map((row) => row.getAttribute("data-machine-id"))).toEqual([
      "ssh:ssh-win", "ssh:ssh-scalper", "ssh:ssh-steam",
    ]);
    expect(within(screen.getByRole("region", { name: "My machines" })).getByText("4 machines")).toBeInTheDocument();
    expect(within(machines).queryByText("old-box")).toBeNull();
    const thisRow = within(machines).getByText("this-box").closest("[data-machine-id]") as HTMLElement;
    expect(within(thisRow).getByTestId("machine-last-seen")).toBeInTheDocument();
    const liveRow = within(machines).getByText("live-box").closest("[data-machine-id]") as HTMLElement;
    expect(within(liveRow).queryByTestId("machine-last-seen")).toBeNull();

    const stale = screen.getByRole("button", { name: /Offline 14\+ days \(1\)/ });
    expect(stale).toHaveAttribute("aria-expanded", "false");
    expandStaleGroup();
    const staleList = screen.getByRole("list", { name: "Machines offline 14+ days" });
    expect(within(staleList).getByText("old-box")).toBeInTheDocument();
    expect(within(staleList).getByTestId("machine-last-seen")).toBeInTheDocument();
  });

  it("removes an offline account machine after confirmation and drops its paired row", async () => {
    mockIpc(enrolledAsThisBox);
    const fetchMock = stubAccount(() => new Response(null, { status: 204 }));
    const { commands } = await renderSection();
    expandStaleGroup();

    await chooseMenuItem("old-box", "Remove from account…");
    expect(screen.getByRole("group", { name: "Confirm account removal" })).toBeInTheDocument();
    expect(revokeCalls(fetchMock)).toHaveLength(0);

    fireEvent.click(screen.getByRole("button", { name: "Cancel account removal" }));
    expect(screen.queryByRole("group", { name: "Confirm account removal" })).toBeNull();
    expect(revokeCalls(fetchMock)).toHaveLength(0);

    fireEvent.click(screen.getByRole("button", { name: "Remove old-box from account" }));
    expect(screen.getByRole("group", { name: "Confirm account removal" })).toBeInTheDocument();
    expect(revokeCalls(fetchMock)).toHaveLength(0);

    const listsBefore = fetchMock.mock.calls.filter(([input]) => String(input).endsWith("/api/account/v1/machines")).length;
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Confirm remove old-box from account" })); });

    const [[url, init]] = revokeCalls(fetchMock);
    expect(String(url)).toBe(`${DEFAULT_RELAY_ORIGIN}/api/account/v1/machines/rec-old-box/revoke`);
    expect((init as RequestInit).method).toBe("POST");
    expect(new Headers((init as RequestInit).headers).get("Authorization")).toBe("Bearer tok");
    expect(commands.forget).toHaveBeenCalledWith({ hostId: oldBoxHostId, generation: "1" });
    expect(fetchMock.mock.calls.filter(([input]) => String(input).endsWith("/api/account/v1/machines")).length).toBeGreaterThan(listsBefore);
    await waitFor(() => expect(screen.queryByText("old-box")).toBeNull());
    expect(screen.queryByRole("button", { name: /Offline 14\+ days/ })).toBeNull();
  });

  it("offers no removal for an online machine or for this machine", async () => {
    mockIpc(enrolledAsThisBox);
    stubAccount(() => new Response(null, { status: 204 }));
    await renderSection();

    expect(await menuItems("live-box")).not.toContain("Remove from account…");
    expect(await menuItems("this-box")).not.toContain("Remove from account…");

    fireEvent.click(screen.getByRole("button", { name: "Details for live-box" }));
    expect(within(screen.getByRole("dialog")).queryByRole("button", { name: /from account/ })).toBeNull();
  });

  it("hides removal while this machine's enrollment cannot be read", async () => {
    mockIpc(async () => { throw { code: "INTERNAL", message: "daemon unavailable" }; });
    stubAccount(() => new Response(null, { status: 204 }));
    await renderSection();
    expandStaleGroup();

    expect(await menuItems("old-box")).not.toContain("Remove from account…");
  });

  it("offers removal on every offline record when this machine is not enrolled", async () => {
    mockIpc(async () => ({ enrolled: false, accountOrigin: null, enrolledAt: null, machineRecordId: null }));
    stubAccount(() => new Response(null, { status: 204 }));
    await renderSection();

    expect(await menuItems("this-box")).toContain("Remove from account…");
  });

  it("keeps the row and shows the account's error when the revoke fails", async () => {
    mockIpc(enrolledAsThisBox);
    const fetchMock = stubAccount(() => jsonResponse({ code: "MACHINE_NOT_FOUND", message: "no such machine on this account" }, 404));
    const { commands } = await renderSection();
    expandStaleGroup();

    await chooseMenuItem("old-box", "Remove from account…");
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Confirm remove old-box from account" })); });

    expect(revokeCalls(fetchMock)).toHaveLength(1);
    const drawerError = within(screen.getByRole("dialog")).getByTestId("machine-drawer-error");
    expect(drawerError).toHaveTextContent("Couldn't remove this computer from your account.");
    expect(drawerError.querySelector("span")).not.toHaveTextContent("no such machine on this account");
    expect(within(drawerError).getByTestId("error-detail")).toHaveTextContent("no such machine on this account");
    expect(drawerError).toHaveAttribute("data-error-kind", "MACHINE_NOT_FOUND");
    expect(commands.forget).not.toHaveBeenCalled();
    fireEvent.keyDown(document.activeElement ?? document.body, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(within(screen.getByRole("list", { name: "Machines offline 14+ days" })).getByText("old-box")).toBeInTheDocument();
  });
});
