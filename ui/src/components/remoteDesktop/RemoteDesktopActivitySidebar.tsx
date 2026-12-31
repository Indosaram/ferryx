import { reachesBySsh } from "../../lib/sshReach";
import {
  useCallback,
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
} from "react";
import { ChevronRight, LayoutGrid, Maximize2, Monitor, Moon, PanelRight, ScreenShare, Server, Terminal, Wifi, WifiOff } from "lucide-react";

import { cn } from "../../lib/cn";
import { copyTextToClipboard } from "../../lib/clipboard";
import { handleContextMenuKeyDown, openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from "../../lib/contextMenu";
import { groupMachines } from "../../lib/machineGroups";
import { onRdHostConsent, rdHostState, useRemoteDesktopSupported, type RdHostState } from "../../lib/remoteDesktop";
import { useSshHosts, type SshHost } from "../../lib/sshHosts";
import {
  clampSidebarWidth,
  loadSidebarWidthForMode,
  saveSidebarWidthForMode,
  SIDEBAR_RANGE_BY_MODE,
} from "../../lib/sidebarPersistence";
import { errorDetail, plainError, type PlainError } from "../../lib/userFacingError";
import { appLanguage, intlLocale, localized, tr } from "../../mail/app/i18n/language";
import { remoteDesktopStore, useRemoteDesktopSession, type RemoteDesktopStatus } from "../../state/remoteDesktopStore";
import { remoteHostStore, selectHostList, type HostEndpoint } from "../../state/remoteHostStore";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { IconButton } from "../ui/IconButton";
import { RdMicIndicator } from "./RdMicControls";

const RANGE = SIDEBAR_RANGE_BY_MODE.remoteDesktop;
const KEYBOARD_STEP = 16;

const SESSION_LABEL: Record<RemoteDesktopStatus, string> = localized<Record<RemoteDesktopStatus, string>>({
  en: {
    idle: "Not connected",
    connecting: "Connecting",
    connected: "Connected",
    error: "Failed",
  },
  ko: {
    idle: "연결되지 않음",
    connecting: "연결 중",
    connected: "연결됨",
    error: "실패",
  },
});

const RD_CODE_COPY: Record<string, string> = localized<Record<string, string>>({
  en: {
    RD_UNSUPPORTED: "Remote desktop is not available in this build.",
    RD_HOST_OFFLINE: "The machine is offline or unreachable.",
    RD_HOST_DISABLED: "Remote desktop hosting is turned off on that machine.",
    RD_AGENT_DISABLED: "Agent control of remote desktop is turned off on that machine.",
    RD_INPUT_DISABLED: "Remote input is turned off on that machine.",
    RD_CLIPBOARD_DISABLED: "Remote clipboard sharing is turned off on that machine.",
    RD_DRIVER_BUSY: "Another agent currently holds control of that desktop.",
    RD_HANDOFF_ACTIVE: "Agent control is paused while waiting for human handoff.",
    RD_PERMISSION_REQUIRED: "The machine has not granted remote desktop access to this device.",
    RD_REPAIR_REQUIRED: "This machine was added with a method Ferryx no longer supports. Add it again with your Ferryx account.",
    RD_NOT_FOUND: "The remote desktop session no longer exists.",
    RD_CONNECT_FAILED: "Could not connect to the remote desktop.",
    RD_HOST_START_FAILED: "That machine's remote desktop host could not start.",
  },
  ko: {
    RD_UNSUPPORTED: "이 버전에서는 원격 데스크톱을 사용할 수 없습니다.",
    RD_HOST_OFFLINE: "그 컴퓨터가 오프라인이거나 연결할 수 없습니다.",
    RD_HOST_DISABLED: "그 컴퓨터에서 원격 데스크톱 공유가 꺼져 있습니다.",
    RD_AGENT_DISABLED: "그 컴퓨터에서 에이전트 원격 데스크톱 제어가 꺼져 있습니다.",
    RD_INPUT_DISABLED: "그 컴퓨터에서 원격 입력이 꺼져 있습니다.",
    RD_CLIPBOARD_DISABLED: "그 컴퓨터에서 원격 클립보드 공유가 꺼져 있습니다.",
    RD_DRIVER_BUSY: "다른 에이전트가 그 데스크톱을 제어하고 있습니다.",
    RD_HANDOFF_ACTIVE: "사용자 인계를 기다리는 동안 에이전트 제어가 일시 중지되었습니다.",
    RD_PERMISSION_REQUIRED: "그 컴퓨터가 이 기기에 원격 데스크톱 접근을 허용하지 않았습니다.",
    RD_REPAIR_REQUIRED: "이 컴퓨터는 Ferryx가 더 이상 지원하지 않는 방식으로 추가되었습니다. Ferryx 계정으로 다시 추가하세요.",
    RD_NOT_FOUND: "원격 데스크톱 세션이 더 이상 존재하지 않습니다.",
    RD_CONNECT_FAILED: "원격 데스크톱에 연결하지 못했습니다.",
    RD_HOST_START_FAILED: "그 컴퓨터의 원격 데스크톱 호스트를 시작하지 못했습니다.",
  },
});

function rdSessionPlainError(error: { code: string; message: string }): PlainError {
  const mapped = RD_CODE_COPY[error.code];
  if (mapped) return { text: mapped, detail: errorDetail(error) };
  return plainError(error, tr("Couldn't connect to the remote desktop.", "원격 데스크톱에 연결하지 못했습니다."));
}

/** Human-friendly transport label so raw enum keys like `sshTunnel` never appear in UI copy. */
export function formatTransportLabel(transport: string | null | undefined): string {
  if (!transport) return "";
  switch (transport) {
    case "tailscale":
      return "Tailscale";
    case "relay":
    case "ws_relay":
      return tr("Relay", "릴레이");
    case "sshTunnel":
      return "SSH";
    case "direct":
    case "lan":
    case "ws_direct":
    case "quic_datagram":
    case "directUdp":
      return tr("Direct", "직접 연결");
    default:
      return tr("Network", "네트워크");
  }
}

/** Concise relative timestamp for offline machine cards. */
export function formatLastSeen(value: number | string | null | undefined): string {
  if (value == null) return tr("Never connected", "연결 기록 없음");
  const ts = typeof value === "number" ? value : Date.parse(value);
  if (!Number.isFinite(ts) || ts <= 0) return tr("Never connected", "연결 기록 없음");
  const diffMs = Math.max(0, Date.now() - ts);
  const mins = Math.floor(diffMs / 60_000);
  if (mins < 1) return tr("Just now", "방금 전");
  if (mins < 60) return tr(`${mins}m ago`, `${mins}분 전`);
  const hours = Math.floor(mins / 60);
  if (hours < 24) return tr(`${hours}h ago`, `${hours}시간 전`);
  const days = Math.floor(hours / 24);
  if (days < 14) return tr(`${days}d ago`, `${days}일 전`);
  return new Date(ts).toLocaleDateString(intlLocale(appLanguage()));
}

function statusDotClass(online: boolean, status: RemoteDesktopStatus): string {
  if (status === "connected") return "bg-status-success";
  if (status === "connecting") return "bg-status-warning";
  if (status === "error") return "bg-destructive";
  return online ? "bg-status-success" : "bg-status-idle";
}

export type RemoteDesktopConnectBlock = {
  /** Structured code for the refusal, from the host's own fields - never from error text. */
  readonly code: string;
  readonly reason: string;
};

/**
 * Why this machine cannot be connected to, decided by structured inventory fields only. `null`
 * means Connect is available; the caller renders the reason next to the disabled button.
 */
export function remoteDesktopConnectBlock(
  host: Pick<HostEndpoint, "authStatus" | "grantScope" | "online">,
): RemoteDesktopConnectBlock | null {
  if (host.authStatus === "revoked") {
    return {
      code: "RD_PERMISSION_REQUIRED",
      reason: tr(
        "Access to this machine was revoked. Pair it again from your Ferryx account.",
        "이 컴퓨터의 접근 권한이 취소되었습니다. Ferryx 계정에서 다시 연결하세요.",
      ),
    };
  }
  if (host.authStatus !== "paired" || host.grantScope !== "machine") {
    return {
      code: "RD_PERMISSION_REQUIRED",
      reason: tr(
        "This machine has not granted remote desktop access to this device.",
        "이 컴퓨터가 이 기기에 원격 데스크톱 접근을 허용하지 않았습니다.",
      ),
    };
  }
  if (!host.online) {
    return {
      code: "RD_HOST_OFFLINE",
      reason: tr("The machine is offline or unreachable.", "그 컴퓨터가 오프라인이거나 연결할 수 없습니다."),
    };
  }
  return null;
}

/** DOM ids and test ids cannot carry a relay host key's slashes. */
function safeId(hostId: string): string {
  return hostId.replace(/[^a-zA-Z0-9_-]/g, "-");
}

export type RemoteDesktopActivitySidebarProps = {
  /** The machine the global canvas shows; the drawer highlights its row. */
  activeHostId: string | null;
  onSelectHost: (hostId: string | null) => void;
  /**
   * Places this machine in a pane beside the focused terminal. Omitted where the surface is not a
   * pane host (the mobile app has no pane tree), which hides the action instead of faking it.
   */
  onOpenBesideTerminal?: (hostId: string) => void;
};

/**
 * Remote Desktop mode's drawer: paired machines from `remoteHostStore` with reachability and
 * remote-desktop grant state, one-click connect/disconnect against the keep-alive session store,
 * and a collapsible host-sharing section (Settings > Remote keeps its own copy).
 */
export const SSH_RD_HOST_PREFIX = "ssh:";

function sshPseudoHost(ssh: SshHost): HostEndpoint {
  const hostId = `${SSH_RD_HOST_PREFIX}${ssh.id}`;
  const address = ssh.username ? `${ssh.username}@${ssh.hostname}` : ssh.hostname;
  const name = ssh.label.trim() || ssh.hostname;
  return {
    hostId,
    machineId: hostId,
    name,
    displayName: name,
    address,
    transport: "sshTunnel",
    authStatus: "paired",
    online: true,
    grantScope: "machine",
    generation: "ssh",
    sshHostId: ssh.id,
  };
}

/** Pseudo-hosts for the other SSH logins of a machine that is paired anyway. */
export function nestedSshAliasesForRemoteDesktop(host: HostEndpoint, sshHosts: readonly SshHost[]): HostEndpoint[] {
  const groups = groupMachines([host], sshHosts, { nowMs: Date.now() });
  const aliases = groups.find((group) => group.key === host.hostId)?.sshAliases ?? [];
  return aliases.filter((alias) => !reachesBySsh(host, alias.id)).map(sshPseudoHost);
}

/**
 * One entry per physical machine: a paired machine owns its SSH logins, and the SSH logins that
 * share a hostname and port collapse onto their first alias. A collapsed alias may still be a
 * different login on that machine; the drawer keeps those under the machine row.
 */
export function mergeSshHostsForRemoteDesktop(
  pairedHosts: readonly HostEndpoint[],
  sshHosts: readonly SshHost[],
): HostEndpoint[] {
  return groupMachines(pairedHosts, sshHosts, { nowMs: Date.now() })
    .map((group) => (group.paired ? group.paired : sshPseudoHost(group.sshAliases[0]!)));
}

export function RemoteDesktopActivitySidebar({
  activeHostId,
  onSelectHost,
  onOpenBesideTerminal,
}: RemoteDesktopActivitySidebarProps) {
  const remoteState = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const rdState = useSyncExternalStore(remoteDesktopStore.subscribe, remoteDesktopStore.getState, remoteDesktopStore.getState);
  const { hosts: sshHosts } = useSshHosts();
  const hosts = mergeSshHostsForRemoteDesktop(selectHostList(remoteState), sshHosts);
  const onlineHosts = hosts.filter((host) => host.online);
  const offlineHosts = hosts.filter((host) => !host.online);
  const [width, setWidth] = useState(() => loadSidebarWidthForMode("remoteDesktop"));
  const [sharingOpen, setSharingOpen] = useState(false);
  const [offlineOpen, setOfflineOpen] = useState(false);
  const [localHostState, setLocalHostState] = useState<RdHostState | null>(null);
  const rdSupported = useRemoteDesktopSupported();
  const widthRef = useRef(width);
  const dragRef = useRef<{ startX: number; startWidth: number } | null>(null);
  widthRef.current = width;

  useEffect(() => {
    if (!rdSupported) return;
    let active = true;
    let unlisten: (() => void) | null = null;
    const loadState = () => {
      rdHostState().then((st) => {
        if (active) setLocalHostState(st);
      }, () => undefined);
    };
    loadState();
    void onRdHostConsent(() => loadState()).then((dispose) => {
      if (!active) dispose();
      else unlisten = dispose;
    });
    return () => {
      active = false;
      unlisten?.();
    };
  }, [rdSupported]);

  const liveCount = Object.values(rdState.sessions).filter(
    (s) => s.status === "connected" || s.status === "connecting",
  ).length;

  const endResize = useCallback(() => {
    if (!dragRef.current) return;
    dragRef.current = null;
    saveSidebarWidthForMode("remoteDesktop", widthRef.current);
    document.body.style.cursor = "";
  }, []);

  useEffect(() => {
    const handlePointerMove = (event: PointerEvent) => {
      const drag = dragRef.current;
      if (!drag) return;
      setWidth(clampSidebarWidth(drag.startWidth + event.clientX - drag.startX, RANGE));
    };
    window.addEventListener("pointermove", handlePointerMove);
    window.addEventListener("pointerup", endResize);
    window.addEventListener("pointercancel", endResize);
    return () => {
      window.removeEventListener("pointermove", handlePointerMove);
      window.removeEventListener("pointerup", endResize);
      window.removeEventListener("pointercancel", endResize);
      document.body.style.cursor = "";
    };
  }, [endResize]);

  const startResize = (event: ReactPointerEvent<HTMLDivElement>) => {
    event.preventDefault();
    dragRef.current = { startX: event.clientX, startWidth: widthRef.current };
    document.body.style.cursor = "col-resize";
    try {
      event.currentTarget.setPointerCapture?.(event.pointerId);
    } catch {
      // The pointer may already be gone; the window listeners still end the drag.
    }
  };

  const resizeWithKeyboard = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
    event.preventDefault();
    const delta = event.key === "ArrowLeft" ? -KEYBOARD_STEP : KEYBOARD_STEP;
    const nextWidth = clampSidebarWidth(widthRef.current + delta, RANGE);
    widthRef.current = nextWidth;
    setWidth(nextWidth);
    saveSidebarWidthForMode("remoteDesktop", nextWidth);
  };

  const connect = (host: HostEndpoint) => {
    const name = host.displayName ?? host.name;
    onSelectHost(host.hostId);
    void remoteDesktopStore.connect(host.hostId, name);
  };

  return (
    <aside
      data-testid="activity-drawer-remote-desktop"
      className="relative flex h-full shrink-0 flex-col overflow-hidden border-r border-border bg-worktree-sidebar text-worktree-sidebar-foreground select-none"
      style={{ width: `${width}px`, minWidth: `${RANGE.min}px`, maxWidth: `${RANGE.max}px` }}
    >
      <header
        data-tauri-drag-region
        className="flex h-titlebar shrink-0 items-center justify-between gap-2 border-b border-border px-3"
      >
        <h2 className="truncate text-[13px] font-semibold tracking-[-0.01em] text-foreground">{tr("Remote Desktop", "원격 데스크톱")}</h2>
        <span className="inline-flex h-5 min-w-5 shrink-0 items-center justify-center rounded-full border border-border/60 bg-background/60 px-1.5 text-[12px] font-medium tabular-nums text-muted-foreground md:text-[11px]">
          {hosts.length}
        </span>
      </header>

      <div className="shrink-0 border-b border-border/60 p-2">
        <button
          type="button"
          onClick={() => onSelectHost(null)}
          className={cn(
            "flex h-9 w-full items-center gap-2 rounded-lg border px-2.5 text-[12px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-8",
            activeHostId === null
              ? "border-border/60 bg-worktree-sidebar-accent text-foreground shadow-elevation-1"
              : "border-transparent text-muted-foreground hover:bg-surface-hover/80 hover:text-foreground",
          )}
        >
          <LayoutGrid aria-hidden="true" className="size-3.5 shrink-0" />
          <span className="truncate">{tr("Computers", "컴퓨터")}</span>
          {liveCount > 0 ? (
            <span className="ml-auto inline-flex h-5 shrink-0 items-center gap-1 rounded-full border border-status-success-border/35 bg-status-success-container px-1.5 text-[12px] font-medium leading-none tabular-nums text-status-success-on md:text-[11px]">
              <span aria-hidden="true" className="size-1.5 rounded-full bg-status-success" />
              {tr(`${liveCount} live`, `${liveCount}개 연결됨`)}
            </span>
          ) : null}
        </button>
      </div>

      <div
        data-testid="remote-desktop-sidebar-scroll"
        className="scrollbar-sleek flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto px-2 py-2.5"
      >
        {hosts.length === 0 ? (
          <div data-testid="rd-no-machines" className="space-y-2 rounded-lg border border-dashed border-border bg-panel/40 px-3 py-5 text-center">
            <span className="mx-auto flex size-8 items-center justify-center rounded-lg border border-border/60 bg-background/70 text-muted-foreground">
              <Monitor aria-hidden="true" className="size-4" />
            </span>
            <p className="text-[12px] leading-relaxed text-muted-foreground md:text-[11.5px]">
              {tr(
                "Pair a machine from Settings > Remote to control it here.",
                "여기에서 제어하려면 설정 > 원격에서 컴퓨터를 연결하세요.",
              )}
            </p>
          </div>
        ) : (
          <div className="space-y-1.5">
            <div className="flex items-center justify-between px-2 py-0.5">
              <p className="text-[12px] font-semibold uppercase tracking-[0.06em] text-muted-foreground md:text-[11px]">
                {tr("Machines", "컴퓨터")}
              </p>
              <span className="text-[12px] font-medium tabular-nums text-muted-foreground md:text-[11px]">
                {onlineHosts.length}
              </span>
            </div>
            <ul aria-label={tr("Paired machines", "연결된 컴퓨터")} className="space-y-1">
              {onlineHosts.map((host) => (
                <PairedMachineRow
                  key={host.hostId}
                  host={host}
                  active={activeHostId === host.hostId}
                  onConnect={connect}
                  onSelect={onSelectHost}
                  onOpenBesideTerminal={onOpenBesideTerminal}
                  nestedAliases={nestedSshAliasesForRemoteDesktop(host, sshHosts)}
                />
              ))}
            </ul>
            {offlineHosts.length > 0 ? (
              <div className="mt-2 border-t border-border/50 pt-2">
                <button
                  type="button"
                  aria-expanded={offlineOpen}
                  data-testid="rd-offline-toggle"
                  onClick={() => setOfflineOpen((open) => !open)}
                  className="flex h-7 w-full items-center gap-1.5 rounded-md px-2 text-left text-[12px] font-semibold uppercase tracking-[0.06em] text-muted-foreground transition-colors hover:bg-surface-hover/80 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:text-[11px]"
                >
                  <ChevronRight
                    aria-hidden="true"
                    className={cn("size-3.5 shrink-0 transition-transform duration-150 motion-reduce:transition-none", offlineOpen && "rotate-90")}
                  />
                  <span className="truncate">{tr(`Offline (${offlineHosts.length})`, `오프라인 (${offlineHosts.length})`)}</span>
                </button>
                {offlineOpen ? (
                  <ul aria-label={tr("Offline machines", "오프라인 컴퓨터")} data-testid="rd-offline-section" className="mt-1 space-y-1">
                    {offlineHosts.map((host) => (
                      <PairedMachineRow
                        key={host.hostId}
                        host={host}
                        active={activeHostId === host.hostId}
                        onConnect={connect}
                        onSelect={onSelectHost}
                        onOpenBesideTerminal={onOpenBesideTerminal}
                      />
                    ))}
                  </ul>
                ) : null}
              </div>
            ) : null}
          </div>
        )}
      </div>

      <section className="shrink-0 border-t border-border bg-panel/60 p-2" data-testid="rd-host-sharing">
        <button
          type="button"
          aria-expanded={sharingOpen}
          aria-controls="rd-host-sharing-panel"
          data-testid="rd-host-sharing-toggle"
          onClick={() => setSharingOpen((open) => !open)}
          className="flex h-9 w-full items-center gap-2 rounded-md px-2 text-left text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover/80 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-8"
        >
          <ChevronRight
            aria-hidden="true"
            className={cn("size-3.5 shrink-0 text-muted-foreground transition-transform duration-150 motion-reduce:transition-none", sharingOpen && "rotate-90")}
          />
          <ScreenShare aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="truncate">{tr("This Computer (Host)", "이 컴퓨터 (호스트)")}</span>
          {localHostState ? (
            <span
              data-testid="rd-host-sharing-indicator"
              aria-label={localHostState.running ? tr("Hosting active", "공유 켜짐") : tr("Hosting off", "공유 꺼짐")}
              className={cn(
                "ml-auto size-2 shrink-0 rounded-full",
                localHostState.running ? "bg-status-success" : "bg-status-idle",
              )}
            />
          ) : null}
        </button>
        {sharingOpen ? (
          <div id="rd-host-sharing-panel" data-testid="rd-host-sharing-panel" className="mt-1.5 space-y-2.5 rounded-lg border border-border/70 bg-background/80 p-2.5 shadow-elevation-1">
            <p className="text-[12px] leading-relaxed text-muted-foreground md:text-[11.5px]">
              {tr(
                "Manage screen sharing, input access and connected viewers from Computers.",
                "컴퓨터 탭에서 화면 공유, 입력 권한 및 연결된 기기를 관리하세요.",
              )}
            </p>
            <Button
              type="button"
              size="sm"
              variant="outline"
              className="h-8 w-full border-border/80 bg-panel text-[12px] font-medium text-foreground shadow-none hover:bg-surface-hover md:h-7 md:text-[11px]"
              onClick={() => onSelectHost(null)}
            >
              {tr("View hosting controls", "공유 설정 보기")}
            </Button>
          </div>
        ) : null}
      </section>

      <div
        role="separator"
        aria-label={tr("Resize remote desktop machines", "원격 데스크톱 컴퓨터 목록 너비 조절")}
        aria-orientation="vertical"
        aria-valuemin={RANGE.min}
        aria-valuemax={RANGE.max}
        aria-valuenow={width}
        tabIndex={0}
        onPointerDown={startResize}
        onLostPointerCapture={endResize}
        onKeyDown={resizeWithKeyboard}
        data-testid="rd-drawer-resize"
        className="no-drag absolute inset-y-0 right-0 z-30 w-1.5 cursor-col-resize touch-none focus-visible:bg-ring/50 focus-visible:outline-none"
      />
    </aside>
  );
}

