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
import { onRdHostConsent, rdErrorMessage, rdHostState, useRemoteDesktopSupported, type RdHostState } from "../../lib/remoteDesktop";
import { useSshHosts, type SshHost } from "../../lib/sshHosts";
import {
  clampSidebarWidth,
  loadSidebarWidthForMode,
  saveSidebarWidthForMode,
  SIDEBAR_RANGE_BY_MODE,
} from "../../lib/sidebarPersistence";
import { remoteDesktopStore, useRemoteDesktopSession, type RemoteDesktopStatus } from "../../state/remoteDesktopStore";
import { remoteHostStore, selectHostList, type HostEndpoint } from "../../state/remoteHostStore";
import { Button } from "../ui/button";
import { IconButton } from "../ui/IconButton";
import { RdMicIndicator } from "./RdMicControls";

const RANGE = SIDEBAR_RANGE_BY_MODE.remoteDesktop;
const KEYBOARD_STEP = 16;

const SESSION_LABEL: Record<RemoteDesktopStatus, string> = {
  idle: "Not connected",
  connecting: "Connecting",
  connected: "Connected",
  error: "Failed",
};

/** Human-friendly transport label so raw enum keys like `sshTunnel` never appear in UI copy. */
export function formatTransportLabel(transport: string | null | undefined): string {
  if (!transport) return "";
  switch (transport) {
    case "tailscale":
      return "Tailscale";
    case "relay":
    case "ws_relay":
      return "Relay";
    case "sshTunnel":
      return "SSH";
    case "direct":
    case "lan":
    case "ws_direct":
    case "quic_datagram":
    case "directUdp":
      return "Direct";
    default:
      return "Network";
  }
}

