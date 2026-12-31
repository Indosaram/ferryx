import { describe, expect, it, vi } from "vitest";

import {
  appendHistory,
  buildSessionProcessTree,
  fetchPairedProcesses,
  fetchPairedResources,
  fetchSshProcesses,
  fetchSshResources,
  fetchSystemProcesses,
  filterAndSortProcesses,
  formatBytes,
  formatDuration,
  formatPercent,
  formatProcessKillError,
  groupSessionsByWorktree,
  killPairedProcess,
  killSshProcess,
  killSystemProcess,
  resourceHosts,
  RESOURCE_HISTORY_LIMIT,
  sessionsByCost,
  sortProcesses,
  unavailableLabel,
  usageRatio,
  worktreeLabel,
  type HostResourceSnapshot,
  type ProcessListSnapshot,
  type ProcessResourceInfo,
  type SessionResourceUsage,
} from "./systemResources";
import type { HostEndpoint } from "../state/remoteHostStore";

function session(overrides: Partial<SessionResourceUsage>): SessionResourceUsage {
  return {
    sessionId: "session",
    pid: 1,
    worktreePath: null,
    cpuPercent: 0,
    residentBytes: 0,
    processCount: 1,
    ...overrides,
  };
}

describe("systemResources", () => {
  it("renders a missing metric as a dash rather than zero", () => {
    expect(formatBytes(null)).toBe("—");
    expect(formatBytes(undefined)).toBe("—");
    expect(formatBytes(Number.NaN)).toBe("—");
    expect(formatPercent(null)).toBe("—");
    expect(formatDuration(null)).toBe("—");
  });

  it("formats bytes with unit scaling", () => {
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(1024)).toBe("1.00 KB");
    expect(formatBytes(1536)).toBe("1.50 KB");
    expect(formatBytes(1024 * 1024 * 1024 * 8)).toBe("8.00 GB");
  });

  it("formats percentages and durations", () => {
    expect(formatPercent(0.426)).toBe("43%");
    expect(formatDuration(90)).toBe("1m");
    expect(formatDuration(3700)).toBe("1h 1m");
    expect(formatDuration(90000)).toBe("1d 1h");
  });

  it("derives a usage ratio only from a positive total", () => {
    expect(usageRatio(5, 10)).toBe(0.5);
    expect(usageRatio(20, 10)).toBe(1);
    expect(usageRatio(null, 10)).toBeNull();
    expect(usageRatio(5, 0)).toBeNull();
    expect(usageRatio(5, null)).toBeNull();
  });

  it("labels a session by its worktree folder and falls back to the session id", () => {
    expect(worktreeLabel(session({ worktreePath: "/Volumes/T9/project/ferryx" }))).toBe("ferryx");
    expect(worktreeLabel(session({ worktreePath: "C:\\Users\\me\\proj" }))).toBe("proj");
    expect(worktreeLabel(session({ worktreePath: null, sessionId: "abc-123" }))).toBe("abc-123");
  });

  it("orders sessions by memory and breaks ties by cpu", () => {
    const ordered = sessionsByCost([
      session({ sessionId: "small", residentBytes: 100, cpuPercent: 9 }),
      session({ sessionId: "big", residentBytes: 900, cpuPercent: 1 }),
      session({ sessionId: "mid", residentBytes: 500, cpuPercent: 2 }),
      session({ sessionId: "unknown", residentBytes: null, cpuPercent: null }),
    ]);
    expect(ordered.map((entry) => entry.sessionId)).toEqual(["big", "mid", "small", "unknown"]);
  });

  it("names only the metrics the host could not report", () => {
    expect(unavailableLabel([])).toBeNull();
    expect(unavailableLabel(undefined)).toBeNull();
    expect(unavailableLabel(null)).toBeNull();
    expect(unavailableLabel(["cpuUtilization"])).toBe("This host could not report: cpuUtilization");
    expect(unavailableLabel(["disk", "swapTotalBytes"])).toBe(
      "This host could not report: disk, swapTotalBytes",
    );
  });

  const host = { hostId: "h1", generation: "4" };
  const sample: HostResourceSnapshot = {
    sampledAtMs: 1, platform: "linux", cpuCount: 8, cpuUtilization: 0.5, loadAverage1m: null,
    memoryTotalBytes: 100, memoryUsedBytes: 25, swapTotalBytes: null, swapUsedBytes: null,
    uptimeSeconds: null, diskTotalBytes: null, diskFreeBytes: null, processCount: null,
    sessions: [], unavailable: [],
  };

  it("reads a paired host through the typed resources operation", async () => {
    const call = vi.fn(async () => ({ hostId: "h1", generation: "4", result: { kind: "resources", data: sample } }));
    await expect(fetchPairedResources(host, call)).resolves.toEqual({ status: "sampled", snapshot: sample });
    expect(call).toHaveBeenCalledWith("paired_host_operation", {
      request: { hostId: "h1", generation: "4", operation: { kind: "resources" } },
    });
  });

  it("treats missing capability as update-required, REPAIR_REQUIRED as repair-required, and anything else as unreachable", async () => {
    const refuse = (error: unknown) => vi.fn(async () => { throw error; });
    await expect(fetchPairedResources(host, refuse({ code: "PAIRED_HOST_CAPABILITY_UNAVAILABLE" })))
      .resolves.toEqual({ status: "update-required" });
    await expect(fetchPairedResources(host, refuse({ code: "REPAIR_REQUIRED" })))
      .resolves.toEqual({ status: "repair-required" });
    await expect(fetchPairedResources(host, refuse({ code: "TRANSPORT" }))).resolves.toEqual({ status: "unreachable" });
    await expect(fetchPairedResources(host, refuse("boom"))).resolves.toEqual({ status: "unreachable" });
  });

  it("rejects a cross-host or malformed answer instead of showing it", async () => {
    const answer = (value: unknown) => vi.fn(async () => value);
    await expect(fetchPairedResources(host, answer({ hostId: "other", result: { kind: "resources", data: sample } })))
      .resolves.toEqual({ status: "unreachable" });
    await expect(fetchPairedResources(host, answer({ hostId: "h1", result: { kind: "resources", data: { platform: 1 } } })))
      .resolves.toEqual({ status: "unreachable" });
    await expect(fetchPairedResources(host, answer(null))).resolves.toEqual({ status: "unreachable" });
  });

  it("samples an SSH host through its own command and never counts a refusal as idle", async () => {
    const call = vi.fn(async () => sample);
    await expect(fetchSshResources({ id: "ssh-1" }, call)).resolves.toEqual({ status: "sampled", snapshot: sample });
    expect(call).toHaveBeenCalledWith("cmd_ssh_host_resources", { hostId: "ssh-1" });
    await expect(fetchSshResources({ id: "ssh-1" }, vi.fn(async () => { throw { code: "TRANSPORT" }; })))
      .resolves.toEqual({ status: "unreachable" });
    await expect(fetchSshResources({ id: "ssh-1" }, vi.fn(async () => ({ platform: 1 }))))
      .resolves.toEqual({ status: "unreachable" });
  });

  it("lists only paired machine-grant hosts, by name", () => {
    const make = (hostId: string, name: string, extra: Partial<HostEndpoint> = {}): HostEndpoint => ({
      hostId, name, address: "", transport: "relay", authStatus: "paired", online: true, generation: "1", grantScope: "machine", ...extra,
    });
    const hosts = resourceHosts({
      b: make("b", "zed"), a: make("a", "alpha"), m: make("m", "mirror", { grantScope: "mirror" }),
      r: make("r", "revoked", { authStatus: "revoked" }), g: make("g", "nogen", { generation: undefined }),
    });
    expect(hosts.map((entry) => entry.hostId)).toEqual(["a", "b"]);
  });

  it("groups sessions by worktree and sums only known costs", () => {
    const groups = groupSessionsByWorktree([
      session({ sessionId: "a1", worktreePath: "/r/a", cpuPercent: 2, residentBytes: 100 }),
      session({ sessionId: "a2", worktreePath: "/r/a", cpuPercent: null, residentBytes: 300 }),
      session({ sessionId: "x", worktreePath: null, cpuPercent: null, residentBytes: null }),
    ], "memory");
    expect(groups.map((group) => [group.label, group.cpuPercent, group.residentBytes, group.sessions.map((s) => s.sessionId)])).toEqual([
      ["a", 2, 400, ["a2", "a1"]],
      ["Other sessions", null, null, ["x"]],
    ]);
  });

  it("keeps a bounded history and records a missing reading as a gap", () => {
    let history = appendHistory(undefined, sample);
    history = appendHistory(history, { ...sample, cpuUtilization: null, memoryTotalBytes: null });
    expect(history).toEqual({ cpu: [0.5, null], memory: [0.25, null] });
    for (let i = 0; i < RESOURCE_HISTORY_LIMIT + 5; i += 1) history = appendHistory(history, sample);
    expect(history.cpu).toHaveLength(RESOURCE_HISTORY_LIMIT);
  });

  it("sorts processes by memory, cpu, and name with deterministic pid tie-breakers", () => {
    const procs = [
      { pid: 10, name: "zeta", cpuPercent: 80, residentBytes: 100 },
      { pid: 20, name: "alpha", cpuPercent: 1, residentBytes: 900 },
      { pid: 35, name: "mid", cpuPercent: 20, residentBytes: 400 },
      { pid: 30, name: "mid", cpuPercent: 20, residentBytes: 400 },
    ];
    expect(sortProcesses(procs, "memory").map((p) => p.pid)).toEqual([20, 30, 35, 10]);
    expect(sortProcesses(procs, "cpu").map((p) => p.pid)).toEqual([10, 30, 35, 20]);
    expect(sortProcesses(procs, "name").map((p) => p.pid)).toEqual([20, 30, 35, 10]);
  });

  const processSnapshot: ProcessListSnapshot = {
    sampledAtMs: 2,
    platform: "linux",
    totalCount: 2,
    truncated: false,
    processes: [
      { pid: 100, parentPid: 1, name: "zsh", startedAt: 10, cpuPercent: 0.5, residentBytes: 1000, sessionId: "s-1" },
      { pid: 101, parentPid: 100, name: "cargo", startedAt: 11, cpuPercent: 50, residentBytes: 5000, sessionId: "s-1" },
    ],
    unavailable: [],
  };

  it("reads and kills local daemon processes via typed commands", async () => {
    const fetchCall = vi.fn(async () => processSnapshot);
    await expect(fetchSystemProcesses("s-1", fetchCall)).resolves.toEqual(processSnapshot);
    expect(fetchCall).toHaveBeenCalledWith("cmd_system_processes", { sessionId: "s-1" });

    const killCall = vi.fn(async () => null);
    await expect(killSystemProcess(101, 11, killCall)).resolves.toBeUndefined();
    expect(killCall).toHaveBeenCalledWith("cmd_system_kill_process", { pid: 101, startedAt: 11 });
  });

  it("reads paired host processes and classifies capability/repair refusals", async () => {
    const call = vi.fn(async () => ({
      hostId: "h1",
      generation: "4",
      result: { kind: "resourceProcesses", data: processSnapshot },
    }));
    await expect(fetchPairedProcesses(host, "s-1", call)).resolves.toEqual({
      status: "sampled",
      snapshot: processSnapshot,
    });
    expect(call).toHaveBeenCalledWith("paired_host_operation", {
      request: {
        hostId: "h1",
        generation: "4",
        operation: { kind: "resourceProcesses", sessionId: "s-1" },
      },
    });

    const refuse = (error: unknown) => vi.fn(async () => { throw error; });
    await expect(fetchPairedProcesses(host, null, refuse({ code: "PAIRED_HOST_CAPABILITY_UNAVAILABLE" })))
      .resolves.toEqual({ status: "update-required" });
    await expect(fetchPairedProcesses(host, null, refuse({ code: "REPAIR_REQUIRED" })))
      .resolves.toEqual({ status: "repair-required" });
    await expect(fetchPairedProcesses(host, null, refuse({ code: "HOST_UNAVAILABLE" })))
      .resolves.toEqual({ status: "unreachable" });
    await expect(
      fetchPairedProcesses(
        host,
        null,
        vi.fn(async () => ({ hostId: "other", result: { kind: "resourceProcesses", data: processSnapshot } })),
      ),
    ).resolves.toEqual({ status: "unreachable" });
  });

  it("kills paired and SSH processes and rejects malformed paired envelopes", async () => {
    const pairedOk = vi.fn(async () => ({
      hostId: "h1",
      generation: "4",
      result: { kind: "killProcess", data: null },
    }));
    await expect(killPairedProcess(host, 101, 11, pairedOk)).resolves.toBeUndefined();
    expect(pairedOk).toHaveBeenCalledWith("paired_host_operation", {
      request: {
        hostId: "h1",
        generation: "4",
        operation: { kind: "killProcess", pid: 101, startedAt: 11 },
      },
    });
    await expect(
      killPairedProcess(host, 101, null, vi.fn(async () => ({ hostId: "wrong", result: { kind: "killProcess" } }))),
    ).rejects.toMatchObject({ code: "PAIRED_HOST_INVALID_RESPONSE" });

    const sshFetch = vi.fn(async () => processSnapshot);
    await expect(fetchSshProcesses({ id: "ssh-1" }, sshFetch)).resolves.toEqual({
      status: "sampled",
      snapshot: processSnapshot,
    });
    expect(sshFetch).toHaveBeenCalledWith("cmd_ssh_host_processes", { hostId: "ssh-1" });

    const sshKill = vi.fn(async () => null);
    await expect(killSshProcess({ id: "ssh-1" }, 101, 11, sshKill)).resolves.toBeUndefined();
    expect(sshKill).toHaveBeenCalledWith("cmd_ssh_host_kill_process", {
      hostId: "ssh-1",
      pid: 101,
      startedAt: 11,
    });
  });

  it("builds a cycle-safe pre-order session process tree and supports subtree-only mode", () => {
    const rows: ProcessResourceInfo[] = [
      { pid: 10, parentPid: 1, name: "zsh", cpuPercent: 0.1, residentBytes: 100 },
      { pid: 20, parentPid: 10, name: "small", cpuPercent: 1, residentBytes: 200 },
      { pid: 21, parentPid: 10, name: "big", cpuPercent: 2, residentBytes: 800 },
      { pid: 30, parentPid: 21, name: "leaf", cpuPercent: 5, residentBytes: 300 },
      { pid: 40, parentPid: 41, name: "cyc-a", cpuPercent: 0, residentBytes: 50 },
      { pid: 41, parentPid: 40, name: "cyc-b", cpuPercent: 0, residentBytes: 90 },
    ];
    const full = buildSessionProcessTree(rows, 10);
    expect(full.map((n) => [n.process.pid, n.depth])).toEqual([
      [10, 0],
      [21, 1],
      [30, 2],
      [20, 1],
      [41, 0],
      [40, 1],
    ]);

    const subtreeOnly = buildSessionProcessTree(rows, 10, { includeOrphans: false });
    expect(subtreeOnly.map((n) => [n.process.pid, n.depth])).toEqual([
      [10, 0],
      [21, 1],
      [30, 2],
      [20, 1],
    ]);
    expect(buildSessionProcessTree(rows, 999, { includeOrphans: false })).toEqual([]);
  });

  it("filters processes by name, pid, or sessionId and sorts by memory, cpu, or name", () => {
    const rows: ProcessResourceInfo[] = [
      { pid: 10, parentPid: 1, name: "zeta", cpuPercent: 80, residentBytes: 100, sessionId: "sess-a" },
      { pid: 20, parentPid: 1, name: "alpha", cpuPercent: 5, residentBytes: 900 },
      { pid: 30, parentPid: 1, name: "mid", cpuPercent: 40, residentBytes: 400 },
    ];
    expect(filterAndSortProcesses(rows, "", "memory").map((p) => p.pid)).toEqual([20, 30, 10]);
    expect(filterAndSortProcesses(rows, "", "cpu").map((p) => p.pid)).toEqual([10, 30, 20]);
    expect(filterAndSortProcesses(rows, "", "name").map((p) => p.pid)).toEqual([20, 30, 10]);
    expect(filterAndSortProcesses(rows, "20", "memory").map((p) => p.pid)).toEqual([20]);
    expect(filterAndSortProcesses(rows, "sess-a", "memory").map((p) => p.pid)).toEqual([10]);
  });

  it("normalizes omitted unavailable field to an empty array across local, paired, and SSH process lists", async () => {
    const { unavailable: _omit, ...withoutUnavailable } = processSnapshot;
    await expect(fetchSystemProcesses(null, vi.fn(async () => withoutUnavailable))).resolves.toEqual(processSnapshot);
    await expect(
      fetchPairedProcesses(
        host,
        null,
        vi.fn(async () => ({ hostId: "h1", generation: "4", result: { kind: "resourceProcesses", data: withoutUnavailable } })),
      ),
    ).resolves.toEqual({ status: "sampled", snapshot: processSnapshot });
    await expect(fetchSshProcesses({ id: "ssh-1" }, vi.fn(async () => withoutUnavailable))).resolves.toEqual({
      status: "sampled",
      snapshot: processSnapshot,
    });
  });

  it("classifies UNSUPPORTED as unsupported on paired and SSH process fetches", async () => {
    const refuse = (error: unknown) => vi.fn(async () => { throw error; });
    await expect(fetchPairedProcesses(host, null, refuse({ code: "UNSUPPORTED" }))).resolves.toEqual({
      status: "unsupported",
    });
    await expect(fetchSshProcesses({ id: "ssh-1" }, refuse({ code: "UNSUPPORTED" }))).resolves.toEqual({
      status: "unsupported",
    });
  });

  it("formats structured process-kill error codes including nested machineError codes and ambiguous delivery", () => {
    expect(formatProcessKillError({ code: "PROCESS_PROTECTED" })).toContain("protected");
    expect(formatProcessKillError({ code: "PROCESS_NOT_FOUND" })).toContain("no longer running");
    expect(
      formatProcessKillError({
        code: "PAIRED_HOST_REMOTE_ERROR",
        machineError: { code: "PROCESS_IDENTITY_MISMATCH" },
      }),
    ).toContain("reused");
    expect(formatProcessKillError({ code: "PERMISSION_DENIED" })).toContain("Permission denied");
    expect(formatProcessKillError({ code: "FORBIDDEN" })).toContain("not authorized");
    expect(formatProcessKillError({ code: "UNAUTHORIZED" })).toContain("authorization expired");
    expect(formatProcessKillError({ code: "TOKEN_EXPIRED" })).toContain("authorization expired");
    expect(formatProcessKillError({ code: "STALE_GENERATION" })).toContain("changed");
    expect(formatProcessKillError({ code: "UNSUPPORTED" })).toContain("not supported");
    expect(formatProcessKillError({ code: "DAEMON_UPGRADE_REQUIRED" })).toContain("background service");
    expect(formatProcessKillError({ code: "PAIRED_HOST_CAPABILITY_UNAVAILABLE" })).toContain("Update Ferryx");
    expect(formatProcessKillError({ code: "REPAIR_REQUIRED" })).toContain("Add it again");
    expect(formatProcessKillError({ code: "HOST_UNAVAILABLE" })).toContain("Could not reach");
    expect(formatProcessKillError({ code: "HOST_UNAVAILABLE", ambiguous: true })).toContain("may or may not have stopped");
    expect(formatProcessKillError({ code: "OPERATION_OUTCOME_UNKNOWN" })).toContain("may or may not have stopped");
    expect(formatProcessKillError({ code: "INTERNAL_ERROR", details: { type: "ambiguousDelivery" } })).toContain(
      "may or may not have stopped",
    );
    const unknown = formatProcessKillError({ code: "UNKNOWN_OTHER", message: "custom error" });
    expect(unknown).not.toContain("custom error");
    expect(unknown).not.toContain("UNKNOWN_OTHER");
    expect(unknown).toContain("Couldn't terminate the process.");
    expect(formatProcessKillError(null)).toContain("Couldn't terminate the process.");
  });
});
