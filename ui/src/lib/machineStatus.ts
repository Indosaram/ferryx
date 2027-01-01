import type { PairedHostReachabilityView } from "./pairedHostReachability";
import type { PairedHostRouteView } from "./pairedHostRoute";
import type { HostEndpoint } from "../state/remoteHostStore";
import type { SshHostSource, SshTargetSummary } from "./sshHosts";
import { userFacingError } from "./userFacingError";

export type MachineState = "connected" | "offline" | "checking" | "needsAccess" | "settingUp" | "error" | "disabled";
export type PrimaryAction = "openProject" | "setUp" | "retry" | "signIn" | "none";

export interface MachineStatus {
  state: MachineState;
  /** Machine-status data-code, kept identical to the pre-redesign codes plus CHECKING. */
  code: string;
  label: string;
  reason: string | null;
  primary: PrimaryAction;
  primaryEnabled: boolean;
}

export const MACHINE_STATE_LABELS: Record<MachineState, string> = {
  connected: "Connected",
  offline: "Offline",
  checking: "Checking\u2026",
  needsAccess: "Needs access",
  settingUp: "Setting up",
  error: "Error",
  disabled: "Disabled",
};

/** Same texts as RemoteSection's `explanations`, so tooltips keep their meaning. */
export const MACHINE_STATUS_EXPLANATIONS: Record<string, string> = {
  NATIVE_CONTEXT_REQUIRED: "Use the desktop app to manage computers; browser access cannot manage them.",
  PAIR_FAILED: "Couldn't pair this computer. Check the connection and update Ferryx on both sides, then try again.",
  MACHINE_GRANT_REQUIRED: "Needs access to this computer. Pair it again from your signed-in account.",
  PAIRING_ACCOUNT: "Signed in to your account; this computer pairs automatically.",
  UNSUPPORTED_CAPABILITY: "Update Ferryx on that computer and on this one to use this feature.",
  STALE_HOST_GENERATION: "Access settings changed during this check. Refresh the list and check again.",
  PAIRED_HOST_UNAVAILABLE: "Couldn't reach that computer. Check its connection and Ferryx version, then try again. Saved projects were not removed.",
  OFFLINE: "That computer is offline. Saved projects stay in your workspace and reconnect automatically when it comes back.",
  UNCHECKED: "Check that computer before adding a project.",
  REPAIR_REQUIRED: "This computer was added with a method Ferryx no longer supports. Add it again with your Ferryx account.",
  CHECKING: "Checking whether that computer is reachable.",
  READY: "Ready to open projects on this computer.",
};

function repairReason(): string {
  return "Sign in to your Ferryx account to add this machine again";
}

function noOpenReason(): string {
  return "Opening projects is not available here";
}

function tailscaleDiagnosticReason(code: string): string {
  if (code === "HOST_UNAVAILABLE") return "That computer is offline.";
  if (code === "UNSUPPORTED") {
    return "That computer's operating system or Ferryx version isn't supported yet.";
  }
  return userFacingError({ code });
}

function status(state: MachineState, code: string, primary: PrimaryAction, primaryEnabled: boolean, reason: string | null, label = MACHINE_STATE_LABELS[state]): MachineStatus {
  // Invariant: a primary the user cannot press always says why.
  return { state, code, label, primary, primaryEnabled, reason: primaryEnabled ? reason : reason ?? MACHINE_STATUS_EXPLANATIONS[code] ?? "Unavailable" };
}

export interface PairedMachineStatusInput {
  host: Pick<HostEndpoint, "authStatus" | "grantScope" | "generation" | "online">;
  /** The local native inventory is ready (remoteHostStore nativeStatus === "ready"). */
  nativeReady: boolean;
  /** The host is an enrolled machine of the signed-in account. */
  accountEnrolled: boolean;
  reachability: PairedHostReachabilityView;
  /** Last capability check result for this host, if any. */
  check?: { generation: string; code: string } | null;
  canOpenProject?: boolean;
}

