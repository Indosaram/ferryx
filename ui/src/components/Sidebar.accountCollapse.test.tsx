import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { useEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { desktopAccountProjectIdentityDependencies, type AccountProjectEntry } from "../lib/accountProjectIdentity";
import { createAccountSidebarSync, type AccountSidebarAccount, type AccountSidebarSync } from "../lib/accountSidebarSync";
import { getAccountSidebarView, setAccountSidebarView, type AccountSidebarView } from "../lib/accountSidebarView";
import { useAccountProjects } from "../lib/useAccountProjects";
import { saveSidebarShowWorktrees, useSidebarShowWorktrees } from "../lib/generalSettings";
import { groupProjects } from "../lib/projectGrouping";
import {
  accountSidebarCollapseOverridesStorageKey,
  SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY,
  SIDEBAR_SHOW_WORKTREES_STORAGE_KEY,
} from "../lib/storageKeys";
import type { RegisteredProject } from "../lib/tauri";
import type { Worktree } from "../lib/types";
import { clearStoredAccountSessionToken, storeAccountSessionToken, type AccountSidebarDocument, type AccountSidebarState } from "../remote/accountSession";
import { remoteHostStore } from "../state/remoteHostStore";
import { memoryStorage } from "../test/memoryStorage";
import { AIR_MACHINE, AIR_ROOT, PRO_MACHINE, PRO_ROOT, airViewer, proViewer, type MachineViewer } from "../test/twoMachineSidebar";
import { Sidebar } from "./Sidebar";

const ACCOUNT: AccountSidebarAccount = { accountOrigin: "https://account.test", sessionToken: "token", accountId: "acct" };
const AIR_KEY = `${AIR_MACHINE}/ferryx`;
const PRO_KEY = `${PRO_MACHINE}/ferryx-pro`;

const entry = (machineId: string, workspaceId: string): AccountProjectEntry => ({
  key: `${machineId}/${workspaceId}`, machineId, workspaceId, label: workspaceId,
});
const doc = (...projects: AccountProjectEntry[]): AccountSidebarDocument => ({
  schemaVersion: 1, projects, collapsedKeys: [], showWorktrees: null, importedMachines: [AIR_MACHINE, PRO_MACHINE],
});

function reply(status: number, body: unknown): Response {
  return { ok: status >= 200 && status < 300, status, json: async () => JSON.parse(JSON.stringify(body)) } as unknown as Response;
}

/** The account server's sidebar routes: a GET naming the current revision parks until a write. */
function createServer(document: AccountSidebarDocument) {
  const parked = new Set<() => void>();
  const server = { revision: 1, document, methods: [] as string[] };
  const state = (): AccountSidebarState => ({ revision: server.revision, document: server.document });
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const method = init?.method ?? "GET";
    server.methods.push(method);
    if (method === "PUT") {
      const body = JSON.parse(String(init?.body));
      if (body.expectedRevision !== server.revision) {
        return reply(409, { code: "SIDEBAR_CONFLICT", message: "conflict", details: { current: state() } });
      }
      server.revision += 1;
      server.document = body.document;
      for (const wake of [...parked]) wake();
      return reply(200, state());
    }
    const after = new URL(String(input)).searchParams.get("afterRevision");
    if (after === null || Number(after) !== server.revision) return reply(200, state());
    return new Promise<Response>((resolve, reject) => {
      const wake = () => {
        parked.delete(wake);
        resolve(reply(200, state()));
      };
      parked.add(wake);
      init?.signal?.addEventListener("abort", () => {
        parked.delete(wake);
        reject(new DOMException("The operation was aborted.", "AbortError"));
      }, { once: true });
    });
  }));
  return { get document() { return server.document; }, methods: server.methods, puts: () => server.methods.filter((method) => method === "PUT").length };
}

const opened: AccountSidebarSync[] = [];

/** One desktop of the account: its own sync store, and its own key for each project it shows. */
function machine(viewer: MachineViewer, keys: Record<string, string>) {
  const sync = createAccountSidebarSync({
    currentAccount: () => ACCOUNT, self: viewer.self, storage: memoryStorage(), events: new EventTarget(),
    locks: null, isPrimaryWindow: () => true, random: () => 0.5,
  });
  opened.push(sync);
  const view: AccountSidebarView = {
    accountId: ACCOUNT.accountId, sync, keyOf: (project) => keys[project.workspaceId] ?? null, apply: (intent) => sync.apply(intent),
  };
  return { viewer, sync, view };
}

type SidebarOptions = {
  projects: RegisteredProject[];
  activeProjectId: string;
  worktrees?: Worktree[];
  inactiveProjectWorktrees?: Record<string, Worktree[]>;
  emptyWorkspaceIds?: string[];
  revealGroupRequest?: { groupId: string; id: number } | null;
};