/** Concise relative timestamp for offline machine cards. */
export function formatLastSeen(value: number | string | null | undefined): string {
  if (value == null) return "Never connected";
  const ts = typeof value === "number" ? value : Date.parse(value);
  if (!Number.isFinite(ts) || ts <= 0) return "Never connected";
  const diffMs = Math.max(0, Date.now() - ts);
  const mins = Math.floor(diffMs / 60_000);
  if (mins < 1) return "Just now";
  if (mins < 60) return `${mins}m ago`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours}h ago`;
  const days = Math.floor(hours / 24);
  if (days < 14) return `${days}d ago`;
  return new Date(ts).toLocaleDateString();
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
      reason: "Access to this machine was revoked. Pair it again from your Ferryx account.",
    };
  }
  if (host.authStatus !== "paired" || host.grantScope !== "machine") {
    return {
      code: "RD_PERMISSION_REQUIRED",
      reason: "This machine has not granted remote desktop access to this device.",
    };
  }
  if (!host.online) {
    return { code: "RD_HOST_OFFLINE", reason: "The machine is offline or unreachable." };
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
   * pane host (the remote web client has no pane tree), which hides the action instead of faking it.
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
  return aliases.filter((alias) => alias.id !== host.sshHostId).map(sshPseudoHost);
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
        <h2 className="truncate text-[13px] font-semibold text-foreground">Remote Desktop</h2>
        <span className="shrink-0 rounded-full bg-muted/70 px-1.5 py-0.5 text-[11px] font-medium tabular-nums text-muted-foreground">
          {hosts.length}
        </span>
      </header>

      <div className="shrink-0 border-b border-border/60 p-2">
        <button
          type="button"
          onClick={() => onSelectHost(null)}
          className={cn(
            "flex h-8 w-full items-center gap-2 rounded-md px-2.5 text-[12px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            activeHostId === null
              ? "bg-worktree-sidebar-accent text-foreground"
              : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
          )}
        >
          <LayoutGrid aria-hidden="true" className="size-3.5 shrink-0" />
          <span className="truncate">Computers</span>
          {liveCount > 0 ? (
            <span className="ml-auto rounded-full bg-status-success-container px-1.5 py-0.5 text-[11px] font-medium tabular-nums text-status-success-on">
              {liveCount} live
            </span>
          ) : null}
        </button>
      </div>

      <div
        data-testid="remote-desktop-sidebar-scroll"
        className="flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto px-2 py-2"
      >
        {hosts.length === 0 ? (
          <div data-testid="rd-no-machines" className="space-y-1 rounded-lg border border-dashed border-border px-3 py-5 text-center">
            <Monitor aria-hidden="true" className="mx-auto size-4 text-muted-foreground" />
            <p className="text-[11px] leading-relaxed text-muted-foreground">
              Pair a machine from Settings &gt; Remote to control it here.
            </p>
          </div>
        ) : (
          <div className="space-y-1">
            <p className="px-2 py-0.5 text-[11px] font-semibold uppercase tracking-[0.06em] text-muted-foreground">
              Machines
            </p>
            <ul aria-label="Paired machines" className="space-y-0.5">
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
              <div className="pt-1">
                <button
                  type="button"
                  aria-expanded={offlineOpen}
                  data-testid="rd-offline-toggle"
                  onClick={() => setOfflineOpen((open) => !open)}
                  className="flex w-full items-center gap-1.5 rounded-md px-2 py-1 text-left text-[11px] font-semibold uppercase tracking-[0.06em] text-muted-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <ChevronRight
                    aria-hidden="true"
                    className={cn("size-3.5 shrink-0 transition-transform duration-150 motion-reduce:transition-none", offlineOpen && "rotate-90")}
                  />
                  <span className="truncate">Offline ({offlineHosts.length})</span>
                </button>
                {offlineOpen ? (
                  <ul aria-label="Offline machines" data-testid="rd-offline-section" className="mt-0.5 space-y-0.5">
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

      <section className="shrink-0 border-t border-border bg-card/30 px-2 py-2" data-testid="rd-host-sharing">
        <button
          type="button"
          aria-expanded={sharingOpen}
          aria-controls="rd-host-sharing-panel"
          data-testid="rd-host-sharing-toggle"
          onClick={() => setSharingOpen((open) => !open)}
          className="flex h-8 w-full items-center gap-1.5 rounded-md px-2 text-left text-[12px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <ChevronRight
            aria-hidden="true"
            className={cn("size-3.5 shrink-0 text-muted-foreground transition-transform duration-150 motion-reduce:transition-none", sharingOpen && "rotate-90")}
          />
          <ScreenShare aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
          <span className="truncate">This Computer (Host)</span>
          {localHostState ? (
            <span
              data-testid="rd-host-sharing-indicator"
              aria-label={localHostState.running ? "Hosting active" : "Hosting off"}
              className={cn(
                "ml-auto size-2 shrink-0 rounded-full",
                localHostState.running ? "bg-status-success" : "bg-status-idle",
              )}
            />
          ) : null}
        </button>
        {sharingOpen ? (
          <div id="rd-host-sharing-panel" data-testid="rd-host-sharing-panel" className="mt-1.5 space-y-2 rounded-lg bg-background/60 p-2.5">
            <p className="text-[11px] leading-relaxed text-muted-foreground">
              Manage screen sharing, input access and connected viewers from Computers.
            </p>
            <Button type="button" size="sm" variant="outline" className="h-7 w-full text-[11px]" onClick={() => onSelectHost(null)}>
              View hosting controls
            </Button>
          </div>
        ) : null}
      </section>

      <div
        role="separator"
        aria-label="Resize remote desktop machines"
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
        ? { kind: "item", id: "disconnect", label: targetStatus === "connecting" ? "Cancel Connection" : "Disconnect", destructive: true }
        : { kind: "item", id: "connect", label: "Connect", enabled: !targetBlocked },
      ...(onOpenBesideTerminal
        ? [{ kind: "item" as const, id: "open-beside", label: "Open Beside Terminal", enabled: !targetBlocked }]
        : []),
      { kind: "item", id: "open-fullscreen", label: "Open Fullscreen", enabled: targetLive || !targetBlocked },
      ...(target.address
        ? [{ kind: "separator" as const }, { kind: "item" as const, id: "copy-address", label: "Copy Address" }]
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
      { signal: controller.signal, ariaLabel: `Machine actions for ${targetName}` },
    ).catch(() => undefined);
  };

  // Compact Ferryx-native sidebar row
  if (!library) {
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
          "flex min-w-0 flex-col gap-1 rounded-lg px-2 py-1.5 transition-colors",
          active
            ? "bg-worktree-sidebar-accent text-foreground"
            : "hover:bg-surface-hover/80",
        )}
      >
        <div className="flex min-w-0 items-center gap-2">
          <button
            type="button"
            onClick={() => (live ? onSelect(host.hostId) : onConnect(host))}
            disabled={!live && block !== null}
            aria-pressed={active}
            aria-label={`Show ${name}`}
            data-testid={`rd-host-select-${id}`}
            className="flex min-w-0 flex-1 items-center gap-2 rounded text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-default"
          >
            <span aria-hidden="true" className={cn("size-2 shrink-0 rounded-full", dotClass)} />
            <span className="min-w-0 flex-1">
              <span className="flex items-center gap-1.5">
                <span className="truncate text-[12.5px] font-medium text-foreground">{name}</span>
                {live ? (
                  <span
                    data-testid={`rd-host-badge-${id}`}
                    className={cn(
                      "shrink-0 rounded-full px-1.5 py-px text-[11px] font-medium",
                      status === "connected"
                        ? "bg-status-success-container text-status-success-on"
                        : "bg-status-warning-container text-status-warning-on",
                    )}
                  >
                    {SESSION_LABEL[status]}
                  </span>
                ) : isSsh ? (
                  <span className="shrink-0 rounded bg-muted px-1 py-px text-[11px] font-medium text-muted-foreground">
                    SSH
                  </span>
                ) : null}
              </span>
              <span
                className={cn(
                  "mt-0.5 flex flex-wrap items-center gap-x-1 text-[11px]",
                  active ? "text-foreground/85" : "text-muted-foreground",
                )}
              >
                <span data-testid={`rd-host-status-${id}`} data-online={host.online ? "true" : "false"}>
                  {host.online ? "Online" : "Offline"}
                </span>
                <span
                  data-testid={`rd-host-grant-${id}`}
                  data-granted={granted ? "true" : "false"}
                  className={granted ? undefined : "text-status-warning"}
                >
                  {granted ? (transportLabel ? `· ${transportLabel}` : "") : "· No access"}
                </span>
                {host.online && host.latencyMs != null ? (
                  <span className="tabular-nums">· {Math.round(host.latencyMs)} ms</span>
                ) : null}
              </span>
            </span>
          </button>

          <div className="flex shrink-0 items-center gap-1">
            <RdMicIndicator
              rdSessionId={session?.rdSessionId ?? null}
              connected={status === "connected"}
              testId={`rd-host-mic-${id}`}
            />
            {onOpenBesideTerminal ? (
              <IconButton
                size="sm"
                label={`Open ${name} beside terminal`}
                data-testid={`rd-open-beside-${id}`}
                disabled={block !== null}
                onClick={() => onOpenBesideTerminal(host.hostId)}
              >
                <PanelRight aria-hidden="true" className="size-3.5" />
              </IconButton>
            ) : null}
            <IconButton
              size="sm"
              label={`Open ${name} in fullscreen`}
              data-testid={`rd-open-fullscreen-${id}`}
              disabled={!live && block !== null}
              onClick={openFullscreen}
            >
              <Maximize2 aria-hidden="true" className="size-3.5" />
            </IconButton>
            {live ? (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                className={cn(
                  "h-6 px-2 text-[11px] hover:bg-destructive/10 hover:text-destructive",
                  active ? "text-foreground/85" : "text-muted-foreground",
                )}
                aria-label={`${status === "connecting" ? "Cancel connection to" : "Disconnect"} ${name}`}
                data-testid={`rd-disconnect-${id}`}
                onClick={() => void remoteDesktopStore.disconnect(host.hostId)}
              >
                {status === "connecting" ? "Cancel" : "End"}
              </Button>
            ) : (
              <Button
                type="button"
                size="sm"
                variant={block ? "ghost" : "outline"}
                className="h-6 px-2 text-[11px]"
                aria-label={`${status === "error" ? "Reconnect" : "Connect"} ${name}`}
                data-testid={`rd-connect-${id}`}
                disabled={block !== null}
                aria-describedby={block ? reasonId : undefined}
                onClick={() => onConnect(host)}
              >
                {status === "error" ? "Reconnect" : "Connect"}
              </Button>
            )}
          </div>
        </div>

        {session?.error ? (
          <p
            role="alert"
            data-testid={`rd-session-error-${id}`}
            data-error-code={session.error.code}
            className={cn(
              "break-words text-[12px] leading-snug text-destructive",
              active ? "mt-1 rounded-md bg-background/85 px-2 py-1" : "pl-4",
            )}
          >
            {rdErrorMessage(session.error)}
          </p>
        ) : null}

        {block && !live ? (
          <p
            id={reasonId}
            data-testid={`rd-connect-reason-${id}`}
            data-reason-code={block.code}
            className="pl-4 text-[12px] leading-snug text-muted-foreground"
          >
            {block.reason}
          </p>
        ) : null}

        {nestedAliases.length > 0 ? (
          <ul aria-label={`SSH logins for ${name}`} className="ml-4 space-y-0.5 border-l border-border/60 pl-2">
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
                  className="flex min-w-0 items-center gap-2 rounded-md px-1.5 py-1 transition-colors hover:bg-surface-hover/60"
                >
                  <Terminal aria-hidden="true" className="size-3 shrink-0 text-muted-foreground" />
                  <span className="min-w-0 flex-1 truncate text-[11.5px] text-muted-foreground" title={alias.address}>
                    {aliasName}
                  </span>
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    className="h-5 px-2 text-[10.5px]"
                    aria-label={`Connect ${aliasName}`}
                    data-testid={`rd-connect-${aliasId}`}
                    onClick={() => onConnect(alias)}
                  >
                    Connect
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
        "flex min-w-0 flex-col justify-between gap-3 rounded-xl border border-border bg-panel p-4 shadow-elevation-1 transition-colors",
        active ? "border-foreground/30" : "hover:border-border/80",
      )}
    >
      <div className="flex min-w-0 items-start gap-3">
        <span className="relative flex size-8 shrink-0 items-center justify-center rounded-lg border border-border/60 bg-background/70 text-foreground">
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
              aria-label={`Show ${name}`}
              data-testid={`rd-host-select-${id}`}
              className="inline-flex min-h-6 min-w-0 flex-1 items-center truncate rounded py-0.5 text-left text-[14px] font-semibold leading-tight text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-default"
            >
              {name}
            </button>
            {live ? (
              <span
                data-testid={`rd-host-badge-${id}`}
                className={cn(
                  "shrink-0 rounded-full border px-2 py-0.5 text-[10px] font-medium",
                  status === "connected"
                    ? "border-status-success-border/40 bg-status-success-container text-status-success-on"
                    : "border-status-warning-border/40 bg-status-warning-container text-status-warning-on",
                )}
              >
                {SESSION_LABEL[status]}
              </span>
            ) : null}
          </div>
          <p className="mt-1 truncate select-text font-mono text-[12px] text-muted-foreground" title={host.address}>
            {host.address}
          </p>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground">
        <span
          data-testid={`rd-host-status-${id}`}
          data-online={host.online ? "true" : "false"}
          className={cn(
            "inline-flex items-center gap-1 rounded-md px-1.5 py-0.5 font-medium",
            host.online ? "bg-background/70 text-foreground" : "bg-background/50 text-muted-foreground",
          )}
        >
          {host.online ? (
            <Wifi aria-hidden="true" className="size-3 text-status-success" />
          ) : (
            <WifiOff aria-hidden="true" className="size-3 text-status-idle" />
          )}
          {host.online ? "Online" : "Offline"}
        </span>

        {transportLabel ? (
          <span className="rounded-md bg-background/60 px-1.5 py-0.5 text-muted-foreground">
            {transportLabel}
          </span>
        ) : null}

        {host.online && host.latencyMs != null ? (
          <span className="rounded-md bg-background/60 px-1.5 py-0.5 font-mono tabular-nums text-muted-foreground">
            {`${Math.round(host.latencyMs)} ms`}
          </span>
        ) : null}

        <span
          data-testid={`rd-host-grant-${id}`}
          data-granted={granted ? "true" : "false"}
          className={cn(
            "rounded-md px-1.5 py-0.5",
            granted ? "sr-only" : "bg-status-warning-container text-status-warning-on font-medium",
          )}
        >
          {granted ? "Access granted" : "No RD access"}
        </span>
      </div>

      {session?.error ? (
        <p
          role="alert"
          data-testid={`rd-session-error-${id}`}
          data-error-code={session.error.code}
          className="break-words rounded-md bg-destructive/10 px-2.5 py-1.5 text-[12px] text-destructive"
        >
          {rdErrorMessage(session.error)}
        </p>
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

      <div className="mt-auto flex items-center justify-between gap-2 border-t border-border/50 pt-2.5">
        <span className="truncate text-[11px] text-muted-foreground">
          {host.online
            ? (live ? "Session active" : "Ready")
            : `Last seen: ${formatLastSeen(host.lastSeenAt)}`}
        </span>
        <div className="flex shrink-0 items-center gap-1.5">
          {onOpenBesideTerminal ? (
            <IconButton
              size="sm"
              className="size-7"
              label={`Open ${name} beside terminal`}
              data-testid={`rd-open-beside-${id}`}
              disabled={block !== null}
              onClick={() => onOpenBesideTerminal(host.hostId)}
            >
              <PanelRight aria-hidden="true" className="size-3.5" />
            </IconButton>
          ) : null}
          <IconButton
            size="sm"
            className="size-7"
            label={`Open ${name} in fullscreen`}
            data-testid={`rd-open-fullscreen-${id}`}
            disabled={!live && block !== null}
            onClick={openFullscreen}
          >
            <Maximize2 aria-hidden="true" className="size-3.5" />
          </IconButton>
          {live ? (
            <>
              <Button
                type="button"
                size="sm"
                variant="secondary"
                className="h-7 px-2.5 text-[11px]"
                onClick={() => onSelect(host.hostId)}
              >
                Open
              </Button>
              <Button
                type="button"
                size="sm"
                variant="ghost"
                className="h-7 px-2 text-[11px] text-muted-foreground hover:bg-destructive/10 hover:text-destructive"
                aria-label={`${status === "connecting" ? "Cancel connection to" : "Disconnect"} ${name}`}
                data-testid={`rd-disconnect-${id}`}
                onClick={() => void remoteDesktopStore.disconnect(host.hostId)}
              >
                {status === "connecting" ? "Cancel" : "Disconnect"}
              </Button>
            </>
          ) : (
            <>
              {!host.online && onWake ? (
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  className="h-7 gap-1 px-2.5 text-[11px]"
                  aria-label={`Wake ${name}`}
                  data-testid={`rd-wake-${id}`}
                  onClick={() => onWake(host)}
                >
                  <Moon aria-hidden="true" className="size-3" />
                  Wake
                </Button>
              ) : null}
              <Button
                type="button"
                size="sm"
                variant={block ? "outline" : "default"}
                className="h-7 px-3 text-[11px]"
                aria-label={`${status === "error" ? "Reconnect" : "Connect"} ${name}`}
                data-testid={`rd-connect-${id}`}
                disabled={block !== null}
                aria-describedby={block ? reasonId : undefined}
                onClick={() => onConnect(host)}
              >
                {status === "error" ? "Reconnect" : "Connect"}
              </Button>
            </>
          )}
        </div>
      </div>
    </li>
  );
}
