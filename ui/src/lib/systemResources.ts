import { invoke } from "@tauri-apps/api/core";

import type { HostEndpoint } from "../state/remoteHostStore";
import type { SshHost } from "./sshHosts";

export type ProcessResourceUsage = {
  pid: number;
  name: string;
  cpuPercent?: number | null;
  residentBytes?: number | null;
};

export type SessionResourceUsage = {
  sessionId: string;
  pid: number | null;
  worktreePath: string | null;
  cpuPercent: number | null;
  residentBytes: number | null;
  processCount: number | null;
  /** Primary running process in this session's tree; absent on older daemons. */
  processName?: string | null;
  /** Individual processes in this session's tree; absent on older daemons. */
  processes?: ProcessResourceUsage[];
};

/**
 * The operating system's own memory-pressure verdict, normalized by the daemon sampler
 * (`MemoryPressureLevel`). A host that cannot say omits it; that is `Unavailable`, never `Nominal`.
 */
export type MemoryPressureLevel = "Nominal" | "Warning" | "Critical";

export type HostResourceSnapshot = {
  sampledAtMs: number;
  platform: string;
  cpuCount: number;
  cpuUtilization: number | null;
  /** Idle share of the whole machine, `0..=1`; additive (`resourcePressureV1`), absent on older hosts. */
  cpuIdleRatio?: number | null;
  /** Diagnostic only: placement never reads the load average. */
  loadAverage1m: number | null;
  /** Additive (`resourcePressureV1`); absent when the host cannot report it. */
  memoryPressure?: MemoryPressureLevel | null;
  memoryTotalBytes: number | null;
  memoryUsedBytes: number | null;
  swapTotalBytes: number | null;
  swapUsedBytes: number | null;
  uptimeSeconds: number | null;
  diskTotalBytes: number | null;
  diskFreeBytes: number | null;
  processCount: number | null;
  sessions: SessionResourceUsage[];
  /** Top named processes across the host; absent on older daemons or host-only probes. */
  topProcesses?: ProcessResourceUsage[];
  /** Private/Tailscale IP addresses held by this host for SSH/paired deduplication. */
  hostAddresses?: string[];
  /** System hostname reported by this host for machine deduplication. */
  hostName?: string | null;
  unavailable: string[];
  /** Cores a held heavy workload window takes from placement; only remote reads carry it. */
  heldCores?: number;
};

export const RESOURCE_SAMPLE_INTERVAL_MS = 2000;

/** An SSH sample spawns a whole `ssh` child, so it runs far less often than a local one. */
export const SSH_RESOURCE_SAMPLE_INTERVAL_MS = 15000;

export async function fetchSystemResources(): Promise<HostResourceSnapshot> {
  return await invoke<HostResourceSnapshot>("cmd_system_resources");
}

/** Host capability that serves `GET /api/v1/resources`. */
export const RESOURCE_USAGE_CAPABILITY = "resourceUsageV1";

/** Host capability that serves `GET /api/v1/resources/processes` and `POST /api/v1/resources/processes/kill`. */
export const RESOURCE_PROCESSES_CAPABILITY = "resourceProcessesV1";

export type ProcessResourceInfo = {
  pid: number;
  parentPid: number;
  name: string;
  startedAt?: number | null;
  cpuPercent: number | null;
  residentBytes: number | null;
  sessionId?: string | null;
  protected?: boolean;
};

export type ProcessListSnapshot = {
  sampledAtMs: number;
  platform: string;
  totalCount: number;
  truncated: boolean;
  processes: ProcessResourceInfo[];
  unavailable: string[];
};

export type PairedProcessListResult =
  | { status: "sampled"; snapshot: ProcessListSnapshot }
  | { status: "unreachable" }
  | { status: "update-required" }
  | { status: "repair-required" }
  | { status: "unsupported" };

/** A paired machine's sample. A host that cannot answer is unknown, never idle. */
export type PairedResourceResult =
  | { status: "sampled"; snapshot: HostResourceSnapshot }
  | { status: "unreachable" }
  | { status: "update-required" }
  | { status: "repair-required" };

export type PairedInvoke = (command: "paired_host_operation", args: { request: unknown }) => Promise<unknown>;

