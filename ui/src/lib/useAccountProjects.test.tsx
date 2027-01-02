import { accountSidebarSyncedKeysStorageKey } from "./storageKeys";
import { act, cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ACCOUNT_SESSION_CHANGED_EVENT } from "../remote/accountSession";
import type { RegisteredProject } from "./tauri";
import type { SshHost } from "./sshHosts";
import { remoteHostStore, remoteHostKey } from "../state/remoteHostStore";
import type { HostReachability, PairedHostReachabilityView } from "./pairedHostReachability";
import { useAccountProjects, type AccountProjects } from "./useAccountProjects";

const proHostId = remoteHostKey("https://relay.ferryx.dev", "machine-pro-acct");

const daemonProject: RegisteredProject = {
  workspaceId: "daemon:5e8f",
  repoRoot: "/Volumes/T9-Mac/project/ferryx",
  gitRoot: "/Volumes/T9-Mac/project/ferryx",
  gitCommonDir: "/Volumes/T9-Mac/project/ferryx/.git",
  target: { kind: "pairedDaemon", hostId: proHostId },
  remoteWorkspaceId: "remote-ferryx",
};

const duplicateSsh: RegisteredProject = {
  workspaceId: "ssh:a2e5",
  repoRoot: "/Volumes/T9-Mac/project/ferryx/",
  gitRoot: "/Volumes/T9-Mac/project/ferryx/",
  gitCommonDir: "/Volumes/T9-Mac/project/ferryx/.git",
  target: { kind: "ssh", hostId: "ssh-macbook-pro" },
};

const unpairedSsh: RegisteredProject = {
  workspaceId: "ssh:omarchy",
  repoRoot: "/home/indo/ferryx",
  gitRoot: "/home/indo/ferryx",
  gitCommonDir: "/home/indo/ferryx/.git",
  target: { kind: "ssh", hostId: "ssh-omarchy" },
};

const sshHosts: SshHost[] = [
  { id: "ssh-macbook-pro", label: "macbook-pro", hostname: "100.110.225.110", username: "indo", source: "manual", authMethod: "agent" },
  { id: "ssh-omarchy", label: "omarchy", hostname: "100.91.254.71", username: "indo", source: "manual", authMethod: "agent" },
];

const mocks = vi.hoisted(() => ({
  dropInventoryReads: vi.fn(),
  noteHostReturned: vi.fn(),
  reachability: { entry: null as HostReachability | null, listeners: new Set<() => void>() },
  signedIn: true,
  accountProjectKey: vi.fn(),
  resolveProject: vi.fn(),
  remoteSshProjects: vi.fn<() => Promise<readonly RegisteredProject[]>>(async () => []),
  apply: vi.fn(() => true),
  snapshot: {
    status: "synced" as const,
    reason: null,
    received: true,
    revision: 1,
    confirmed: {
      version: 1 as const,
      importedMachines: ["machine-air"],
      projects: [
        {
          key: "machine-pro-acct:/Volumes/T9-Mac/project/ferryx",
          machineId: "machine-pro-acct",
          workspaceId: "remote-ferryx",
          repoRoot: "/Volumes/T9-Mac/project/ferryx",
          name: "ferryx",
        },
      ],
      collapsedGroupIds: [],
    },
    document: {
      version: 1 as const,
      importedMachines: ["machine-air"],
      projects: [
        {
          key: "machine-pro-acct:/Volumes/T9-Mac/project/ferryx",
          machineId: "machine-pro-acct",
          workspaceId: "remote-ferryx",
          repoRoot: "/Volumes/T9-Mac/project/ferryx",
          name: "ferryx",
        },
      ],
      collapsedGroupIds: [],
    },
  },
}));

vi.mock("../remote/accountSession", async (importOriginal) => ({
  ...await importOriginal<typeof import("../remote/accountSession")>(),
  getStoredAccount: () => (mocks.signedIn ? {
    accountId: "acct-1",
    origin: "https://relay.ferryx.dev",
    token: "tok",
    email: "user@test.dev",
  } : null),
}));

