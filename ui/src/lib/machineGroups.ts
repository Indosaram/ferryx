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

export type ResolveSshHostOptions = {
  /** Additional private/Tailscale IPs observed for each paired host (e.g. from resource snapshots). */
  pairedAddressesByHostId?: ReadonlyMap<string, readonly string[]>;
  /** Additional system hostnames observed for each paired host (e.g. from resource snapshots). */
  pairedHostNamesByHostId?: ReadonlyMap<string, string>;
};

export type GroupMachinesOptions = ResolveSshHostOptions & {
  nowMs: number;
  /** Keep disabled SSH hosts, each as its own group (Settings lists them so they can be re-enabled). */
  includeDisabledSsh?: boolean;
  /** Account `lastSeenAt` (Unix seconds) by machine id; only Settings knows it. */
  lastSeenAtByMachineId?: ReadonlyMap<string, number>;
  /**
   * IPs belonging to the local machine; SSH-only entries pointing at one of its tailnet addresses are
   * omitted. LAN addresses are ignored: another network can give the same one to a different machine.
   */
  localAddresses?: readonly string[];
  /** Names of the local machine; SSH-only entries whose hostname (not label) matches are omitted. */
  localHostNames?: readonly string[];
  /**
   * Auto-discovered unprovisioned SSH hosts (e.g. raw Tailscale peers). They still bridge paired
   * hosts to configured SSH aliases sharing the same address, but never form standalone SSH cards
   * or clutter alias lists.
   */
  isUnprovisionedSsh?: (host: SshHost) => boolean;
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

function canonicalMachineSlug(raw: string): string {
  return normalizeMachineToken(raw)
    .replace(/['\u2019]/g, "")
    .replace(/[\s_-]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

/**
 * True when two machine display names or hostnames name the same host, tolerating spaces vs
 * hyphens, apostrophes, and a possessive leading owner token (e.g. `Indo MacBook Air` vs
 * `indos-macbook-air.taila0cef2.ts.net`).
 */
export function machineNamesMatch(left: string, right: string): boolean {
  const lTok = normalizeMachineToken(left);
  const rTok = normalizeMachineToken(right);
  if (!lTok || !rTok) return false;
  if (lTok === rTok) return true;
  const lSlug = canonicalMachineSlug(left);
  const rSlug = canonicalMachineSlug(right);
  if (!lSlug || !rSlug) return false;
  if (lSlug === rSlug) return true;
  const lDash = lSlug.indexOf("-");
  const rDash = rSlug.indexOf("-");
  if (lDash > 0 && rDash > 0) {
    const lHead = lSlug.slice(0, lDash);
    const lRest = lSlug.slice(lDash + 1);
    const rHead = rSlug.slice(0, rDash);
    const rRest = rSlug.slice(rDash + 1);
    if (lRest === rRest && (lHead === `${rHead}s` || rHead === `${lHead}s`)) {
      return true;
    }
  }
  return false;
}

function publishedOriginHost(origin: string): string | null {
  try {
    return new URL(origin).hostname.replace(/^\[|\]$/g, "").toLowerCase();
  } catch {
    return null;
  }
}

/** A literal address Tailscale assigns: IPv4 100.64.0.0/10 or IPv6 fd7a:115c:a1e0::/48. */
function isTailnetAddress(address: string): boolean {
  return /^100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d+\.\d+$/.test(address) || address.startsWith("fd7a:115c:a1e0:");
}

function sshAddressKey(host: SshHost): string | null {
  const hostname = (host.hostname ?? "").trim().toLowerCase();
  return hostname ? `${hostname}:${host.port ?? DEFAULT_SSH_PORT}` : null;
}

export function resolveSshHostToPairedHost(
  hosts: readonly (SidebarHost & { readonly port?: number | null })[],
  remoteState: RemoteHostState,
  options?: ResolveSshHostOptions,
): Map<string, string> {
  const map = new Map<string, string>();
  const pairedHosts: HostEndpoint[] = Object.values(remoteState.hosts ?? {});
  if (pairedHosts.length === 0 || hosts.length === 0) return map;

  for (const paired of pairedHosts) {
    for (const sshHostId of [paired.sshHostId, ...(paired.sshAliasHostIds ?? [])]) {
      if (sshHostId) map.set(sshHostId, paired.hostId);
    }
    const originIps = new Set(
      (paired.publishedOrigins ?? [])
        .map((o) => publishedOriginHost(o.origin))
        .filter((h): h is string => Boolean(h)),
    );
    for (const addr of options?.pairedAddressesByHostId?.get(paired.hostId) ?? []) {
      const normalized = addr.trim().toLowerCase();
      if (normalized) originIps.add(normalized);
    }
    const wantedNames = [
      paired.displayName ?? paired.name,
      options?.pairedHostNamesByHostId?.get(paired.hostId),
    ].filter((name): name is string => Boolean(name && normalizeMachineToken(name)));
    // IP-only matching applies only to default-port (22) SSH entries so a container/VM tunnel
    // listening on a custom port of a paired host is never merged into the host by IP alone.
    const matchedAddresses = new Set<string>(
      [...originIps].map((ip) => `${ip}:${DEFAULT_SSH_PORT}`),
    );

    for (const ssh of hosts) {
      if (ssh.disabled) continue;
      const hostIp = (ssh.hostname ?? "").trim().toLowerCase();
      if (!hostIp) continue;
      const port = ssh.port ?? DEFAULT_SSH_PORT;
      const matchesName = wantedNames.some(
        (wanted) => machineNamesMatch(wanted, ssh.label ?? "") || machineNamesMatch(wanted, hostIp),
      );
      if ((port === DEFAULT_SSH_PORT && originIps.has(hostIp)) || matchesName) {
        matchedAddresses.add(`${hostIp}:${port}`);
      }
    }

    for (const ssh of hosts) {
      if (ssh.disabled) continue;
      const hostIp = (ssh.hostname ?? "").trim().toLowerCase();
      if (!hostIp) continue;
      const port = ssh.port ?? DEFAULT_SSH_PORT;
      if (matchedAddresses.has(`${hostIp}:${port}`) && !map.has(ssh.id)) {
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

  const resolveOptions: ResolveSshHostOptions | undefined =
    options.pairedAddressesByHostId || options.pairedHostNamesByHostId
      ? {
          pairedAddressesByHostId: options.pairedAddressesByHostId,
          pairedHostNamesByHostId: options.pairedHostNamesByHostId,
        }
      : undefined;

  const enabled = ssh.filter((host) => !host.disabled);
  const sshToPaired = resolveSshHostToPairedHost(
    enabled,
    { hosts, activeHostId: null, discovering: false },
    resolveOptions,
  );
  const matchesOnItsOwn = (host: SshHost, pairedHostId: string) =>
    resolveSshHostToPairedHost(
      [host],
      { hosts: { [pairedHostId]: hosts[pairedHostId] }, activeHostId: null, discovering: false },
      resolveOptions,
    ).get(host.id) === pairedHostId;
  const pairedByAddressKey = new Map<string, string>();
  const directIds = new Set<string>();
  for (const host of enabled) {
    const pairedHostId = sshToPaired.get(host.id);
    if (!pairedHostId || !matchesOnItsOwn(host, pairedHostId)) continue;
    directIds.add(host.id);
    const addressKey = sshAddressKey(host);
    if (addressKey && !pairedByAddressKey.has(addressKey)) pairedByAddressKey.set(addressKey, pairedHostId);
  }

  const localAddressSet = new Set(
    (options.localAddresses ?? []).map((addr) => addr.trim().toLowerCase()).filter(isTailnetAddress),
  );
  const localNames = (options.localHostNames ?? []).filter((name) => Boolean(normalizeMachineToken(name)));
  const isLocalMachineSsh = (host: SshHost): boolean => {
    const hostname = (host.hostname ?? "").trim().toLowerCase();
    if ((host.port ?? DEFAULT_SSH_PORT) !== DEFAULT_SSH_PORT) return false;
    return localAddressSet.has(hostname) || localNames.some((localName) => machineNamesMatch(localName, hostname));
  };

  const sshOnlyGroups = new Map<string, MachineGroup>();
  for (const host of ssh) {
    if (host.disabled) {
      if (options.includeDisabledSsh) {
        groups.push({ key: `ssh:${host.id}`, paired: null, sshAliases: [host], stale: false });
      }
      continue;
    }
    if (options.isUnprovisionedSsh?.(host)) {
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
    if (isLocalMachineSsh(host)) {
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