/** Paired machines with a machine grant: the only hosts whose resources this desktop may read. */
export function resourceHosts(hosts: Readonly<Record<string, HostEndpoint>>): HostEndpoint[] {
  return Object.values(hosts)
    .filter((host) => host.authStatus === "paired" && host.grantScope === "machine" && host.generation)
    .sort((a, b) => (a.displayName ?? a.name).localeCompare(b.displayName ?? b.name));
}

/** Routes to `cmd_ssh_host_resources`; a host that fails is unknown, never idle. */
export async function fetchSshResources(
  host: Pick<SshHost, "id">,
  call: (command: "cmd_ssh_host_resources", args: { hostId: string }) => Promise<unknown>
    = (command, args) => invoke<unknown>(command, args),
): Promise<PairedResourceResult> {
  try {
    const raw = await call("cmd_ssh_host_resources", { hostId: host.id });
    return isSnapshot(raw) ? { status: "sampled", snapshot: raw } : { status: "unreachable" };
  } catch {
    return { status: "unreachable" };
  }
}

function errorCode(error: unknown): string | null {
  if (!error || typeof error !== "object") return null;
  const record = error as { code?: unknown; machineError?: { code?: unknown } | null };
  if (record.machineError && typeof record.machineError === "object" && typeof record.machineError.code === "string") {
    return record.machineError.code;
  }
  return typeof record.code === "string" ? record.code : null;
}

function isSnapshot(value: unknown): value is HostResourceSnapshot {
  if (!value || typeof value !== "object") return false;
  const row = value as Partial<HostResourceSnapshot>;
  return typeof row.platform === "string" && typeof row.cpuCount === "number"
    && Array.isArray(row.sessions) && Array.isArray(row.unavailable);
}

function isProcessListSnapshot(value: unknown): value is ProcessListSnapshot {
  if (!value || typeof value !== "object") return false;
  const row = value as Partial<ProcessListSnapshot>;
  return typeof row.platform === "string"
    && typeof row.totalCount === "number"
    && typeof row.truncated === "boolean"
    && Array.isArray(row.processes)
    && (row.unavailable === undefined || Array.isArray(row.unavailable));
}

function normalizeProcessListSnapshot(raw: ProcessListSnapshot): ProcessListSnapshot {
  return Array.isArray(raw.unavailable) ? raw : { ...raw, unavailable: [] };
}

export async function fetchSystemProcesses(
  sessionId?: string | null,
  call: (command: "cmd_system_processes", args: { sessionId: string | null }) => Promise<unknown>
    = (command, args) => invoke<unknown>(command, args),
): Promise<ProcessListSnapshot> {
  const raw = await call("cmd_system_processes", { sessionId: sessionId ?? null });
  if (!isProcessListSnapshot(raw)) {
    throw { code: "INTERNAL_ERROR", message: "Invalid process list response from daemon." };
  }
  return normalizeProcessListSnapshot(raw);
}

export async function killSystemProcess(
  pid: number,
  startedAt?: number | null,
  call: (command: "cmd_system_kill_process", args: { pid: number; startedAt: number | null }) => Promise<unknown>
    = (command, args) => invoke<unknown>(command, args),
): Promise<void> {
  await call("cmd_system_kill_process", { pid, startedAt: startedAt ?? null });
}

export async function fetchPairedProcesses(
  host: Pick<HostEndpoint, "hostId" | "generation">,
  sessionId?: string | null,
  call: PairedInvoke = (command, args) => invoke<unknown>(command, args),
): Promise<PairedProcessListResult> {
  try {
    const operation = sessionId
      ? { kind: "resourceProcesses", sessionId }
      : { kind: "resourceProcesses" };
    const raw = await call("paired_host_operation", {
      request: { hostId: host.hostId, generation: host.generation, operation },
    });
    const envelope = raw && typeof raw === "object" ? (raw as { hostId?: unknown; result?: unknown }) : {};
    const result = envelope.result && typeof envelope.result === "object"
      ? (envelope.result as { kind?: unknown; data?: unknown })
      : {};
    if (envelope.hostId !== host.hostId || result.kind !== "resourceProcesses" || !isProcessListSnapshot(result.data)) {
      return { status: "unreachable" };
    }
    return { status: "sampled", snapshot: normalizeProcessListSnapshot(result.data) };
  } catch (error) {
    const code = errorCode(error);
    if (code === "PAIRED_HOST_CAPABILITY_UNAVAILABLE") return { status: "update-required" };
    if (code === "REPAIR_REQUIRED") return { status: "repair-required" };
    if (code === "UNSUPPORTED") return { status: "unsupported" };
    return { status: "unreachable" };
  }
}