vi.mock("./pairedHostReachability", async (importOriginal) => ({
  ...await importOriginal<typeof import("./pairedHostReachability")>(),
  getPairedHostReachability: (): PairedHostReachabilityView => ({ supported: true, entry: mocks.reachability.entry }),
  subscribePairedHostReachability: (listener: () => void) => {
    mocks.reachability.listeners.add(listener);
    return () => { mocks.reachability.listeners.delete(listener); };
  },
}));

vi.mock("./sshHosts", async (importOriginal) => ({
  ...await importOriginal<typeof import("./sshHosts")>(),
  useSshHosts: () => ({ hosts: sshHosts, loading: false, error: null, refresh: vi.fn() }),
  getCachedSshHosts: () => sshHosts,
}));

vi.mock("./accountSidebarSync", async (importOriginal) => ({
  ...await importOriginal<typeof import("./accountSidebarSync")>(),
  createAccountSidebarSync: () => ({
    subscribe: () => () => undefined,
    getSnapshot: () => mocks.snapshot,
    apply: mocks.apply,
    send: vi.fn(async () => undefined),
    dispose: vi.fn(),
  }),
}));

vi.mock("./accountProjectIdentity", async (importOriginal) => ({
  ...await importOriginal<typeof import("./accountProjectIdentity")>(),
  selfMachineId: vi.fn(async () => "machine-air"),
  forgetSelfMachineId: vi.fn(),
  createAccountProjectIdentity: () => ({
    subscribe: () => () => undefined,
    serviceTooOld: vi.fn(async () => false),
    accountProjectKey: mocks.accountProjectKey,
    dropInventoryReads: mocks.dropInventoryReads,
    noteHostReturned: mocks.noteHostReturned,
    catalogOnce: vi.fn(() => Promise.resolve([])),
    remoteSshProjects: mocks.remoteSshProjects,
    projectFromAccountEntry: mocks.resolveProject,
  }),
}));

const { createAccountProjectIdentity, desktopAccountProjectIdentityDependencies } = await vi.importActual<typeof import("./accountProjectIdentity")>("./accountProjectIdentity");

