import { afterEach, describe, expect, it, vi } from "vitest";
import {
  createAccountProjectIdentity,
  INVENTORY_ATTEMPT_TIMEOUT_MS,
  INVENTORY_RETRY_OFFSETS_MS,
  isAccountIdentitySegment,
  type AccountInventoryRow,
  type AccountProjectEntry,
  type AccountProjectIdentity,
  type AccountProjectIdentityDependencies,
} from "./accountProjectIdentity";
import { applySidebarIntent, emptyAccountSidebarDocument } from "./accountSidebarSync";
import { remoteHostKey, type HostEndpoint, type RemoteHostState } from "../state/remoteHostStore";
import type { RegisteredProject } from "./tauri";

const SELF = "machine-a";
const PEER = "machine-b";
const RELAY = "https://relay.test";
const MINTED = `daemon:${"b".repeat(64)}`;
const LAST_RETRY_MS = INVENTORY_RETRY_OFFSETS_MS[INVENTORY_RETRY_OFFSETS_MS.length - 1];

function host(machineId: string, overrides: Partial<HostEndpoint> = {}): HostEndpoint {
  return {
    hostId: remoteHostKey(RELAY, machineId), machineId, name: machineId, displayName: machineId, address: RELAY,
    relayOrigin: RELAY, transport: "relay", authStatus: "paired", grantScope: "machine", online: true, generation: "7",
    ...overrides,
  };
}

function remote(...hosts: HostEndpoint[]): RemoteHostState {
  return {
    hosts: Object.fromEntries(hosts.map((entry) => [entry.hostId, entry])), activeHostId: null, discovering: false,
    nativeStatus: "ready", machineFeaturesEnabled: true,
  };
}

function inventoryRow(hostId: string, remoteWorkspaceId: string, repoRoot: string): AccountInventoryRow {
  return {
    workspaceId: `daemon:${"0".repeat(64)}`, remoteWorkspaceId, repoRoot, gitRoot: repoRoot, gitCommonDir: null,
    gitRemote: "git@github.com:Indosaram/ferryx.git", gitBranch: "main", gitHead: null, availability: "ready",
    revision: "1", target: { kind: "pairedDaemon", hostId },
  };
}

function entry(machineId: string, workspaceId: string, label = workspaceId): AccountProjectEntry {
  return { key: `${machineId}/${workspaceId}`, machineId, workspaceId, label };
}

function setup(overrides: Partial<AccountProjectIdentityDependencies> = {}) {
  const local: RegisteredProject[] = [];
  const deps = {
    remoteStatus: vi.fn(async (): Promise<{ machineId?: string | null }> => ({ machineId: SELF })),
    pairedDesktopWorkspaceId: vi.fn(async (_hostId: string, _remoteWorkspaceId: string) => MINTED),
    catalogProjects: vi.fn(async (): Promise<readonly { workspaceId: string; repoRoot: string }[]> => []),
    closeSessionsSupported: vi.fn(async () => true),
    hostProjects: vi.fn(async (_host: HostEndpoint & { generation: string }): Promise<readonly AccountInventoryRow[]> => []),
    localProjects: () => local,
    addLocalProject: vi.fn((project: RegisteredProject) => { local.push(project); }),
    ...overrides,
  };
  return { identity: createAccountProjectIdentity(deps), deps, local };
}

/** Resolves on the next change notification; subscribe before the call that causes it. */
function nextChange(identity: AccountProjectIdentity): Promise<void> {
  return new Promise((resolve) => {
    const stop = identity.subscribe(() => { stop(); resolve(); });
  });
}

afterEach(() => {
  vi.useRealTimers();
});