export function PairedMachineRow({ host, active, onConnect, onSelect, onWake, onOpenBesideTerminal, library = false, nestedAliases = [] }: {
  host: HostEndpoint;
  active: boolean;
  onConnect: (host: HostEndpoint) => void;
  onSelect: (hostId: string) => void;
  onWake?: (host: HostEndpoint) => void;
  onOpenBesideTerminal?: (hostId: string) => void;
  library?: boolean;
  /** Other SSH logins that reach this machine; each may log in as a different user. */
  nestedAliases?: HostEndpoint[];
}) {
  const session = useRemoteDesktopSession(host.hostId);
  const name = host.displayName ?? host.name;
  const id = `${library ? "library-" : ""}${safeId(host.hostId)}`;
  const reasonId = `rd-connect-reason-${id}`;
  const block = remoteDesktopConnectBlock(host);
  const granted = host.authStatus === "paired" && host.grantScope === "machine";
  const status: RemoteDesktopStatus = session?.status ?? "idle";
  const live = status === "connected" || status === "connecting";
  const isSsh = host.transport === "sshTunnel";
  const transportLabel = formatTransportLabel(host.transport);
  const dotClass = statusDotClass(host.online, status);
  const openFullscreen = () => {
    remoteDesktopStore.requestFullscreen(host.hostId);
    if (live) onSelect(host.hostId);
    else onConnect(host);
  };
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);

  const openHostMenu = (target: HostEndpoint, position: NativeMenuPoint, targetBlocked: boolean) => {
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    const targetName = target.displayName ?? target.name;
    const targetStatus: RemoteDesktopStatus =
      remoteDesktopStore.getState().sessions[target.hostId]?.status ?? "idle";
    const targetLive = targetStatus === "connected" || targetStatus === "connecting";
    const items: NativeMenuEntry[] = [
      targetLive
        ? {
            kind: "item",
            id: "disconnect",
            label: targetStatus === "connecting" ? tr("Cancel Connection", "연결 취소") : tr("Disconnect", "연결 끊기"),
            destructive: true,
          }
        : { kind: "item", id: "connect", label: tr("Connect", "연결"), enabled: !targetBlocked },
      ...(onOpenBesideTerminal
        ? [{ kind: "item" as const, id: "open-beside", label: tr("Open Beside Terminal", "터미널 옆에 열기"), enabled: !targetBlocked }]
        : []),
      { kind: "item", id: "open-fullscreen", label: tr("Open Fullscreen", "전체 화면으로 열기"), enabled: targetLive || !targetBlocked },
      ...(target.address
        ? [{ kind: "separator" as const }, { kind: "item" as const, id: "copy-address", label: tr("Copy Address", "주소 복사") }]
        : []),
    ];
    void openContextMenu(
      "cmd_native_sidebar_context_menu",
      items,
      position,
      (actionId) => {
        if (actionId === "connect") onConnect(target);
        else if (actionId === "disconnect") void remoteDesktopStore.disconnect(target.hostId);
        else if (actionId === "open-beside") onOpenBesideTerminal?.(target.hostId);
        else if (actionId === "open-fullscreen") {
          remoteDesktopStore.requestFullscreen(target.hostId);
          if (targetLive) onSelect(target.hostId);
          else onConnect(target);
        } else if (actionId === "copy-address" && target.address) {
          void copyTextToClipboard(target.address);
        }
      },
      { signal: controller.signal, ariaLabel: tr(`Machine actions for ${targetName}`, `${targetName} 컴퓨터 작업`) },
    ).catch(() => undefined);
  };

  // Compact Ferryx-native sidebar row
  if (!library) {
    const hasVisibleMeta = !live || !granted || (Boolean(transportLabel) && !isSsh) || (host.online && host.latencyMs != null);
    const metaLeadPresent = !live || !granted || (Boolean(transportLabel) && !isSsh);

    return (
      <li
        role="listitem"
        data-testid={`rd-host-${id}`}
        data-active={active ? "true" : "false"}
        data-session={status}
        onKeyDown={(event) => {
          handleContextMenuKeyDown(event, (position) => openHostMenu(host, position, block !== null));
        }}
        onContextMenu={(event) => {
          event.preventDefault();
          event.stopPropagation();
          openHostMenu(host, { x: event.clientX, y: event.clientY }, block !== null);
        }}
        className={cn(
          "group flex min-w-0 flex-col gap-1 rounded-lg border px-2 py-1.5 transition-colors",
          active
            ? "border-border/60 bg-worktree-sidebar-accent text-foreground shadow-elevation-1"
            : "border-transparent hover:bg-surface-hover/70",
        )}
      >
        {/* Row 1: Status dot + full machine name + primary action */}
        <div className="flex min-w-0 items-center gap-1.5">
          <button
            type="button"
            onClick={() => (live ? onSelect(host.hostId) : onConnect(host))}
            disabled={!live && block !== null}
            aria-pressed={active}
            aria-label={tr(`Show ${name}`, `${name} 보기`)}
            data-testid={`rd-host-select-${id}`}
            className="flex min-w-0 flex-1 items-center gap-2 rounded py-0.5 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-default"
          >
            <span aria-hidden="true" className={cn("size-2 shrink-0 rounded-full", dotClass)} />
            <span className="min-w-0 flex-1 truncate text-[12.5px] font-medium leading-tight text-foreground">
              {name}
            </span>
          </button>

          {live ? (
            <Button
              type="button"
              size="sm"
              variant="ghost"
              className={cn(
                "h-6 shrink-0 px-2 text-[12px] font-medium hover:bg-destructive/10 hover:text-destructive md:text-[11px]",
                active ? "text-foreground/85" : "text-muted-foreground",
              )}
              aria-label={
                status === "connecting"
                  ? tr(`Cancel connection to ${name}`, `${name} 연결 취소`)
                  : tr(`Disconnect ${name}`, `${name} 연결 끊기`)
              }
              data-testid={`rd-disconnect-${id}`}
              onClick={() => void remoteDesktopStore.disconnect(host.hostId)}
            >
              {status === "connecting" ? tr("Cancel", "취소") : tr("End", "종료")}
            </Button>
          ) : (
            <Button
              type="button"
              size="sm"
              variant={block ? "ghost" : "outline"}
              className={cn(
                "h-6 shrink-0 px-2 text-[12px] font-medium md:text-[11px]",
                block
                  ? "text-muted-foreground disabled:opacity-55"
                  : "border-border/80 bg-background/70 text-foreground shadow-none hover:bg-surface-hover",
              )}
              aria-label={
                status === "error"
                  ? tr(`Reconnect ${name}`, `${name} 다시 연결`)
                  : tr(`Connect ${name}`, `${name} 연결`)
              }
              data-testid={`rd-connect-${id}`}
              disabled={block !== null}
              aria-describedby={block ? reasonId : undefined}
              onClick={() => onConnect(host)}
            >
              {status === "error" ? tr("Reconnect", "다시 연결") : tr("Connect", "연결")}
            </Button>
          )}
        </div>

        {/* Row 2: Single-line status/metadata + secondary view actions */}
        <div className="flex min-w-0 items-center justify-between gap-1.5 pl-4">
          <div className="flex min-w-0 flex-1 items-center gap-1.5">
            {live ? (
              <span
                data-testid={`rd-host-badge-${id}`}
                className={cn(
                  "inline-flex h-[18px] shrink-0 items-center rounded-full border px-1.5 text-[12px] font-medium leading-none md:text-[11px]",
                  status === "connected"
                    ? "border-status-success-border/35 bg-status-success-container text-status-success-on"
                    : "border-status-warning-border/35 bg-status-warning-container text-status-warning-on",
                )}
              >
                {SESSION_LABEL[status]}
              </span>
            ) : null}
            <RdMicIndicator
              rdSessionId={session?.rdSessionId ?? null}
              connected={status === "connected"}
              testId={`rd-host-mic-${id}`}
            />
            <span
              className={cn(
                "min-w-0 truncate text-[12px] leading-tight md:text-[11px]",
                active ? "text-foreground/85" : "text-muted-foreground",
                !hasVisibleMeta && "sr-only",
              )}
            >
              <span
                data-testid={`rd-host-status-${id}`}
                data-online={host.online ? "true" : "false"}
                className={live ? "sr-only" : undefined}
              >
                {host.online ? tr("Online", "온라인") : tr("Offline", "오프라인")}
              </span>
              <span
                data-testid={`rd-host-grant-${id}`}
                data-granted={granted ? "true" : "false"}
                className={granted ? undefined : "font-medium text-status-warning-on"}
              >
                {granted
                  ? (transportLabel && !isSsh ? (live ? transportLabel : ` · ${transportLabel}`) : "")
                  : (live ? tr("No access", "권한 없음") : ` · ${tr("No access", "권한 없음")}`)}
              </span>
              {host.online && host.latencyMs != null ? (
                <span className="tabular-nums">
                  {metaLeadPresent ? ` · ${Math.round(host.latencyMs)} ms` : `${Math.round(host.latencyMs)} ms`}
                </span>
              ) : null}
            </span>
            {isSsh ? (
              <span
                className={cn(
                  "inline-flex h-[18px] shrink-0 items-center rounded border px-1 text-[12px] font-medium leading-none md:text-[11px]",
                  active
                    ? "border-border/80 bg-background/50 text-foreground/85"
                    : "border-border/60 bg-background/60 text-muted-foreground",
                )}
              >
                SSH
              </span>
            ) : null}
          </div>

          <div className="flex shrink-0 items-center gap-0.5 opacity-75 transition-opacity group-hover:opacity-100 group-focus-within:opacity-100 motion-reduce:transition-none">
            {onOpenBesideTerminal ? (
              <IconButton
                size="sm"
                className={cn(
                  "hover:bg-surface-hover",
                  active ? "text-foreground/85 hover:text-foreground" : "text-muted-foreground hover:text-foreground",
                )}
                label={tr(`Open ${name} beside terminal`, `터미널 옆에 ${name} 열기`)}
                data-testid={`rd-open-beside-${id}`}
                disabled={block !== null}
                onClick={() => onOpenBesideTerminal(host.hostId)}
              >
                <PanelRight aria-hidden="true" className="size-3.5" />
              </IconButton>
            ) : null}
            <IconButton
              size="sm"
              className={cn(
                "hover:bg-surface-hover",
                active ? "text-foreground/85 hover:text-foreground" : "text-muted-foreground hover:text-foreground",
              )}
              label={tr(`Open ${name} in fullscreen`, `전체 화면으로 ${name} 열기`)}
              data-testid={`rd-open-fullscreen-${id}`}
              disabled={!live && block !== null}
              onClick={openFullscreen}
            >
              <Maximize2 aria-hidden="true" className="size-3.5" />
            </IconButton>
          </div>
        </div>

        {session?.error ? (
          <div
            data-testid={`rd-session-error-${id}`}
            data-error-code={session.error.code}
            className={cn(
              "mt-0.5 rounded-md border border-destructive/25 px-2 py-1 leading-snug",
              active ? "bg-background/90" : "ml-4 bg-destructive/10",
            )}
          >
            <ErrorNote error={rdSessionPlainError(session.error)} />
          </div>
        ) : null}

        {block && !live ? (
          <p
            id={reasonId}
            data-testid={`rd-connect-reason-${id}`}
            data-reason-code={block.code}
            className={cn(
              "pl-4 text-[12px] leading-snug",
              active ? "text-foreground/85" : "text-muted-foreground",
            )}
          >
            {block.reason}
          </p>
        ) : null}

        {nestedAliases.length > 0 ? (
          <ul aria-label={tr(`SSH logins for ${name}`, `${name}의 SSH 로그인`)} className="ml-2.5 mt-0.5 space-y-0.5 border-l border-border/70 pl-2.5">
            {nestedAliases.map((alias) => {
              const aliasId = safeId(alias.hostId);
              const aliasName = alias.displayName ?? alias.name;
              return (
                <li
                  key={alias.hostId}
                  data-testid={`rd-host-alias-${aliasId}`}
                  onKeyDown={(event) => {
                    handleContextMenuKeyDown(event, (position) => openHostMenu(alias, position, false));
                  }}
                  onContextMenu={(event) => {
                    event.preventDefault();
                    event.stopPropagation();
                    openHostMenu(alias, { x: event.clientX, y: event.clientY }, false);
                  }}
                  className="flex min-w-0 items-center gap-1.5 rounded-md px-1.5 py-1 transition-colors hover:bg-surface-hover/70"
                >
                  <Terminal
                    aria-hidden="true"
                    className={cn("size-3 shrink-0", active ? "text-foreground/80" : "text-muted-foreground")}
                  />
                  <span
                    className={cn(
                      "min-w-0 flex-1 truncate text-[12px] font-medium md:text-[11.5px]",
                      active ? "text-foreground/85" : "text-muted-foreground",
                    )}
                    title={alias.address}
                  >
                    {aliasName}
                  </span>
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    className="h-6 shrink-0 border-border/80 bg-background/70 px-2 text-[12px] font-medium text-foreground shadow-none hover:bg-surface-hover md:text-[11px]"
                    aria-label={tr(`Connect ${aliasName}`, `${aliasName} 연결`)}
                    data-testid={`rd-connect-${aliasId}`}
                    onClick={() => onConnect(alias)}
                  >
                    {tr("Connect", "연결")}
                  </Button>
                </li>
              );
            })}
          </ul>
        ) : null}
      </li>
    );
  }

  // Elevated Computers library card (aligned with DESIGN.md §15 Machine Cards)
  return (
    <li
      role="listitem"
      data-testid={`rd-library-host-${id}`}
      data-active={active ? "true" : "false"}
      data-session={status}
      onKeyDown={(event) => {
        handleContextMenuKeyDown(event, (position) => openHostMenu(host, position, block !== null));
      }}
      onContextMenu={(event) => {
        event.preventDefault();
        event.stopPropagation();
        openHostMenu(host, { x: event.clientX, y: event.clientY }, block !== null);
      }}
      className={cn(
        "flex min-w-0 flex-col justify-between gap-3.5 rounded-xl border bg-panel p-4 shadow-elevation-1 transition-colors",
        live && status === "connected"
          ? "border-status-success-border/35"
          : active
            ? "border-foreground/30"
            : "border-border hover:border-foreground/20",
      )}
    >
      <div className="flex min-w-0 items-start gap-3">
        <span className="relative flex size-9 shrink-0 items-center justify-center rounded-lg border border-border/70 bg-background/75 text-foreground">
          {isSsh ? (
            <Terminal aria-hidden="true" className="size-4 text-muted-foreground" />
          ) : host.online ? (
            <Monitor aria-hidden="true" className="size-4 text-foreground" />
          ) : (
            <Server aria-hidden="true" className="size-4 text-muted-foreground" />
          )}
          <span
            aria-hidden="true"
            className={cn(
              "absolute -bottom-0.5 -right-0.5 size-2.5 rounded-full border-2 border-panel",
              dotClass,
            )}
          />
        </span>

        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => (live ? onSelect(host.hostId) : onConnect(host))}
              disabled={!live && block !== null}
              aria-pressed={active}
              aria-label={tr(`Show ${name}`, `${name} 보기`)}
              data-testid={`rd-host-select-${id}`}
              className="inline-flex min-h-9 min-w-0 flex-1 items-center rounded text-left text-[14px] font-semibold leading-tight text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-default md:min-h-6"
            >
              <span className="truncate">{name}</span>
            </button>
            {live ? (
              <span
                data-testid={`rd-host-badge-${id}`}
                className={cn(
                  "inline-flex h-5 shrink-0 items-center gap-1 rounded-full border px-2 text-[12px] font-medium leading-none md:text-[11px]",
                  status === "connected"
                    ? "border-status-success-border/35 bg-status-success-container text-status-success-on"
                    : "border-status-warning-border/35 bg-status-warning-container text-status-warning-on",
                )}
              >
                <span
                  aria-hidden="true"
                  className={cn("size-1.5 rounded-full", status === "connected" ? "bg-status-success" : "bg-status-warning")}
                />
                {SESSION_LABEL[status]}
              </span>
            ) : null}
          </div>
          <p className="mt-0.5 truncate select-text font-mono text-[12px] leading-snug text-muted-foreground" title={host.address}>
            {host.address}
          </p>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-1.5 text-[12px] text-muted-foreground md:text-[11px]">
        <span
          data-testid={`rd-host-status-${id}`}
          data-online={host.online ? "true" : "false"}
          className={cn(
            "inline-flex h-5 items-center gap-1 rounded-md border border-border/50 bg-background/70 px-1.5 font-medium leading-none",
            host.online ? "text-foreground" : "text-muted-foreground",
          )}
        >
          {host.online ? (
            <Wifi aria-hidden="true" className="size-3 text-status-success" />
          ) : (
            <WifiOff aria-hidden="true" className="size-3 text-status-idle" />
          )}
          {host.online ? tr("Online", "온라인") : tr("Offline", "오프라인")}
        </span>

        {transportLabel ? (
          <span className="inline-flex h-5 items-center rounded-md border border-border/50 bg-background/70 px-1.5 leading-none text-muted-foreground">
            {transportLabel}
          </span>
        ) : null}

        {host.online && host.latencyMs != null ? (
          <span className="inline-flex h-5 items-center rounded-md border border-border/50 bg-background/70 px-1.5 font-mono leading-none tabular-nums text-muted-foreground">
            {`${Math.round(host.latencyMs)} ms`}
          </span>
        ) : null}

        <span
          data-testid={`rd-host-grant-${id}`}
          data-granted={granted ? "true" : "false"}
          className={cn(
            granted
              ? "sr-only"
              : "inline-flex h-5 items-center rounded-md border border-status-warning-border/35 bg-status-warning-container px-1.5 font-medium leading-none text-status-warning-on",
          )}
        >
          {granted ? tr("Access granted", "접근 허용됨") : tr("No RD access", "원격 데스크톱 권한 없음")}
        </span>
      </div>

      {session?.error ? (
        <div
          data-testid={`rd-session-error-${id}`}
          data-error-code={session.error.code}
          className="rounded-md border border-destructive/25 bg-destructive/10 px-2.5 py-1.5 leading-snug"
        >
          <ErrorNote error={rdSessionPlainError(session.error)} />
        </div>
      ) : null}

      {block && !live ? (
        <p
          id={reasonId}
          data-testid={`rd-connect-reason-${id}`}
          data-reason-code={block.code}
          className="text-[12px] leading-snug text-muted-foreground"
        >
          {block.reason}
        </p>
      ) : null}

      <div className="mt-auto flex flex-wrap items-center justify-between gap-2 border-t border-border/60 pt-3">
        <span className="min-w-0 truncate text-[12px] text-muted-foreground md:text-[11px]">
          {host.online
            ? (live ? tr("Session active", "세션 활성") : tr("Ready", "준비됨"))
            : tr(`Last seen: ${formatLastSeen(host.lastSeenAt)}`, `마지막 접속: ${formatLastSeen(host.lastSeenAt)}`)}
        </span>
        <div className="flex shrink-0 items-center gap-2">
          <div className="inline-flex items-center gap-1">
            {onOpenBesideTerminal ? (
              <IconButton
                size="sm"
                className={cn(
                  "size-9 rounded-md border border-border/60 bg-background/60 text-muted-foreground hover:border-border hover:bg-surface-hover hover:text-foreground md:size-7",
                  block !== null && !live && "disabled:opacity-30",
                )}
                label={tr(`Open ${name} beside terminal`, `터미널 옆에 ${name} 열기`)}
                data-testid={`rd-open-beside-${id}`}
                disabled={block !== null}
                onClick={() => onOpenBesideTerminal(host.hostId)}
              >
                <PanelRight aria-hidden="true" className="size-4 md:size-3.5" />
              </IconButton>
            ) : null}
            <IconButton
              size="sm"
              className={cn(
                "size-9 rounded-md border border-border/60 bg-background/60 text-muted-foreground hover:border-border hover:bg-surface-hover hover:text-foreground md:size-7",
                block !== null && !live && "disabled:opacity-30",
              )}
              label={tr(`Open ${name} in fullscreen`, `전체 화면으로 ${name} 열기`)}
              data-testid={`rd-open-fullscreen-${id}`}
              disabled={!live && block !== null}
              onClick={openFullscreen}
            >
              <Maximize2 aria-hidden="true" className="size-4 md:size-3.5" />
            </IconButton>
          </div>
          <div className="inline-flex items-center gap-1.5">
            {live ? (
              <>
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  className="h-9 px-3 text-[12px] font-medium md:h-7 md:px-2.5 md:text-[11px]"
                  onClick={() => onSelect(host.hostId)}
                >
                  {tr("Open", "열기")}
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="ghost"
                  className="h-9 px-2.5 text-[12px] font-medium text-muted-foreground hover:bg-destructive/10 hover:text-destructive md:h-7 md:px-2 md:text-[11px]"
                  aria-label={
                    status === "connecting"
                      ? tr(`Cancel connection to ${name}`, `${name} 연결 취소`)
                      : tr(`Disconnect ${name}`, `${name} 연결 끊기`)
                  }
                  data-testid={`rd-disconnect-${id}`}
                  onClick={() => void remoteDesktopStore.disconnect(host.hostId)}
                >
                  {status === "connecting" ? tr("Cancel", "취소") : tr("Disconnect", "연결 끊기")}
                </Button>
              </>
            ) : (
              <>
                {!host.online && onWake ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    className="h-9 gap-1.5 border-border bg-background/80 px-3 text-[12px] font-medium text-foreground shadow-none hover:bg-surface-hover [&_svg]:size-3.5 md:h-7 md:gap-1 md:px-2.5 md:text-[11px] md:[&_svg]:size-3"
                    aria-label={tr(`Wake ${name}`, `${name} 깨우기`)}
                    data-testid={`rd-wake-${id}`}
                    onClick={() => onWake(host)}
                  >
                    <Moon aria-hidden="true" className="size-3.5 md:size-3" />
                    {tr("Wake", "깨우기")}
                  </Button>
                ) : null}
                <Button
                  type="button"
                  size="sm"
                  variant={block ? "ghost" : "default"}
                  className={cn(
                    "h-9 px-3 text-[12px] font-medium md:h-7 md:px-3 md:text-[11px]",
                    block
                      ? !host.online && onWake
                        ? "text-muted-foreground disabled:opacity-60"
                        : "border border-border/60 bg-background/40 text-muted-foreground disabled:opacity-65"
                      : undefined,
                  )}
                  aria-label={
                    status === "error"
                      ? tr(`Reconnect ${name}`, `${name} 다시 연결`)
                      : tr(`Connect ${name}`, `${name} 연결`)
                  }
                  data-testid={`rd-connect-${id}`}
                  disabled={block !== null}
                  aria-describedby={block ? reasonId : undefined}
                  onClick={() => onConnect(host)}
                >
                  {status === "error" ? tr("Reconnect", "다시 연결") : tr("Connect", "연결")}
                </Button>
              </>
            )}
          </div>
        </div>
      </div>
    </li>
  );
}