describe("useAccountProjects SSH-to-paired dedup guard", () => {
  beforeEach(() => {
    window.localStorage.clear();
    mocks.accountProjectKey.mockReset();
    mocks.resolveProject.mockReset();
    mocks.remoteSshProjects.mockReset().mockResolvedValue([]);
    mocks.apply.mockReset();
    mocks.apply.mockReturnValue(true);
    // Simulate offline paired host / undecided SSH key -> returns undefined for paired SSH, null for unpaired SSH
    mocks.accountProjectKey.mockImplementation((project: RegisteredProject) => {
      if (project.workspaceId === "ssh:a2e5") return undefined;
      if (project.workspaceId === "ssh:omarchy") return null;
      return "machine-pro-acct:/Volumes/T9-Mac/project/ferryx";
    });
    mocks.resolveProject.mockResolvedValue(daemonProject);
    remoteHostStore.setState((s) => ({
      ...s,
      nativeStatus: "ready",
      machineFeaturesEnabled: true,
      hosts: {
        [proHostId]: {
          hostId: proHostId,
          machineId: "machine-pro-acct",
          name: "Indoui-MacBookPro-3",
          displayName: "Indoui-MacBookPro-3",
          address: "https://relay.ferryx.dev",
          relayOrigin: "https://relay.ferryx.dev",
          transport: "relay",
          authStatus: "paired",
          grantScope: "machine",
          generation: "1",
          online: false,
          sshHostId: "ssh-macbook-pro",
        },
      },
    }));
  });

  afterEach(cleanup);

  function Harness({
    localProjects,
    liveSshWorkspaceIds,
    onResult,
  }: {
    localProjects: RegisteredProject[];
    liveSshWorkspaceIds?: ReadonlySet<string>;
    onResult: (value: AccountProjects) => void;
  }) {
    const result = useAccountProjects(localProjects, vi.fn(), vi.fn(), liveSshWorkspaceIds);
    onResult(result);
    return null;
  }

  it("does not resurrect duplicate local ssh:* when paired daemon:* is in the account document (even offline), while keeping unpaired SSH", async () => {
    // Assigned from the render callback, so keep the declared type instead of narrowing to null.
    let latest = null as AccountProjects | null;
    await act(async () => {
      render(
        <Harness
          localProjects={[duplicateSsh, unpairedSsh]}
          liveSshWorkspaceIds={new Set()}
          onResult={(value) => { latest = value; }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(latest?.active).toBe(true);
    expect(latest?.projects?.map((p) => p.workspaceId)).toEqual(["daemon:5e8f", "ssh:omarchy"]);
  });

  it("lists a live folded ssh:* row whose twin's key is already synced, without a key of its own", async () => {
    let latest = null as AccountProjects | null;
    const onResult = (value: AccountProjects) => { latest = value; };
    const local = [duplicateSsh];
    // The row's key is decided and is the twin's.
    mocks.accountProjectKey.mockReturnValue("machine-pro-acct:/Volumes/T9-Mac/project/ferryx");
    const view = render(<Harness localProjects={local} liveSshWorkspaceIds={new Set()} onResult={onResult} />);
    await waitFor(() => expect(latest?.projects?.map((p) => p.workspaceId)).toEqual(["daemon:5e8f"]));
    const twinKey = latest!.keyOf(duplicateSsh)!;
    expect(twinKey).toBe("machine-pro-acct:/Volumes/T9-Mac/project/ferryx");
    localStorage.setItem(accountSidebarSyncedKeysStorageKey("acct-1"), JSON.stringify([twinKey]));
    act(() => { window.dispatchEvent(new StorageEvent("storage")); });

    view.rerender(<Harness localProjects={local} liveSshWorkspaceIds={new Set(["ssh:a2e5"])} onResult={onResult} />);
    await waitFor(() => expect(latest?.projects?.map((p) => p.workspaceId)).toEqual(["daemon:5e8f", "ssh:a2e5"]));
    expect(latest!.keyOf(duplicateSsh)).toBeNull();

    view.rerender(<Harness localProjects={local} liveSshWorkspaceIds={new Set()} onResult={onResult} />);
    await waitFor(() => expect(latest?.projects?.map((p) => p.workspaceId)).toEqual(["daemon:5e8f"]));
  });

  it("preserves duplicate local ssh:* during live-PTY holdover when listed in liveSshWorkspaceIds", async () => {
    // Assigned from the render callback, so keep the declared type instead of narrowing to null.
    let latest = null as AccountProjects | null;
    await act(async () => {
      render(
        <Harness
          localProjects={[duplicateSsh, unpairedSsh]}
          liveSshWorkspaceIds={new Set(["ssh:a2e5"])}
          onResult={(value) => { latest = value; }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(latest?.active).toBe(true);
    expect(latest?.projects?.map((p) => p.workspaceId)).toEqual([
      "daemon:5e8f",
      "ssh:a2e5",
      "ssh:omarchy",
    ]);
  });

  it("offers no list of this machine's projects while one of them could not be read", async () => {
    const entry = { key: "machine-air/own", machineId: "machine-air", workspaceId: "own", repoRoot: "/own", name: "own" };
    const lists = [mocks.snapshot.confirmed.projects, mocks.snapshot.document.projects];
    lists.forEach((list) => list.push(entry));
    let latest = null as AccountProjects | null;
    const show = async () => {
      const view = render(<Harness localProjects={[]} liveSshWorkspaceIds={new Set()} onResult={(value) => { latest = value; }} />);
      await waitFor(() => expect(latest?.projects?.map((project) => project.workspaceId)).toContain("daemon:5e8f"));
      const own = latest?.ownProjects;
      view.unmount();
      latest = null;
      return own;
    };
    try {
      const identity = createAccountProjectIdentity({
        ...desktopAccountProjectIdentityDependencies,
        localProjects: () => [],
        catalogProjects: async () => { throw new Error("daemon restarting"); },
      });
      type Args = Parameters<typeof identity.projectFromAccountEntry>;
      mocks.resolveProject.mockImplementation((entry: Args[0], self: Args[1], remoteState: Args[2], revision: Args[3]) =>
        entry.workspaceId === "own" ? identity.projectFromAccountEntry(entry, self, remoteState, revision) : Promise.resolve(daemonProject));
      expect(await show()).toBeNull();
    } finally {
      lists.forEach((list) => list.splice(list.indexOf(entry), 1));
    }
    // An entry that is really gone leaves a complete list without it.
    expect(await show()).toEqual([]);
  });

  it("stops reading machines that left the host list, and all of them after signing out or closing", async () => {
    const view = render(<Harness localProjects={[]} liveSshWorkspaceIds={new Set()} onResult={() => undefined} />);
    await act(async () => undefined);
    act(() => { remoteHostStore.setState((state) => ({ ...state, hosts: {} })); });
    expect(mocks.dropInventoryReads).toHaveBeenLastCalledWith(expect.objectContaining({ hosts: {} }));
    try {
      mocks.signedIn = false;
      act(() => { window.dispatchEvent(new Event(ACCOUNT_SESSION_CHANGED_EVENT)); });
      expect(mocks.dropInventoryReads).toHaveBeenLastCalledWith(null);
    } finally {
      mocks.signedIn = true;
    }
    mocks.dropInventoryReads.mockClear();
    view.unmount();
    expect(mocks.dropInventoryReads).toHaveBeenCalledExactlyOnceWith(null);
  });

  it("reads a machine again as soon as it can be reached again", async () => {
    const report = (state: HostReachability["state"], generation = "1") => act(() => {
      mocks.reachability.entry = { hostId: proHostId, generation, state, checkedAtMs: 1, lastError: null };
      for (const listener of mocks.reachability.listeners) listener();
    });
    try {
      render(<Harness localProjects={[]} liveSshWorkspaceIds={new Set()} onResult={() => undefined} />);
      await act(async () => undefined);
      report("offline");
      // Of a pairing that is over.
      report("online", "0");
      expect(mocks.noteHostReturned).not.toHaveBeenCalled();
      report("online");
      report("online");
      expect(mocks.noteHostReturned).toHaveBeenCalledExactlyOnceWith(proHostId);
    } finally {
      mocks.reachability.entry = null;
    }
  });

  it("reads this machine's id and its own projects again on focus after a failed start", async () => {
    const { selfMachineId } = await import("./accountProjectIdentity");
    vi.mocked(selfMachineId).mockResolvedValueOnce(null);
    const entry = { key: "machine-air/own", machineId: "machine-air", workspaceId: "own", repoRoot: "/own", name: "own" };
    const lists = [mocks.snapshot.confirmed.projects, mocks.snapshot.document.projects];
    lists.forEach((list) => list.push(entry));
    let readable = false;
    mocks.resolveProject.mockImplementation(async (asked: { workspaceId: string }) => {
      if (asked.workspaceId !== "own") return daemonProject;
      if (!readable) throw new Error("daemon restarting");
      return { workspaceId: "own", repoRoot: "/own" };
    });
    let latest = null as AccountProjects | null;
    try {
      await act(async () => {
        render(<Harness localProjects={[]} liveSshWorkspaceIds={new Set()} onResult={(value) => { latest = value; }} />);
      });
      expect(latest?.active).toBe(false);

      act(() => { window.dispatchEvent(new Event("focus")); });
      await waitFor(() => expect(latest?.projects?.map((project) => project.workspaceId)).toContain("daemon:5e8f"));
      expect(latest?.ownProjects).toBeNull();

      readable = true;
      act(() => { window.dispatchEvent(new Event("focus")); });
      await waitFor(() => expect(latest?.ownProjects?.map((project) => project.workspaceId)).toEqual(["own"]));
    } finally {
      lists.forEach((list) => list.splice(list.indexOf(entry), 1));
    }
  });

  it("backfills an already-imported local ssh:* project once its machine recovers and never resurrects it after removal", async () => {
    mocks.accountProjectKey.mockImplementation((project: RegisteredProject) => {
      if (project.workspaceId === "ssh:omarchy") return "machine-omarchy/ferryx";
      return undefined;
    });

    let latest = null as AccountProjects | null;
    let rendered!: ReturnType<typeof render>;
    await act(async () => {
      rendered = render(
        <Harness
          localProjects={[unpairedSsh]}
          liveSshWorkspaceIds={new Set()}
          onResult={(value) => { latest = value; }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Backfilled once into the account document instead of silently hidden.
    expect(mocks.apply).toHaveBeenCalledTimes(1);
    expect(mocks.apply).toHaveBeenCalledWith({
      type: "addProject",
      project: {
        key: "machine-omarchy/ferryx",
        machineId: "machine-omarchy",
        workspaceId: "ferryx",
        label: "ferryx",
      },
    });
    // Before server confirmation, the local ssh:* row remains visible without a 1-frame vanish
    // and is NOT permanently locked into syncedKeys (so a server rejection won't hide it).
    expect(latest?.projects?.map((p) => p.workspaceId)).toEqual(["daemon:5e8f", "ssh:omarchy"]);

    // Once explicitly removed (or confirmed then removed), remounting with the same local ssh:*
    // entry must never backfill or resurrect it.
    act(() => {
      latest?.apply({ type: "removeProject", key: "machine-omarchy/ferryx" });
    });
    mocks.apply.mockClear();
    rendered.unmount();
    await act(async () => {
      render(
        <Harness
          localProjects={[unpairedSsh]}
          liveSshWorkspaceIds={new Set()}
          onResult={(value) => { latest = value; }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(mocks.apply).not.toHaveBeenCalled();
    expect(latest?.projects?.map((p) => p.workspaceId)).toEqual(["daemon:5e8f"]);
  });

  it("backfills a persisted remote_projects.json SSH entry missing from ferryx.projects once its host recovers", async () => {
    const persistedEcliptic: RegisteredProject = {
      workspaceId: "ssh:ecliptic-only-in-store",
      repoRoot: "/home/indo/EclipticRD-Rewrite",
      gitRoot: "/home/indo/EclipticRD-Rewrite",
      target: { kind: "ssh", hostId: "ssh-omarchy" },
    };
    mocks.remoteSshProjects.mockResolvedValue([persistedEcliptic]);
    mocks.accountProjectKey.mockImplementation((project: RegisteredProject) => {
      if (project.workspaceId === persistedEcliptic.workspaceId) return "machine-omarchy/ecliptic";
      return null;
    });

    let latest = null as AccountProjects | null;
    await act(async () => {
      render(
        <Harness
          localProjects={[]}
          liveSshWorkspaceIds={new Set()}
          onResult={(value) => { latest = value; }}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(mocks.apply).toHaveBeenCalledTimes(1);
    expect(mocks.apply).toHaveBeenCalledWith({
      type: "addProject",
      project: {
        key: "machine-omarchy/ecliptic",
        machineId: "machine-omarchy",
        workspaceId: "ecliptic",
        label: "EclipticRD-Rewrite",
      },
    });
    // remote_projects.json entries never leak into the sidebar as unsynced local ssh:* rows.
    expect(latest?.projects?.map((p) => p.workspaceId)).toEqual(["daemon:5e8f"]);
  });
});