describe("account project identity", () => {
  it("gives the same project one key from its owner and from a peer", () => {
    const { identity } = setup();
    const owner: RegisteredProject = { workspaceId: "ferryx", repoRoot: "/Users/a/code/ferryx", gitRoot: null };
    const seenFromPeer: RegisteredProject = {
      workspaceId: MINTED, remoteWorkspaceId: "ferryx", repoRoot: "/Users/a/code/ferryx",
      target: { kind: "pairedDaemon", hostId: host(SELF).hostId },
    };
    const ownerKey = identity.accountProjectKey(owner, SELF, remote(host(PEER)));
    const peerKey = identity.accountProjectKey(seenFromPeer, PEER, remote(host(SELF)));
    expect(ownerKey).toBe("machine-a/ferryx");
    expect(peerKey).toBe(ownerKey);
  });

  it("gives two machines with the folder name ferryx two keys", () => {
    const { identity } = setup();
    const mine: RegisteredProject = { workspaceId: "ferryx", repoRoot: "/Users/a/ferryx", gitRoot: null };
    const theirs: RegisteredProject = {
      workspaceId: MINTED, remoteWorkspaceId: "ferryx", repoRoot: "/home/b/ferryx",
      target: { kind: "pairedDaemon", hostId: host(PEER).hostId },
    };
    const state = remote(host(PEER));
    expect(identity.accountProjectKey(mine, SELF, state)).toBe("machine-a/ferryx");
    expect(identity.accountProjectKey(theirs, SELF, state)).toBe("machine-b/ferryx");
  });

  it("gives an SSH project on a paired machine that machine's key", async () => {
    const peer = host(PEER);
    const { identity, deps } = setup({ hostProjects: vi.fn(async () => [inventoryRow(peer.hostId, "ferryx-b", "/srv/ferryx")]) });
    const ssh: RegisteredProject = { workspaceId: "ssh:box:/srv/ferryx", repoRoot: "/srv/ferryx/", target: { kind: "ssh", hostId: "ssh-b" } };
    const sshHosts = [{ id: "ssh-b", label: "machine-b", hostname: "machine-b" }];
    const answered = nextChange(identity);
    expect(identity.accountProjectKey(ssh, SELF, remote(peer), sshHosts)).toBeUndefined();
    await answered;
    expect(identity.accountProjectKey(ssh, SELF, remote(peer), sshHosts)).toBe("machine-b/ferryx-b");
    expect(deps.hostProjects).toHaveBeenCalledTimes(1);
  });

  it("gives an SSH project on an unpaired host no key", () => {
    const { identity, deps } = setup();
    const ssh: RegisteredProject = { workspaceId: "ssh:box:/srv/app", repoRoot: "/srv/app", target: { kind: "ssh", hostId: "ssh-c" } };
    const sshHosts = [{ id: "ssh-c", label: "build-box", hostname: "10.0.0.9" }];
    expect(identity.accountProjectKey(ssh, SELF, remote(host(PEER)), sshHosts)).toBeNull();
    expect(deps.hostProjects).not.toHaveBeenCalled();
  });

  it("lists local, paired and SSH-on-paired projects in the account document's order", async () => {
    const peer = host(PEER);
    const { identity } = setup({ hostProjects: vi.fn(async () => [inventoryRow(peer.hostId, "over-ssh", "/srv/over-ssh")]) });
    const state = remote(peer);
    const sshHosts = [{ id: "ssh-b", label: "machine-b", hostname: "machine-b" }];
    const local: RegisteredProject = { workspaceId: "local", repoRoot: "/Users/a/local", gitRoot: null };
    const paired: RegisteredProject = {
      workspaceId: MINTED, remoteWorkspaceId: "paired", repoRoot: "/x", target: { kind: "pairedDaemon", hostId: peer.hostId },
    };
    const ssh: RegisteredProject = { workspaceId: "ssh:box:/srv/over-ssh", repoRoot: "/srv/over-ssh", target: { kind: "ssh", hostId: "ssh-b" } };
    const answered = nextChange(identity);
    identity.accountProjectKey(ssh, SELF, state, sshHosts);
    await answered;
    const entries = [local, paired, ssh].map((project) => {
      const key = identity.accountProjectKey(project, SELF, state, sshHosts)!;
      const [machineId, workspaceId] = key.split("/");
      return entry(machineId, workspaceId);
    });

    const imported = applySidebarIntent(emptyAccountSidebarDocument(), { type: "importLocal", projects: entries }, SELF);
    const reordered = applySidebarIntent(imported, { type: "reorderProjects", keys: [entries[2].key, entries[0].key, entries[1].key] }, SELF);

    expect(imported.projects.map((project) => project.key)).toEqual(["machine-a/local", "machine-b/paired", "machine-b/over-ssh"]);
    expect(reordered.projects.map((project) => project.key)).toEqual(["machine-b/over-ssh", "machine-a/local", "machine-b/paired"]);
  });

  it("gives ids the account server rejects no key", () => {
    const { identity } = setup();
    const local = (workspaceId: string): RegisteredProject => ({ workspaceId, repoRoot: "/tmp/x", gitRoot: null });
    for (const bad of ["", "a/b", "a\\b", "a~b", "-lead", "a b", "tab\there", "nul\u0000", "x".repeat(1025)]) {
      expect(identity.accountProjectKey(local(bad), SELF, remote()), JSON.stringify(bad)).toBeNull();
    }
    expect(identity.accountProjectKey(local("ferryx"), "bad/machine", remote())).toBeNull();
    expect(identity.accountProjectKey(local("ferryx"), null, remote())).toBeNull();
    const noMachineId: RegisteredProject = {
      workspaceId: MINTED, remoteWorkspaceId: "ferryx", repoRoot: "/x",
      target: { kind: "pairedDaemon", hostId: host(PEER).hostId },
    };
    expect(identity.accountProjectKey(noMachineId, SELF, remote(host(PEER, { machineId: undefined })))).toBeNull();
    expect(isAccountIdentitySegment("\uD504\uB85C\uC81D\uD2B8")).toBe(true);
    expect(identity.accountProjectKey(local("x".repeat(1024)), SELF, remote())).toBe(`${SELF}/${"x".repeat(1024)}`);
  });

  it("leaves a key undecided while the paired host, the SSH hosts or the host's inventory are unknown", () => {
    const { identity, deps } = setup();
    const peer = host(PEER);
    const paired: RegisteredProject = {
      workspaceId: MINTED, remoteWorkspaceId: "ferryx", repoRoot: "/x", target: { kind: "pairedDaemon", hostId: peer.hostId },
    };
    const hostsLoading: RemoteHostState = { hosts: {}, activeHostId: null, discovering: false };
    // A host the inventory does not list (not loaded yet, or forgotten) decides nothing.
    expect(identity.accountProjectKey(paired, SELF, hostsLoading)).toBeUndefined();
    expect(identity.accountProjectKey(paired, SELF, remote())).toBeUndefined();
    expect(identity.accountProjectKey(paired, SELF, remote(peer))).toBe("machine-b/ferryx");
    const ssh: RegisteredProject = { workspaceId: "ssh:box:/srv/app", repoRoot: "/srv/app", target: { kind: "ssh", hostId: "ssh-b" } };
    const sshHosts = [{ id: "ssh-b", label: "machine-b", hostname: "machine-b" }];
    expect(identity.accountProjectKey(ssh, SELF, hostsLoading, sshHosts)).toBeUndefined();
    expect(identity.accountProjectKey(ssh, SELF, remote(peer), null)).toBeUndefined();
    expect(identity.accountProjectKey(ssh, SELF, remote({ ...peer, online: false }), sshHosts)).toBeUndefined();
    expect(deps.hostProjects).not.toHaveBeenCalled();
  });

  it("lists an entry of a machine this desktop has not paired as a notPaired placeholder", async () => {
    const { identity, deps } = setup();
    const result = await identity.projectFromAccountEntry(entry("machine-z", "ferryx", "ferryx on z"), SELF, remote(host(PEER)));
    expect(result).toEqual({
      key: "machine-z/ferryx", machineId: "machine-z", workspaceId: "ferryx", label: "ferryx on z", unavailable: "notPaired",
    });
    expect(deps.hostProjects).not.toHaveBeenCalled();
  });

  it("opens a peer entry with the id the command mints and the inventory's root", async () => {
    const peer = host(PEER);
    const { identity, deps } = setup({ hostProjects: vi.fn(async () => [inventoryRow(peer.hostId, "ferryx", "/home/b/code/ferryx")]) });
    const answered = nextChange(identity);
    await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer));
    await answered;
    const project = await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer));
    expect(project).toMatchObject({
      workspaceId: MINTED, remoteWorkspaceId: "ferryx", repoRoot: "/home/b/code/ferryx",
      target: { kind: "pairedDaemon", hostId: peer.hostId }, hostLabel: "machine-b",
    });
    expect(deps.pairedDesktopWorkspaceId).toHaveBeenCalledWith(peer.hostId, "ferryx");
  });

  it("shows a peer entry as machineOffline before the inventory answers and while the host is offline", async () => {
    const peer = host(PEER);
    const { identity, deps } = setup({ hostProjects: vi.fn(() => new Promise<readonly AccountInventoryRow[]>(() => {})) });
    const pending = await identity.projectFromAccountEntry(entry(PEER, "ferryx", "Ferryx"), SELF, remote(peer));
    expect(pending).toMatchObject({ unavailable: "machineOffline", label: "Ferryx", machineId: PEER });
    const offline = await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(host(PEER, { online: false })));
    expect(offline).toMatchObject({ unavailable: "machineOffline" });
    expect(deps.hostProjects).toHaveBeenCalledTimes(1);
    expect(deps.pairedDesktopWorkspaceId).not.toHaveBeenCalled();
  });

  it("refetches a peer inventory that misses an entry and opens the entry once it is listed", async () => {
    vi.useFakeTimers();
    const peer = host(PEER);
    const answers = [[inventoryRow(peer.hostId, "other", "/home/b/other")], [inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")]];
    const hostProjects = vi.fn(async () => answers.shift() ?? []);
    const { identity } = setup({ hostProjects });
    const first = nextChange(identity);
    await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 3);
    await first;
    const refetched = nextChange(identity);
    const waiting = await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 3);
    expect(waiting).toMatchObject({ unavailable: "pendingInventory" });
    await refetched;
    expect(hostProjects).toHaveBeenCalledTimes(2);
    const project = await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 3);
    expect(project).toMatchObject({ workspaceId: MINTED, repoRoot: "/home/b/ferryx" });
    await vi.advanceTimersByTimeAsync(LAST_RETRY_MS);
    expect(hostProjects).toHaveBeenCalledTimes(2);
  });

  it("asks again after a peer's inventory could not be read and opens the entry", async () => {
    vi.useFakeTimers();
    const peer = host(PEER);
    const hostProjects = vi.fn(async (): Promise<readonly AccountInventoryRow[]> => [inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")]);
    hostProjects.mockRejectedValueOnce(new Error("offline")).mockRejectedValueOnce(new Error("offline"));
    const { identity } = setup({ hostProjects });
    // As the window does: every announcement resolves the entry again.
    const resolved: unknown[] = [];
    const resolve = async () => { resolved.push(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 3)); };
    identity.subscribe(() => { void resolve(); });
    await resolve();
    expect(resolved).toEqual([expect.objectContaining({ unavailable: "machineOffline" })]);
    await vi.advanceTimersByTimeAsync(LAST_RETRY_MS);
    expect(hostProjects).toHaveBeenCalledTimes(3);
    expect(resolved[resolved.length - 1]).toMatchObject({ workspaceId: MINTED, repoRoot: "/home/b/ferryx" });
    await vi.advanceTimersByTimeAsync(60_000);
    expect(hostProjects).toHaveBeenCalledTimes(3);
  });

  describe("while machines do not answer", () => {
    /** Resolves every entry, and again on every announcement, as the window does. */
    function resolving(peers: readonly HostEndpoint[], failing: ReadonlySet<string>) {
      vi.useFakeTimers();
      const reads: string[] = [];
      const hostProjects = vi.fn(async (peer: HostEndpoint): Promise<readonly AccountInventoryRow[]> => {
        reads.push(peer.machineId!);
        if (failing.has(peer.machineId!)) throw new Error("offline");
        return [inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")];
      });
      const { identity } = setup({ hostProjects });
      const pass = () => Promise.all(peers.map((peer) =>
        identity.projectFromAccountEntry(entry(peer.machineId!, "ferryx"), SELF, remote(...peers), 3)));
      identity.subscribe(() => { void pass(); });
      const count = (machineId: string) => reads.filter((read) => read === machineId).length;
      return { identity, pass, count };
    }

    it("reads a machine once per wait, however often its entries are resolved", async () => {
      const { pass, count } = resolving([host(PEER)], new Set([PEER]));
      await pass();
      for (let extra = 0; extra < 10; extra++) await pass();
      expect(count(PEER)).toBe(1);
      expect(vi.getTimerCount()).toBe(1);
      // The waits are 1, 2, 5, 15 and 30 s.
      await vi.advanceTimersByTimeAsync(8_000);
      for (let extra = 0; extra < 10; extra++) await pass();
      expect(count(PEER)).toBe(4);
      expect(vi.getTimerCount()).toBe(1);
      await vi.advanceTimersByTimeAsync(45_000);
      expect(count(PEER)).toBe(6);
      expect(vi.getTimerCount()).toBe(1);
    });

    it("keeps each machine on its own schedule and leaves an answered one alone", async () => {
      const { pass, count } = resolving([host("m-1"), host("m-2"), host("m-3")], new Set(["m-1", "m-2"]));
      await pass();
      await vi.advanceTimersByTimeAsync(8_000);
      expect([count("m-1"), count("m-2"), count("m-3")]).toEqual([4, 4, 1]);
      expect(vi.getTimerCount()).toBe(2);
    });

    it("drops the wait of a machine that answers, is unpaired or offline, or after signing out", async () => {
      const peer = host(PEER);
      const failing = new Set([PEER]);
      const { identity, pass, count } = resolving([peer], failing);
      for (const state of [remote(), remote(host(PEER, { online: false })), null]) {
        await pass();
        expect(vi.getTimerCount()).toBe(1);
        identity.dropInventoryReads(remote(peer));
        expect(vi.getTimerCount()).toBe(1);
        identity.dropInventoryReads(state);
        expect(vi.getTimerCount()).toBe(0);
      }
      // Nothing of the earlier waits is left: it is read at once.
      expect(count(PEER)).toBe(3);
      failing.clear();
      await pass();
      expect(count(PEER)).toBe(4);
      expect(vi.getTimerCount()).toBe(0);
    });

    it("reads a machine that was paired again at once", async () => {
      const { identity, pass, count } = resolving([host(PEER)], new Set([PEER]));
      await pass();
      await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(host(PEER, { generation: "8" })), 3);
      expect(count(PEER)).toBe(2);
    });
  });

  it("ignores a read that fails after the one that replaced it", async () => {
    vi.useFakeTimers();
    const peer = host(PEER);
    let failLate!: (error: Error) => void;
    const hostProjects = vi.fn(async (): Promise<readonly AccountInventoryRow[]> => [inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")]);
    hostProjects.mockReturnValueOnce(new Promise((_, reject) => { failLate = reject; }));
    const { identity } = setup({ hostProjects });
    const resolve = () => identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 3);
    await resolve();
    identity.dropInventoryReads(remote());
    const answered = nextChange(identity);
    await resolve();
    await answered;
    failLate(new Error("offline"));
    await vi.advanceTimersByTimeAsync(0);
    expect(vi.getTimerCount()).toBe(0);
    expect(await resolve()).toMatchObject({ workspaceId: MINTED });
    expect(hostProjects).toHaveBeenCalledTimes(2);
  });

  it("marks a peer entry notOnHost after the fourth miss and retries again on a new revision", async () => {
    vi.useFakeTimers();
    const peer = host(PEER);
    const hostProjects = vi.fn(async () => [inventoryRow(peer.hostId, "other", "/home/b/other")]);
    const { identity } = setup({ hostProjects });
    const loaded = nextChange(identity);
    await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1);
    await loaded;
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ unavailable: "pendingInventory" });
    await vi.advanceTimersByTimeAsync(LAST_RETRY_MS - 1);
    expect(hostProjects).toHaveBeenCalledTimes(1 + INVENTORY_RETRY_OFFSETS_MS.length - 1);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ unavailable: "pendingInventory" });
    const exhausted = nextChange(identity);
    await vi.advanceTimersByTimeAsync(1);
    await exhausted;
    expect(hostProjects).toHaveBeenCalledTimes(1 + INVENTORY_RETRY_OFFSETS_MS.length);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ unavailable: "notOnHost", label: "ferryx" });
    await vi.advanceTimersByTimeAsync(60_000);
    expect(hostProjects).toHaveBeenCalledTimes(1 + INVENTORY_RETRY_OFFSETS_MS.length);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 2))
      .toMatchObject({ unavailable: "pendingInventory" });
  });

  it("opens a peer entry through the ready host when its machine is listed under two host ids", async () => {
    const stale = host(PEER, { online: false });
    const live = host(PEER, { relayOrigin: "https://relay-2.test", hostId: remoteHostKey("https://relay-2.test", PEER) });
    const { identity, deps } = setup({ hostProjects: vi.fn(async () => [inventoryRow(live.hostId, "ferryx", "/home/b/code/ferryx")]) });
    const answered = nextChange(identity);
    await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(stale, live));
    await answered;
    const project = await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(stale, live));
    expect(project).toMatchObject({
      workspaceId: MINTED, repoRoot: "/home/b/code/ferryx", target: { kind: "pairedDaemon", hostId: live.hostId },
    });
    expect(deps.pairedDesktopWorkspaceId).toHaveBeenCalledWith(live.hostId, "ferryx");
    expect(deps.hostProjects).toHaveBeenCalledWith(expect.objectContaining({ hostId: live.hostId }));
  });

  it("counts a hung inventory retry as a miss and still reaches notOnHost", async () => {
    vi.useFakeTimers();
    const peer = host(PEER);
    let calls = 0;
    const hostProjects = vi.fn(async (): Promise<readonly AccountInventoryRow[]> => {
      calls += 1;
      if (calls === 1) return [inventoryRow(peer.hostId, "other", "/home/b/other")];
      return new Promise<readonly AccountInventoryRow[]>(() => {});
    });
    const { identity } = setup({ hostProjects });
    const loaded = nextChange(identity);
    await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 4);
    await loaded;
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 4))
      .toMatchObject({ unavailable: "pendingInventory" });
    await vi.advanceTimersByTimeAsync(LAST_RETRY_MS - 1);
    // The tries before the first one's bound fires still wait on the same hung call.
    expect(hostProjects).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(1);
    // The bound dropped the hung call, so the last try issued a fresh one.
    expect(hostProjects).toHaveBeenCalledTimes(3);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 4))
      .toMatchObject({ unavailable: "pendingInventory" });
    const settled = nextChange(identity);
    await vi.advanceTimersByTimeAsync(INVENTORY_ATTEMPT_TIMEOUT_MS);
    await settled;
    expect(hostProjects).toHaveBeenCalledTimes(3);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 4))
      .toMatchObject({ unavailable: "notOnHost", label: "ferryx" });
  });

  it("ignores a hung inventory call that answers after the call that replaced it", async () => {
    vi.useFakeTimers();
    const peer = host(PEER);
    let answerHung: (rows: readonly AccountInventoryRow[]) => void = () => undefined;
    const hostProjects = vi.fn<AccountProjectIdentityDependencies["hostProjects"]>()
      .mockResolvedValueOnce([inventoryRow(peer.hostId, "other", "/home/b/other")])
      .mockImplementationOnce(() => new Promise((resolve) => { answerHung = resolve; }))
      .mockResolvedValue([inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")]);
    const { identity } = setup({ hostProjects });
    const loaded = nextChange(identity);
    await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 4);
    await loaded;
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 4))
      .toMatchObject({ unavailable: "pendingInventory" });
    const listed = nextChange(identity);
    await vi.advanceTimersByTimeAsync(LAST_RETRY_MS);
    await listed;
    expect(hostProjects).toHaveBeenCalledTimes(3);
    // The dropped call answers last, with rows older than the ones that replaced them.
    answerHung([inventoryRow(peer.hostId, "other", "/home/b/other")]);
    await vi.advanceTimersByTimeAsync(0);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 4))
      .toMatchObject({ remoteWorkspaceId: "ferryx", repoRoot: "/home/b/ferryx", target: { kind: "pairedDaemon" } });
  });

  it("drops a hung initial inventory read after the attempt timeout and opens the entry on retry", async () => {
    vi.useFakeTimers();
    const peer = host(PEER);
    let answerHung!: (rows: readonly AccountInventoryRow[]) => void;
    const hostProjects = vi.fn<AccountProjectIdentityDependencies["hostProjects"]>()
      .mockImplementationOnce(() => new Promise((resolve) => { answerHung = resolve; }))
      .mockResolvedValue([inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")]);
    const { identity } = setup({ hostProjects });
    const resolved: unknown[] = [];
    const resolve = async () => {
      resolved.push(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1));
    };
    identity.subscribe(() => { void resolve(); });
    await resolve();
    expect(resolved).toEqual([expect.objectContaining({ unavailable: "machineOffline" })]);
    expect(hostProjects).toHaveBeenCalledTimes(1);
    // The hung call times out at INVENTORY_ATTEMPT_TIMEOUT_MS and retries after the 1 s failure wait.
    await vi.advanceTimersByTimeAsync(INVENTORY_ATTEMPT_TIMEOUT_MS + 1_000);
    expect(hostProjects).toHaveBeenCalledTimes(2);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ workspaceId: MINTED, repoRoot: "/home/b/ferryx" });
    expect(vi.getTimerCount()).toBe(0);
    // A late answer from the dropped hung call must not overwrite the fresh inventory.
    answerHung([inventoryRow(peer.hostId, "other", "/home/b/other")]);
    await vi.advanceTimersByTimeAsync(0);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ workspaceId: MINTED, repoRoot: "/home/b/ferryx" });
  });

  it("keeps a good late inventory answer after timeout or noteHostReturned, and schedules failure once", async () => {
    vi.useFakeTimers();
    const peer = host(PEER);
    let answerLate!: (rows: readonly AccountInventoryRow[]) => void;
    const hostProjects = vi.fn<AccountProjectIdentityDependencies["hostProjects"]>()
      .mockImplementationOnce(() => new Promise((resolve) => { answerLate = resolve; }));
    const { identity } = setup({ hostProjects });
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ unavailable: "machineOffline" });
    expect(hostProjects).toHaveBeenCalledTimes(1);

    // The attempt timeout schedules one back-off timer, but keeps a good answer arriving before a replacement call.
    await vi.advanceTimersByTimeAsync(INVENTORY_ATTEMPT_TIMEOUT_MS);
    expect(vi.getTimerCount()).toBe(1);
    let changes = 0;
    identity.subscribe(() => { changes += 1; });
    answerLate([inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")]);
    await vi.advanceTimersByTimeAsync(0);
    expect(changes).toBe(1);
    expect(hostProjects).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ workspaceId: MINTED, repoRoot: "/home/b/ferryx" });

    // A timed-out call that later rejects must not schedule a second failure timer.
    let rejectLate!: (error: Error) => void;
    const hostProjects2 = vi.fn<AccountProjectIdentityDependencies["hostProjects"]>()
      .mockImplementationOnce(() => new Promise((_, reject) => { rejectLate = reject; }))
      .mockResolvedValue([inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")]);
    const second = setup({ hostProjects: hostProjects2 });
    const resolveSecond = async () => {
      await second.identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1);
    };
    second.identity.subscribe(() => { void resolveSecond(); });
    await resolveSecond();
    await vi.advanceTimersByTimeAsync(INVENTORY_ATTEMPT_TIMEOUT_MS);
    expect(vi.getTimerCount()).toBe(1);
    rejectLate(new Error("timed out"));
    await vi.advanceTimersByTimeAsync(0);
    expect(vi.getTimerCount()).toBe(1);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(hostProjects2).toHaveBeenCalledTimes(2);
    expect(await second.identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ workspaceId: MINTED, repoRoot: "/home/b/ferryx" });

    // noteHostReturned while a read is in flight keeps its answer if it arrives before a replacement read starts.
    let answerReturned!: (rows: readonly AccountInventoryRow[]) => void;
    const hostProjects3 = vi.fn<AccountProjectIdentityDependencies["hostProjects"]>()
      .mockImplementationOnce(() => new Promise((resolve) => { answerReturned = resolve; }));
    const third = setup({ hostProjects: hostProjects3 });
    expect(await third.identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ unavailable: "machineOffline" });
    third.identity.noteHostReturned(peer.hostId);
    let returnedChanges = 0;
    third.identity.subscribe(() => { returnedChanges += 1; });
    answerReturned([inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")]);
    await vi.advanceTimersByTimeAsync(0);
    expect(returnedChanges).toBe(1);
    expect(hostProjects3).toHaveBeenCalledTimes(1);
    expect(await third.identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ workspaceId: MINTED, repoRoot: "/home/b/ferryx" });
  });

  it("wakes a machine at once on noteHostReturned after a long outage or exhausted notOnHost retries", async () => {
    vi.useFakeTimers();
    const peer = host(PEER);
    let online = false;
    const hostProjects = vi.fn(async (): Promise<readonly AccountInventoryRow[]> => {
      if (!online) throw new Error("offline");
      return [inventoryRow(peer.hostId, "ferryx", "/home/b/ferryx")];
    });
    const { identity } = setup({ hostProjects });
    const resolved: unknown[] = [];
    const resolve = async () => {
      resolved.push(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1));
    };
    identity.subscribe(() => { void resolve(); });
    await resolve();
    // Away long enough to hit the 30 s failure back-off cap (1 + 2 + 5 + 15 + 30 s).
    await vi.advanceTimersByTimeAsync(120_000);
    expect(resolved[resolved.length - 1]).toMatchObject({ unavailable: "machineOffline" });
    expect(vi.getTimerCount()).toBe(1);
    const readsWhileAway = hostProjects.mock.calls.length;

    // Machine returns while the 30 s timer still has time left: noteHostReturned reads it immediately.
    online = true;
    identity.noteHostReturned(peer.hostId);
    await nextChange(identity);
    expect(hostProjects.mock.calls.length).toBe(readsWhileAway + 1);
    expect(await identity.projectFromAccountEntry(entry(PEER, "ferryx"), SELF, remote(peer), 1))
      .toMatchObject({ workspaceId: MINTED, repoRoot: "/home/b/ferryx" });
    expect(vi.getTimerCount()).toBe(0);

    // Exhausted notOnHost retries on the same revision also recover when the host returns.
    const peer2 = host("machine-c");
    let hasProject = false;
    const hostProjects2 = vi.fn(async (): Promise<readonly AccountInventoryRow[]> =>
      hasProject
        ? [inventoryRow(peer2.hostId, "ferryx", "/home/c/ferryx")]
        : [inventoryRow(peer2.hostId, "other", "/home/c/other")]);
    const second = setup({ hostProjects: hostProjects2 });
    const loaded = nextChange(second.identity);
    await second.identity.projectFromAccountEntry(entry("machine-c", "ferryx"), SELF, remote(peer2), 1);
    await loaded;
    await second.identity.projectFromAccountEntry(entry("machine-c", "ferryx"), SELF, remote(peer2), 1);
    await vi.advanceTimersByTimeAsync(LAST_RETRY_MS);
    expect(await second.identity.projectFromAccountEntry(entry("machine-c", "ferryx"), SELF, remote(peer2), 1))
      .toMatchObject({ unavailable: "notOnHost" });

    hasProject = true;
    second.identity.noteHostReturned(peer2.hostId);
    const refetched = nextChange(second.identity);
    expect(await second.identity.projectFromAccountEntry(entry("machine-c", "ferryx"), SELF, remote(peer2), 1))
      .toMatchObject({ unavailable: "pendingInventory" });
    await refetched;
    expect(await second.identity.projectFromAccountEntry(entry("machine-c", "ferryx"), SELF, remote(peer2), 1))
      .toMatchObject({ workspaceId: MINTED, repoRoot: "/home/c/ferryx" });
  });

  it("opens a self entry from the local list first, else from the daemon catalog and keeps it", async () => {
    const { identity, deps, local } = setup({
      catalogProjects: vi.fn(async () => [{ workspaceId: "shared", repoRoot: "/Users/a/shared" }, { workspaceId: "x", repoRoot: "/x" }]),
    });
    local.push({ workspaceId: "ferryx", repoRoot: "/Users/a/ferryx", gitRoot: "/Users/a/ferryx" });
    expect(await identity.projectFromAccountEntry(entry(SELF, "ferryx"), SELF, remote())).toBe(local[0]);
    expect(deps.catalogProjects).not.toHaveBeenCalled();
    const fromCatalog = await identity.projectFromAccountEntry(entry(SELF, "shared"), SELF, remote());
    expect(fromCatalog).toEqual({ workspaceId: "shared", repoRoot: "/Users/a/shared", gitRoot: null });
    expect(deps.addLocalProject).toHaveBeenCalledWith(fromCatalog);
    expect(local.map((project) => project.workspaceId)).toEqual(["ferryx", "shared"]);
  });

  it("lists a self entry this machine does not have as a notOnThisMachine placeholder", async () => {
    const missing = setup({ catalogProjects: vi.fn(async () => [{ workspaceId: "other", repoRoot: "/other" }]) });
    expect(await missing.identity.projectFromAccountEntry(entry(SELF, "gone", "Gone"), SELF, remote()))
      .toEqual({ key: "machine-a/gone", machineId: SELF, workspaceId: "gone", label: "Gone", unavailable: "notOnThisMachine" });
    const unreadable = setup({ catalogProjects: vi.fn(async () => { throw new Error("catalog unreadable"); }) });
    expect(await unreadable.identity.projectFromAccountEntry(entry(SELF, "gone"), SELF, remote()))
      .toMatchObject({ unavailable: "notRead" });
    expect(missing.deps.addLocalProject).not.toHaveBeenCalled();
    expect(unreadable.deps.addLocalProject).not.toHaveBeenCalled();
  });

  it("names an older daemon on a self entry instead of saying the project left this machine", async () => {
    const upgradeRequired = { code: "DAEMON_UPGRADE_REQUIRED", message: "Malformed request: unknown variant", details: {} };
    const { identity, deps } = setup({ catalogProjects: vi.fn(async () => { throw upgradeRequired; }) });
    expect(await identity.projectFromAccountEntry(entry(SELF, "ferryx", "Ferryx"), SELF, remote()))
      .toEqual({ key: "machine-a/ferryx", machineId: SELF, workspaceId: "ferryx", label: "Ferryx", unavailable: "serviceTooOld" });
    expect(deps.addLocalProject).not.toHaveBeenCalled();
  });

  it("reports an older daemon from its capability, and an unanswered question as not older", async () => {
    expect(await setup({ closeSessionsSupported: vi.fn(async () => false) }).identity.serviceTooOld()).toBe(true);
    expect(await setup({ closeSessionsSupported: vi.fn(async () => true) }).identity.serviceTooOld()).toBe(false);
    const unanswered = setup({ closeSessionsSupported: vi.fn(async () => { throw new Error("daemon unreachable"); }) });
    expect(await unanswered.identity.serviceTooOld()).toBe(false);
  });

  it("reads the daemon catalog once for every self entry of one resolve pass", async () => {
    const { identity, deps } = setup({
      catalogProjects: vi.fn(async () => [{ workspaceId: "one", repoRoot: "/one" }, { workspaceId: "two", repoRoot: "/two" }]),
    });
    const catalog = identity.catalogOnce();
    const rows = await Promise.all(["one", "two", "gone"].map((workspaceId) =>
      identity.projectFromAccountEntry(entry(SELF, workspaceId), SELF, remote(), 1, catalog)));
    expect(rows.map((row) => ("unavailable" in row ? row.unavailable : row.repoRoot))).toEqual(["/one", "/two", "notOnThisMachine"]);
    expect(deps.catalogProjects).toHaveBeenCalledTimes(1);
    await identity.projectFromAccountEntry(entry(SELF, "gone"), SELF, remote(), 2, identity.catalogOnce());
    expect(deps.catalogProjects).toHaveBeenCalledTimes(2);
  });

  it("reads this machine's id once and asks again only while it is unknown", async () => {
    const remoteStatus = vi.fn<AccountProjectIdentityDependencies["remoteStatus"]>()
      .mockResolvedValueOnce({ machineId: null })
      .mockResolvedValue({ machineId: SELF });
    const { identity } = setup({ remoteStatus });
    expect(await identity.selfMachineId()).toBeNull();
    expect(await identity.selfMachineId()).toBe(SELF);
    expect(await identity.selfMachineId()).toBe(SELF);
    expect(remoteStatus).toHaveBeenCalledTimes(2);
  });

  it("matches a pairedDaemon project by machineId when its host re-enrolled under a new hostId", () => {
    const { identity } = setup();
    const oldHostId = "https://old-relay.test/host/machine-omarchy";
    const newHostId = "https://new-relay.test/host/machine-omarchy";
    const project: RegisteredProject = {
      workspaceId: "daemon:old-omarchy-mhc",
      remoteWorkspaceId: "mhc",
      repoRoot: "/home/projects/mhc",
      gitRoot: "/home/projects/mhc",
      target: { kind: "pairedDaemon", hostId: oldHostId },
    };
    const state = remote(host("machine-omarchy", {
      hostId: newHostId,
      name: "Omarchy",
      address: "https://new-relay.test",
      relayOrigin: "https://new-relay.test",
      generation: "2",
    }));
    expect(identity.accountProjectKey(project, SELF, state)).toBe("machine-omarchy/mhc");
  });
});