function sidebar(options: SidebarOptions) {
  return (
    <Sidebar
      projects={options.projects}
      activeProjectId={options.activeProjectId}
      worktrees={options.worktrees ?? []}
      inactiveProjectWorktrees={options.inactiveProjectWorktrees ?? {}}
      emptyWorkspaceIds={options.emptyWorkspaceIds ?? []}
      revealGroupRequest={options.revealGroupRequest ?? null}
      agents={[]}
      activePath=""
      onSelectWorktree={() => undefined}
      onCreateWorktree={() => undefined}
    />
  );
}

function show(desktop: ReturnType<typeof machine>, options: SidebarOptions) {
  setAccountSidebarView(desktop.view);
  remoteHostStore.setState((previous) => ({ ...previous, ...desktop.viewer.remoteState }));
  return render(sidebar(options));
}

/** The aria-label of each group's expand/collapse toggle, in render order. */
const toggles = () => screen.getAllByRole("button", { name: /^(Expand|Collapse) / }).map((button) => button.getAttribute("aria-label"));

async function settle() {
  await act(async () => {
    for (let round = 0; round < 40; round += 1) await vi.advanceTimersByTimeAsync(0);
  });
}

beforeEach(() => {
  vi.useFakeTimers({ now: new Date("2026-12-16T00:00:00Z") });
  localStorage.clear();
  localStorage.setItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY, "[]");
});

