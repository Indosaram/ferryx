import { localized, tr } from "../mail/app/i18n/language";
import { isTailscaleProvisioned } from "./tailscaleDiscovery";
import type { PairedHostReachabilityView } from "./pairedHostReachability";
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

export const MACHINE_STATE_LABELS: Record<MachineState, string> = localized({
  en: {
    connected: "Connected",
    offline: "Offline",
    checking: "Checking\u2026",
    needsAccess: "Needs access",
    settingUp: "Setting up",
    error: "Error",
    disabled: "Disabled",
  },
  ko: {
    connected: "연결됨",
    offline: "오프라인",
    checking: "확인하는 중\u2026",
    needsAccess: "접근 권한 필요",
    settingUp: "설정하는 중",
    error: "오류",
    disabled: "비활성화됨",
  },
});

/** Same texts as RemoteSection's `explanations`, so tooltips keep their meaning. */
export const MACHINE_STATUS_EXPLANATIONS: Record<string, string> = localized({
  en: {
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
  },
  ko: {
    NATIVE_CONTEXT_REQUIRED: "컴퓨터 관리는 데스크톱 앱에서 할 수 있습니다. 브라우저에서는 관리할 수 없습니다.",
    PAIR_FAILED: "이 컴퓨터를 연결하지 못했습니다. 연결 상태와 양쪽 Ferryx 버전을 확인한 뒤 다시 시도하세요.",
    MACHINE_GRANT_REQUIRED: "이 컴퓨터에 대한 접근 권한이 필요합니다. 로그인한 계정에서 다시 페어링하세요.",
    PAIRING_ACCOUNT: "계정에 로그인되어 있어 이 컴퓨터가 자동으로 연결됩니다.",
    UNSUPPORTED_CAPABILITY: "이 기능을 사용하려면 그 컴퓨터와 이 컴퓨터의 Ferryx를 모두 업데이트하세요.",
    STALE_HOST_GENERATION: "확인하는 동안 접근 설정이 바뀌었습니다. 목록을 새로 고친 뒤 다시 확인하세요.",
    PAIRED_HOST_UNAVAILABLE: "그 컴퓨터에 연결하지 못했습니다. 연결 상태와 Ferryx 버전을 확인한 뒤 다시 시도하세요. 저장된 프로젝트는 삭제되지 않았습니다.",
    OFFLINE: "그 컴퓨터가 오프라인입니다. 저장된 프로젝트는 그대로 유지되며 컴퓨터가 돌아오면 자동으로 다시 연결됩니다.",
    UNCHECKED: "프로젝트를 추가하기 전에 그 컴퓨터의 상태를 확인하세요.",
    REPAIR_REQUIRED: "이 컴퓨터는 Ferryx가 더 이상 지원하지 않는 방식으로 추가되었습니다. Ferryx 계정으로 다시 추가하세요.",
    CHECKING: "그 컴퓨터에 연결할 수 있는지 확인하는 중입니다.",
    READY: "이 컴퓨터에서 프로젝트를 열 준비가 되었습니다.",
  },
});

function repairReason(): string {
  return tr("Sign in to your Ferryx account to add this machine again", "이 컴퓨터를 다시 추가하려면 Ferryx 계정에 로그인하세요.");
}

function noOpenReason(): string {
  return tr("Opening projects is not available here", "여기에서는 프로젝트를 열 수 없습니다.");
}

function tailscaleDiagnosticReason(code: string): string {
  if (code === "HOST_UNAVAILABLE") return tr("That computer is offline.", "그 컴퓨터가 오프라인입니다.");
  if (code === "UNSUPPORTED") {
    return tr(
      "That computer's operating system or Ferryx version isn't supported yet.",
      "그 컴퓨터의 운영체제나 Ferryx 버전은 아직 지원되지 않습니다.",
    );
  }
  return userFacingError({ code });
}

function status(state: MachineState, code: string, primary: PrimaryAction, primaryEnabled: boolean, reason: string | null, label = MACHINE_STATE_LABELS[state]): MachineStatus {
  // Invariant: a primary the user cannot press always says why.
  return { state, code, label, primary, primaryEnabled, reason: primaryEnabled ? reason : reason ?? MACHINE_STATUS_EXPLANATIONS[code] ?? tr("Unavailable", "사용할 수 없음") };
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
      ? status("settingUp", "PAIRING_ACCOUNT", "openProject", false, tr("Access was revoked; pairing again happens automatically.", "접근 권한이 취소되어 자동으로 다시 연결하는 중입니다."))
      : status("needsAccess", "MACHINE_GRANT_REQUIRED", "none", false, tr(`Access to this machine was revoked. ${repairReason()}`, "이 컴퓨터의 접근 권한이 취소되었습니다. 다시 추가하려면 Ferryx 계정에 로그인하세요."));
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
      return status("checking", "UNCHECKED", "openProject", false, tr("Checking that computer", "그 컴퓨터를 확인하는 중입니다."));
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
    ? { enabled: false, reason: tr("Tailscale discovery is in progress", "Tailscale 컴퓨터를 찾는 중입니다.") }
    : { enabled: true, reason };

  if (host.disabled) return status("disabled", "DISABLED", "none", false, tr("Machine is disabled", "컴퓨터가 비활성화되었습니다."));
  if (refreshing && !target && host.source === "tailscale") {
    return status("checking", "CONNECTING", "openProject", false, tr("Discovering Tailscale machines\u2026", "Tailscale 컴퓨터를 찾는 중\u2026"));
  }
  if (target?.diagnostic) {
    const retry = retryTailscale(tailscaleDiagnosticReason(target.diagnostic.code));
    return status("error", target.diagnostic.code, "retry", retry.enabled, retry.reason);
  }
  if (target && !target.reachable) {
    const retry = retryTailscale(tr("That computer is offline.", "그 컴퓨터가 오프라인입니다."));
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
    const setUp = retryTailscale(tr("Tailscale machine needs setup", "Tailscale 컴퓨터 설정이 필요합니다."));
    return status("settingUp", code, "setUp", setUp.enabled, setUp.reason);
  }
  switch (code) {
    case "TESTING":
      return status("checking", "TESTING", "retry", false, tr("Testing connection\u2026", "연결을 확인하는 중\u2026"));
    case "READY":
    case "REACHABLE":
      return needsTailscale
        ? status(
          "settingUp",
          code,
          "setUp",
          !refreshing,
          refreshing
            ? tr("Tailscale discovery is in progress", "Tailscale 컴퓨터를 찾는 중입니다.")
            : tr("Tailscale machine needs setup", "Tailscale 컴퓨터 설정이 필요합니다."),
        )
        : openable(code, input);
    case "ERROR":
      return status("error", "ERROR", "retry", true, tr("Connection test failed", "연결 확인에 실패했습니다."));
    default:
      return status("settingUp", "UNCHECKED", "retry", true, null, tr("Not checked", "확인되지 않음"));
  }
}

function openable(code: "READY" | "REACHABLE", input: SshMachineStatusInput): MachineStatus {
  return input.canOpenProject === false
    ? status("connected", code, "openProject", false, noOpenReason())
    : status("connected", code, "openProject", true, null);
}