export async function killPairedProcess(
  host: Pick<HostEndpoint, "hostId" | "generation">,
  pid: number,
  startedAt?: number | null,
  call: PairedInvoke = (command, args) => invoke<unknown>(command, args),
): Promise<void> {
  const operation = startedAt !== null && startedAt !== undefined
    ? { kind: "killProcess", pid, startedAt }
    : { kind: "killProcess", pid };
  const raw = await call("paired_host_operation", {
    request: { hostId: host.hostId, generation: host.generation, operation },
  });
  const envelope = raw && typeof raw === "object" ? (raw as { hostId?: unknown; result?: unknown }) : {};
  const result = envelope.result && typeof envelope.result === "object"
    ? (envelope.result as { kind?: unknown })
    : {};
  if (envelope.hostId !== host.hostId || result.kind !== "killProcess") {
    throw { code: "PAIRED_HOST_INVALID_RESPONSE", message: "Unexpected response from paired host." };
  }
}

export async function fetchSshProcesses(
  host: Pick<SshHost, "id">,
  call: (command: "cmd_ssh_host_processes", args: { hostId: string }) => Promise<unknown>
    = (command, args) => invoke<unknown>(command, args),
): Promise<PairedProcessListResult> {
  try {
    const raw = await call("cmd_ssh_host_processes", { hostId: host.id });
    return isProcessListSnapshot(raw)
      ? { status: "sampled", snapshot: normalizeProcessListSnapshot(raw) }
      : { status: "unreachable" };
  } catch (error) {
    if (errorCode(error) === "UNSUPPORTED") return { status: "unsupported" };
    return { status: "unreachable" };
  }
}

export async function killSshProcess(
  host: Pick<SshHost, "id">,
  pid: number,
  startedAt?: number | null,
  call: (command: "cmd_ssh_host_kill_process", args: { hostId: string; pid: number; startedAt: number | null }) => Promise<unknown>
    = (command, args) => invoke<unknown>(command, args),
): Promise<void> {
  await call("cmd_ssh_host_kill_process", {
    hostId: host.id,
    pid,
    startedAt: startedAt ?? null,
  });
}

export async function fetchPairedResources(
  host: Pick<HostEndpoint, "hostId" | "generation">,
  call: PairedInvoke = (command, args) => invoke<unknown>(command, args),
): Promise<PairedResourceResult> {
  try {
    const raw = await call("paired_host_operation", {
      request: { hostId: host.hostId, generation: host.generation, operation: { kind: "resources" } },
    });
    const envelope = raw && typeof raw === "object" ? (raw as { hostId?: unknown; result?: unknown }) : {};
    const result = envelope.result && typeof envelope.result === "object"
      ? (envelope.result as { kind?: unknown; data?: unknown })
      : {};
    if (envelope.hostId !== host.hostId || result.kind !== "resources" || !isSnapshot(result.data)) {
      return { status: "unreachable" };
    }
    return { status: "sampled", snapshot: result.data };
  } catch (error) {
    const code = errorCode(error);
    if (code === "PAIRED_HOST_CAPABILITY_UNAVAILABLE") return { status: "update-required" };
    if (code === "REPAIR_REQUIRED") return { status: "repair-required" };
    return { status: "unreachable" };
  }
}

export type ResourceSort = "name" | "cpu" | "memory";

export type WorktreeResourceGroup = {
  key: string;
  label: string;
  cpuPercent: number | null;
  residentBytes: number | null;
  sessions: SessionResourceUsage[];
};

function sumKnown(values: readonly (number | null)[]): number | null {
  const known = values.filter((value): value is number => value !== null && Number.isFinite(value));
  return known.length === 0 ? null : known.reduce((total, value) => total + value, 0);
}

function compareBy(sort: ResourceSort) {
  return (left: { label: string; cpuPercent: number | null; residentBytes: number | null },
    right: { label: string; cpuPercent: number | null; residentBytes: number | null }) => {
    if (sort === "name") return left.label.localeCompare(right.label);
    const primary = sort === "cpu"
      ? (right.cpuPercent ?? -1) - (left.cpuPercent ?? -1)
      : (right.residentBytes ?? -1) - (left.residentBytes ?? -1);
    return primary !== 0 ? primary : left.label.localeCompare(right.label);
  };
}

