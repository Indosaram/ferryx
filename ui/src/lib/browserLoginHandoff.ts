import { invoke } from "@tauri-apps/api/core";

import type { SendLoginToMachineTarget } from "../components/browser/maho/mahoTabContextMenu";
import type { HostEndpoint } from "../state/remoteHostStore";
import { createPairedDaemonProjectAdapter } from "./pairedDaemonProject";

/** Capability advertised by paired Machine + Control hosts supporting single-site login handoff. */
export const BROWSER_LOGIN_HANDOFF_CAPABILITY = "browserLoginHandoffV1";

/** Target reload classification after importing a handed-off site login. */
export type LoginHandoffOutcome = "works" | "refused" | "unknown";

/** Result returned by `cmd_browser_login_send` and `POST /api/v1/browser/login-handoff`. */
export type LoginHandoffResult = {
  readonly outcome: LoginHandoffOutcome;
  readonly registrableDomain: string;
  readonly profileId: string;
  readonly tabId?: string | null;
  readonly browserId?: string | null;
  readonly message: string;
  readonly offerLiveView: boolean;
  readonly offerVaultSignIn: boolean;
};

/** Notice state displayed in Browser mode after sending one site's login to another machine. */
export type LoginHandoffNoticeState = {
  readonly browserId: string;
  readonly target: SendLoginToMachineTarget;
  readonly result: LoginHandoffResult;
};

/**
 * Hands one tab's login (cookies + `localStorage` for its registrable domain ONLY) to
 * `targetHost` once, after confirming local OS presence on this machine.
 */
export function sendBrowserLoginToMachine(
  browserId: string,
  targetHost: string,
): Promise<LoginHandoffResult> {
  return invoke<LoginHandoffResult>("cmd_browser_login_send", {
    browserId,
    targetHost,
  });
}

/**
 * Returns online paired Machine hosts advertising `browserLoginHandoffV1`, formatted for
 * Maho's `"Use this login on <machine>"` context-menu slot.
 */
export async function listSendLoginTargets(
  hosts: readonly HostEndpoint[],
  options: {
    getCapabilities?: (host: HostEndpoint) => Promise<readonly string[]>;
  } = {},
): Promise<SendLoginToMachineTarget[]> {
  const eligible = hosts.filter(
    (host) => host.online && host.authStatus === "paired" && host.grantScope === "machine",
  );
  if (eligible.length === 0) return [];

  const getCapabilities = options.getCapabilities ?? (async (host: HostEndpoint) => {
    const adapter = createPairedDaemonProjectAdapter({
      hostId: host.hostId,
      generation: host.generation ?? "",
    });
    const doc = await adapter.capabilities();
    return doc.capabilities;
  });

  const settled = await Promise.allSettled(
    eligible.map(async (host) => {
      const capabilities = await getCapabilities(host);
      if (!capabilities.includes(BROWSER_LOGIN_HANDOFF_CAPABILITY)) return null;
      const machineId = host.machineId?.trim() || host.hostId;
      const machineName = host.displayName?.trim() || host.name?.trim() || machineId;
      return {
        machineId,
        machineName,
        hostId: host.hostId,
      } satisfies SendLoginToMachineTarget;
    }),
  );

  const targets: SendLoginToMachineTarget[] = [];
  for (const outcome of settled) {
    if (outcome.status === "fulfilled" && outcome.value) {
      targets.push(outcome.value);
    }
  }
  return targets.sort((a, b) => a.machineName.localeCompare(b.machineName));
}

/** Deterministic user-facing headline for each login handoff outcome. */
export function formatLoginHandoffHeadline(
  machineName: string,
  outcome: LoginHandoffOutcome,
): string {
  const label = machineName.trim() || "Target machine";
  switch (outcome) {
    case "works":
      return `Login sent to ${label} and active`;
    case "unknown":
      return `Login sent to ${label} (status unknown)`;
    case "refused":
      return `${label} could not reuse this login (device-bound session)`;
  }
}
