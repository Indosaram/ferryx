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
    return decodeURIComponent(match[1]!) || null;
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
