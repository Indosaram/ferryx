import { useCallback, useEffect, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { isTauri } from "@tauri-apps/api/core";
import { Radio } from "lucide-react";
import type { MachineFilter, MachineProjectTarget, RemoteContext } from "../../lib/machineNavigation";
import { DEFAULT_MACHINE_LABEL, pairedHostInventory, type ReconcileReport } from "../../lib/pairedHostInventory";
import type { PairedHostContext } from "../../lib/pairedDaemonProject";
import { bootstrapPairedHostReachability } from "../../lib/pairedHostReachability";
import { bootstrapPairedHostRoute } from "../../lib/pairedHostRoute";
import { useSshHosts, type SshHost } from "../../lib/sshHosts";
import { hasSshTunnelCapability } from "../../lib/sshTunnels";
import { isTailscaleProvisioned, syncTailscaleMachines, useTailscaleDiscovery, useTailscaleTargetsByHost } from "../../lib/tailscaleDiscovery";
import { remoteHostStore, type HostEndpoint, type RemoteHostStore } from "../../state/remoteHostStore";
import {
  ACCOUNT_SESSION_CHANGED_EVENT,
  AccountSessionError,
  clearStoredAccountSessionToken,
  getAccountSessionExpiredOrigin,
  getConfiguredAccountOrigin,
  getStoredAccountSessionToken,
  approveMachineRequest,
  denyMachineRequest,
  issueInstallKey,
  listMachines,
  listPendingMachineRequests,
  lookupMachineRequest,
  markAccountSessionExpired,
  normalizeAccountOrigin,
  revokeMachine,
  type AccountMachineView,
  type PendingMachineRequest,
} from "../../remote/accountSession";
import { adoptAccountSession, adoptAccountSessionWithReport } from "../../lib/accountPairing";
import { getAccountEnrollmentStatus, getAgentIntegration, toIpcError, type AccountEnrollmentStatus } from "../../lib/tauri";
import { groupMachines, type MachineGroup } from "../../lib/machineGroups";
import { useRemoteDesktopSupported } from "../../lib/remoteDesktop";
import { plainError, userFacingError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { SegmentedControl } from "../ui/SegmentedControl";
import { AUTO_PAIR_KEY, readAutoPairEnabled } from "./AccountSection";
import { AddMachineModal, getModalErrorMessage, type AddMachineMethod } from "./AddMachineModal";
import { MicroButton, SettingsHeading } from "./primitives";
import { AdvancedSection } from "./remote/AdvancedSection";
import { CloudProvidersSection } from "./remote/CloudProvidersSection";
import { DiscoveredList } from "./remote/DiscoveredList";
import { deleteCloudMachine } from "../../lib/cloudHost";
import { MachineDrawer, RemoveSshIntegrationDialog, type MachineDrawerContent, type RepairFeedback } from "./remote/MachineDrawer";
import { MachineList, StaleMachineGroup } from "./remote/MachineList";
import { MachineApprovalCard } from "./remote/MachineApprovalCard";
import { PairedMachineRow, pairedDisplayName, SshMachineRow, sshRowStatus } from "./remote/MachineRow";
import { SshTunnelsPanel } from "./remote/SshTunnelsPanel";
import { ThisMachineSection } from "./remote/ThisMachineSection";
import {
  CHECK_RESULT_CODES,
  defaultNegotiate,
  matchesQuery,
  mergePairedHosts,
  type MixedItem,
} from "./remote/remoteModel";
import { useSshActions } from "./remote/useSshActions";
import { useSshTunnels } from "./remote/useSshTunnels";

type RemoteTab = "machines" | "access" | "cloud" | "details";

/** Account-wide failures a reconciliation pass can report, in plain words. */
function repairBlockedMessage(code: string): string {
  switch (code) {
    case "NOT_SIGNED_IN":
      return tr(
        "You aren't signed in yet. Sign in under Account, then try again.",
        "아직 로그인되어 있지 않습니다. 계정에서 로그인한 뒤 다시 시도하세요.",
      );
    case "UNAUTHORIZED":
    case "SESSION_EXPIRED":
      return tr(
        "Your account session has expired. Sign in again to pair this computer.",
        "계정 세션이 만료되었습니다. 이 컴퓨터를 다시 연결하려면 로그인하세요.",
      );
    case "SESSION_NOT_SAVED":
      return tr(
        "Couldn't save your sign-in on this computer. Try signing in again.",
        "이 컴퓨터에 로그인 정보를 저장하지 못했습니다. 다시 로그인해 보세요.",
      );
    case "INVENTORY_UNAVAILABLE":
      return tr(
        "Couldn't check your computers right now. Try again in a moment.",
        "지금은 컴퓨터 목록을 확인할 수 없습니다. 잠시 후 다시 시도하세요.",
      );
    default:
      return tr(
        "Couldn't pair this computer again. Try again in a moment.",
        "이 컴퓨터를 다시 연결하지 못했습니다. 잠시 후 다시 시도하세요.",
      );
  }
}

/**
 * Turns one reconciliation pass into the drawer's outcome line. Every branch maps a structured
 * code into plain guidance without showing raw codes or inventing details the UI cannot see.
 */
function describeReconcileReport(report: ReconcileReport | null, host: HostEndpoint): RepairFeedback {
  if (!report) {
    return {
      tone: "error",
      code: "PAIRED_HOST_UNAVAILABLE",
      message: tr(
        "Couldn't pair this computer again. Check your connection and try again.",
        "이 컴퓨터를 다시 연결하지 못했습니다. 연결을 확인한 뒤 다시 시도하세요.",
      ),
    };
  }
  if (report.blocked) {
    return {
      tone: "error",
      code: report.blocked,
      message: repairBlockedMessage(report.blocked),
    };
  }
  const skip = report.skipped.find((entry) => entry.machineId === host.machineId);
  if (skip) {
    return {
      tone: "error",
      code: skip.code,
      message: getModalErrorMessage(skip.code),
    };
  }
  if (report.paired.includes(host.hostId)) {
    return {
      tone: "success",
      code: "PAIRED",
      message: tr(
        "This computer is paired again and ready to use.",
        "이 컴퓨터가 다시 연결되어 사용할 준비가 되었습니다.",
      ),
    };
  }
  if (host.machineId && report.alreadyUsable.includes(host.machineId)) {
    return {
      tone: "success",
      code: "ALREADY_USABLE",
      message: tr(
        "This computer is already paired with your account, so nothing needed to change.",
        "이 컴퓨터는 이미 계정에 연결되어 있어 변경할 내용이 없습니다.",
      ),
    };
  }
  return {
    tone: "neutral",
    code: "NO_CHANGE",
    message: tr(
      "Finished checking your account. No changes were needed for this computer.",
      "계정 확인을 마쳤습니다. 이 컴퓨터에는 변경할 내용이 없습니다.",
    ),
  };
}

/** Account polling cadence while the Add Machine wizard is open or a machine awaits approval. */
export const ACCOUNT_ONBOARDING_POLL_MS = 5_000;

export interface RemoteSectionProps {
  initialContext?: RemoteContext;
  legacySsh?: boolean;
  onOpenProject?: (target: MachineProjectTarget, context: RemoteContext) => void;
  onOpenSshProject?: (hostId: string) => void;
  /** Opens a remote desktop pane for a paired host; the action shows only when RD is supported. */
  onOpenRemoteDesktop?: (hostId: string, label: string) => void;
  /** Switches Settings to the Account section so the user can sign in or change servers. */
  onOpenAccount?: () => void;
  store?: RemoteHostStore;
  inventory?: typeof pairedHostInventory;
  negotiate?: (context: PairedHostContext) => Promise<unknown>;
  accountSessionToken?: string | null;
  accountOrigin?: string;
  accountOriginResolver?: () => string;
  onAccountSessionChange?: (token: string | null, origin: string) => void;
  /**
   * The capabilities the connected background service advertises. Absent/empty means the
   * tunnel section explains itself and sends nothing; it is a caller input, never discovered
   * by a failed invoke (MH-10).
   */
  daemonCapabilities?: readonly string[] | null;
}

export function RemoteSection({
  initialContext,
  legacySsh = false,
  onOpenProject,
  onOpenSshProject,
  onOpenRemoteDesktop,
  onOpenAccount,
  store = remoteHostStore,
  inventory = pairedHostInventory,
  negotiate = defaultNegotiate,
  accountSessionToken: accountSessionTokenProp,
  accountOrigin: accountOriginProp,
  accountOriginResolver = getConfiguredAccountOrigin,
  onAccountSessionChange,
  daemonCapabilities,
}: RemoteSectionProps) {
  const [configuredOrigin, setConfiguredOrigin] = useState(() => accountOriginResolver());
  const accountOrigin = accountOriginProp ?? configuredOrigin;
  const remoteDesktopSupported = useRemoteDesktopSupported();
  // Declared first: the account-list effect below reports failures through this setter, so it
  // must exist before that effect is created (a later binding would be a TDZ error on render).
  const [actionError, setActionErrorState] = useState<PlainError | string | null>(null);
  /* The structured reason behind `actionError`: the drawer renders it as a token so a caller
     asserts the cause instead of the sentence. */
  const [actionErrorKind, setActionErrorKind] = useState<string | null>(null);
  const setActionError = useCallback((error: PlainError | string | null, kind: string | null = null) => {
    setActionErrorState(error);
    setActionErrorKind(kind);
  }, []);
  const [accountToken, setAccountToken] = useState<string | null>(() => {
    if (accountSessionTokenProp !== undefined) return accountSessionTokenProp;
    return getStoredAccountSessionToken(accountOrigin);
  });

  useEffect(() => {
    if (accountSessionTokenProp !== undefined) {
      setAccountToken(accountSessionTokenProp);
    }
  }, [accountSessionTokenProp]);

  const [accountMachines, setAccountMachines] = useState<AccountMachineView[]>([]);
  const [expiredOrigin, setExpiredOrigin] = useState<string | null>(() => getAccountSessionExpiredOrigin());
  const [cloudRefreshSignal, setCloudRefreshSignal] = useState(0);
  const [deletingCloudName, setDeletingCloudName] = useState<string | null>(null);
  // Monotonic id of the newest account-machine list request. A response is applied only while
  // it is still the newest, so a sign-out or origin switch mid-request cannot repopulate the list.
  const machinesRequestRef = useRef(0);

  useEffect(() => {
    const syncSession = () => {
      const nextOrigin = accountOriginProp ?? accountOriginResolver();
      const nextToken = getStoredAccountSessionToken(nextOrigin);
      if (accountOriginProp === undefined) setConfiguredOrigin(nextOrigin);
      setExpiredOrigin(getAccountSessionExpiredOrigin());
      if (accountSessionTokenProp === undefined || nextToken === null) {
        if (nextToken === null) {
          machinesRequestRef.current += 1;
          setAccountMachines([]);
        }
        setAccountToken(nextToken);
      }
    };
    window.addEventListener(ACCOUNT_SESSION_CHANGED_EVENT, syncSession);
    window.addEventListener("storage", syncSession);
    return () => {
      window.removeEventListener(ACCOUNT_SESSION_CHANGED_EVENT, syncSession);
      window.removeEventListener("storage", syncSession);
    };
  }, [accountOriginProp, accountOriginResolver, accountSessionTokenProp]);

  const onAccountSessionChangeRef = useRef(onAccountSessionChange);
  onAccountSessionChangeRef.current = onAccountSessionChange;

  useEffect(() => {
    onAccountSessionChangeRef.current?.(accountToken, accountOrigin);
  }, [accountToken, accountOrigin]);

  useEffect(() => {
    const requestId = ++machinesRequestRef.current;
    if (!accountToken) {
      setAccountMachines([]);
      return;
    }
    let active = true;
    listMachines(accountOrigin, accountToken)
      .then((machines) => {
        if (!active || requestId !== machinesRequestRef.current) return;
        setAccountMachines(machines);
      })
      .catch((err: unknown) => {
        if (!active || requestId !== machinesRequestRef.current) return;
        if (
          err instanceof AccountSessionError &&
          err.code === "UNAUTHORIZED"
        ) {
          markAccountSessionExpired(accountOrigin);
          setExpiredOrigin(normalizeAccountOrigin(accountOrigin));
          endAccountSession();
          return;
        }
        setActionError(
          plainError(err, tr("Couldn't load your computers.", "컴퓨터 목록을 불러오지 못했습니다.")),
        );
      });
    return () => {
      active = false;
    };
    // `endAccountSession` is declared below and only called from inside the callback, so it is
    // deliberately not a dependency: listing it here would evaluate it during render (TDZ).
  }, [accountToken, accountOrigin, setActionError]);

  const refreshAccountMachines = async (
    token: string,
    origin: string,
    describe: (message: string) => string = (message) => message,
  ) => {
    const requestId = ++machinesRequestRef.current;
    try {
      const machines = await listMachines(origin, token);
      if (requestId === machinesRequestRef.current) setAccountMachines(machines);
    } catch (err: unknown) {
      if (requestId !== machinesRequestRef.current) return;
      if (err instanceof AccountSessionError && err.code === "UNAUTHORIZED") {
        // The account no longer accepts this session, so the daemon must stop using it too;
        // otherwise it keeps retrying pairing with a token the server already rejected.
        markAccountSessionExpired(origin);
        setExpiredOrigin(normalizeAccountOrigin(origin));
        void adoptAccountSession(origin, null);
        clearStoredAccountSessionToken();
        setAccountToken(null);
        return;
      }
      const next = plainError(err, tr("Couldn't refresh your computers.", "컴퓨터 목록을 새로 고치지 못했습니다."));
      setActionError({ ...next, text: describe(next.text) });
    }
  };

  // Pending approval requests addressed to this account (by email hint). An older account
  // server without the endpoint, or any transient failure, leaves the list as it was: the
  // cards are an addition to the machine list, never a reason to show an error.
  const [pendingRequests, setPendingRequests] = useState<PendingMachineRequest[]>([]);
  const pendingRequestRef = useRef(0);
  const refreshPendingRequests = async (token: string, origin: string) => {
    const requestId = ++pendingRequestRef.current;
    try {
      const pending = await listPendingMachineRequests(origin, token);
      if (requestId === pendingRequestRef.current) setPendingRequests(pending);
    } catch {
      // Optional surface; see above.
    }
  };

  useEffect(() => {
    pendingRequestRef.current += 1;
    setPendingRequests([]);
    if (!accountToken) return;
    void refreshPendingRequests(accountToken, accountOrigin);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [accountToken, accountOrigin]);

  // A rejected token or session reset ends here, so the daemon is always told to stop using it.
  const endAccountSession = () => {
    machinesRequestRef.current += 1;
    clearStoredAccountSessionToken();
    setAccountToken(null);
    setAccountMachines([]);
    setPendingRequests([]);
    void adoptAccountSession(accountOrigin, null);
  };
  const [autoPair, setAutoPairState] = useState(readAutoPairEnabled);
  useEffect(() => {
    const onStorage = (event: StorageEvent) => {
      if (event.key === AUTO_PAIR_KEY) setAutoPairState(readAutoPairEnabled());
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, []);
  useEffect(() => {
    if (!accountToken || !autoPair) return;
    void adoptAccountSession(accountOrigin, accountToken);
  }, [accountToken, accountOrigin, autoPair]);

  const [context] = useState<RemoteContext>(
    initialContext ?? { page: "machines", filter: legacySsh ? "ssh" : "all" },
  );
  const [activeTab, setActiveTab] = useState<RemoteTab>(() => {
    if (context.page === "access") return "access";
    if (context.page === "details") return "details";
    return "machines";
  });
  // A deep link may scope the list to SSH machines. The scope is a dismissible view, never a
  // trap: the pill below the header clears it back to every machine.
  const [machineFilter, setMachineFilter] = useState<MachineFilter>(context.filter);
  const [searchQuery, setSearchQuery] = useState("");
  const [isAddModalOpen, setIsAddModalOpen] = useState(false);
  // undefined opens the wizard on "Choose a method"; a method opens it on that method's step.
  const [addMachineMethod, setAddMachineMethod] = useState<AddMachineMethod | undefined>(undefined);
  const openAddMachine = (method?: AddMachineMethod) => {
    setAddMachineMethod(method);
    setIsAddModalOpen(true);
  };

  // Bounded polling: only while the wizard is open (an install or SSH enrollment is landing) or a
  // request is waiting for approval, and only while signed in. Closing the wizard, deciding the
  // last request, signing out or unmounting clears the interval.
  const pollingActive = Boolean(accountToken) && (isAddModalOpen || pendingRequests.length > 0);
  useEffect(() => {
    if (!pollingActive || !accountToken) return;
    const token = accountToken;
    const origin = accountOrigin;
    const interval = setInterval(() => {
      const requestId = ++machinesRequestRef.current;
      listMachines(origin, token)
        .then((machines) => {
          if (requestId === machinesRequestRef.current) setAccountMachines(machines);
        })
        .catch(() => {
          // A failed background poll keeps the last list; Refresh reports errors explicitly.
        });
      void refreshPendingRequests(token, origin);
    }, ACCOUNT_ONBOARDING_POLL_MS);
    return () => clearInterval(interval);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pollingActive, accountToken, accountOrigin]);

  const handleIssueInstallKey = async () => {
    if (!accountToken) throw new Error("Sign in to issue an install key");
    return issueInstallKey(accountOrigin, accountToken);
  };
  const handleLookupMachineRequest = async (userCode: string) => {
    if (!accountToken) throw new Error("Sign in to approve a machine");
    return lookupMachineRequest(accountOrigin, accountToken, userCode);
  };
  const handleApproveMachineRequest = async (requestId: string, userCode: string) => {
    if (!accountToken) throw new Error("Sign in to approve a machine");
    const result = await approveMachineRequest(accountOrigin, accountToken, requestId, userCode);
    void refreshAccountMachines(accountToken, accountOrigin);
    return result;
  };
  const handleDenyMachineRequest = async (requestId: string, userCode: string) => {
    if (!accountToken) throw new Error("Sign in to deny a machine");
    await denyMachineRequest(accountOrigin, accountToken, requestId, userCode);
  };

  // Namespaced selected machine key (e.g. "paired:xyz" or "ssh:xyz")
  const [selectedKey, setSelectedKey] = useState<string | undefined>(() => {
    if (!initialContext?.machine) return undefined;
    return `${initialContext.machine.kind === "pairedDaemon" ? "paired" : "ssh"}:${initialContext.machine.hostId}`;
  });


  // Store & Host inventory
  const state = useSyncExternalStore(store.subscribe, store.getState);
  const { hosts: sshHosts, refresh: refreshHosts } = useSshHosts();
  const tailscaleState = useTailscaleDiscovery();
  const tailscaleTargets = useTailscaleTargetsByHost();

  // Paired host states
  const [checks, setChecks] = useState<Record<string, { generation: string; code: string }>>({});
  const [confirmForget, setConfirmForget] = useState<PairedHostContext | null>(null);
  // The account record the user asked to remove, waiting for the drawer's confirmation.
  const [confirmRemove, setConfirmRemove] = useState<{ hostId: string; machineRecordId: string } | null>(null);
  // This installation's enrollment; null while it loads or when it could not be read, which hides
  // "Remove from account" because this machine cannot be told apart from the others yet.
  const [enrollment, setEnrollment] = useState<AccountEnrollmentStatus | null>(null);
  const [repairHostId, setRepairHostId] = useState<string | null>(null);
  const [repairBusyHostId, setRepairBusyHostId] = useState<string | null>(null);
  const [repairFeedback, setRepairFeedback] = useState<(RepairFeedback & { hostId: string }) | null>(null);

  const [agentIntegrationEnabled, setAgentIntegrationEnabled] = useState(true);
  const [pendingRemoveSshHost, setPendingRemoveSshHost] = useState<SshHost | null>(null);
  const [busy, setBusy] = useState(false);

  // Details drawer: the open row key, and the control that receives focus back on close: the row's
  // Details button, or its "More actions" trigger when the drawer was opened from that menu.
  const [drawerKey, setDrawerKey] = useState<string | null>(null);

  // One tunnel read for the whole section. Only active on the Machines tab or when an SSH drawer
  // is open, so other tabs never poll tunnel state they are not rendering.
  const tunnelSource = useSshTunnels({
    enabled:
      isTauri() &&
      (activeTab === "machines" || drawerKey !== null) &&
      (daemonCapabilities == null || hasSshTunnelCapability(daemonCapabilities)),
  });

  const {
    sshTestResults, setSshTestResults, sshPreparedHosts, sshRemovalResults, sshPasswordFeedback,
    editingSshHost, setEditingSshHost, editFormData, setEditFormData, editPassword, setEditPassword,
    showAdvancedEditSsh, setShowAdvancedEditSsh, confirmDeleteSshId, setConfirmDeleteSshId,
    handleTestSsh, handlePrepareSsh, handleRemoveSshIntegration, handleToggleDisableSsh, handleDeleteSsh,
    handleStartEditSsh, handleSaveEditSsh, handleClearSshPassword, resetTransientState, tunnels,
  } = useSshActions({
    sshHosts,
    busy,
    setBusy,
    setActionError,
    capabilities: daemonCapabilities,
    // The tunnel capability probe waits for a drawer: with no SSH drawer open nothing reads the
    // section, and a settings surface must not ask the daemon anything it does not render.
    tunnelSectionOpen: drawerKey !== null,
    tunnelSource,
  });

  const lastDrawerKeyRef = useRef<string | null>(null);
  // Bumped whenever the drawer closes or moves to another machine, so a re-pair pass that was
  // started for the previous machine cannot write its outcome into the new one.
  const drawerGenerationRef = useRef(0);
  const drawerOpenedFromMenuRef = useRef(false);
  const detailsRefs = useRef(new Map<string, HTMLButtonElement>());
  const menuTriggerRefs = useRef(new Map<string, HTMLButtonElement>());
  // Namespaced row refs to avoid ID collisions; used to reveal the row named by initialContext.
  const rowRefs = useRef(new Map<string, HTMLDivElement>());
  const pendingRevealRef = useRef(Boolean(initialContext?.machine));
  /**
   * Forgets everything the drawer was showing. `returnFocusTo` reads its own ref, so closing a
   * drawer still returns focus to the control that opened it.
   */
  const resetDrawerState = () => {
    drawerGenerationRef.current += 1;
    resetTransientState();
    setConfirmForget(null);
    setConfirmRemove(null);
    setRepairHostId(null);
    setRepairBusyHostId(null);
    setRepairFeedback(null);
    setActionError(null);
  };
  const openDrawer = (key: string, fromMenu = false) => {
    // Moving between machines starts the new drawer clean: no leftover edit form, confirmation
    // prompt or error from the machine the user just left.
    if (lastDrawerKeyRef.current !== null && lastDrawerKeyRef.current !== key) resetDrawerState();
    lastDrawerKeyRef.current = key;
    drawerOpenedFromMenuRef.current = fromMenu;
    setDrawerKey(key);
  };
  const closeDrawer = () => {
    setDrawerKey(null);
    resetDrawerState();
  };


  useEffect(() => {
    let active = true;
    getAgentIntegration()
      .then(state => {
        if (active) setAgentIntegrationEnabled(state.enabled);
      })
      .catch((err: unknown) => {
        if (active) {
          setActionError(
            plainError(err, tr("Couldn't load the agent integration setting.", "에이전트 연동 설정을 불러오지 못했습니다.")),
          );
        }
      });
    return () => {
      active = false;
    };
  }, [setActionError]);

  useEffect(() => {
    let active = true;
    setEnrollment(null);
    getAccountEnrollmentStatus()
      .then((status) => {
        if (active) setEnrollment(typeof status?.enrolled === "boolean" ? status : null);
      })
      .catch(() => {
        if (active) setEnrollment(null);
      });
    return () => {
      active = false;
    };
    // Signing in can enroll this machine, so the status is read again for each session.
  }, [accountToken]);

  useEffect(() => {
    if (!isTauri()) return;
    void inventory.refresh();
    const refresh = () => { void inventory.refresh(); };
    window.addEventListener("focus", refresh);
    return () => window.removeEventListener("focus", refresh);
  }, [inventory]);

  // Reachability and route both keep their own retry state: a transient daemon failure leaves
  // them un-bootstrapped, so coming back to the window is a cheap second chance. Both are
  // idempotent once bootstrapped, and an unsupported backend resolves without a request.
  useEffect(() => {
    if (!isTauri()) return;
    const retry = () => {
      void bootstrapPairedHostReachability();
      void bootstrapPairedHostRoute();
    };
    window.addEventListener("focus", retry);
    return () => window.removeEventListener("focus", retry);
  }, []);

  const handleOpenProject = (target: MachineProjectTarget) => {
    if (onOpenProject) {
      onOpenProject(target, { ...context, machine: target });
    } else if (target.kind === "ssh") {
      onOpenSshProject?.(target.hostId);
    }
  };

  const handleRefreshAll = () => {
    // Refresh is the one control that must re-read everything the section shows: the paired
    // inventory, the saved SSH machines (its store, not just the cache), Tailscale discovery,
    // cloud machines, and the two paired-host observers. Only the account list is conditional on
    // being signed in.
    if (isTauri()) {
      void inventory.refresh();
      void refreshHosts().catch(() => undefined);
      void syncTailscaleMachines().catch(() => undefined);
      void bootstrapPairedHostReachability();
      void bootstrapPairedHostRoute();
    }
    setCloudRefreshSignal((n) => n + 1);
    if (accountToken) {
      void refreshAccountMachines(accountToken, accountOrigin);
    }
  };

  const handleDeleteCloudMachine = async (name: string) => {
    if (deletingCloudName) return;
    setDeletingCloudName(name);
    setActionError(null);
    try {
      await deleteCloudMachine(name);
      setCloudRefreshSignal((n) => n + 1);
    } catch (failure) {
      setActionError(
        plainError(failure, tr("Couldn't delete that cloud computer.", "클라우드 컴퓨터를 삭제하지 못했습니다.")),
      );
    } finally {
      setDeletingCloudName(null);
    }
  };


  const handleCheckPaired = async (host: HostEndpoint) => {
    if (!host.generation || state.nativeStatus !== "ready" || busy) return;
    setBusy(true);
    setActionError(null);
    let code = "READY";
    const ctx: PairedHostContext = { hostId: host.hostId, generation: host.generation };
    setChecks(prev => ({ ...prev, [host.hostId]: { generation: ctx.generation, code: "UNCHECKED" } }));

    try {
      const current = store.getState().hosts[host.hostId];
      if (current?.generation !== ctx.generation) throw new Error("STALE_HOST_GENERATION");
      if (current.authStatus !== "paired" || current.grantScope !== "machine") throw new Error("MACHINE_GRANT_REQUIRED");
      await negotiate(ctx);
    } catch (failure) {
      // Structured code first (PairedOperationError carries it); plain Errors thrown locally
      // (stale generation, missing grant, unsupported capability) carry the code as message.
      const ipc = toIpcError(failure);
      code = [ipc.code, ipc.message].find((key) => CHECK_RESULT_CODES.has(key))
        ?? "PAIRED_HOST_UNAVAILABLE";
    } finally {
      setBusy(false);
    }

    if (store.getState().hosts[host.hostId]?.generation !== ctx.generation) return;
    setChecks(prev => ({ ...prev, [host.hostId]: { generation: ctx.generation, code } }));
  };

  const handleConfirmForgetPaired = async () => {
    if (!confirmForget) return;
    const current = state.hosts[confirmForget.hostId];
    if (current?.generation !== confirmForget.generation) {
      setActionError(
        tr(
          "Your computer list changed while this was running. Refresh and try again.",
          "요청하는 동안 컴퓨터 목록이 바뀌었습니다. 새로 고친 뒤 다시 시도하세요.",
        ),
      );
      setConfirmForget(null);
      return;
    }
    setBusy(true);
    setActionError(null);
    try {
      if (await inventory.forget(confirmForget.hostId)) {
        setConfirmForget(null);
      } else {
        setActionError(tr("Couldn't forget this computer. Try again.", "이 컴퓨터 연결을 해제하지 못했습니다. 다시 시도하세요."));
      }
    } finally {
      setBusy(false);
    }
  };

  /**
   * Removes an account machine: the account revokes the record, the matching paired row is
   * forgotten so it disappears at once, then both lists are read again. A failed revoke keeps the
   * row and shows the account's own error.
   */
  const handleConfirmRemoveFromAccount = async () => {
    if (!confirmRemove || !accountToken) return;
    const target = confirmRemove;
    const token = accountToken;
    const origin = accountOrigin;
    setBusy(true);
    setActionError(null);
    try {
      await revokeMachine(origin, token, target.machineRecordId);
    } catch (err: unknown) {
      setActionError(
        plainError(err, tr("Couldn't remove this computer from your account.", "계정에서 이 컴퓨터를 제거하지 못했습니다.")),
        err instanceof AccountSessionError ? err.code : null,
      );
      setBusy(false);
      return;
    }
    try {
      if (store.getState().hosts[target.hostId]) {
        const forgotten = await inventory.forget(target.hostId);
        if (!forgotten) {
          // The account record is already revoked; the next daemon reconcile prune clears any
          // surviving local paired row.
          console.warn("Could not forget local paired host after account revoke:", target.hostId);
        }
      }
      await refreshAccountMachines(token, origin);
      if (isTauri()) await inventory.refresh();
    } finally {
      setBusy(false);
    }
    closeDrawer();
  };

  /**
   * Re-pair hands the account session to the daemon again and reports what that pass actually did.
   * A report can be a success (`paired`), a no-op (`alreadyUsable`) or a specific refusal
   * (`blocked` / `skipped`), so the drawer never shows a generic "done" it cannot back up.
   */
  const handleRepairPaired = async (host: HostEndpoint) => {
    if (!accountToken || repairBusyHostId) return;
    const generation = drawerGenerationRef.current;
    setRepairBusyHostId(host.hostId);
    setRepairFeedback(null);
    setRepairHostId(null);
    setActionError(null);
    try {
      const report = await adoptAccountSessionWithReport(accountOrigin, accountToken);
      if (drawerGenerationRef.current !== generation) return;
      await inventory.refresh();
      if (drawerGenerationRef.current !== generation) return;
      setRepairFeedback({ hostId: host.hostId, ...describeReconcileReport(report, host) });
    } finally {
      setRepairBusyHostId((current) => (current === host.hostId ? null : current));
    }
  };

  const nativeReady = state.nativeStatus === "ready";
  const isEnrolled = (host: HostEndpoint) => accountMachines.some((m) => m.machineId === host.machineId);
  const tailscaleTargetFor = (host: SshHost) => tailscaleTargets.get(host.id);
  // A Tailscale peer whose helper is not installed is not usable yet; it waits under Discovered.
  // A disabled host stays under My machines: sync skips disabled hosts, so Discovered could never
  // recover it, and only its row menu offers Enable, Edit and Delete.
  const isDiscovered = (host: SshHost) => {
    if (host.disabled) return false;
    const target = tailscaleTargetFor(host);
    return (host.source === "tailscale" || Boolean(target)) && !isTailscaleProvisioned(target);
  };
  const pairedHosts = mergePairedHosts(accountMachines, state, accountOrigin);
  const accountRecordFor = (host: HostEndpoint) =>
    host.machineId ? accountMachines.find((m) => m.machineId === host.machineId) : undefined;
  // Only an offline record that is not this installation can be removed. A loaded status that is
  // not enrolled means no listed record is this machine; an enrolled one names its record.
  const removableRecord = (host: HostEndpoint): AccountMachineView | null => {
    const record = accountRecordFor(host);
    if (!record || record.online || !accountToken || !enrollment) return null;
    if (!enrollment.enrolled) return record;
    return enrollment.machineRecordId && enrollment.machineRecordId !== record.machineRecordId ? record : null;
  };
  const byName = (a: MixedItem, b: MixedItem) => a.name.localeCompare(b.name);
  const pairedItem = (h: HostEndpoint): MixedItem => ({ kind: "paired", id: h.hostId, name: h.name || DEFAULT_MACHINE_LABEL, host: h });
  const sshItem = (h: SshHost): MixedItem => ({ kind: "ssh", id: h.id, name: h.label || h.hostname, host: h });
  const listedSshHosts = sshHosts.filter((h) => !isDiscovered(h));
  // One entry per physical machine: SSH logins that reach a paired machine, or share an address,
  // are nested under it. Disabled hosts stay listed so their menu can enable them again.
  const groups = groupMachines(pairedHosts, listedSshHosts, {
    nowMs: Date.now(),
    includeDisabledSsh: true,
    lastSeenAtByMachineId: new Map(accountMachines.map((m) => [m.machineId, m.lastSeenAt])),
  });
  const groupItems = (group: MachineGroup): MixedItem[] => [
    ...(group.paired ? [pairedItem(group.paired)] : []),
    ...group.sshAliases.map(sshItem),
  ];
  const isStaleAccountGroup = (group: MachineGroup) => group.stale && Boolean(group.paired && accountRecordFor(group.paired));
  const visibleGroups = groups.filter((group) => groupItems(group).some((item) => matchesQuery(item, searchQuery)));
  const activeGroups = visibleGroups.filter((group) => !isStaleAccountGroup(group));
  const staleGroups = visibleGroups.filter(isStaleAccountGroup);
  // The filter narrows what is shown, never what exists: `total` follows the scoped list so the
  // header count and the empty state describe the same thing the user is looking at.
  const sshScopedItems = listedSshHosts.map(sshItem).sort(byName);
  const total = machineFilter === "ssh" ? sshScopedItems.length : groups.length;
  const filteredSshItems = sshScopedItems.filter((item) => matchesQuery(item, searchQuery));
  const shown = machineFilter === "ssh" ? filteredSshItems.length : visibleGroups.length;
  const sshStatusInput = (host: SshHost) => ({
    host,
    target: tailscaleTargetFor(host),
    discoveryRefreshing: tailscaleState.refreshing,
    test: sshTestResults[host.id],
    prepared: Boolean(sshPreparedHosts[host.id]),
    canOpenProject: Boolean(onOpenProject || onOpenSshProject),
  });
  const discovered = sshHosts.filter(isDiscovered).map((host) => ({ host, target: tailscaleTargetFor(host), status: sshRowStatus(sshStatusInput(host)) }));
  const discoveryBanner = tailscaleState.status !== "idle" && (tailscaleState.refreshing || tailscaleState.status === "error" || tailscaleState.hosts.length === 0)
    ? {
        tone: tailscaleState.status === "error" ? ("alert" as const) : ("status" as const),
        message: tailscaleState.refreshing
          ? tr("Finding Tailscale computers…", "Tailscale 컴퓨터를 찾는 중…")
          : tailscaleState.status === "error"
          ? userFacingError(
              tailscaleState.discoveryError ?? tailscaleState.lastError,
              { lead: tr("Couldn't check Tailscale computers.", "Tailscale 컴퓨터를 확인하지 못했습니다.") },
            )
          : tr("No Tailscale computers found.", "찾은 Tailscale 컴퓨터가 없습니다."),
      }
    : null;
  const retryTailscale = () => void syncTailscaleMachines().catch(() => undefined);
  const bindRow = (key: string) => (node: HTMLDivElement | null) => {
    if (node) rowRefs.current.set(key, node);
    else rowRefs.current.delete(key);
  };
  const bindDetails = (key: string) => (node: HTMLButtonElement | null) => {
    if (node) detailsRefs.current.set(key, node);
    else detailsRefs.current.delete(key);
  };
  const bindMenuTrigger = (key: string) => (node: HTMLButtonElement | null) => {
    if (node) menuTriggerRefs.current.set(key, node);
    else menuTriggerRefs.current.delete(key);
  };

  // Reveal the machine named by initialContext once its row exists.
  useEffect(() => {
    if (!pendingRevealRef.current || !selectedKey) return;
    const row = rowRefs.current.get(selectedKey);
    if (!row) return;
    pendingRevealRef.current = false;
    row.scrollIntoView?.({ block: "nearest" });
    row.focus({ preventScroll: true });
  });

  const rowCommon = (key: string) => ({
    selected: selectedKey === key,
    busy,
    onDetails: () => openDrawer(key),
    onMenuDetails: () => openDrawer(key, true),
    rowRef: bindRow(key),
    detailsRef: bindDetails(key),
    menuTriggerRef: bindMenuTrigger(key),
  });
  const renderSshRow = (host: SshHost, aliases?: ReactNode) => {
    const key = `ssh:${host.id}`;
    return (
      <SshMachineRow
        key={key}
        {...rowCommon(key)}
        {...sshStatusInput(host)}
        aliases={aliases}
        onAddProject={() => handleOpenProject({ kind: "ssh", hostId: host.id })}
        onRetry={() => void handleTestSsh(host)}
        onSetUp={() => openDrawer(key)}
        onEdit={() => { openDrawer(key, true); handleStartEditSsh(host); }}
        onToggleDisable={() => void handleToggleDisableSsh(host)}
        onDelete={() => { openDrawer(key, true); setConfirmDeleteSshId(host.id); }}
      />
    );
  };
  const renderAliases = (label: string, hosts: readonly SshHost[]) => hosts.length === 0 ? undefined : (
    <div role="list" aria-label={tr(`SSH logins for ${label}`, `${label}의 SSH 로그인`)} className="space-y-2 border-l border-border/70 pl-3">
      {hosts.map((host) => renderSshRow(host))}
    </div>
  );
  const renderGroup = (group: MachineGroup) => {
    if (!group.paired) {
      const [head, ...rest] = group.sshAliases;
      return renderSshRow(head, renderAliases(head.label || head.hostname, rest));
    }
    const host = group.paired;
    const key = `paired:${host.hostId}`;
    const record = accountRecordFor(host);
    const removable = removableRecord(host);
    return (
      <PairedMachineRow
        key={key}
        {...rowCommon(key)}
        host={host}
        nativeReady={nativeReady}
        accountEnrolled={isEnrolled(host)}
        check={checks[host.hostId]}
        canOpenProject={Boolean(onOpenProject)}
        signedIn={Boolean(accountToken)}
        lastSeenAt={record && !record.online ? record.lastSeenAt : null}
        aliases={renderAliases(pairedDisplayName(host), group.sshAliases)}
        onAddProject={() => handleOpenProject({ kind: "pairedDaemon", hostId: host.hostId, generation: host.generation! })}
        onCheck={() => void handleCheckPaired(host)}
        onForget={() => { openDrawer(key, true); setConfirmForget({ hostId: host.hostId, generation: host.generation! }); }}
        onRemoveFromAccount={removable
          ? () => { openDrawer(key, true); setConfirmRemove({ hostId: host.hostId, machineRecordId: removable.machineRecordId }); }
          : undefined}
        onOpenRemoteDesktop={remoteDesktopSupported && onOpenRemoteDesktop
          ? () => onOpenRemoteDesktop(host.hostId, pairedDisplayName(host))
          : undefined}
      />
    );
  };

  // Every saved SSH host keeps its drawer, including Discovered ones and those listed as a route.
  const drawerCandidates: MixedItem[] = [
    ...pairedHosts.map(pairedItem),
    ...sshHosts.map(sshItem),
  ];
  const drawerItem = drawerKey ? drawerCandidates.find((item) => `${item.kind}:${item.id}` === drawerKey) : undefined;
  let drawerContent: MachineDrawerContent | null = null;
  if (drawerItem?.kind === "paired") {
    const host = drawerItem.host;
    const enrolled = isEnrolled(host);
    const removable = removableRecord(host);
    drawerContent = {
      kind: "paired", host, nativeReady, accountEnrolled: enrolled, check: checks[host.hostId], canOpenProject: Boolean(onOpenProject), busy,
      signedIn: Boolean(accountToken),
      lastSeenAt: accountRecordFor(host)?.lastSeenAt ?? null,
      onRemoveFromAccount: removable
        ? () => setConfirmRemove({ hostId: host.hostId, machineRecordId: removable.machineRecordId })
        : undefined,
      confirmingRemove: Boolean(removable) && confirmRemove?.hostId === host.hostId,
      onConfirmRemove: () => void handleConfirmRemoveFromAccount(),
      onCancelRemove: () => setConfirmRemove(null),
      repairRequested: repairHostId === host.hostId,
      repairBusy: repairBusyHostId === host.hostId,
      repairFeedback: repairFeedback?.hostId === host.hostId ? repairFeedback : null,
      confirmingForget: confirmForget?.hostId === host.hostId,
      onCheck: () => void handleCheckPaired(host),
      onRepair: () => {
        // An enrolled account machine re-pairs by handing the session to the daemon again, which
        // redeems a fresh machine grant through the same identity-checked path as signing in.
        // A machine the account does not know cannot be re-paired from here at all.
        if (enrolled && accountToken) {
          void handleRepairPaired(host);
          return;
        }
        setRepairHostId(host.hostId);
      },
      onForget: () => setConfirmForget({ hostId: host.hostId, generation: host.generation! }),
      onConfirmForget: () => void handleConfirmForgetPaired(),
      onCancelForget: () => setConfirmForget(null),
    };
  } else if (drawerItem?.kind === "ssh") {
    const host = drawerItem.host;
    drawerContent = {
      kind: "ssh", ...sshStatusInput(host), test: sshTestResults[host.id], busy, agentIntegrationEnabled,
      removalResult: sshRemovalResults[host.id],
      passwordFeedback: sshPasswordFeedback[host.id] ?? null,
      tunnels,
      confirmingDelete: confirmDeleteSshId === host.id,
      edit: editingSshHost?.id === host.id && editFormData
        ? {
            form: editFormData,
            password: editPassword,
            showAdvanced: showAdvancedEditSsh,
            onChange: (update) => setEditFormData((f) => f && update(f)),
            onPasswordChange: setEditPassword,
            onToggleAdvanced: () => setShowAdvancedEditSsh((v) => !v),
            onSubmit: handleSaveEditSsh,
            onCancel: () => { setEditingSshHost(null); setEditFormData(null); },
          }
        : null,
      onTest: () => void handleTestSsh(host),
      onPrepare: () => void handlePrepareSsh(host),
      // The confirm dialog is a separate modal; close the drawer first so it is not inert under the Sheet.
      onRemoveIntegration: () => { closeDrawer(); setPendingRemoveSshHost(host); },
      onClearPassword: () => void handleClearSshPassword(host),
      onEdit: () => handleStartEditSsh(host),
      onToggleDisable: () => void handleToggleDisableSsh(host),
      onDelete: () => setConfirmDeleteSshId(host.id),
      onConfirmDelete: () => void handleDeleteSsh(host.id),
      onCancelDelete: () => setConfirmDeleteSshId(null),
    };
  }

  const normalizedAccountOrigin = normalizeAccountOrigin(accountOrigin);
  const sessionExpired = !accountToken && expiredOrigin !== null && expiredOrigin === normalizedAccountOrigin;

  return (
    <section aria-label={tr("Remote", "원격")}>
      <SettingsHeading
        icon={<Radio />}
        title={tr("Remote", "원격")}
        description={tr(
          "Connect to other computers and control which devices can reach this one.",
          "다른 컴퓨터에 연결하고 이 컴퓨터에 접근할 수 있는 기기를 관리합니다.",
        )}
      />

      {!accountToken ? (
        <div
          data-testid="remote-signed-out-notice"
          role={sessionExpired ? "alert" : undefined}
          className={
            sessionExpired
              ? "mb-5 flex flex-wrap items-center justify-between gap-3 rounded-[10px] border border-status-warning-border bg-status-warning-container px-4 py-2.5 text-[12px] text-status-warning-on"
              : "mb-5 flex flex-wrap items-center justify-between gap-3 rounded-[10px] border border-border bg-panel/70 px-4 py-2.5 text-[12px] text-muted-foreground"
          }
        >
          <span className="min-w-0 flex-1">
            {sessionExpired ? (
              <>
                {tr(
                  "Your account session expired. Already-paired computers stay connected, but new ones won't appear until you sign in again under",
                  "계정 세션이 만료되었습니다. 이미 연결된 컴퓨터는 유지되지만 새 컴퓨터를 보려면 다음에서 다시 로그인하세요:",
                )}{" "}
                <span className="font-medium">{tr("Account", "계정")}</span>.
              </>
            ) : (
              <>
                {tr(
                  "Not signed in. SSH computers still work; sign in under",
                  "로그인되어 있지 않습니다. SSH 컴퓨터는 계속 사용할 수 있으며, 다음에서 로그인하면",
                )}{" "}
                <span className="font-medium text-foreground">{tr("Account", "계정")}</span>{" "}
                {tr(
                  "to auto-pair computers and connect from your phone.",
                  "컴퓨터를 자동으로 연결하고 휴대폰에서 접속할 수 있습니다.",
                )}
              </>
            )}
          </span>
          {onOpenAccount ? (
            <MicroButton type="button" variant="outline" onClick={onOpenAccount}>
              {tr("Sign in", "로그인")}
            </MicroButton>
          ) : null}
        </div>
      ) : null}

      <SegmentedControl<RemoteTab>
        label={tr("Remote sections", "원격 섹션")}
        value={activeTab}
        onChange={setActiveTab}
        options={[
          {
            value: "machines",
            label: tr("Machines", "컴퓨터"),
            count: accountToken && pendingRequests.length > 0 ? pendingRequests.length : undefined,
            countTestId: "remote-pending-count",
          },
          { value: "access", label: tr("This machine", "이 컴퓨터") },
          { value: "cloud", label: tr("Cloud", "클라우드") },
          { value: "details", label: tr("Advanced", "고급") },
        ]}
      />

      <div className="pt-5">
        {activeTab === "machines" ? (
          <div className="space-y-7">
            {accountToken && pendingRequests.length > 0 ? (
              <section aria-label={tr("Machines waiting for approval", "승인 대기 중인 컴퓨터")} className="space-y-2">
                <h2 className="px-1 text-[13px] font-semibold text-foreground">{tr("Waiting for approval", "승인 대기 중")}</h2>
                {pendingRequests.map((request) => (
                  <MachineApprovalCard
                    key={request.requestId}
                    request={request}
                    autoFocus={false}
                    onApprove={() => handleApproveMachineRequest(request.requestId, request.userCode)}
                    onDeny={() => handleDenyMachineRequest(request.requestId, request.userCode)}
                    onDecided={() => {
                      if (accountToken) void refreshPendingRequests(accountToken, accountOrigin);
                    }}
                  />
                ))}
              </section>
            ) : null}

            {machineFilter === "ssh" ? (
              <div className="flex flex-wrap items-center gap-2">
                <span
                  data-testid="remote-machine-filter-pill"
                  className="inline-flex items-center gap-1 rounded-full border border-border bg-muted/40 py-0.5 pl-2.5 pr-1 text-[12px] text-muted-foreground"
                >
                  {tr("Showing SSH machines", "SSH 컴퓨터만 표시 중")}
                  <button
                    type="button"
                    aria-label={tr("Show all machines", "모든 컴퓨터 표시")}
                    className="rounded-full px-1.5 py-0.5 font-medium text-foreground hover:bg-accent"
                    onClick={() => setMachineFilter("all")}
                  >
                    {tr("Show all", "모두 표시")}
                  </button>
                </span>
              </div>
            ) : null}

            <MachineList
              total={total}
              shown={shown}
              searchQuery={searchQuery}
              actionError={drawerContent ? null : actionError}
              signedIn={Boolean(accountToken)}
              onSearchChange={setSearchQuery}
              onAddMachine={() => openAddMachine()}
              onRefresh={handleRefreshAll}
              cloudRefreshSignal={cloudRefreshSignal}
              onDeleteCloudMachine={handleDeleteCloudMachine}
              deletingCloudName={deletingCloudName}
              staleMachines={machineFilter !== "ssh" && staleGroups.length > 0 ? (
                <StaleMachineGroup
                  count={staleGroups.length}
                  defaultOpen={staleGroups.some((group) => groupItems(group).some((item) => selectedKey === `${item.kind}:${item.id}`))}
                >
                  {staleGroups.map(renderGroup)}
                </StaleMachineGroup>
              ) : null}
            >
              {machineFilter === "ssh"
                ? filteredSshItems.map((item) => item.kind === "ssh" ? renderSshRow(item.host) : null)
                : activeGroups.map(renderGroup)}
            </MachineList>

            <DiscoveredList
              hosts={discovered}
              banner={discoveryBanner}
              refreshing={tailscaleState.refreshing}
              // Setup is per machine: it opens that host's drawer, where the failed step and its own
              // Retry live. Re-running discovery for the whole tailnet would not help this peer.
              onSetUp={(host) => openDrawer(`ssh:${host.id}`)}
              onRetryDiscovery={retryTailscale}
              onDetails={(hostId) => openDrawer(`ssh:${hostId}`)}
              detailsRef={(hostId) => bindDetails(`ssh:${hostId}`)}
            />

            {/* Every tunnel the daemon reports, saved and ad-hoc, in one list. The capability is the
                section's own input, so an absent one renders nothing and asks the daemon nothing. */}
            <SshTunnelsPanel
              hosts={sshHosts}
              capabilities={daemonCapabilities}
              enabled={isTauri()}
              snapshot={tunnelSource}
            />
          </div>
        ) : null}

        {activeTab === "access" ? (
          <ThisMachineSection onOpenAdvanced={() => setActiveTab("details")} />
        ) : null}

        {activeTab === "cloud" ? (
          <CloudProvidersSection showEmpty />
        ) : null}

        {activeTab === "details" ? (
          <AdvancedSection
            nativeStatus={state.nativeStatus}
            migrationStatus={state.migrationStatus}
          />
        ) : null}
      </div>

      <MachineDrawer
        content={drawerContent}
        error={actionError}
        errorKind={actionErrorKind}
        onClose={closeDrawer}
        returnFocusTo={() => {
          const key = lastDrawerKeyRef.current;
          if (!key) return null;
          return (drawerOpenedFromMenuRef.current ? menuTriggerRefs.current : detailsRefs.current).get(key);
        }}
      />

      {/* ONE Add Machine opens the method-first wizard: install command, approval, SSH, or config import */}
      <AddMachineModal
        isOpen={isAddModalOpen}
        onClose={() => setIsAddModalOpen(false)}
        inventory={inventory}
        initialMethod={addMachineMethod}
        accountOrigin={accountOrigin}
        onIssueInstallKey={accountToken ? handleIssueInstallKey : undefined}
        accountMachines={accountMachines}
        onLookupMachineRequest={accountToken ? handleLookupMachineRequest : undefined}
        onApproveMachineRequest={accountToken ? handleApproveMachineRequest : undefined}
        onDenyMachineRequest={accountToken ? handleDenyMachineRequest : undefined}
        onSuccess={result => {
          if (result.kind === "pairedDaemon") {
            // Propagate verified generation-bound state
            setChecks(prev => ({ ...prev, [result.hostId]: { generation: result.generation, code: "READY" } }));
            setSelectedKey(`paired:${result.hostId}`);
          } else if (result.kind === "ssh") {
            // Propagate verified SSH connection test result
            setSshTestResults(prev => ({
              ...prev,
              [result.hostId]: { testing: false, reachable: result.summary.reachable, environment: result.summary.environment },
            }));
            setSelectedKey(`ssh:${result.hostId}`);
          }
        }}
        onOfferProject={target => handleOpenProject(target)}
        onImportDone={importedHostId => {
          // Select newly imported host; status remains UNCHECKED until user tests it
          setSelectedKey(`ssh:${importedHostId}`);
        }}
      />
      {pendingRemoveSshHost ? (
        <RemoveSshIntegrationDialog
          hostLabel={pendingRemoveSshHost.label}
          onCancel={() => setPendingRemoveSshHost(null)}
          onConfirm={() => {
            const host = pendingRemoveSshHost;
            setPendingRemoveSshHost(null);
            void handleRemoveSshIntegration(host);
          }}
        />
      ) : null}
    </section>
  );
}
