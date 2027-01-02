import { normalizeHostPlatform, type HostPlatform } from "./platform";

/**
 * How a computer is named on screen. The account and relay hand out ids a person cannot read - a
 * 12-hex machine id (which an unnamed machine also reports as its display name), a relay host
 * UUID, an `unmapped:<relay url>` key - and those never reach the screen as names.
 */

const PLATFORM_NOUN: Record<HostPlatform, string> = {
  macos: "Mac",
  linux: "Linux computer",
  windows: "Windows PC",
  unknown: "Computer",
};

const HEX_ID = /^[0-9a-f]{8,}$/i;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const URL_OR_KEY = /^(unmapped:|[a-z][a-z0-9+.-]*:\/\/)/i;

/** True for a machine or host identifier that names nothing a person would recognise. */
export function isOpaqueMachineId(value: string): boolean {
  const text = value.trim();
  return HEX_ID.test(text) || UUID.test(text) || URL_OR_KEY.test(text);
}

/**
 * The account machine id a relay host URL names (`https://relay/host/<machine>`, also behind an
 * `unmapped:` key); null for anything else.
 */
export function relayHostMachineId(value: string): string | null {
  const match = /^(?:unmapped:)?[a-z][a-z0-9+.-]*:\/\/[^/]+(?:\/[^?#]*)?\/host\/([^/?#]+)/i.exec(value.trim());
  if (!match) return null;
  try {
    return decodeURIComponent(match[1]!).trim() || null;
  } catch {
    return null;
  }
}

/**
 * The machine's own name when it has one, then a readable id; otherwise its kind and the first
 * characters of its id ("Linux computer bb0c"), so two unnamed machines still read apart.
 */
export function machineDisplayLabel(machine: {
  readonly displayName?: string | null;
  readonly machineId: string;
  readonly platform?: string | null;
}): string {
  const name = machine.displayName?.trim();
  if (name && name !== machine.machineId && !isOpaqueMachineId(name)) return name;
  if (machine.machineId.trim() && !isOpaqueMachineId(machine.machineId)) return machine.machineId.trim();
  const noun = PLATFORM_NOUN[normalizeHostPlatform(machine.platform)];
  const tail = machine.machineId.replace(/[^0-9a-z]/gi, "").slice(0, 4);
  return tail ? `${noun} ${tail}` : noun;
}

export interface HostLabelSources {
  readonly sessions?: ReadonlyArray<{
    readonly hostId: string;
    readonly hostLabel?: string | null;
  }>;
  readonly remoteHosts?: Readonly<
    Record<
      string,
      {
        readonly hostId: string;
        readonly machineId?: string;
        readonly displayName?: string;
        readonly name?: string;
      }
    >
  >;
  readonly sshHosts?: ReadonlyArray<{
    readonly id: string;
    readonly label?: string;
  }>;
}

function machineIdsEqual(
  left: string | null | undefined,
  right: string | null | undefined,
): boolean {
  const a = left?.trim();
  const b = right?.trim();
  if (!a || !b) return false;
  if (a === b) return true;
  return isOpaqueMachineId(a) && isOpaqueMachineId(b) && a.toLowerCase() === b.toLowerCase();
}

function extractHostMachineId(host: {
  readonly hostId: string;
  readonly machineId?: string;
}): string | null {
  const raw = host.machineId?.trim();
  if (raw) return relayHostMachineId(raw) ?? raw;
  return relayHostMachineId(host.hostId);
}

function readableHostName(
  candidate: string | null | undefined,
  ...rawIds: ReadonlyArray<string | undefined>
): string | null {
  const trimmed = candidate?.trim();
  if (!trimmed || isOpaqueMachineId(trimmed)) return null;
  if (rawIds.some((id) => id && trimmed === id)) return null;
  return trimmed;
}

/**
 * Resolves a non-local session `hostId` (which may be a raw relay URL such as
 * `https://relay.ferryx.dev/host/<uuid>`) to a human-readable machine name.
 * Never returns a raw relay URL or opaque UUID.
 */
export function resolveHostDisplayLabel(hostId: string, sources: HostLabelSources): string {
  const trimmed = hostId.trim();
  if (!trimmed) return "";
  const relayMachineId = relayHostMachineId(trimmed);

  if (sources.sessions) {
    for (const session of sources.sessions) {
      const sessionHostId = session.hostId.trim();
      const sessionMachineId = relayHostMachineId(sessionHostId);
      const matches =
        sessionHostId === trimmed ||
        machineIdsEqual(sessionMachineId, relayMachineId ?? trimmed);
      if (!matches) continue;
      const label = readableHostName(
        session.hostLabel,
        sessionHostId,
        trimmed,
        relayMachineId ?? undefined,
        sessionMachineId ?? undefined,
      );
      if (label) return label;
    }
  }

  if (sources.remoteHosts) {
    if (Object.prototype.hasOwnProperty.call(sources.remoteHosts, trimmed)) {
      const direct = sources.remoteHosts[trimmed];
      if (direct) {
        const directMachineId = extractHostMachineId(direct);
        const label =
          readableHostName(
            direct.displayName,
            trimmed,
            direct.hostId,
            direct.machineId,
            directMachineId ?? undefined,
            relayMachineId ?? undefined,
          ) ??
          readableHostName(
            direct.name,
            trimmed,
            direct.hostId,
            direct.machineId,
            directMachineId ?? undefined,
            relayMachineId ?? undefined,
          );
        if (label) return label;
      }
    }
    for (const host of Object.values(sources.remoteHosts)) {
      const hostMachineId = extractHostMachineId(host);
      const matches =
        host.hostId.trim() === trimmed ||
        machineIdsEqual(hostMachineId, trimmed) ||
        (relayMachineId !== null && machineIdsEqual(hostMachineId, relayMachineId));
      if (!matches) continue;
      const label =
        readableHostName(
          host.displayName,
          trimmed,
          host.hostId,
          host.machineId,
          hostMachineId ?? undefined,
          relayMachineId ?? undefined,
        ) ??
        readableHostName(
          host.name,
          trimmed,
          host.hostId,
          host.machineId,
          hostMachineId ?? undefined,
          relayMachineId ?? undefined,
        );
      if (label) return label;
    }
  }

  if (sources.sshHosts) {
    const sshId = trimmed.startsWith("ssh:") ? trimmed.slice("ssh:".length) : trimmed;
    const ssh = sources.sshHosts.find((host) => host.id === trimmed || host.id === sshId);
    const label = readableHostName(ssh?.label, trimmed, sshId);
    if (label) return label;
  }

  if (relayMachineId !== null) {
    return machineDisplayLabel({ machineId: relayMachineId });
  }
  if (URL_OR_KEY.test(trimmed)) {
    return PLATFORM_NOUN.unknown;
  }
  return machineDisplayLabel({ machineId: trimmed });
}
