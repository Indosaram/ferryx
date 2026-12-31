import { useCallback, useEffect, useId, useRef, useState, type FormEvent, type KeyboardEvent } from "react";
import { isTauri } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import {
  AlertCircle,
  Check,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Circle,
  Copy,
  Download,
  FileCode,
  LoaderCircle,
  ShieldCheck,
  Terminal,
  XCircle,
  type LucideIcon,
} from "lucide-react";
import { cn } from "../../lib/cn";
import { copyTextToClipboard } from "../../lib/clipboard";
import type { MachineProjectTarget } from "../../lib/machineNavigation";
import {
  DEFAULT_RELAY_ORIGIN,
  pairedHostInventory,
  type PairedHostError,
} from "../../lib/pairedHostInventory";
import { isStructuredIpcError } from "../../lib/tauri";
import {
  formatSshTarget,
  getSshConfigPathOverride,
  importSshConfig,
  installFerryxNode,
  readSystemSshConfig,
  setSshConfigPathOverride,
  setSshPassword,
  testSshConnection,
  updateSshHost,
  type SshAuthMethod,
  type SshHost,
  type SshNodeInstallReport,
  type SshRemoteEnvironment,
  type SystemSshConfig,
} from "../../lib/sshHosts";
import {
  AccountSessionError,
  INSTALL_KEY_LIMIT,
  PLAN_LIMIT_REACHED,
  type AccountMachineView,
  type IssueInstallKeyResponse,
  type MachineRequestView,
} from "../../remote/accountSession";
import { safeRandomUUID } from "../../lib/uuid";
import { errorDetail, plainError, userFacingError, type PlainError } from "../../lib/userFacingError";
import { appLanguage, intlLocale, tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "../ui/dialog";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { Label } from "../ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "../ui/select";
import { MicroButton } from "./primitives";
import { applySshTarget, hostnamePasteHandler, SshCommandField } from "./remote/SshCommandField";
import { parseSshTarget, type ParsedSshTarget } from "../../lib/sshTarget";
import { MachineApprovalCard, machineApprovalErrorMessage } from "./remote/MachineApprovalCard";

export interface HostFormData {
  label: string;
  hostname: string;
  username: string;
  port: string;
  identityFile: string;
  jumpHost: string;
  authMethod: SshAuthMethod;
  /** Shell a remote pane should start on this host; empty keeps the remote default. */
  shell: string;
}

export const DEFAULT_SSH_FORM: HostFormData = {
  label: "",
  hostname: "",
  username: "",
  port: "22",
  identityFile: "",
  jumpHost: "",
  authMethod: "agent",
  shell: "",
};

const MODAL_ERROR_CODES = new Set([
  "WRONG_RELAY",
  "INVALID_RELAY_ORIGIN",
  "DAEMON_UNAVAILABLE",
  "HOST_UNAVAILABLE",
  "STALE_HOST_GENERATION",
  "PAIRED_HOST_STALE_GENERATION",
  "MACHINE_GRANT_REQUIRED",
  "PAIRED_HOST_UNAUTHORIZED",
  "UNAUTHORIZED",
  "NATIVE_CONTEXT_REQUIRED",
  "UNSUPPORTED_CAPABILITY",
  "PAIRED_HOST_UNAVAILABLE",
  "OFFLINE",
  "UNCHECKED",
  "READY",
  "PAIR_FAILED",
]);

function explanationFor(code: string): string | null {
  switch (code) {
    case "WRONG_RELAY":
    case "INVALID_RELAY_ORIGIN":
      return tr(
        `Both computers are using different Ferryx servers. Check the server address in Settings > Account on both computers (default: ${DEFAULT_RELAY_ORIGIN}), then try again.`,
        `두 컴퓨터가 서로 다른 Ferryx 서버를 사용하고 있습니다. 두 컴퓨터의 설정 > 계정에서 서버 주소(기본값: ${DEFAULT_RELAY_ORIGIN})를 확인한 뒤 다시 시도하세요.`,
      );
    case "DAEMON_UNAVAILABLE":
    case "HOST_UNAVAILABLE":
      return tr(
        "The background service on that computer isn't responding. Start Ferryx on that computer and try again.",
        "그 컴퓨터의 백그라운드 서비스가 응답하지 않습니다. 그 컴퓨터에서 Ferryx를 실행한 뒤 다시 시도하세요.",
      );
    case "STALE_HOST_GENERATION":
    case "PAIRED_HOST_STALE_GENERATION":
      return tr(
        "Your computer list changed while this was running. Refresh the list and try again.",
        "요청하는 동안 컴퓨터 목록이 바뀌었습니다. 목록을 새로 고친 뒤 다시 시도하세요.",
      );
    case "MACHINE_GRANT_REQUIRED":
      return tr(
        "This computer needs permission to connect. Sign in to your Ferryx account and pair it again.",
        "이 컴퓨터에 연결 권한이 필요합니다. Ferryx 계정에 로그인해 다시 연결하세요.",
      );
    case "PAIRED_HOST_UNAUTHORIZED":
    case "UNAUTHORIZED":
      return tr(
        "Your account session expired or access was denied. Sign in again and retry.",
        "계정 세션이 만료되었거나 접근이 거부되었습니다. 다시 로그인한 뒤 시도하세요.",
      );
    case "NATIVE_CONTEXT_REQUIRED":
      return tr(
        "Computer management isn't available here. Open the Ferryx desktop app on this computer to manage machines.",
        "여기서는 컴퓨터를 관리할 수 없습니다. 이 컴퓨터의 Ferryx 데스크톱 앱에서 관리하세요.",
      );
    case "UNSUPPORTED_CAPABILITY":
      return tr(
        "Update Ferryx on this computer and that computer, then try again.",
        "이 컴퓨터와 그 컴퓨터의 Ferryx를 업데이트한 뒤 다시 시도하세요.",
      );
    case "PAIRED_HOST_UNAVAILABLE":
      return tr(
        "Couldn't reach that computer. Check your connection, update Ferryx if needed, and try again.",
        "그 컴퓨터에 연결하지 못했습니다. 연결을 확인하고 필요하면 Ferryx를 업데이트한 뒤 다시 시도하세요.",
      );
    case "OFFLINE":
      return tr(
        "That computer is offline. Open Ferryx on it, then try again.",
        "그 컴퓨터가 오프라인입니다. 그 컴퓨터에서 Ferryx를 연 뒤 다시 시도하세요.",
      );
    case "UNCHECKED":
      return tr(
        "Check the connection to that computer before adding a project.",
        "프로젝트를 추가하기 전에 그 컴퓨터와의 연결을 확인하세요.",
      );
    case "READY":
      return tr(
        "That computer is ready for projects.",
        "그 컴퓨터에 프로젝트를 추가할 준비가 되었습니다.",
      );
    case "PAIR_FAILED":
      return tr(
        "Couldn't pair that computer. Check your connection, update Ferryx if needed, and try again.",
        "그 컴퓨터를 연결하지 못했습니다. 연결을 확인하고 필요하면 Ferryx를 업데이트한 뒤 다시 시도하세요.",
      );
    default:
      return null;
  }
}

export function getModalErrorMessage(error: PairedHostError | string): string {
  const code = typeof error === "string" ? error : error.code;
  return explanationFor(code) ?? tr(
    "Couldn't connect that computer. Check your connection and try again.",
    "그 컴퓨터를 연결하지 못했습니다. 연결을 확인한 뒤 다시 시도하세요.",
  );
}

export type VerifiedMachineResult =
  | {
      kind: "pairedDaemon";
      hostId: string;
      generation: string;
      name: string;
    }
  | {
      kind: "ssh";
      hostId: string;
      name: string;
      summary: { reachable: boolean; environment?: SshRemoteEnvironment | null };
    };

export type AddMachineMethod = "install" | "approve" | "ssh" | "import";

function getMethods(): ReadonlyArray<{ value: AddMachineMethod; title: string; description: string; Icon: LucideIcon }> {
  return [
    {
      value: "install",
      title: tr("Install command", "설치 명령"),
      description: tr(
        "Paste one command on that computer. It installs Ferryx and joins your account, with no open ports.",
        "그 컴퓨터에 명령 하나만 붙여 넣으세요. 포트를 열지 않고 Ferryx를 설치하고 계정에 연결합니다.",
      ),
      Icon: Download,
    },
    {
      value: "approve",
      title: tr("Approve a machine", "컴퓨터 승인"),
      description: tr(
        "Enter the code shown after running ferryx-cli up on that computer.",
        "그 컴퓨터에서 ferryx-cli up을 실행했을 때 표시된 코드를 입력하세요.",
      ),
      Icon: ShieldCheck,
    },
    {
      value: "ssh",
      title: tr("Connect with SSH", "SSH로 연결"),
      description: tr(
        "Host, user, and key. Ferryx tests the connection before saving it.",
        "호스트, 사용자, 키를 입력합니다. 저장하기 전에 연결을 확인합니다.",
      ),
      Icon: Terminal,
    },
    {
      value: "import",
      title: tr("Import SSH Config", "SSH 설정 가져오기"),
      description: tr(
        "Pick computers from ~/.ssh/config or paste a config block.",
        "~/.ssh/config에서 컴퓨터를 고르거나 설정 내용을 붙여 넣으세요.",
      ),
      Icon: FileCode,
    },
  ];
}

function getMethodStepDescription(method: AddMachineMethod): string {
  switch (method) {
    case "install":
      return tr("Run this command on the computer you want to add.", "추가할 컴퓨터에서 이 명령을 실행하세요.");
    case "approve":
      return tr("Enter the code shown on the computer you want to add.", "추가할 컴퓨터에 표시된 코드를 입력하세요.");
    case "ssh":
      return tr("Enter the connection details for that computer.", "그 컴퓨터의 연결 정보를 입력하세요.");
    case "import":
      return tr("Import computers from an SSH configuration.", "SSH 설정에서 컴퓨터를 가져옵니다.");
  }
}

function isAddMachineMethod(value: unknown): value is AddMachineMethod {
  return value === "install" || value === "approve" || value === "ssh" || value === "import";
}

/** Account refusals of install-key issuing, mapped by structured code. */
export function installKeyErrorMessage(err: unknown): string {
  const code = err && typeof err === "object" && "code" in err ? (err as { code: unknown }).code : undefined;
  if (code === INSTALL_KEY_LIMIT) {
    return tr(
      "You already have 10 unused install keys. Wait for one to expire or revoke one, then try again.",
      "사용하지 않은 설치 키가 이미 10개 있습니다. 하나가 만료되기를 기다리거나 폐기한 뒤 다시 시도하세요.",
    );
  }
  if (code === PLAN_LIMIT_REACHED) {
    return tr(
      "Your plan's machine limit is reached. Remove a machine or upgrade before adding another.",
      "요금제의 컴퓨터 수 한도에 도달했습니다. 다른 컴퓨터를 추가하려면 기존 컴퓨터를 제거하거나 요금제를 업그레이드하세요.",
    );
  }
  if (code === "UNAUTHORIZED") {
    return tr("Your account session expired. Sign in again.", "계정 세션이 만료되었습니다. 다시 로그인하세요.");
  }
  return userFacingError(err, { lead: tr("Couldn't create an install key.", "설치 키를 만들지 못했습니다.") });
}

function formatExpiry(expiresAtSecs: number, nowMs: number): string {
  const minutes = Math.max(0, Math.round((expiresAtSecs * 1000 - nowMs) / 60_000));
  const at = new Date(expiresAtSecs * 1000).toLocaleTimeString(intlLocale(appLanguage()), { hour: "2-digit", minute: "2-digit" });
  return minutes >= 120
    ? tr(`at ${at}`, `${at}에`)
    : tr(`in ${minutes} min (${at})`, `${minutes}분 후 (${at})`);
}

/**
 * The selected subset of an SSH config, in the format the config parser reads.
 *
 * The import IPC parses and stores the whole text it is handed, so per-host selection is
 * expressed by rebuilding a config that holds only the chosen blocks: every host here came
 * from a parse of the same file, so the round trip preserves each host's fields.
 */
export function selectedHostsConfig(hosts: readonly SshHost[]): string {
  const lines: string[] = [];
  for (const host of hosts) {
    lines.push(`Host ${host.label}`);
    lines.push(`  HostName ${host.hostname}`);
    if (host.username) lines.push(`  User ${host.username}`);
    if (host.port) lines.push(`  Port ${host.port}`);
    // Only IdentityFile is read through the parser's quoted-value path (ssh/config.rs
    // parse_ssh_value); unquoted, a space or `#` in the path would truncate it.
    if (host.identityFile) {
      lines.push(`  IdentityFile "${host.identityFile.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"`);
    }
    if (host.jumpHost) lines.push(`  ProxyJump ${host.jumpHost}`);
  }
  return lines.join("\n");
}

function getSshAuthOptions(): ReadonlyArray<{ value: SshAuthMethod; label: string }> {
  return [
    { value: "agent", label: tr("SSH Agent", "SSH 에이전트") },
    { value: "key", label: tr("Key File", "키 파일") },
    { value: "password", label: tr("Password", "비밀번호") },
  ];
}

const FOCUSABLE =
  'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

export interface AddMachineModalProps {
  isOpen: boolean;
  onClose: () => void;
  inventory?: typeof pairedHostInventory;
  onSuccess: (result: VerifiedMachineResult) => void;
  onOfferProject?: (target: MachineProjectTarget) => void;
  onImportDone?: (selectedHostId: string) => void;
  /** Opens directly on step 2 of this method; otherwise the wizard starts at "Choose a method". */
  initialMethod?: AddMachineMethod;
  /** Account server origin the machine-request approval talks to. */
  accountOrigin?: string;
  /** Issues a single-use install key for the signed-in account; absent while signed out. */
  onIssueInstallKey?: () => Promise<IssueInstallKeyResponse>;
  /** Latest account machine list (kept fresh by the caller while the wizard is open). */
  accountMachines?: readonly AccountMachineView[];
  /** Looks up a pending machine request by its user code; absent while signed out. */
  onLookupMachineRequest?: (userCode: string) => Promise<MachineRequestView>;
  onApproveMachineRequest?: (requestId: string, userCode: string) => Promise<unknown>;
  onDenyMachineRequest?: (requestId: string, userCode: string) => Promise<unknown>;
}

/** Add Machine wizard: step 1 chooses a method, step 2 runs it. Built on the Dialog primitive. */
export function AddMachineModal(props: AddMachineModalProps) {
  const { isOpen, onClose } = props;
  const [busy, setBusy] = useState(false);
  const contentRef = useRef<HTMLDivElement | null>(null);
  // Selects portal into the dialog: a body-level portal sits outside the dialog's focus scope, and
  // the two Radix focus scopes then bounce focus between each other until the stack overflows.
  const [dialogContainer, setDialogContainer] = useState<HTMLDivElement | null>(null);
  const setContentNode = useCallback((node: HTMLDivElement | null) => {
    contentRef.current = node;
    setDialogContainer(node);
  }, []);
  const triggerRef = useRef<HTMLElement | null>(null);
  const openRef = useRef(isOpen);
  openRef.current = isOpen;
  // A new wizard session (fresh state) per open. Captured during render, before the dialog's
  // focus scope moves focus inside, so the trigger that opened it gets focus back on close.
  const renderOpenRef = useRef(false);
  const sessionRef = useRef(0);
  if (isOpen && !renderOpenRef.current) {
    sessionRef.current += 1;
    triggerRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  }
  renderOpenRef.current = isOpen;

  const prevOpenRef = useRef(isOpen);
  useEffect(() => {
    if (prevOpenRef.current && !isOpen) {
      setBusy(false);
      triggerRef.current?.focus();
    }
    prevOpenRef.current = isOpen;
  }, [isOpen]);

  // Disabling the focused control while busy would strand focus on <body>, outside the
  // focus scope; park it on the dialog container instead.
  useEffect(() => {
    if (isOpen && busy && !contentRef.current?.contains(document.activeElement)) {
      contentRef.current?.focus();
    }
  }, [isOpen, busy]);

  const handleClose = () => {
    if (busy) return;
    onClose();
  };

  const handleKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.key === "Escape") {
      // Keep the Escape inside the wizard so the surrounding SettingsDialog stays open.
      e.stopPropagation();
      e.preventDefault();
      handleClose();
      return;
    }
    if (e.key === "Tab" && contentRef.current) {
      if (contentRef.current.querySelectorAll(FOCUSABLE).length === 0) {
        // Nothing is tabbable (every control disabled): keep focus on the dialog container.
        e.preventDefault();
        contentRef.current.focus();
      }
    }
  };

  return (
    <Dialog open={isOpen} onOpenChange={(next) => { if (!next) handleClose(); }}>
      <DialogContent
        ref={setContentNode}
        closeDisabled={busy}
        onKeyDown={handleKeyDown}
        // Escape is handled in onKeyDown so it can stop propagation; outside clicks never
        // discard a half-filled form; focus return is handled above, synchronously.
        onEscapeKeyDown={(e) => e.preventDefault()}
        onInteractOutside={(e) => e.preventDefault()}
        onCloseAutoFocus={(e) => e.preventDefault()}
        className="max-h-[90vh] max-w-[520px] gap-4 overflow-y-auto p-5 max-sm:bottom-0 max-sm:left-0 max-sm:top-auto max-sm:max-w-none max-sm:translate-x-0 max-sm:translate-y-0 max-sm:rounded-b-none"
      >
        <AddMachineWizard
          key={sessionRef.current}
          {...props}
          busy={busy}
          setBusy={setBusy}
          onClose={handleClose}
          isActive={() => openRef.current}
          dialogContainer={dialogContainer}
        />
      </DialogContent>
    </Dialog>
  );
}