/** Sessions grouped by worktree with summed known costs; an unknown session adds nothing. */
export function groupSessionsByWorktree(
  sessions: readonly SessionResourceUsage[],
  sort: ResourceSort,
): WorktreeResourceGroup[] {
  const groups = new Map<string, SessionResourceUsage[]>();
  for (const session of sessions) {
    const key = session.worktreePath ?? "";
    let bucket = groups.get(key);
    if (!bucket) {
      bucket = [];
      groups.set(key, bucket);
    }
    bucket.push(session);
  }
  const order = compareBy(sort);
  return [...groups.entries()]
    .map(([key, members]) => ({
      key,
      label: key === "" ? "Other sessions" : worktreeLabel(members[0]!),
      cpuPercent: sumKnown(members.map((member) => member.cpuPercent)),
      residentBytes: sumKnown(members.map((member) => member.residentBytes)),
      sessions: members
        .map((member) => ({
          member,
          label: member.processName?.trim() || member.sessionId,
          cpuPercent: member.cpuPercent,
          residentBytes: member.residentBytes,
        }))
        .sort(order)
        .map(({ member }) => member),
    }))
    .sort(order);
}

/** Oldest-first bounded history; a missing reading is kept as a gap rather than a zero. */
export const RESOURCE_HISTORY_LIMIT = 60;

export type ResourceHistory = { cpu: (number | null)[]; memory: (number | null)[] };

export function appendHistory(history: ResourceHistory | undefined, snapshot: HostResourceSnapshot): ResourceHistory {
  const push = (values: (number | null)[] | undefined, next: number | null) =>
    [...(values ?? []), next].slice(-RESOURCE_HISTORY_LIMIT);
  return {
    cpu: push(history?.cpu, snapshot.cpuUtilization),
    memory: push(history?.memory, usageRatio(snapshot.memoryUsedBytes, snapshot.memoryTotalBytes)),
  };
}

export function formatBytes(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) return "—";
  if (value < 1024) return `${Math.round(value)} B`;
  const units = ["KB", "MB", "GB", "TB", "PB"] as const;
  let next = value;
  let unit = -1;
  do {
    next /= 1024;
    unit += 1;
  } while (next >= 1024 && unit < units.length - 1);
  const digits = next >= 100 ? 0 : next >= 10 ? 1 : 2;
  return `${next.toFixed(digits)} ${units[unit]}`;
}

export function formatPercent(ratio: number | null | undefined): string {
  if (ratio === null || ratio === undefined || !Number.isFinite(ratio)) return "—";
  return `${Math.round(ratio * 100)}%`;
}

