import type { SidebarHost } from "../components/sidebar/sidebarLabels";
import type { SshHost } from "./sshHosts";
import type { HostEndpoint, RemoteHostState } from "../state/remoteHostStore";

export const STALE_MACHINE_AFTER_MS = 14 * 24 * 60 * 60 * 1000;

const DEFAULT_SSH_PORT = 22;

export type MachineGroup = {
  key: string;
  paired: HostEndpoint | null;
  sshAliases: SshHost[];
  stale: boolean;
};

export type GroupMachinesOptions = {
  nowMs: number;
  /** Keep disabled SSH hosts, each as its own group (Settings lists them so they can be re-enabled). */
  includeDisabledSsh?: boolean;
  /** Account `lastSeenAt` (Unix seconds) by machine id; only Settings knows it. */
  lastSeenAtByMachineId?: ReadonlyMap<string, number>;
};

export function normalizeMachineToken(raw: string): string {
  const trimmed = raw.trim().replace(/\.+$/, "").toLowerCase();
  if (trimmed.endsWith(".local")) return trimmed.slice(0, -".local".length);
  const dot = trimmed.indexOf(".");
  if (dot > 0) {
    const tail = trimmed.slice(dot + 1);
    if (tail === "ts.net" || tail.endsWith(".ts.net")) return trimmed.slice(0, dot);
  }
  return trimmed;
}

function publishedOriginHost(origin: string): string | null {
  try {
    return new URL(origin).hostname.replace(/^\[|\]$/g, "").toLowerCase();
  } catch {
    return null;
  }
}

function sshAddressKey(host: SshHost): string | null {
  const hostname = (host.hostname ?? "").trim().toLowerCase();
  return hostname ? `${hostname}:${host.port ?? DEFAULT_SSH_PORT}` : null;
}

export function resolveSshHostToPairedHost(
  hosts: readonly SidebarHost[],
  remoteState: RemoteHostState,
): Map<string, string> {
  const map = new Map<string, string>();
  const pairedHosts: HostEndpoint[] = Object.values(remoteState.hosts ?? {});
  if (pairedHosts.length === 0 || hosts.length === 0) return map;

  for (const paired of pairedHosts) {
    if (paired.sshHostId) {
      map.set(paired.sshHostId, paired.hostId);
    }
    const originIps = new Set(
      (paired.publishedOrigins ?? [])
        .map((o) => publishedOriginHost(o.origin))
        .filter((h): h is string => Boolean(h)),
    );
    const wantedName = normalizeMachineToken(paired.displayName ?? paired.name);
    const matchedHostnames = new Set<string>(originIps);

    for (const ssh of hosts) {
      if (ssh.disabled) continue;
      const hostIp = (ssh.hostname ?? "").trim().toLowerCase();
      if (!hostIp) continue;
      const labelNorm = normalizeMachineToken(ssh.label ?? "");
      if (
        originIps.has(hostIp)
        || (wantedName && (labelNorm === wantedName || normalizeMachineToken(hostIp) === wantedName))
      ) {
        matchedHostnames.add(hostIp);
      }
    }

    for (const ssh of hosts) {
      if (ssh.disabled) continue;
      const hostIp = (ssh.hostname ?? "").trim().toLowerCase();
      if (hostIp && matchedHostnames.has(hostIp) && !map.has(ssh.id)) {
        map.set(ssh.id, paired.hostId);
      }
    }
  }
  return map;
}

function isStale(paired: HostEndpoint, options: GroupMachinesOptions): boolean {
  if (paired.online) return false;
  const lastSeenAt = paired.machineId ? options.lastSeenAtByMachineId?.get(paired.machineId) : undefined;
  if (lastSeenAt === undefined) return true;
  return options.nowMs - lastSeenAt * 1000 > STALE_MACHINE_AFTER_MS;
}

function groupLabel(group: MachineGroup): string {
  if (group.paired) return group.paired.displayName ?? group.paired.name;
  return group.sshAliases[0]?.label ?? "";
}

/**
 * Groups paired hosts and SSH hosts into one entry per physical machine.
 *
 * An SSH host joins the paired host `resolveSshHostToPairedHost` links it to when it matches that
 * host on its own (sshHostId, name or published IP) or shares hostname and port with an alias that
 * does; the resolver's hostname-only sibling match is not enough, because tunnels on one address
 * with different ports reach different machines. The remaining enabled SSH hosts group by hostname
 * and port. Paired hosts are never merged with each other, and a disabled SSH host (kept only with
 * `includeDisabledSsh`) always stands alone.
 */
export function groupMachines(
  paired: readonly HostEndpoint[],
  ssh: readonly SshHost[],
  options: GroupMachinesOptions,
): MachineGroup[] {
  const hosts: Record<string, HostEndpoint> = {};
  const groups: MachineGroup[] = [];
  const pairedGroups = new Map<string, MachineGroup>();
  for (const host of paired) {
    if (pairedGroups.has(host.hostId)) continue;
    hosts[host.hostId] = host;
    const group: MachineGroup = { key: host.hostId, paired: host, sshAliases: [], stale: isStale(host, options) };
    pairedGroups.set(host.hostId, group);
    groups.push(group);
  }

  const enabled = ssh.filter((host) => !host.disabled);
  const sshToPaired = resolveSshHostToPairedHost(enabled, { hosts, activeHostId: null, discovering: false });
  const matchesOnItsOwn = (host: SshHost, pairedHostId: string) =>
    resolveSshHostToPairedHost([host], { hosts: { [pairedHostId]: hosts[pairedHostId] }, activeHostId: null, discovering: false })
      .get(host.id) === pairedHostId;
  const pairedByAddressKey = new Map<string, string>();
  const directIds = new Set<string>();
  for (const host of enabled) {
    const pairedHostId = sshToPaired.get(host.id);
    if (!pairedHostId || !matchesOnItsOwn(host, pairedHostId)) continue;
    directIds.add(host.id);
    const addressKey = sshAddressKey(host);
    if (addressKey && !pairedByAddressKey.has(addressKey)) pairedByAddressKey.set(addressKey, pairedHostId);
  }

  const sshOnlyGroups = new Map<string, MachineGroup>();
  for (const host of ssh) {
    if (host.disabled) {
      if (options.includeDisabledSsh) {
        groups.push({ key: `ssh:${host.id}`, paired: null, sshAliases: [host], stale: false });
      }
      continue;
    }
    const addressKey = sshAddressKey(host);
    const pairedHostId = directIds.has(host.id)
      ? sshToPaired.get(host.id)
      : addressKey ? pairedByAddressKey.get(addressKey) : undefined;
    const pairedGroup = pairedHostId ? pairedGroups.get(pairedHostId) : undefined;
    if (pairedGroup) {
      pairedGroup.sshAliases.push(host);
      continue;
    }
    const existing = addressKey ? sshOnlyGroups.get(addressKey) : undefined;
    if (existing) {
      existing.sshAliases.push(host);
      continue;
    }
    const group: MachineGroup = { key: `ssh:${host.id}`, paired: null, sshAliases: [host], stale: false };
    if (addressKey) sshOnlyGroups.set(addressKey, group);
    groups.push(group);
  }

  return groups.sort((a, b) => groupLabel(a).localeCompare(groupLabel(b)));
}