interface AddMachineWizardProps extends AddMachineModalProps {
  busy: boolean;
  setBusy: (busy: boolean) => void;
  isActive: () => boolean;
  dialogContainer: HTMLElement | null;
}

function AddMachineWizard({
  onClose,
  inventory = pairedHostInventory,
  onSuccess,
  onOfferProject,
  onImportDone,
  initialMethod,
  accountOrigin = DEFAULT_RELAY_ORIGIN,
  onIssueInstallKey,
  accountMachines,
  onLookupMachineRequest,
  onApproveMachineRequest,
  onDenyMachineRequest,
  busy,
  setBusy,
  isActive,
  dialogContainer,
}: AddMachineWizardProps) {
  const idPrefix = useId();
  const [step, setStep] = useState<"choose" | "details">(isAddMachineMethod(initialMethod) ? "details" : "choose");
  const [method, setMethod] = useState<AddMachineMethod>(() => {
    if (isAddMachineMethod(initialMethod)) return initialMethod;
    return onIssueInstallKey ? "install" : "ssh";
  });

  const [sshForm, setSshForm] = useState<HostFormData>(DEFAULT_SSH_FORM);
  const [sshPassword, setSshPasswordInput] = useState("");
  const [showAdvancedSsh, setShowAdvancedSsh] = useState(false);

  // Config Import state
  const [configText, setConfigText] = useState("");
  const [importSubMode, setImportSubMode] = useState<"system" | "paste">("paste");
  const [systemConfig, setSystemConfig] = useState<SystemSshConfig | null>(null);
  const [configPathOverride, setConfigPathOverrideState] = useState<string | null>(() =>
    getSshConfigPathOverride(),
  );
  // Every discovered host starts checked; the set is reset when a different config loads.
  const [selectedConfigHosts, setSelectedConfigHosts] = useState<ReadonlySet<string>>(() => new Set());

  // Status state
  const [error, setError] = useState<PlainError | string | null>(null);
  const [structuredError, setStructuredError] = useState<PairedHostError | null>(null);
  const [systemConfigError, setSystemConfigError] = useState<PlainError | null>(null);
  const [successTarget, setSuccessTarget] = useState<{ target: MachineProjectTarget; name: string } | null>(null);
  const [importResult, setImportResult] = useState<{ count: number; hosts: SshHost[] } | null>(null);

  const bodyRef = useRef<HTMLDivElement>(null);
  const radioRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const isMountedRef = useRef(true);
  const stepMountedRef = useRef(false);

  useEffect(() => {
    isMountedRef.current = true;
    return () => {
      isMountedRef.current = false;
    };
  }, []);
  // A result that lands after the wizard was dismissed is discarded.
  const alive = () => isMountedRef.current && isActive();

  // Move focus into the new step; the dialog's own open autofocus covers the first step.
  useEffect(() => {
    if (!stepMountedRef.current) {
      stepMountedRef.current = true;
      return;
    }
    bodyRef.current
      ?.querySelector<HTMLElement>('input:not([disabled]), textarea:not([disabled]), [role="radio"][aria-checked="true"], button:not([disabled])')
      ?.focus();
  }, [step, method]);

  useEffect(() => {
    if (successTarget || importResult) {
      bodyRef.current?.querySelector<HTMLElement>("[data-result-action]")?.focus();
    }
  }, [successTarget, importResult]);

  useEffect(() => {
    // A newer request (path override change, close/reopen) supersedes this one, so a
    // slow earlier read can never overwrite the config the user is now looking at.
    let stale = false;
    setSystemConfigError(null);
    void readSystemSshConfig(configPathOverride)
      .then(cfg => {
        if (!stale && alive()) {
          setSystemConfig(cfg);
          setSelectedConfigHosts(new Set((cfg?.hosts ?? []).map(host => host.id)));
          if (cfg && cfg.hosts.length > 0) {
            setImportSubMode("system");
          }
        }
      })
      .catch(err => {
        if (!stale && alive()) {
          setSystemConfig(null);
          setSystemConfigError(plainError(err, tr("Couldn't read the system SSH configuration.", "시스템 SSH 설정을 읽지 못했습니다.")));
        }
      });
    return () => {
      stale = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [configPathOverride]);

  const showError = (message: PlainError | string, structured: PairedHostError | null = null) => {
    setError(message);
    setStructuredError(structured);
  };

  const clearError = () => {
    setError(null);
    setStructuredError(null);
  };

  // Structured IPC errors carry a stable `code`; keep it so the code-specific
  // guidance below renders, and keep the raw error only behind "Details".
  const reportError = (err: unknown, fallback: string) => {
    if (isStructuredIpcError(err) && MODAL_ERROR_CODES.has(err.code)) {
      const structured: PairedHostError = { code: err.code, message: err.message, retryable: false };
      showError({ text: getModalErrorMessage(structured), detail: errorDetail(err) }, structured);
      return;
    }
    showError(plainError(err, fallback));
  };

  const goBack = () => {
    if (busy) return;
    clearError();
    setStep("choose");
  };

  const methods = getMethods();
  const sshAuthOptions = getSshAuthOptions();

  const handleMethodKeyDown = (e: KeyboardEvent<HTMLButtonElement>, index: number) => {
    let next: number | null = null;
    if (e.key === "ArrowDown" || e.key === "ArrowRight") next = (index + 1) % methods.length;
    else if (e.key === "ArrowUp" || e.key === "ArrowLeft") next = (index - 1 + methods.length) % methods.length;
    else if (e.key === "Home") next = 0;
    else if (e.key === "End") next = methods.length - 1;
    if (next === null) return;
    e.preventDefault();
    setMethod(methods[next].value);
    radioRefs.current[next]?.focus();
  };

  const handleSshSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;

    if (!sshForm.hostname.trim()) {
      showError(tr("Hostname or IP is required.", "호스트 이름 또는 IP를 입력하세요."));
      return;
    }
    const portNumber = sshForm.port.trim() ? Number(sshForm.port) : 22;
    if (isNaN(portNumber) || portNumber < 1 || portNumber > 65535 || !Number.isInteger(portNumber)) {
      showError(tr("Port must be an integer between 1 and 65535.", "포트는 1에서 65535 사이의 정수여야 합니다."));
      return;
    }

    setBusy(true);
    setError(null);

    const candidateHost: SshHost = {
      id: safeRandomUUID(),
      label: sshForm.label.trim() || sshForm.hostname.trim(),
      hostname: sshForm.hostname.trim(),
      username: sshForm.username.trim() || undefined,
      port: portNumber,
      identityFile: sshForm.identityFile.trim() || undefined,
      jumpHost: sshForm.jumpHost.trim() || undefined,
      shell: sshForm.shell.trim() || undefined,
      source: "manual",
      authMethod: sshForm.authMethod,
      disabled: false,
    };

    try {
      // The typed password is a candidate only: it rides along with the probe and is
      // persisted after the host is saved, so a failed add never touches the credentials
      // of a host that already exists.
      const summary = await testSshConnection(
        candidateHost,
        candidateHost.authMethod === "password" ? sshPassword : undefined,
      );
      if (!alive()) return;

      if (!summary.reachable) {
        showError({
          text: tr(
            "Couldn't connect over SSH. Check the address, login details, and network, then try again.",
            "SSH로 연결하지 못했습니다. 주소, 로그인 정보, 네트워크를 확인한 뒤 다시 시도하세요.",
          ),
          detail: summary.lastError?.trim() || null,
        });
        return;
      }

      await updateSshHost(candidateHost);
      if (!alive()) return;

      if (candidateHost.authMethod === "password") {
        try {
          await setSshPassword(candidateHost, sshPassword);
        } catch (err) {
          if (!alive()) return;
          reportError(err, tr("The computer was saved, but its SSH password couldn't be stored.", "컴퓨터는 저장되었지만 SSH 비밀번호를 저장하지 못했습니다."));
          return;
        }
        if (!alive()) return;
      }

      const target: MachineProjectTarget = { kind: "ssh", hostId: candidateHost.id };
      setSshPasswordInput("");
      setSuccessTarget({ target, name: candidateHost.label });
      onSuccess({
        kind: "ssh",
        hostId: candidateHost.id,
        name: candidateHost.label,
        summary: { reachable: true, environment: summary.environment },
      });
    } catch (err) {
      if (!alive()) return;
      reportError(err, tr("Couldn't connect that SSH computer.", "SSH 컴퓨터에 연결하지 못했습니다."));
    } finally {
      setBusy(false);
    }
  };

  const fillSshForm = (target: ParsedSshTarget) => {
    setSshForm(f => applySshTarget(f, target));
    if (target.jumpHost || target.identityFile) setShowAdvancedSsh(true);
  };

  const handleImportTextSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (busy || !configText.trim()) return;

    // A one-line `ssh user@host` is a connection, not a config file: open it in the SSH form.
    const sshCommand = /\bHost(Name)?\s/i.test(configText) ? null : parseSshTarget(configText);
    if (sshCommand) {
      fillSshForm(sshCommand);
      setMethod("ssh");
      setError(null);
      return;
    }

    setBusy(true);
    setError(null);

    try {
      const importedHosts = await importSshConfig(configText);
      if (!alive()) return;

      if (Array.isArray(importedHosts) && importedHosts.length > 0) {
        // Imported entries remain UNCHECKED until actual check.
        // Clearly separate imported-not-verified result with NO ready/project offer.
        setImportResult({ count: importedHosts.length, hosts: importedHosts });
        onImportDone?.(importedHosts[0].id);
      } else {
        showError(tr("No hosts were found in that SSH configuration. Check the text and try again.", "해당 SSH 설정에서 호스트를 찾지 못했습니다. 내용을 확인한 뒤 다시 시도하세요."));
      }
    } catch (err) {
      if (!alive()) return;
      reportError(err, tr("Couldn't import the SSH configuration.", "SSH 설정을 가져오지 못했습니다."));
      // Retains configText on failure!
    } finally {
      setBusy(false);
    }
  };

  const chosenConfigHosts = (systemConfig?.hosts ?? []).filter(host => selectedConfigHosts.has(host.id));

  const toggleConfigHost = (id: string) => {
    setSelectedConfigHosts(current => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const handleImportSystemSelected = async () => {
    if (busy || chosenConfigHosts.length === 0) return;
    setBusy(true);
    setError(null);

    try {
      const importedHosts = await importSshConfig(selectedHostsConfig(chosenConfigHosts));
      if (!alive()) return;

      if (Array.isArray(importedHosts) && importedHosts.length > 0) {
        setImportResult({ count: importedHosts.length, hosts: importedHosts });
        onImportDone?.(importedHosts[0].id);
      } else {
        showError(tr("No hosts were found in the system SSH configuration.", "시스템 SSH 설정에서 호스트를 찾지 못했습니다."));
      }
    } catch (err) {
      if (!alive()) return;
      reportError(err, tr("Couldn't import the system SSH configuration.", "시스템 SSH 설정을 가져오지 못했습니다."));
    } finally {
      setBusy(false);
    }
  };

  const handleChooseConfigFile = async () => {
    if (!isTauri() || busy) return;
    try {
      const selected = await open({
        multiple: false,
        directory: false,
        title: tr("Select an SSH config file", "SSH 설정 파일 선택"),
      });
      const chosen = Array.isArray(selected) ? selected[0] : selected;
      if (!chosen) return;
      setConfigPathOverrideState(chosen);
      setSshConfigPathOverride(chosen);
    } catch (err) {
      reportError(err, tr("Couldn't select a configuration file.", "설정 파일을 선택하지 못했습니다."));
    }
  };

  const methodTitle = methods.find((m) => m.value === method)?.title ?? "";
  const showingResult = Boolean(successTarget || importResult);

  return (
    <>
      <div className="space-y-1 pr-8">
        <p className="text-[13px] font-medium text-muted-foreground">
          {step === "choose"
            ? tr("Step 1 of 2", "1/2단계")
            : tr(`Step 2 of 2 · ${methodTitle}`, `2/2단계 · ${methodTitle}`)}
        </p>
        <DialogTitle className="text-[16px]">{tr("Add Machine", "컴퓨터 추가")}</DialogTitle>
        <DialogDescription>
          {step === "choose"
            ? tr("Choose a method. How do you want to connect?", "연결 방법을 선택하세요.")
            : getMethodStepDescription(method)}
        </DialogDescription>
      </div>

      <div ref={bodyRef} className="space-y-4">
        {error ? (
          <div className="flex items-start gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-3 text-[13px] text-destructive">
            <AlertCircle className="mt-0.5 size-4 shrink-0" />
            <div className="flex w-full flex-col gap-1">
              <ErrorNote error={error} className="text-[13px]" />
              {structuredError?.code === "WRONG_RELAY" || structuredError?.code === "INVALID_RELAY_ORIGIN" ? (
                <span className="text-[13px] font-medium text-destructive/90">
                  {tr(
                    `Check that both computers use the same Ferryx server (default: ${DEFAULT_RELAY_ORIGIN}).`,
                    `두 컴퓨터가 같은 Ferryx 서버를 사용하는지 확인하세요 (기본값: ${DEFAULT_RELAY_ORIGIN}).`,
                  )}
                </span>
              ) : structuredError?.code === "DAEMON_UNAVAILABLE" || structuredError?.code === "HOST_UNAVAILABLE" ? (
                <span className="text-[13px] font-medium text-destructive/90">
                  {tr("Start Ferryx on that computer, then try again.", "그 컴퓨터에서 Ferryx를 실행한 뒤 다시 시도하세요.")}
                </span>
              ) : structuredError?.code === "STALE_HOST_GENERATION" || structuredError?.code === "PAIRED_HOST_STALE_GENERATION" ? (
                <div className="mt-1 flex items-center gap-2">
                  <span className="text-[13px] font-medium text-destructive/90">
                    {tr("The computer list changed.", "컴퓨터 목록이 바뀌었습니다.")}
                  </span>
                  <MicroButton
                    type="button"
                    variant="outline"
                    onClick={() => {
                      void inventory.refresh();
                      clearError();
                    }}
                  >
                    {tr("Refresh list", "목록 새로 고침")}
                  </MicroButton>
                </div>
              ) : null}
            </div>
          </div>
        ) : null}

        {/* Success View for verified SSH machines */}
        {successTarget ? (
          <div className="space-y-4 py-4 text-center">
            <div className="flex justify-center">
              <CheckCircle2 className="size-10 text-status-success" />
            </div>
            <p className="text-[14px] font-medium text-foreground">
              {tr(
                `Machine "${successTarget.name}" connected and verified successfully!`,
                `"${successTarget.name}" 컴퓨터가 연결되고 확인되었습니다!`,
              )}
            </p>
            <p className="text-[13px] text-muted-foreground">
              {tr(
                "This computer has been saved and is ready to use.",
                "이 컴퓨터가 저장되어 바로 사용할 수 있습니다.",
              )}
            </p>
            {onIssueInstallKey && successTarget.target.kind === "ssh" ? (
              <SshInstallOffer
                hostId={successTarget.target.hostId}
                accountOrigin={accountOrigin}
                onIssueInstallKey={onIssueInstallKey}
                accountMachines={accountMachines}
                setBusy={setBusy}
                alive={alive}
              />
            ) : null}
            <div className="flex justify-center gap-3 pt-2">
              <Button
                type="button"
                data-result-action
                disabled={busy}
                onClick={() => {
                  onOfferProject?.(successTarget.target);
                  onClose();
                }}
              >
                {tr("Add Project", "프로젝트 추가")}
              </Button>
              <Button type="button" variant="outline" disabled={busy} onClick={onClose}>
                {tr("Done", "완료")}
              </Button>
            </div>
          </div>
        ) : importResult ? (
          /* Separate Imported Result: clearly separated with NO ready/project offer */
          <div className="space-y-4 py-4 text-center">
            <div className="flex justify-center">
              <FileCode className="size-10 text-primary" />
            </div>
            <p className="text-[14px] font-medium text-foreground">
              {tr(
                `Imported ${importResult.count} machine${importResult.count === 1 ? "" : "s"}`,
                `컴퓨터 ${importResult.count}대를 가져왔습니다`,
              )}
            </p>
            <p className="mx-auto max-w-sm text-[13px] text-muted-foreground">
              {tr(
                "Imported machines are recorded as unchecked. Test the connection from machine details before adding remote projects.",
                "가져온 컴퓨터는 아직 연결이 확인되지 않았습니다. 원격 프로젝트를 추가하기 전에 컴퓨터 세부 정보에서 연결을 확인하세요.",
              )}
            </p>
            <div className="flex justify-center gap-3 pt-2">
              <Button type="button" data-result-action disabled={busy} onClick={onClose}>
                {tr("Done", "완료")}
              </Button>
            </div>
          </div>
        ) : null}

        {!showingResult && step === "choose" ? (
          <>
            <div role="radiogroup" aria-label={tr("Connection methods", "연결 방법")} className="flex flex-col gap-1.5">
              {methods.map(({ value, title, description, Icon }, index) => {
                const selected = value === method;
                const titleId = `${idPrefix}-${value}-title`;
                const descriptionId = `${idPrefix}-${value}-description`;
                return (
                  <button
                    key={value}
                    ref={(element) => { radioRefs.current[index] = element; }}
                    type="button"
                    role="radio"
                    aria-checked={selected}
                    aria-labelledby={titleId}
                    aria-describedby={descriptionId}
                    tabIndex={selected ? 0 : -1}
                    onClick={() => setMethod(value)}
                    onKeyDown={(e) => handleMethodKeyDown(e, index)}
                    className={cn(
                      "flex w-full items-center gap-3 rounded-lg border border-border px-3 py-2.5 text-left transition-colors hover:bg-accent/40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                      selected && "bg-muted",
                    )}
                  >
                    <span
                      className={cn(
                        "grid size-7 shrink-0 place-items-center rounded-md bg-muted text-muted-foreground",
                        selected && "bg-accent text-foreground",
                      )}
                    >
                      <Icon className="size-3.5" aria-hidden="true" />
                    </span>
                    <span className="flex min-w-0 flex-1 flex-col gap-0.5">
                      <span id={titleId} className="text-[14px] font-medium text-foreground">{title}</span>
                      <span id={descriptionId} className="text-[13px] text-muted-foreground">{description}</span>
                    </span>
                    <span
                      aria-hidden="true"
                      className={cn(
                        "size-3.5 shrink-0 rounded-full",
                        selected ? "border-4 border-primary" : "border border-input",
                      )}
                    />
                  </button>
                );
              })}
            </div>
            <div className="flex justify-end gap-2 border-t border-border pt-3">
              <Button type="button" variant="ghost" size="sm" className="text-[13px]" onClick={onClose}>
                {tr("Cancel", "취소")}
              </Button>
              <Button
                type="button"
                size="sm"
                className="text-[13px]"
                onClick={() => {
                  clearError();
                  setStep("details");
                }}
              >
                {tr("Continue", "계속")}
              </Button>
            </div>
          </>
        ) : null}

        {!showingResult && step === "details" && method === "install" ? (
          <InstallStep
            onIssueInstallKey={onIssueInstallKey}
            accountMachines={accountMachines}
            onBack={goBack}
            onDone={onClose}
          />
        ) : null}

        {!showingResult && step === "details" && method === "approve" ? (
          <ApproveStep
            onLookupMachineRequest={onLookupMachineRequest}
            onApproveMachineRequest={onApproveMachineRequest}
            onDenyMachineRequest={onDenyMachineRequest}
            onBack={goBack}
            onDone={onClose}
          />
        ) : null}

        {!showingResult && step === "details" && method === "ssh" ? (
          <form className="space-y-3" onSubmit={handleSshSubmit}>
            <SshCommandField disabled={busy} onParsed={fillSshForm} />
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div className="space-y-1">
                <Label htmlFor="ssh-label" className="text-[13px] font-medium">{tr("Label", "이름")}</Label>
                <Input
                  id="ssh-label"
                  aria-label={tr("Label", "이름")}
                  disabled={busy}
                  value={sshForm.label}
                  placeholder={sshForm.hostname.trim() || tr("Defaults to the hostname", "비워 두면 호스트 이름 사용")}
                  onChange={e => setSshForm(f => ({ ...f, label: e.target.value }))}
                />
              </div>
              <div className="space-y-1">
                <Label htmlFor="ssh-hostname" className="text-[13px] font-medium">{tr("Hostname", "호스트 이름")}</Label>
                <Input
                  id="ssh-hostname"
                  aria-label={tr("Hostname", "호스트 이름")}
                  disabled={busy}
                  required
                  value={sshForm.hostname}
                  placeholder={tr("IP or hostname", "IP 또는 호스트 이름")}
                  autoComplete="off"
                  spellCheck={false}
                  onPaste={hostnamePasteHandler(fillSshForm)}
                  onChange={e => setSshForm(f => ({ ...f, hostname: e.target.value }))}
                />
              </div>
            </div>

            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div className="space-y-1">
                <Label htmlFor="ssh-username" className="text-[13px] font-medium">{tr("Username", "사용자 이름")}</Label>
                <Input
                  id="ssh-username"
                  aria-label={tr("Username", "사용자 이름")}
                  disabled={busy}
                  value={sshForm.username}
                  placeholder="ubuntu"
                  onChange={e => setSshForm(f => ({ ...f, username: e.target.value }))}
                />
              </div>
              <div className="space-y-1">
                <Label htmlFor="ssh-port" className="text-[13px] font-medium">{tr("Port", "포트")}</Label>
                <Input
                  id="ssh-port"
                  aria-label={tr("Port", "포트")}
                  disabled={busy}
                  value={sshForm.port}
                  placeholder="22"
                  onChange={e => setSshForm(f => ({ ...f, port: e.target.value }))}
                />
              </div>
            </div>

            <div className="space-y-1">
              <Label htmlFor="ssh-auth-method" className="text-[13px] font-medium">{tr("Authentication method", "인증 방식")}</Label>
              <Select
                value={sshForm.authMethod}
                disabled={busy}
                onValueChange={value => { setSshForm(f => ({ ...f, authMethod: value as SshAuthMethod })); setSshPasswordInput(""); }}
              >
                <SelectTrigger id="ssh-auth-method" aria-label={tr("Authentication method", "인증 방식")} className="text-[13px]">
                  {/* Explicit text: a bare SelectValue stays blank until the menu has opened once. */}
                  <SelectValue>{sshAuthOptions.find(option => option.value === sshForm.authMethod)?.label}</SelectValue>
                </SelectTrigger>
                <SelectContent container={dialogContainer}>
                  {sshAuthOptions.map(option => (
                    <SelectItem key={option.value} value={option.value} className="text-[13px]">
                      {option.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            {sshForm.authMethod === "key" ? (
              <div className="space-y-1">
                <Label htmlFor="ssh-identity" className="text-[13px] font-medium">{tr("Identity File", "키 파일")}</Label>
                <Input
                  id="ssh-identity"
                  aria-label={tr("Identity file", "키 파일")}
                  disabled={busy}
                  value={sshForm.identityFile}
                  placeholder="~/.ssh/id_ed25519"
                  onChange={e => setSshForm(f => ({ ...f, identityFile: e.target.value }))}
                />
              </div>
            ) : null}
            {sshForm.authMethod === "password" ? <div className="space-y-1">
              <Label htmlFor="ssh-password" className="text-[13px] font-medium">{tr("SSH password", "SSH 비밀번호")}</Label>
              <Input id="ssh-password" type="password" autoComplete="off" required disabled={busy}
                value={sshPassword} onChange={e => setSshPasswordInput(e.target.value)} />
              <p className="text-[13px] text-muted-foreground">{tr("Kept in memory for connections, not saved in machine settings.", "연결하는 동안 메모리에만 보관되며 컴퓨터 설정에는 저장되지 않습니다.")}</p>
            </div> : null}

            {/* Advanced SSH fields collapsed per approved proposal */}
            <div className="pt-1">
              <button
                type="button"
                disabled={busy}
                className="flex items-center gap-1 text-[13px] font-medium text-muted-foreground hover:text-foreground"
                onClick={() => setShowAdvancedSsh(v => !v)}
              >
                {showAdvancedSsh ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
                {showAdvancedSsh
                  ? tr("Hide Advanced Options", "고급 옵션 숨기기")
                  : tr("Show Advanced Options (Key, Agent, Jump Host)", "고급 옵션 보기 (키, 에이전트, 점프 호스트)")}
              </button>
            </div>

            {showAdvancedSsh ? (
              <div className="space-y-3 border-t border-border/50 pt-2">
                {sshForm.authMethod !== "key" ? (
                  <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                    <div className="space-y-1">
                      <Label htmlFor="ssh-identity" className="text-[13px] font-medium">{tr("Identity File", "키 파일")}</Label>
                      <Input
                        id="ssh-identity"
                        aria-label={tr("Identity file", "키 파일")}
                        disabled={busy}
                        value={sshForm.identityFile}
                        placeholder="~/.ssh/id_ed25519"
                        onChange={e => setSshForm(f => ({ ...f, identityFile: e.target.value }))}
                      />
                    </div>
                  </div>
                ) : null}

                <div className="space-y-1">
                  <Label htmlFor="ssh-jump-host" className="text-[13px] font-medium">{tr("Jump Host", "점프 호스트")}</Label>
                  <Input
                    id="ssh-jump-host"
                    aria-label={tr("Jump host", "점프 호스트")}
                    disabled={busy}
                    value={sshForm.jumpHost}
                    placeholder="bastion.corp.net"
                    onChange={e => setSshForm(f => ({ ...f, jumpHost: e.target.value }))}
                  />
                </div>

                <div className="space-y-1">
                  <Label htmlFor="ssh-shell" className="text-[13px] font-medium">{tr("Shell", "셸")}</Label>
                  <Input
                    id="ssh-shell"
                    aria-label={tr("Remote shell", "원격 셸")}
                    disabled={busy}
                    value={sshForm.shell}
                    placeholder={tr("pwsh, cmd, wsl, zsh — leave empty for the machine default", "pwsh, cmd, wsl, zsh — 비워 두면 기본 셸 사용")}
                    onChange={e => setSshForm(f => ({ ...f, shell: e.target.value }))}
                  />
                </div>
              </div>
            ) : null}

            <div className="flex items-center gap-2 border-t border-border pt-3">
              <Button type="button" variant="ghost" size="sm" className="text-[13px]" disabled={busy} onClick={goBack}>
                {tr("Back", "뒤로")}
              </Button>
              <span className="flex-1" />
              <Button type="button" variant="outline" size="sm" className="text-[13px]" disabled={busy} onClick={onClose}>
                {tr("Cancel", "취소")}
              </Button>
              <Button type="submit" size="sm" className="text-[13px]" disabled={busy}>
                {busy ? tr("Testing & Connecting…", "연결 확인 중…") : tr("Connect SSH Machine", "SSH 컴퓨터 연결")}
              </Button>
            </div>
          </form>
        ) : null}

        {!showingResult && step === "details" && method === "import" ? (
          <div className="space-y-4">
            {systemConfigError ? (
              <ErrorNote error={systemConfigError} className="text-[13px]" />
            ) : null}
            <div className="flex gap-2 border-b border-border/60 pb-2">
              <Button
                type="button"
                variant={importSubMode === "system" ? "default" : "outline"}
                size="sm"
                className="text-[13px]"
                disabled={busy}
                onClick={() => setImportSubMode("system")}
              >
                {tr("System Config", "시스템 설정")}{systemConfig?.exists ? ` (${systemConfig.hosts.length})` : ""}
              </Button>
              <Button
                type="button"
                variant={importSubMode === "paste" ? "default" : "outline"}
                size="sm"
                className="text-[13px]"
                disabled={busy}
                onClick={() => setImportSubMode("paste")}
              >
                {tr("Paste Configuration", "설정 붙여 넣기")}
              </Button>
            </div>

            {importSubMode === "system" ? (
              <>
                <Card className="space-y-3 border-border bg-muted/20 p-3.5">
                  <div className="space-y-1 text-[13px]">
                    <div className="flex items-center justify-between">
                      <span className="font-medium text-foreground">
                        {configPathOverride
                          ? tr("Custom SSH Config", "사용자 지정 SSH 설정")
                          : tr("System SSH Config", "시스템 SSH 설정")}
                      </span>
                      <span className="font-mono text-[13px] text-muted-foreground">
                        {tr(`${systemConfig?.hosts.length ?? 0} hosts found`, `호스트 ${systemConfig?.hosts.length ?? 0}개 발견`)}
                      </span>
                    </div>
                    <p className="break-all text-[13px] text-muted-foreground">
                      {systemConfig?.path || "~/.ssh/config"}
                    </p>
                    {systemConfig && !systemConfig.exists ? (
                      <p className="text-[13px] text-muted-foreground">
                        {tr(
                          "No SSH config at that path. Choose another file, or paste a configuration.",
                          "해당 경로에 SSH 설정 파일이 없습니다. 다른 파일을 선택하거나 설정 내용을 붙여 넣으세요.",
                        )}
                      </p>
                    ) : null}
                  </div>

                  <div className="flex flex-wrap gap-2 pt-1">
                    {isTauri() ? (
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        className="text-[13px]"
                        disabled={busy}
                        aria-label={tr("Choose custom SSH config file", "사용자 지정 SSH 설정 파일 선택")}
                        onClick={handleChooseConfigFile}
                      >
                        {tr("Choose file…", "파일 선택…")}
                      </Button>
                    ) : null}
                    {configPathOverride ? (
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        className="text-[13px]"
                        disabled={busy}
                        onClick={() => {
                          setConfigPathOverrideState(null);
                          setSshConfigPathOverride(null);
                        }}
                      >
                        {tr("Use default", "기본 파일 사용")}
                      </Button>
                    ) : null}
                  </div>
                </Card>

                {systemConfig && systemConfig.hosts.length > 0 ? (
                  <fieldset className="space-y-2" disabled={busy}>
                    <legend className="sr-only">{tr("Hosts to import", "가져올 호스트")}</legend>
                    <div className="flex items-center justify-between">
                      <span className="text-[13px] font-medium text-muted-foreground">{tr("Hosts to import", "가져올 호스트")}</span>
                      <MicroButton
                        type="button"
                        variant="ghost"
                        disabled={busy}
                        onClick={() =>
                          setSelectedConfigHosts(
                            chosenConfigHosts.length === systemConfig.hosts.length
                              ? new Set<string>()
                              : new Set(systemConfig.hosts.map(host => host.id)),
                          )
                        }
                      >
                        {chosenConfigHosts.length === systemConfig.hosts.length
                          ? tr("Clear", "선택 해제")
                          : tr("Select All", "모두 선택")}
                      </MicroButton>
                    </div>
                    <ul className="max-h-48 space-y-1 overflow-y-auto">
                      {systemConfig.hosts.map(host => (
                        <li key={host.id}>
                          <label className="flex items-center gap-2 rounded-md border border-border px-2 py-1.5 text-[13px]">
                            <input
                              type="checkbox"
                              aria-label={tr(`Import ${host.label}`, `${host.label} 가져오기`)}
                              checked={selectedConfigHosts.has(host.id)}
                              disabled={busy}
                              onChange={() => toggleConfigHost(host.id)}
                            />
                            <span className="min-w-0">
                              <span className="block font-medium text-foreground">{host.label}</span>
                              <span className="block break-all font-mono text-[13px] text-muted-foreground">
                                {formatSshTarget(host)}:{host.port ?? 22}
                              </span>
                            </span>
                          </label>
                        </li>
                      ))}
                    </ul>
                  </fieldset>
                ) : null}

                <div className="flex items-center gap-2 border-t border-border pt-3">
                  <Button type="button" variant="ghost" size="sm" className="text-[13px]" disabled={busy} onClick={goBack}>
                    {tr("Back", "뒤로")}
                  </Button>
                  <span className="flex-1" />
                  <Button type="button" variant="outline" size="sm" className="text-[13px]" disabled={busy} onClick={onClose}>
                    {tr("Cancel", "취소")}
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    className="text-[13px]"
                    disabled={busy || chosenConfigHosts.length === 0}
                    aria-label={tr("Import selected system hosts", "선택한 시스템 호스트 가져오기")}
                    onClick={handleImportSystemSelected}
                  >
                    {busy
                      ? tr("Importing…", "가져오는 중…")
                      : tr(`Import Selected (${chosenConfigHosts.length})`, `선택 항목 가져오기 (${chosenConfigHosts.length})`)}
                  </Button>
                </div>
              </>
            ) : (
              <form className="space-y-3" onSubmit={handleImportTextSubmit}>
                <div className="space-y-1">
                  <Label htmlFor="ssh-config-text" className="text-[13px] font-medium">
                    {tr("SSH Configuration", "SSH 설정")}
                  </Label>
                  <textarea
                    id="ssh-config-text"
                    aria-label={tr("SSH Configuration", "SSH 설정")}
                    disabled={busy}
                    rows={6}
                    className="w-full rounded-md border border-input bg-transparent p-2 font-mono text-[13px] shadow-sm placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50"
                    placeholder={tr(
                      "Host dev-box\n  HostName 10.0.0.1\n  User ubuntu\n  Port 22\n\nor a single command: ssh -J bastion ubuntu@10.0.0.1",
                      "Host dev-box\n  HostName 10.0.0.1\n  User ubuntu\n  Port 22\n\n또는 한 줄 명령: ssh -J bastion ubuntu@10.0.0.1",
                    )}
                    value={configText}
                    onChange={e => setConfigText(e.target.value)}
                  />
                </div>

                <div className="flex items-center gap-2 border-t border-border pt-3">
                  <Button type="button" variant="ghost" size="sm" className="text-[13px]" disabled={busy} onClick={goBack}>
                    {tr("Back", "뒤로")}
                  </Button>
                  <span className="flex-1" />
                  <Button type="button" variant="outline" size="sm" className="text-[13px]" disabled={busy} onClick={onClose}>
                    {tr("Cancel", "취소")}
                  </Button>
                  <Button type="submit" size="sm" className="text-[13px]" disabled={busy || !configText.trim()}>
                    {busy ? tr("Importing…", "가져오는 중…") : tr("Import Configuration", "설정 가져오기")}
                  </Button>
                </div>
              </form>
            )}
          </div>
        ) : null}
      </div>
    </>
  );
}

type CopyState = "idle" | "copied" | "failed";

function CommandBlock({ label, command, testId }: { label: string; command: string; testId: string }) {
  const [copyState, setCopyState] = useState<CopyState>("idle");
  const mountedRef = useRef(true);
  const timerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      clearTimeout(timerRef.current);
    };
  }, []);
  const handleCopy = () => {
    void copyTextToClipboard(command).then((copied) => {
      if (!mountedRef.current) return;
      setCopyState(copied ? "copied" : "failed");
      clearTimeout(timerRef.current);
      timerRef.current = setTimeout(() => setCopyState("idle"), 2000);
    });
  };
  return (
    <div className="space-y-1">
      <p className="text-[13px] font-medium text-muted-foreground">{label}</p>
      <div className="flex items-start gap-2 rounded-md border border-border bg-muted/60 py-1.5 pl-2.5 pr-1.5">
        <code
          data-testid={testId}
          className="min-w-0 flex-1 select-all break-all pt-1 font-mono text-[13px] leading-relaxed text-foreground"
        >
          {command}
        </code>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="h-7 shrink-0 px-2 text-[13px]"
          aria-label={tr(`Copy ${label}`, `${label} 복사`)}
          onClick={handleCopy}
        >
          {copyState === "failed" ? (
            <>
              <AlertCircle className="size-3" /> {tr("Copy failed", "복사 실패")}
            </>
          ) : copyState === "copied" ? (
            <>
              <Check className="size-3" /> {tr("Copied", "복사됨")}
            </>
          ) : (
            <>
              <Copy className="size-3" /> {tr("Copy", "복사")}
            </>
          )}
        </Button>
      </div>
    </div>
  );
}

/** Machines present in the account list but absent from the baseline taken when the key was issued. */
function newMachinesSince(
  baseline: ReadonlySet<string> | null,
  machines: readonly AccountMachineView[] | undefined,
): AccountMachineView[] {
  if (!baseline || !machines) return [];
  return machines.filter((m) => !baseline.has(m.machineRecordId));
}

interface InstallStepProps {
  onIssueInstallKey?: () => Promise<IssueInstallKeyResponse>;
  accountMachines?: readonly AccountMachineView[];
  onBack: () => void;
  onDone: () => void;
}

/** Add machine step 2 for the "Install command" method: one install key, sh + PowerShell one-liners. */
function InstallStep({ onIssueInstallKey, accountMachines, onBack, onDone }: InstallStepProps) {
  const [issued, setIssued] = useState<IssueInstallKeyResponse | null>(null);
  const [issuing, setIssuing] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const [baseline, setBaseline] = useState<ReadonlySet<string> | null>(null);
  // Drives the live expiry countdown; without it the "in N min" text freezes at issue time.
  const [now, setNow] = useState(() => Date.now());
  const mountedRef = useRef(false);
  const requestedRef = useRef(false);
  const issuingRef = useRef(false);
  const machinesRef = useRef(accountMachines);
  machinesRef.current = accountMachines;

  const issue = async () => {
    if (!onIssueInstallKey || issuingRef.current) return;
    issuingRef.current = true;
    setIssuing(true);
    setError(null);
    try {
      const next = await onIssueInstallKey();
      if (mountedRef.current) {
        setIssued(next);
        setBaseline(new Set((machinesRef.current ?? []).map((m) => m.machineRecordId)));
      }
    } catch (err) {
      if (mountedRef.current) setError({ text: installKeyErrorMessage(err), detail: errorDetail(err) });
    } finally {
      issuingRef.current = false;
      if (mountedRef.current) setIssuing(false);
    }
  };

  useEffect(() => {
    mountedRef.current = true;
    // One key per visit to this step; the ref survives StrictMode's simulated remount.
    if (!requestedRef.current) {
      requestedRef.current = true;
      void issue();
    }
    return () => {
      mountedRef.current = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const expiresAtMs = issued ? issued.expiresAt * 1000 : null;
  const expired = expiresAtMs !== null && now >= expiresAtMs;

  // Tick once a second while a key is showing, and stop for good at expiry.
  useEffect(() => {
    if (expiresAtMs === null || expired) return;
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [expiresAtMs, expired]);

  if (!onIssueInstallKey) {
    return (
      <div className="space-y-4">
        <p role="status" className="rounded-md border border-border bg-muted/40 p-3 text-[13px] text-muted-foreground">
          {tr(
            "Sign in to get an install command. Sign in from Settings > Account, then add the machine again.",
            "설치 명령을 받으려면 로그인하세요. 설정 > 계정에서 로그인한 뒤 컴퓨터를 다시 추가하세요.",
          )}
        </p>
        <div className="flex items-center gap-2 border-t border-border pt-3">
          <Button type="button" variant="ghost" size="sm" className="text-[13px]" onClick={onBack}>{tr("Back", "뒤로")}</Button>
          <span className="flex-1" />
          <Button type="button" size="sm" className="text-[13px]" onClick={onDone}>{tr("Done", "완료")}</Button>
        </div>
      </div>
    );
  }

  const joined = newMachinesSince(baseline, accountMachines);
  const joinedNames = joined.map((m) => m.displayName || m.machineId).join(", ");
  return (
    <div className="space-y-4">
      {error ? (
        <div className="flex items-start gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-3 text-[13px] text-destructive">
          <AlertCircle className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
          <ErrorNote error={error} className="text-[13px]" />
        </div>
      ) : null}

      {issuing && !issued ? (
        <p role="status" className="flex items-center gap-2 text-[13px] text-muted-foreground">
          <LoaderCircle className="size-3.5 animate-spin motion-reduce:animate-none" aria-hidden="true" />
          {tr("Creating an install key…", "설치 키를 만드는 중…")}
        </p>
      ) : null}

      {issued ? (
        <div data-testid="install-key-card" className="space-y-3">
          <CommandBlock label={tr("Linux and macOS", "Linux 및 macOS")} command={issued.installCommand.sh} testId="install-command-sh" />
          <CommandBlock label={tr("Windows PowerShell", "Windows PowerShell")} command={issued.installCommand.ps1} testId="install-command-ps1" />
          <p
            data-testid="install-key-expiry"
            data-expired={expired ? "true" : "false"}
            data-remaining-ms={expiresAtMs === null ? undefined : Math.max(0, expiresAtMs - now)}
            className="text-[13px] text-muted-foreground"
          >
            {expired
              ? tr("Single use. The key has expired; create a new one.", "1회용입니다. 키가 만료되었으니 새 키를 만드세요.")
              : tr(
                  `Single use. The key expires ${formatExpiry(issued.expiresAt, now)}; it is shown only here.`,
                  `1회용입니다. 키는 ${formatExpiry(issued.expiresAt, now)} 만료되며 여기에서만 표시됩니다.`,
                )}
          </p>
          {joined.length > 0 ? (
            <p role="status" data-testid="install-machine-joined" className="flex items-center gap-2 text-[13px] text-foreground">
              <CheckCircle2 className="size-4 text-status-success" aria-hidden="true" />
              {tr(`${joinedNames} joined your account.`, `${joinedNames} 컴퓨터가 계정에 연결되었습니다.`)}
            </p>
          ) : (
            <p role="status" data-testid="install-waiting" className="flex items-center gap-2 text-[13px] text-muted-foreground">
              <LoaderCircle className="size-3.5 animate-spin motion-reduce:animate-none" aria-hidden="true" />
              {tr("Waiting for the machine to join…", "컴퓨터가 연결되기를 기다리는 중…")}
            </p>
          )}
        </div>
      ) : null}

      <div className="flex items-center gap-2 border-t border-border pt-3">
        <Button type="button" variant="ghost" size="sm" className="text-[13px]" onClick={onBack}>{tr("Back", "뒤로")}</Button>
        <span className="flex-1" />
        <Button type="button" variant="outline" size="sm" className="text-[13px]" disabled={issuing} onClick={() => { setNow(Date.now()); void issue(); }}>
          {issuing ? tr("Creating…", "생성 중…") : tr("New key", "새 키")}
        </Button>
        <Button type="button" size="sm" className="text-[13px]" onClick={onDone}>{tr("Done", "완료")}</Button>
      </div>
    </div>
  );
}

interface ApproveStepProps {
  onLookupMachineRequest?: (userCode: string) => Promise<MachineRequestView>;
  onApproveMachineRequest?: (requestId: string, userCode: string) => Promise<unknown>;
  onDenyMachineRequest?: (requestId: string, userCode: string) => Promise<unknown>;
  onBack: () => void;
  onDone: () => void;
}

/** Add machine step 2 for the "Approve a machine" method: code entry, lookup, approval card. */
function ApproveStep({ onLookupMachineRequest, onApproveMachineRequest, onDenyMachineRequest, onBack, onDone }: ApproveStepProps) {
  const [code, setCode] = useState("");
  const [looking, setLooking] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const [found, setFound] = useState<{ request: MachineRequestView; userCode: string } | null>(null);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const signedIn = Boolean(onLookupMachineRequest && onApproveMachineRequest && onDenyMachineRequest);

  const handleLookup = async (e: FormEvent) => {
    e.preventDefault();
    if (!onLookupMachineRequest || looking) return;
    const userCode = code.trim();
    if (!userCode) return;
    setLooking(true);
    setError(null);
    try {
      const request = await onLookupMachineRequest(userCode);
      if (mountedRef.current) setFound({ request, userCode });
    } catch (err) {
      if (mountedRef.current) setError({ text: machineApprovalErrorMessage(err), detail: errorDetail(err) });
    } finally {
      if (mountedRef.current) setLooking(false);
    }
  };

  if (!signedIn) {
    return (
      <div className="space-y-4">
        <p role="status" className="rounded-md border border-border bg-muted/40 p-3 text-[13px] text-muted-foreground">
          {tr(
            "Sign in to approve a machine. Sign in from Settings > Account, then add the machine again.",
            "컴퓨터를 승인하려면 로그인하세요. 설정 > 계정에서 로그인한 뒤 다시 추가하세요.",
          )}
        </p>
        <div className="flex items-center gap-2 border-t border-border pt-3">
          <Button type="button" variant="ghost" size="sm" className="text-[13px]" onClick={onBack}>{tr("Back", "뒤로")}</Button>
          <span className="flex-1" />
          <Button type="button" size="sm" className="text-[13px]" onClick={onDone}>{tr("Done", "완료")}</Button>
        </div>
      </div>
    );
  }

  return (
    <div className="space-y-4">
      {found ? (
        <MachineApprovalCard
          request={found.request}
          onApprove={() => onApproveMachineRequest!(found.request.requestId, found.userCode)}
          onDeny={() => onDenyMachineRequest!(found.request.requestId, found.userCode)}
        />
      ) : (
        <form className="space-y-3" onSubmit={handleLookup}>
          <div className="space-y-1">
            <Label htmlFor="approve-user-code" className="text-[13px] font-medium">{tr("Approval code", "승인 코드")}</Label>
            <Input
              id="approve-user-code"
              aria-label={tr("Approval code", "승인 코드")}
              autoComplete="off"
              spellCheck={false}
              maxLength={9}
              placeholder="XXXX-XXXX"
              disabled={looking}
              value={code}
              className="font-mono uppercase tracking-wider"
              onChange={(e) => setCode(e.target.value)}
            />
            <p className="text-[13px] text-muted-foreground">
              {tr("Run ", "그 컴퓨터에서 ")}
              <code className="font-mono">ferryx-cli up</code>
              {tr(" on that computer; it prints this code.", " 명령을 실행하면 이 코드가 표시됩니다.")}
            </p>
          </div>
          {error ? (
            <div className="flex items-start gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-3 text-[13px] text-destructive">
              <AlertCircle className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
              <ErrorNote error={error} className="text-[13px]" />
            </div>
          ) : null}
          <div className="flex justify-end">
            <Button type="submit" size="sm" className="text-[13px]" disabled={looking || !code.trim()}>
              {looking ? tr("Looking up…", "찾는 중…") : tr("Find machine", "컴퓨터 찾기")}
            </Button>
          </div>
        </form>
      )}
      <div className="flex items-center gap-2 border-t border-border pt-3">
        <Button type="button" variant="ghost" size="sm" className="text-[13px]" onClick={onBack}>{tr("Back", "뒤로")}</Button>
        <span className="flex-1" />
        <Button type="button" size="sm" className="text-[13px]" onClick={onDone}>{tr("Done", "완료")}</Button>
      </div>
    </div>
  );
}

/** How long the SSH install offer waits for the enrolled machine to report online. */
export const SSH_INSTALL_ONLINE_TIMEOUT_MS = 60_000;

type SshInstallStage = "idle" | "issuing" | "installing" | "waiting" | "online" | "timeout" | "failed";

function getSshInstallStages(): ReadonlyArray<{ stage: SshInstallStage; label: string }> {
  return [
    { stage: "issuing", label: tr("Create install key", "설치 키 만들기") },
    { stage: "installing", label: tr("Install Ferryx over SSH", "SSH로 Ferryx 설치") },
    { stage: "waiting", label: tr("Wait for the machine to come online", "컴퓨터가 온라인이 되기를 기다리는 중") },
  ];
}

/** Structured SSH_NODE_INSTALL_FAILED details: {stage, exitCode, stderrTail}. */
function sshInstallFailure(err: unknown): PlainError {
  if (err instanceof AccountSessionError) {
    // Issuing the install key failed; the account code decides the message.
    return { text: installKeyErrorMessage(err), detail: errorDetail(err) };
  }
  if (isStructuredIpcError(err)) {
    const details = (err.details ?? {}) as Record<string, unknown>;
    const stage = typeof details.stage === "string" ? details.stage : undefined;
    const stderrTail = typeof details.stderrTail === "string" && details.stderrTail.trim() ? details.stderrTail.trim() : undefined;
    const exitCode = typeof details.exitCode === "number" ? details.exitCode : undefined;
    if (err.code === "SSH_NODE_INSTALL_FAILED") {
      const parts = [
        err.code,
        stage ? `stage=${stage}` : null,
        exitCode !== undefined ? `exit=${exitCode}` : null,
        stderrTail ?? null,
      ].filter(Boolean);
      return {
        text: tr(
          "Couldn't install Ferryx on that computer. Check that it can reach the internet and try again.",
          "그 컴퓨터에 Ferryx를 설치하지 못했습니다. 인터넷 연결을 확인한 뒤 다시 시도하세요.",
        ),
        detail: parts.join("\n"),
      };
    }
    return plainError(err, tr("Couldn't install Ferryx on that computer.", "그 컴퓨터에 Ferryx를 설치하지 못했습니다."));
  }
  if (err && typeof err === "object" && "code" in err) {
    return { text: installKeyErrorMessage(err), detail: errorDetail(err) };
  }
  return plainError(err, tr("Couldn't install Ferryx on that computer.", "그 컴퓨터에 Ferryx를 설치하지 못했습니다."));
}

interface SshInstallOfferProps {
  hostId: string;
  accountOrigin: string;
  onIssueInstallKey: () => Promise<IssueInstallKeyResponse>;
  accountMachines?: readonly AccountMachineView[];
  setBusy: (busy: boolean) => void;
  alive: () => boolean;
}

/**
 * After an SSH machine is saved: install Ferryx on it and enroll it into the signed-in account.
 * The key travels to the remote over ssh stdin (installFerryxNode); online state comes from the
 * account machine list, which the caller polls while the wizard is open.
 */
function SshInstallOffer({ hostId, accountOrigin, onIssueInstallKey, accountMachines, setBusy, alive }: SshInstallOfferProps) {
  const [stage, setStage] = useState<SshInstallStage>("idle");
  const [report, setReport] = useState<SshNodeInstallReport | null>(null);
  const [failure, setFailure] = useState<PlainError | null>(null);
  const [failedAt, setFailedAt] = useState<SshInstallStage | null>(null);

  const machineRecordId = report?.enrolled?.machineRecordId ?? null;
  const enrolledMachine = machineRecordId
    ? accountMachines?.find((m) => m.machineRecordId === machineRecordId)
    : undefined;

  useEffect(() => {
    if (stage === "waiting" && enrolledMachine?.online) setStage("online");
  }, [stage, enrolledMachine?.online]);

  useEffect(() => {
    if (stage !== "waiting") return;
    const timer = setTimeout(() => setStage((s) => (s === "waiting" ? "timeout" : s)), SSH_INSTALL_ONLINE_TIMEOUT_MS);
    return () => clearTimeout(timer);
  }, [stage]);

  const run = async () => {
    if (stage !== "idle" && stage !== "failed" && stage !== "timeout") return;
    setFailure(null);
    setFailedAt(null);
    setReport(null);
    setBusy(true);
    let current: SshInstallStage = "issuing";
    setStage(current);
    try {
      const key = await onIssueInstallKey();
      if (!alive()) return;
      current = "installing";
      setStage(current);
      const result = await installFerryxNode(hostId, accountOrigin, key.key);
      if (!alive()) return;
      setReport(result);
      setStage(result.enrolled ? "waiting" : "online");
    } catch (err) {
      if (!alive()) return;
      setFailure(sshInstallFailure(err));
      setFailedAt(current);
      setStage("failed");
    } finally {
      setBusy(false);
    }
  };

  const order: SshInstallStage[] = ["issuing", "installing", "waiting"];
  const stageState = (s: SshInstallStage): "done" | "active" | "failed" | "pending" => {
    if (stage === "failed") {
      const failedIndex = order.indexOf(failedAt ?? "issuing");
      const index = order.indexOf(s);
      return index < failedIndex ? "done" : index === failedIndex ? "failed" : "pending";
    }
    if (stage === "timeout") return s === "waiting" ? "failed" : "done";
    if (stage === "online") return "done";
    const currentIndex = order.indexOf(stage);
    const index = order.indexOf(s);
    if (currentIndex < 0) return "pending";
    return index < currentIndex ? "done" : index === currentIndex ? "active" : "pending";
  };

  if (stage === "idle") {
    return (
      <div className="mx-auto max-w-sm space-y-2 rounded-md border border-border bg-muted/20 p-3 text-left">
        <p className="text-[13px] text-foreground">
          {tr(
            "Also run Ferryx on this computer so you can reach it from any device on your account.",
            "이 컴퓨터에도 Ferryx를 실행해 두면 계정의 모든 기기에서 연결할 수 있습니다.",
          )}
        </p>
        <Button type="button" size="sm" className="text-[13px]" onClick={() => void run()}>
          {tr("Install Ferryx and add to account", "Ferryx 설치 후 계정에 추가")}
        </Button>
      </div>
    );
  }

  return (
    <div data-testid="ssh-install-progress" className="mx-auto max-w-sm space-y-2 rounded-md border border-border bg-muted/20 p-3 text-left">
      <ol className="space-y-1.5">
        {getSshInstallStages().map(({ stage: s, label }) => {
          const state = stageState(s);
          return (
            <li key={s} data-testid={`ssh-install-stage-${s}`} data-state={state} className="flex items-center gap-2 text-[13px]">
              {state === "done" ? (
                <CheckCircle2 className="size-3.5 text-status-success" aria-hidden="true" />
              ) : state === "active" ? (
                <LoaderCircle className="size-3.5 animate-spin motion-reduce:animate-none" aria-hidden="true" />
              ) : state === "failed" ? (
                <XCircle className="size-3.5 text-destructive" aria-hidden="true" />
              ) : (
                <Circle className="size-3.5 text-muted-foreground" aria-hidden="true" />
              )}
              <span className={state === "pending" ? "text-muted-foreground" : "text-foreground"}>{label}</span>
            </li>
          );
        })}
      </ol>
      {stage === "online" ? (
        <p role="status" className="text-[13px] text-foreground">
          {report?.enrolled
            ? tr(
                `Ferryx ${report.version} is running and this computer joined your account.`,
                `Ferryx ${report.version}이(가) 실행 중이며 이 컴퓨터가 계정에 연결되었습니다.`,
              )
            : tr(
                `Ferryx ${report?.version ?? ""} is installed.`,
                `Ferryx ${report?.version ?? ""}이(가) 설치되었습니다.`,
              )}
          {report && !report.service.supervised && report.service.reason
            ? tr(
                " It will need to be started again after a reboot.",
                " 재부팅 후에는 다시 실행해야 합니다.",
              )
            : ""}
        </p>
      ) : null}
      {stage === "timeout" ? (
        <p role="alert" className="text-[13px] text-destructive">
          {tr(
            "Ferryx was installed, but that computer did not come online within 60 seconds. Open Ferryx on that computer, then refresh.",
            "Ferryx를 설치했지만 60초 안에 그 컴퓨터가 온라인이 되지 않았습니다. 그 컴퓨터에서 Ferryx를 연 뒤 새로 고치세요.",
          )}
        </p>
      ) : null}
      {stage === "failed" && failure ? (
        <ErrorNote error={failure} className="text-[13px]" />
      ) : null}
      {stage === "failed" || stage === "timeout" ? (
        <Button type="button" variant="outline" size="sm" className="text-[13px]" onClick={() => void run()}>
          {tr("Try again", "다시 시도")}
        </Button>
      ) : null}
    </div>
  );
}