export function formatDuration(seconds: number | null | undefined): string {
  if (seconds === null || seconds === undefined || !Number.isFinite(seconds) || seconds < 0) return "—";
  const days = Math.floor(seconds / 86400);
  const hours = Math.floor((seconds % 86400) / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  if (days > 0) return `${days}d ${hours}h`;
  if (hours > 0) return `${hours}h ${minutes}m`;
  return `${minutes}m`;
}

export function usageRatio(used: number | null | undefined, total: number | null | undefined): number | null {
  if (used === null || used === undefined || total === null || total === undefined) return null;
  if (!Number.isFinite(used) || !Number.isFinite(total) || total <= 0) return null;
  return Math.min(1, Math.max(0, used / total));
}

export function worktreeLabel(session: SessionResourceUsage): string {
  const path = session.worktreePath;
  if (!path) return session.sessionId;
  const parts = path.split(/[\\/]/).filter((part) => part.length > 0);
  return parts[parts.length - 1] ?? session.sessionId;
}

export function sortProcesses(
  processes: readonly ProcessResourceUsage[],
  sort: ResourceSort,
): ProcessResourceUsage[] {
  return [...processes].sort((left, right) => {
    if (sort === "name") {
      const byName = left.name.localeCompare(right.name);
      return byName !== 0 ? byName : left.pid - right.pid;
    }
    if (sort === "cpu") {
      const byCpu = (right.cpuPercent ?? -1) - (left.cpuPercent ?? -1);
      if (byCpu !== 0) return byCpu;
      const byMem = (right.residentBytes ?? -1) - (left.residentBytes ?? -1);
      if (byMem !== 0) return byMem;
      const byName = left.name.localeCompare(right.name);
      return byName !== 0 ? byName : left.pid - right.pid;
    }
    const byMem = (right.residentBytes ?? -1) - (left.residentBytes ?? -1);
    if (byMem !== 0) return byMem;
    const byCpu = (right.cpuPercent ?? -1) - (left.cpuPercent ?? -1);
    if (byCpu !== 0) return byCpu;
    const byName = left.name.localeCompare(right.name);
    return byName !== 0 ? byName : left.pid - right.pid;
  });
}

export function sessionsByCost(sessions: readonly SessionResourceUsage[]): SessionResourceUsage[] {
  return [...sessions].sort((left, right) => {
    const memory = (right.residentBytes ?? 0) - (left.residentBytes ?? 0);
    if (memory !== 0) return memory;
    return (right.cpuPercent ?? 0) - (left.cpuPercent ?? 0);
  });
}

export function unavailableLabel(names: readonly string[] | null | undefined): string | null {
  if (!names || names.length === 0) return null;
  return `This host could not report: ${names.join(", ")}`;
}

/** A sample older than this says nothing about the host now (hub `placement::SAMPLE_MAX_AGE_MS`). */
export const PLACEMENT_SAMPLE_MAX_AGE_MS = 90_000;
/** The hub guard's default free-disk floor (`lanes::guard::DEFAULT_DISK_FREE_MIN_GB`). */
export const DEFAULT_DISK_FREE_MIN_GB = 50;
const BYTES_PER_GIB = 1_073_741_824;

export type PlacementReject =
  | "STALE_SAMPLE"
  | "INSUFFICIENT_DISK"
  | "CRITICAL_MEMORY_PRESSURE"
  | "NO_OPEN_SEATS";

/** Agents one host runs at once: one and a half per core, never fewer than four. */
export function seatCap(cpuCount: number): number {
  return Math.max(4, Math.floor(1.5 * cpuCount));
}

/** Idle CPU share, `0..=1`: the reported idle ratio, else the complement of utilization. */
export function idleRatio(snapshot: Pick<HostResourceSnapshot, "cpuIdleRatio" | "cpuUtilization">): number | null {
  const idle = snapshot.cpuIdleRatio ?? (snapshot.cpuUtilization === null ? null : 1 - snapshot.cpuUtilization);
  if (idle === null || idle === undefined || !Number.isFinite(idle)) return null;
  return Math.min(1, Math.max(0, idle));
}

/** Older than the placement window, or stamped further ahead than it (clock skew). */
export function isSampleStale(sampledAtMs: number, nowMs: number): boolean {
  return nowMs - sampledAtMs > PLACEMENT_SAMPLE_MAX_AGE_MS || sampledAtMs > nowMs + PLACEMENT_SAMPLE_MAX_AGE_MS;
}

export type PlacementMetrics = {
  idleRatio: number | null;
  memoryPressure: MemoryPressureLevel | "Unavailable";
  diskFloorBytes: number;
  /** `null` when the host cannot measure its disk: it is not known to have room. */
  diskBelowFloor: boolean | null;
  seatCap: number;
  working: number;
  openSeats: number;
  heldCores: number;
  /** A held heavy workload window pauses quiet windows and takes `heldCores` from placement. */
  heavyWindow: boolean;
  ageMs: number;
  stale: boolean;
  /** `min(cores * idle, cores - held) + 2 * openSeats`; `null` when the host takes no lane now. */
  score: number | null;
  reject: PlacementReject | null;
};

/**
 * The hub's placement reading of one sample (`lanes::placement::score`), for display. The load
 * average is never an input.
 */
export function placementMetrics(
  snapshot: HostResourceSnapshot,
  { nowMs, working, diskFreeMinGb = DEFAULT_DISK_FREE_MIN_GB }: { nowMs: number; working: number; diskFreeMinGb?: number },
): PlacementMetrics {
  const cap = seatCap(snapshot.cpuCount);
  const held = snapshot.heldCores !== undefined && Number.isFinite(snapshot.heldCores) ? Math.max(0, snapshot.heldCores) : 0;
  const idle = idleRatio(snapshot);
  const diskFloorBytes = diskFreeMinGb * BYTES_PER_GIB;
  const diskBelowFloor = snapshot.diskFreeBytes === null ? null : snapshot.diskFreeBytes < diskFloorBytes;
  const pressure = snapshot.memoryPressure ?? "Unavailable";
  const stale = isSampleStale(snapshot.sampledAtMs, nowMs);
  let reject: PlacementReject | null = null;
  if (stale) reject = "STALE_SAMPLE";
  else if (diskBelowFloor !== false) reject = "INSUFFICIENT_DISK";
  else if (pressure === "Critical") reject = "CRITICAL_MEMORY_PRESSURE";
  else if (working >= cap) reject = "NO_OPEN_SEATS";
  const openSeats = Math.max(0, cap - working);
  const cores = snapshot.cpuCount;
  const score = reject === null
    ? Math.min(cores * (idle ?? 0), Math.max(0, cores - held)) + 2 * openSeats
    : null;
  return {
    idleRatio: idle,
    memoryPressure: pressure,
    diskFloorBytes,
    diskBelowFloor,
    seatCap: cap,
    working,
    openSeats,
    heldCores: held,
    heavyWindow: held > 0,
    ageMs: Math.max(0, nowMs - snapshot.sampledAtMs),
    stale,
    score,
    reject,
  };
}

export const PLACEMENT_REJECT_LABEL: Record<PlacementReject, string> = {
  STALE_SAMPLE: "Stale sample",
  INSUFFICIENT_DISK: "Disk below floor",
  CRITICAL_MEMORY_PRESSURE: "Critical memory pressure",
  NO_OPEN_SEATS: "No open seats",
};

export function formatScore(score: number | null): string {
  return score === null ? "—" : score.toFixed(1);
}

/** One active cloud-host lease (`cloud_host::pool::PoolLease`), shown read-only. */
export type CloudPoolLease = {
  leaseId: string;
  machine: string;
  ownerPid: number;
  taskId: string | null;
  acquiredAt: number;
};

/** Strips control, ANSI-introducing and bidi-override characters from a remote-supplied name. */
export function displaySafeText(value: string): string {
  return value.replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, "").trim();
}

