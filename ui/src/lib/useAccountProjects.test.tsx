import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RegisteredProject } from "./tauri";
import type { SshHost } from "./sshHosts";
import { remoteHostStore, remoteHostKey } from "../state/remoteHostStore";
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
  accountProjectKey: vi.fn(),
  resolveProject: vi.fn(),
  snapshot: {
    status: "synced" as const,
    reason: null,
    received: true,
    revision: 1,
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
  getStoredAccount: () => ({
    accountId: "acct-1",
    origin: "https://relay.ferryx.dev",
    token: "tok",
    email: "user@test.dev",
  }),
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
    catalogOnce: vi.fn(() => Promise.resolve([])),
    projectFromAccountEntry: mocks.resolveProject,
  }),
}));

describe("useAccountProjects SSH-to-paired dedup guard", () => {
  beforeEach(() => {
    window.localStorage.clear();
    mocks.accountProjectKey.mockReset();
    mocks.resolveProject.mockReset();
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
});