export function pairedMachineStatus(input: PairedMachineStatusInput): MachineStatus {
  const { host, nativeReady, accountEnrolled, reachability, check } = input;
  if (!nativeReady && !accountEnrolled) {
    return status("error", "NATIVE_CONTEXT_REQUIRED", "none", false, MACHINE_STATUS_EXPLANATIONS.NATIVE_CONTEXT_REQUIRED);
  }
  if (host.authStatus === "revoked") {
    return accountEnrolled
      ? status("settingUp", "PAIRING_ACCOUNT", "openProject", false, "Access was revoked; pairing again happens automatically.")
      : status("needsAccess", "MACHINE_GRANT_REQUIRED", "none", false, `Access to this machine was revoked. ${repairReason()}`);
  }
  if (host.authStatus !== "paired" || host.grantScope !== "machine") {
    // Signed in means paired: the background service redeems this machine's access on its own, so the row is
    // waiting on a pairing pass that is already scheduled, not on anything the user must do.
    return accountEnrolled
      ? status("settingUp", "PAIRING_ACCOUNT", "openProject", false, MACHINE_STATUS_EXPLANATIONS.PAIRING_ACCOUNT)
      : status("needsAccess", "MACHINE_GRANT_REQUIRED", "none", false, repairReason());
  }
  if (reachability.supported) {
    // No probe for the current credential generation yet counts as checking (Wire contract).
    const entry = reachability.entry?.generation === host.generation ? reachability.entry : null;
    if (entry?.state === "offline") {
      if (entry.lastError === "REPAIR_REQUIRED") {
        // No machine key is stored, so nothing can be sent to it: probing again cannot help.
        return status("needsAccess", "REPAIR_REQUIRED", "none", false, MACHINE_STATUS_EXPLANATIONS.REPAIR_REQUIRED);
      }
      return status("offline", "OFFLINE", "openProject", false, MACHINE_STATUS_EXPLANATIONS.OFFLINE);
    }
    if (entry?.state !== "online") {
      return status("checking", "CHECKING", "openProject", false, MACHINE_STATUS_EXPLANATIONS.CHECKING);
    }
  } else if (!host.online) {
    return status("offline", "OFFLINE", "openProject", false, MACHINE_STATUS_EXPLANATIONS.OFFLINE);
  }
  if (check && check.generation === host.generation && check.code !== "READY") {
    if (check.code === "UNCHECKED") {
      // RemoteSection writes UNCHECKED for the duration of an in-flight capability check.
      return status("checking", "UNCHECKED", "openProject", false, "Checking that computer");
    }
    if (check.code === "OFFLINE") return status("offline", "OFFLINE", "openProject", false, MACHINE_STATUS_EXPLANATIONS.OFFLINE);
    if (check.code === "MACHINE_GRANT_REQUIRED") {
      return accountEnrolled
        ? status("settingUp", "PAIRING_ACCOUNT", "openProject", false, MACHINE_STATUS_EXPLANATIONS.PAIRING_ACCOUNT)
        : status("needsAccess", "MACHINE_GRANT_REQUIRED", "none", false, repairReason());
    }
    const reason = MACHINE_STATUS_EXPLANATIONS[check.code] ?? MACHINE_STATUS_EXPLANATIONS.PAIRED_HOST_UNAVAILABLE;
    return nativeReady
      ? status("error", check.code, "retry", true, reason)
      : status("error", check.code, "retry", false, MACHINE_STATUS_EXPLANATIONS.NATIVE_CONTEXT_REQUIRED);
  }
  return input.canOpenProject === false
    ? status("connected", "READY", "openProject", false, noOpenReason())
    : status("connected", "READY", "openProject", true, null);
}

export interface SshMachineStatusInput {
  host: { source: SshHostSource; disabled?: boolean | null };
  tailscaleTarget?: SshTargetSummary;
  /** Tailscale discovery is refreshing (useTailscaleDiscovery().refreshing). */
  discoveryRefreshing: boolean;
  test?: { testing?: boolean; reachable?: boolean } | null;
  /** Agent integration was prepared on the host. */
  prepared: boolean;
  canOpenProject?: boolean;
}

/** The SSH code ladder of RemoteSection, code for code, mapped onto the unified states. */
export function sshMachineStatus(input: SshMachineStatusInput): MachineStatus {
  const { host, tailscaleTarget: target, discoveryRefreshing: refreshing, test, prepared } = input;
  const provisioned = isTailscaleProvisioned(target);
  const needsTailscale = (host.source === "tailscale" || Boolean(target)) && !provisioned;
  const retryTailscale = (reason: string) => refreshing
    ? { enabled: false, reason: "Tailscale discovery is in progress" }
    : { enabled: true, reason };

  if (host.disabled) return status("disabled", "DISABLED", "none", false, "Machine is disabled");
  if (refreshing && !target && host.source === "tailscale") {
    return status("checking", "CONNECTING", "openProject", false, "Discovering Tailscale machines\u2026");
  }
  if (target?.diagnostic) {
    const retry = retryTailscale(tailscaleDiagnosticReason(target.diagnostic.code));
    return status("error", target.diagnostic.code, "retry", retry.enabled, retry.reason);
  }
  if (target && !target.reachable) {
    const retry = retryTailscale("That computer is offline.");
    return status("offline", "OFFLINE", "retry", retry.enabled, retry.reason);
  }
  if (provisioned) return openable("READY", input);
  // Reachable Tailscale peer whose helper is not installed: the row belongs under Discovered.
  // The code keeps the test ladder value below so existing data-code assertions hold.
  const code = test?.testing
    ? "TESTING"
    : test?.reachable === true
    ? prepared ? "READY" : "REACHABLE"
    : test?.reachable === false
    ? "ERROR"
    : "UNCHECKED";
  if (target?.reachable) {
    const setUp = retryTailscale("Tailscale machine needs setup");
    return status("settingUp", code, "setUp", setUp.enabled, setUp.reason);
  }
  switch (code) {
    case "TESTING":
      return status("checking", "TESTING", "retry", false, "Testing connection\u2026");
    case "READY":
    case "REACHABLE":
      return needsTailscale
        ? status(
          "settingUp",
          code,
          "setUp",
          !refreshing,
          refreshing
            ? "Tailscale discovery is in progress"
            : "Tailscale machine needs setup",
        )
        : openable(code, input);
    case "ERROR":
      return status("error", "ERROR", "retry", true, "Connection test failed");
    default:
      return status("settingUp", "UNCHECKED", "retry", true, null, "Not checked");
  }
}

function openable(code: "READY" | "REACHABLE", input: SshMachineStatusInput): MachineStatus {
  return input.canOpenProject === false
    ? status("connected", code, "openProject", false, noOpenReason())
    : status("connected", code, "openProject", true, null);
}

export function isTailscaleProvisioned(target: SshTargetSummary | undefined): boolean {
  return Boolean(target?.reachable && target.helper === "installed" && !target.diagnostic);
}

/** Chip text for a paired row: the live route when the daemon reports it, else the transport. */
export function pairedPathLabel(transport: string, route: PairedHostRouteView): string {
  if (route.supported && route.entry) {
    const labels = { direct: "Direct", relay: "Relay", ssh: "SSH", attempting: "Connecting", disconnected: "Offline" } as const;
    return labels[route.entry.state];
  }
  return transport === "relay" ? "Relay" : transport;
}