export type ProcessTreeNode = {
  process: ProcessResourceInfo;
  depth: number;
};

function compareProcessesByCost(left: ProcessResourceInfo, right: ProcessResourceInfo): number {
  const mem = (right.residentBytes ?? -1) - (left.residentBytes ?? -1);
  if (mem !== 0) return mem;
  const cpu = (right.cpuPercent ?? -1) - (left.cpuPercent ?? -1);
  if (cpu !== 0) return cpu;
  return left.pid - right.pid;
}

/**
 * Flattens a session's process list into pre-order depth-annotated rows. Cycle-safe: each PID is
 * visited at most once even if parent pointers form a loop.
 */
export function buildSessionProcessTree(
  processes: readonly ProcessResourceInfo[],
  rootPid: number | null,
  options: { includeOrphans?: boolean } = {},
): ProcessTreeNode[] {
  const includeOrphans = options.includeOrphans ?? true;
  const byPid = new Map<number, ProcessResourceInfo>();
  for (const proc of processes) {
    if (!byPid.has(proc.pid)) byPid.set(proc.pid, proc);
  }
  const childrenByParent = new Map<number, ProcessResourceInfo[]>();
  for (const proc of byPid.values()) {
    if (proc.parentPid === proc.pid || !byPid.has(proc.parentPid)) continue;
    const list = childrenByParent.get(proc.parentPid);
    if (list) list.push(proc);
    else childrenByParent.set(proc.parentPid, [proc]);
  }
  for (const list of childrenByParent.values()) {
    list.sort(compareProcessesByCost);
  }

  const out: ProcessTreeNode[] = [];
  const visited = new Set<number>();
  const visit = (proc: ProcessResourceInfo, depth: number) => {
    if (visited.has(proc.pid)) return;
    visited.add(proc.pid);
    out.push({ process: proc, depth });
    const kids = childrenByParent.get(proc.pid);
    if (!kids) return;
    for (const child of kids) visit(child, depth + 1);
  };

  if (rootPid !== null && byPid.has(rootPid)) {
    visit(byPid.get(rootPid)!, 0);
  } else if (!includeOrphans) {
    return out;
  }

  if (includeOrphans) {
    const roots = [...byPid.values()]
      .filter((proc) => !visited.has(proc.pid) && (proc.parentPid === proc.pid || !byPid.has(proc.parentPid)))
      .sort(compareProcessesByCost);
    for (const root of roots) visit(root, 0);

    const cyclic = [...byPid.values()]
      .filter((proc) => !visited.has(proc.pid))
      .sort(compareProcessesByCost);
    for (const node of cyclic) visit(node, 0);
  }

  return out;
}