afterEach(() => {
  cleanup();
  setAccountSidebarView(null);
  for (const sync of opened.splice(0)) sync.dispose();
  remoteHostStore.reset();
  localStorage.clear();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("collapsed groups follow the account", () => {
  it("a collapse on A appears collapsed on B for the same project although their group ids differ", async () => {
    const air = airViewer();
    const pro = proViewer();
    const airLocal = air.projects[0]!;
    const airOnPro = pro.projects[1]!;
    expect(groupProjects([airLocal])[0]!.groupId).toBe("ferryx");
    expect(groupProjects([airOnPro])[0]!.groupId).toBe("daemon:air-ferryx");
    const server = createServer(doc(entry(AIR_MACHINE, "ferryx")));
    const a = machine(air, { ferryx: AIR_KEY });
    const b = machine(pro, { "daemon:air-ferryx": AIR_KEY });
    await settle();

    show(a, { projects: [airLocal], activeProjectId: "ferryx", worktrees: [AIR_ROOT] });
    expect(toggles()).toEqual([expect.stringMatching(/^Collapse /)]);
    fireEvent.click(screen.getByRole("button", { name: /^Collapse / }));
    await settle();
    expect(server.document.collapsedKeys).toEqual([AIR_KEY]);
    expect(toggles()).toEqual([expect.stringMatching(/^Expand /)]);
    cleanup();

    expect(b.sync.document?.collapsedKeys).toEqual([AIR_KEY]);
    show(b, { projects: [airOnPro], activeProjectId: "daemon:air-ferryx", inactiveProjectWorktrees: { "daemon:air-ferryx": [AIR_ROOT] } });
    expect(toggles()).toEqual([expect.stringMatching(/^Expand /)]);
  });

  it("a group of Air/ferryx and Pro/ferryx collapsed on Air shows collapsed on Pro, and expanding it on Pro expands it on Air", async () => {
    const air = airViewer();
    const pro = proViewer();
    // One group on each viewer, named by that viewer's own checkout.
    expect(groupProjects(air.projects).map((group) => group.groupId)).toEqual(["ferryx"]);
    expect(groupProjects(pro.projects).map((group) => group.groupId)).toEqual(["ferryx-pro"]);
    const server = createServer(doc(entry(AIR_MACHINE, "ferryx"), entry(PRO_MACHINE, "ferryx-pro")));
    const a = machine(air, { ferryx: AIR_KEY, "daemon:pro-ferryx": PRO_KEY });
    const b = machine(pro, { "ferryx-pro": PRO_KEY, "daemon:air-ferryx": AIR_KEY });
    await settle();
    const showAir = () => show(a, {
      projects: air.projects, activeProjectId: air.activeProjectId, worktrees: air.worktrees, inactiveProjectWorktrees: air.inactiveProjectWorktrees,
    });
    const showPro = () => show(b, {
      projects: pro.projects, activeProjectId: pro.activeProjectId, worktrees: pro.worktrees, inactiveProjectWorktrees: pro.inactiveProjectWorktrees,
    });

    showAir();
    fireEvent.click(screen.getByRole("button", { name: /^Collapse / }));
    await settle();
    // Every member's key, so the viewer whose primary is the other member reads it too.
    expect([...server.document.collapsedKeys].sort()).toEqual([AIR_KEY, PRO_KEY]);
    cleanup();

    showPro();
    expect(toggles()).toEqual([expect.stringMatching(/^Expand /)]);
    fireEvent.click(screen.getByRole("button", { name: /^Expand / }));
    await settle();
    expect(server.document.collapsedKeys).toEqual([]);
    expect(toggles()).toEqual([expect.stringMatching(/^Collapse /)]);
    cleanup();

    expect(a.sync.document?.collapsedKeys).toEqual([]);
    showAir();
    expect(toggles()).toEqual([expect.stringMatching(/^Collapse /)]);
    expect(server.puts()).toBe(2);
  });

  it("B booting with an offline peer (an empty group) collapses it on B alone and sends no PUT", async () => {
    const pro = proViewer();
    const proLocal = pro.projects[0]!;
    // Air is offline: its project is the placeholder row, with no worktrees.
    const airOffline: RegisteredProject = { workspaceId: `account:${AIR_KEY}`, repoRoot: "", gitRoot: null };
    const server = createServer(doc(entry(AIR_MACHINE, "ferryx"), entry(PRO_MACHINE, "ferryx-pro")));
    const b = machine(pro, { "ferryx-pro": PRO_KEY, [airOffline.workspaceId]: AIR_KEY });
    await settle();
    const requests = server.methods.length;

    show(b, {
      projects: [proLocal, airOffline], activeProjectId: proLocal.workspaceId, worktrees: [PRO_ROOT],
      emptyWorkspaceIds: [airOffline.workspaceId],
    });
    await settle();

    expect(toggles()).toEqual([expect.stringMatching(/^Collapse /), expect.stringMatching(/^Expand /)]);
    expect(server.puts()).toBe(0);
    expect(server.methods.slice(requests).every((method) => method === "GET")).toBe(true);
    expect(b.sync.pending).toEqual([]);
    expect(server.document.collapsedKeys).toEqual([]);
    expect(JSON.parse(localStorage.getItem(accountSidebarCollapseOverridesStorageKey(ACCOUNT.accountId)) ?? "{}"))
      .toEqual({ [airOffline.workspaceId]: { collapsed: true, base: false } });
  });
});

describe("automatic collapse changes stay local", () => {
  it("a peer that comes back online shows the account's collapsed state again, with no PUT", async () => {
    const pro = proViewer();
    const airOnPro = pro.projects[1]!;
    const server = createServer({ ...doc(entry(AIR_MACHINE, "ferryx")), collapsedKeys: [AIR_KEY] });
    const b = machine(pro, { "daemon:air-ferryx": AIR_KEY });
    await settle();
    const options = { projects: [airOnPro], activeProjectId: "ferryx-pro", inactiveProjectWorktrees: { "daemon:air-ferryx": [AIR_ROOT] } };
    const view = show(b, options);
    expect(toggles()).toEqual([expect.stringMatching(/^Expand /)]);

    // The peer goes offline (its group is empty), then comes back.
    view.rerender(sidebar({ ...options, emptyWorkspaceIds: ["daemon:air-ferryx"] }));
    await settle();
    expect(toggles()).toEqual([expect.stringMatching(/^Expand /)]);
    view.rerender(sidebar(options));
    await settle();

    expect(toggles()).toEqual([expect.stringMatching(/^Expand /)]);
    expect(localStorage.getItem(accountSidebarCollapseOverridesStorageKey(ACCOUNT.accountId))).toBeNull();
    expect(server.puts()).toBe(0);
  });

  it("a newly empty peer group expanded in the document collapses on its return to the document's state", async () => {
    const pro = proViewer();
    const airOnPro = pro.projects[1]!;
    createServer(doc(entry(AIR_MACHINE, "ferryx")));
    const b = machine(pro, { "daemon:air-ferryx": AIR_KEY });
    await settle();
    const options = { projects: [airOnPro], activeProjectId: "ferryx-pro", inactiveProjectWorktrees: { "daemon:air-ferryx": [AIR_ROOT] } };
    const view = show(b, options);
    expect(toggles()).toEqual([expect.stringMatching(/^Collapse /)]);

    view.rerender(sidebar({ ...options, emptyWorkspaceIds: ["daemon:air-ferryx"] }));
    await settle();
    expect(toggles()).toEqual([expect.stringMatching(/^Expand /)]);
    view.rerender(sidebar(options));
    await settle();
    expect(toggles()).toEqual([expect.stringMatching(/^Collapse /)]);
  });

  it("a group revealed while empty stays expanded once its new row arrives, with no PUT", async () => {
    const pro = proViewer();
    const airOnPro = pro.projects[1]!;
    const server = createServer({ ...doc(entry(AIR_MACHINE, "ferryx")), collapsedKeys: [AIR_KEY] });
    const b = machine(pro, { "daemon:air-ferryx": AIR_KEY });
    await settle();
    // The document has the group collapsed, and this desktop has no tabs in it.
    const options = { projects: [airOnPro], activeProjectId: "ferryx-pro", emptyWorkspaceIds: ["daemon:air-ferryx"] };
    const view = show(b, options);
    await settle();
    expect(toggles()).toEqual([expect.stringMatching(/^Expand /)]);

    // Creating a worktree reveals the group, then the new worktree's tab opens.
    view.rerender(sidebar({ ...options, revealGroupRequest: { groupId: "daemon:air-ferryx", id: 1 } }));
    await settle();
    expect(toggles()).toEqual([expect.stringMatching(/^Collapse /)]);
    view.rerender(sidebar({ ...options, emptyWorkspaceIds: [], inactiveProjectWorktrees: { "daemon:air-ferryx": [AIR_ROOT] } }));
    await settle();

    expect(toggles()).toEqual([expect.stringMatching(/^Collapse /)]);
    expect(JSON.parse(localStorage.getItem(accountSidebarCollapseOverridesStorageKey(ACCOUNT.accountId)) ?? "{}"))
      .toEqual({ "daemon:air-ferryx": { collapsed: false, base: true } });
    expect(server.puts()).toBe(0);
  });

  it("the commit in which useAccountProjects makes the document the source writes nothing into the signed-out collapsed set", async () => {
    const pro = proViewer();
    const proLocal = pro.projects[0]!;
    createServer(doc(entry(PRO_MACHINE, "ferryx-pro")));
    localStorage.setItem("ferryx.account.origin", ACCOUNT.accountOrigin);
    const remoteStatus = vi.spyOn(desktopAccountProjectIdentityDependencies, "remoteStatus").mockResolvedValue({ machineId: PRO_MACHINE });
    remoteHostStore.setState((previous) => ({ ...previous, ...pro.remoteState }));
    // What a passive effect of a child saw in the first commit with the document as the source.
    const seen: { view: AccountSidebarView | null }[] = [];
    function Probe({ active }: { active: boolean }) {
      useEffect(() => {
        if (active && seen.length === 0) seen.push({ view: getAccountSidebarView() });
      }, [active]);
      return null;
    }
    const local = [proLocal];
    // App's composition: the account's list once it is the source, the group empty only then.
    function Shell() {
      const account = useAccountProjects(local, () => undefined, () => undefined);
      return (
        <>
          {sidebar({
            projects: account.projects ?? local,
            activeProjectId: proLocal.workspaceId,
            worktrees: [PRO_ROOT],
            emptyWorkspaceIds: account.active ? [proLocal.workspaceId] : [],
          })}
          <Probe active={account.active} />
        </>
      );
    }
    try {
      render(<Shell />);
      await settle();
      expect(seen).toEqual([]);
      await act(async () => { storeAccountSessionToken(ACCOUNT.sessionToken, ACCOUNT.accountOrigin, ACCOUNT.accountId); });
      await settle();

      expect(seen).toHaveLength(1);
      expect(seen[0]!.view?.accountId).toBe(ACCOUNT.accountId);
      expect(localStorage.getItem(SIDEBAR_COLLAPSED_PROJECTS_STORAGE_KEY)).toBe("[]");
      expect(JSON.parse(localStorage.getItem(accountSidebarCollapseOverridesStorageKey(ACCOUNT.accountId)) ?? "{}"))
        .toEqual({ [proLocal.workspaceId]: { collapsed: true, base: false } });
    } finally {
      cleanup();
      clearStoredAccountSessionToken();
      remoteStatus.mockRestore();
    }
  });
});

describe("Show worktrees follows the account", () => {
  it("a showWorktrees toggle on A applies on B", async () => {
    const server = createServer(doc(entry(AIR_MACHINE, "ferryx")));
    const a = machine(airViewer(), { ferryx: AIR_KEY });
    const b = machine(proViewer(), {});
    await settle();

    setAccountSidebarView(a.view);
    act(() => { saveSidebarShowWorktrees(true); });
    await settle();
    expect(server.document.showWorktrees).toBe(true);

    // B's own stored choice says otherwise; the account's value wins.
    localStorage.setItem(SIDEBAR_SHOW_WORKTREES_STORAGE_KEY, "false");
    setAccountSidebarView(b.view);
    const { result } = renderHook(() => useSidebarShowWorktrees());
    expect(b.sync.document?.showWorktrees).toBe(true);
    expect(result.current).toBe(true);

    act(() => { setAccountSidebarView(a.view); });
    act(() => { saveSidebarShowWorktrees(false); });
    await settle();
    expect(server.document.showWorktrees).toBe(false);
    act(() => { setAccountSidebarView(b.view); });
    expect(result.current).toBe(false);

    // Signed out (no account view), the desktop's own stored value is back.
    localStorage.setItem(SIDEBAR_SHOW_WORKTREES_STORAGE_KEY, "true");
    act(() => { setAccountSidebarView(null); });
    expect(result.current).toBe(true);
  });
});