export function filterAndSortProcesses(
  processes: readonly ProcessResourceInfo[],
  query: string,
  sort: ResourceSort,
): ProcessResourceInfo[] {
  const trimmed = query.trim().toLowerCase();
  const filtered = trimmed === ""
    ? [...processes]
    : processes.filter((proc) => {
        const safeName = displaySafeText(proc.name).toLowerCase();
        return safeName.includes(trimmed)
          || String(proc.pid).includes(trimmed)
          || (proc.sessionId ? proc.sessionId.toLowerCase().includes(trimmed) : false);
      });
  filtered.sort((left, right) => {
    if (sort === "name") {
      return displaySafeText(left.name).localeCompare(displaySafeText(right.name)) || left.pid - right.pid;
    }
    if (sort === "cpu") {
      const cpu = (right.cpuPercent ?? -1) - (left.cpuPercent ?? -1);
      if (cpu !== 0) return cpu;
      const mem = (right.residentBytes ?? -1) - (left.residentBytes ?? -1);
      return mem !== 0 ? mem : left.pid - right.pid;
    }
    return compareProcessesByCost(left, right);
  });
  return filtered;
}

function isAmbiguousKillError(error: unknown, code: string | null): boolean {
  if (code === "OPERATION_OUTCOME_UNKNOWN") return true;
  if (!error || typeof error !== "object") return false;
  const record = error as { ambiguous?: unknown; details?: unknown };
  if (record.ambiguous === true) return true;
  if (record.details && typeof record.details === "object") {
    const details = record.details as {
      type?: unknown;
      delivery?: unknown;
      ambiguous?: unknown;
      ambiguousDelivery?: unknown;
    };
    if (
      details.type === "ambiguousDelivery"
      || details.delivery === "ambiguous"
      || details.ambiguous === true
      || details.ambiguousDelivery === true
    ) {
      return true;
    }
  }
  return false;
}

/** Maps a structured backend or paired-host error code to a clear user-facing explanation. */
export function formatProcessKillError(error: unknown): string {
  const code = errorCode(error);
  if (isAmbiguousKillError(error, code)) {
    return "The connection dropped after sending the terminate request, so the process may or may not have stopped. Refresh and check before retrying.";
  }
  switch (code) {
    case "PROCESS_PROTECTED":
      return "This process is protected and cannot be terminated.";
    case "PROCESS_NOT_FOUND":
      return "This process is no longer running.";
    case "PROCESS_IDENTITY_MISMATCH":
      return "This PID was reused by a different process since it was sampled. Refresh and try again.";
    case "PERMISSION_DENIED":
      return "Permission denied. Ferryx does not have privileges to terminate this process.";
    case "FORBIDDEN":
      return "Permission denied. This request is not authorized to terminate processes.";
    case "UNAUTHORIZED":
    case "TOKEN_EXPIRED":
      return "Session authorization expired. Re-authenticate or re-pair this host and try again.";
    case "STALE_GENERATION":
      return "Connection to this host changed. Refresh and try again.";
    case "UNSUPPORTED":
      return "Process termination is not supported on this host.";
    case "DAEMON_UPGRADE_REQUIRED":
      return "Restart or update the local Ferryx background service to terminate processes.";
    case "PAIRED_HOST_CAPABILITY_UNAVAILABLE":
      return "Update Ferryx on this host to terminate processes.";
    case "REPAIR_REQUIRED":
      return "This machine was added with a method Ferryx no longer supports. Add it again with your Ferryx account.";
    case "INVALID_REQUEST":
    case "INVALID_ARGUMENT":
      return "Invalid process identifier.";
    case "HOST_UNAVAILABLE":
    case "TIMEOUT":
    case "MACHINE_SERVICE_UNAVAILABLE":
      return "Could not reach this host to terminate the process.";
    default:
      if (error && typeof error === "object" && "message" in error) {
        const message = (error as { message?: unknown }).message;
        if (typeof message === "string" && message.trim() !== "") return message;
      }
      return "Failed to terminate process.";
  }
}
