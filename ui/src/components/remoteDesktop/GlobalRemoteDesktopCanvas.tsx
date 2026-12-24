import { useMemo, useState, useSyncExternalStore } from "react";
import { LayoutGrid, Maximize2, Monitor, PanelRight, PlugZap, ScreenShare, Search, X } from "lucide-react";

import { cn } from "../../lib/cn";
import {
  DEFAULT_RELAY_ORIGIN,
  nativePairedHostCommands,
} from "../../lib/pairedHostInventory";
import { rdErrorMessage, rdWakeOnLan } from "../../lib/remoteDesktop";
import { loadRdHostMacs, saveRdHostMac } from "../../lib/remoteDesktopPrefs";
import { toIpcError } from "../../lib/tauri";
import {
  remoteDesktopStore,
  type RemoteDesktopSession,
  type RemoteDesktopState,
} from "../../state/remoteDesktopStore";
import { RemoteDesktopPane } from "../RemoteDesktopPane";
import { remoteHostStore, selectHostList, type HostEndpoint } from "../../state/remoteHostStore";
import { useSshHosts } from "../../lib/sshHosts";
import { RdMicIndicator } from "./RdMicControls";
import { mergeSshHostsForRemoteDesktop, PairedMachineRow } from "./RemoteDesktopActivitySidebar";
import { RemoteDesktopHostSection } from "../settings/remote/RemoteDesktopHostSection";
import { Input } from "../ui/input";
import { Button } from "../ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "../ui/dialog";

function tabStatusDotClass(status: RemoteDesktopSession["status"]): string {
  switch (status) {
    case "connected":
      return "bg-status-success";
    case "connecting":
      return "bg-status-warning";
    case "error":
      return "bg-destructive";
    default:
      return "bg-status-idle";
  }
}

function ComputerLibrary({ onSelectHost }: Pick<GlobalRemoteDesktopCanvasProps, "onSelectHost">) {
  const inventory = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState, remoteHostStore.getState);
  const [query, setQuery] = useState("");
  const [availableOnly, setAvailableOnly] = useState(false);
  const [directOpen, setDirectOpen] = useState(false);
  const [directOrigin, setDirectOrigin] = useState(DEFAULT_RELAY_ORIGIN);
  const [directPin, setDirectPin] = useState("");
  const [directLabel, setDirectLabel] = useState("");
  const [directBusy, setDirectBusy] = useState(false);
  const [directError, setDirectError] = useState<string | null>(null);
  const [hostMacs, setHostMacs] = useState<Record<string, string>>(() => loadRdHostMacs());
  const [wakeTarget, setWakeTarget] = useState<HostEndpoint | null>(null);
  const [wakeMacDraft, setWakeMacDraft] = useState("");
  const [wakeBusy, setWakeBusy] = useState(false);
  const [wakeStatus, setWakeStatus] = useState<{ tone: "info" | "error"; text: string } | null>(null);
  const { hosts: sshHosts } = useSshHosts();
  const hosts = mergeSshHostsForRemoteDesktop(selectHostList(inventory), sshHosts);
  const filtered = hosts.filter((host) => (!availableOnly || host.online) &&
    `${host.displayName ?? host.name} ${host.address}`.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase()));
  const hasFilters = Boolean(query.trim()) || availableOnly;

  const submitDirectConnect = async () => {
    const pin = directPin.trim();
    if (!pin) {
      setDirectError("Enter the 6-digit pairing PIN.");
      return;
    }
    setDirectBusy(true);
    setDirectError(null);
    try {
      const host = await nativePairedHostCommands.pair({
        relayOrigin: directOrigin.trim() || DEFAULT_RELAY_ORIGIN,
        pin,
        displayLabel: directLabel.trim() || "Computer",
      });
      setDirectOpen(false);
      setDirectPin("");
      setDirectLabel("");
      onSelectHost(host.hostId);
      void remoteDesktopStore.connect(host.hostId, host.displayLabel || host.hostId);
    } catch (err: unknown) {
      setDirectError(rdErrorMessage(toIpcError(err)));
    } finally {
      setDirectBusy(false);
    }
  };

  const triggerWake = async (target: HostEndpoint, mac: string) => {
    setWakeBusy(true);
    setWakeStatus(null);
    try {
      await rdWakeOnLan(mac);
      setHostMacs(saveRdHostMac(target.hostId, mac));
      setWakeTarget(null);
      setWakeStatus({ tone: "info", text: `Sent Wake-on-LAN packet to ${target.displayName ?? target.name}.` });
    } catch (err: unknown) {
      setWakeStatus({ tone: "error", text: rdErrorMessage(toIpcError(err)) });
    } finally {
      setWakeBusy(false);
    }
  };

  const handleWakeRequest = (target: HostEndpoint) => {
    const saved = hostMacs[target.hostId];
    if (saved) {
      void triggerWake(target, saved);
      return;
    }
    setWakeMacDraft("");
    setWakeStatus(null);
    setWakeTarget(target);
  };

  return (
    <div data-testid="remote-desktop-library" className="h-full overflow-y-auto px-4 py-5 sm:px-6 sm:py-6">
      <div className="mx-auto flex max-w-6xl flex-col gap-6">
        <header className="flex flex-wrap items-end justify-between gap-3">
          <div className="min-w-0 space-y-1">
            <div className="flex items-center gap-2">
              <h1 className="text-[20px] font-semibold tracking-tight text-foreground">Computers</h1>
              <span className="rounded-full border border-border bg-panel px-2 py-0.5 text-[11px] font-medium tabular-nums text-muted-foreground">
                {filtered.length}
              </span>
            </div>
            <p className="text-[12.5px] text-muted-foreground">
              Connect to paired or SSH-reachable desktops, or share this machine with your devices.
            </p>
          </div>
          <Button
            type="button"
            size="sm"
            variant="outline"
            className="h-8 gap-1.5 px-3 text-[12px]"
            data-testid="rd-direct-connect-open"
            onClick={() => { setDirectError(null); setDirectOpen(true); }}
          >
            <PlugZap aria-hidden="true" className="size-3.5" />
            Direct connect
          </Button>
        </header>

        {wakeStatus ? (
          <p
            role={wakeStatus.tone === "error" ? "alert" : "status"}
            data-testid="rd-wake-status"
            className={cn(
              "rounded-lg border px-3 py-2 text-[12px]",
              wakeStatus.tone === "error"
                ? "border-destructive/30 bg-destructive/10 text-destructive"
                : "border-border bg-panel text-foreground",
            )}
          >
            {wakeStatus.text}
          </p>
        ) : null}

        <div className="grid items-start gap-6 xl:grid-cols-[minmax(0,1fr)_340px]">
          <div className="min-w-0 space-y-5">
            <div className="flex flex-wrap items-center gap-2">
              <div className="relative min-w-[200px] flex-1">
                <Search aria-hidden="true" className="pointer-events-none absolute left-2.5 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground" />
                <Input
                  type="search"
                  aria-label="Search computers"
                  placeholder="Search computers by name or address…"
                  value={query}
                  onChange={(event) => setQuery(event.target.value)}
                  className="h-8 bg-panel pl-8 pr-7 text-[12.5px]"
                />
                {query ? (
                  <button
                    type="button"
                    aria-label="Clear search"
                    onClick={() => setQuery("")}
                    className="absolute right-1.5 top-1/2 inline-flex size-6 -translate-y-1/2 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    <X aria-hidden="true" className="size-3" />
                  </button>
                ) : null}
              </div>
              <button
                type="button"
                aria-pressed={availableOnly}
                onClick={() => setAvailableOnly((value) => !value)}
                className={cn(
                  "inline-flex h-8 shrink-0 items-center gap-1.5 rounded-md border px-3 text-[12px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  availableOnly
                    ? "border-border bg-accent text-foreground"
                    : "border-border bg-panel text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                )}
              >
                <span
                  aria-hidden="true"
                  className={cn("size-1.5 rounded-full", availableOnly ? "bg-status-success" : "bg-status-idle")}
                />
                Available only
              </button>
            </div>

            {filtered.length === 0 ? (
              <div
                data-testid="remote-desktop-empty"
                role="status"
                className="flex flex-col items-center gap-3 rounded-xl border border-dashed border-border bg-panel/60 px-6 py-10 text-center"
              >
                <span className="flex size-10 items-center justify-center rounded-xl border border-border/60 bg-background/70 text-muted-foreground">
                  <Monitor aria-hidden="true" className="size-5" />
                </span>
                <div className="space-y-1">
                  <p className="text-[13px] font-medium text-foreground">
                    {hosts.length === 0 ? "No paired computers yet" : "No computers match these filters"}
                  </p>
                  <p className="max-w-sm text-[12px] text-muted-foreground">
                    {hosts.length === 0
                      ? "Pair a machine with Direct connect or configure an SSH host in Settings > Remote."
                      : "Clear your search or show offline computers to see all machines."}
                  </p>
                </div>
                {hasFilters ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    className="h-8 text-[12px]"
                    onClick={() => {
                      setQuery("");
                      setAvailableOnly(false);
                    }}
                  >
                    Reset filters
                  </Button>
                ) : (
                  <Button
                    type="button"
                    size="sm"
                    variant="default"
                    className="h-8 gap-1.5 text-[12px]"
                    onClick={() => { setDirectError(null); setDirectOpen(true); }}
                  >
                    <PlugZap aria-hidden="true" className="size-3.5" />
                    Direct connect
                  </Button>
                )}
              </div>
            ) : (
              <div className="space-y-6">
                {[true, false].map((online) => {
                  const group = filtered.filter((host) => host.online === online);
                  return group.length ? (
                    <section key={String(online)} aria-label={online ? "Available computers" : "Offline computers"} className="space-y-2.5">
                      <div className="flex items-center gap-2">
                        <span
                          aria-hidden="true"
                          className={cn("size-1.5 rounded-full", online ? "bg-status-success" : "bg-status-idle")}
                        />
                        <h2 className="text-[11px] font-semibold uppercase tracking-[0.06em] text-muted-foreground">
                          {online ? "Available" : "Offline"}
                        </h2>
                        <span className="text-[11px] tabular-nums text-muted-foreground">
                          {group.length}
                        </span>
                      </div>
                      <ul className="grid grid-cols-[repeat(auto-fill,minmax(min(17.5rem,100%),1fr))] gap-3">
                        {group.map((host) => (
                          <PairedMachineRow
                            key={host.hostId}
                            host={host}
                            active={false}
                            library
                            onSelect={onSelectHost}
                            onWake={handleWakeRequest}
                            onConnect={(target) => {
                              onSelectHost(target.hostId);
                              void remoteDesktopStore.connect(target.hostId, target.displayName ?? target.name);
                            }}
                          />
                        ))}
                      </ul>
                    </section>
                  ) : null;
                })}
              </div>
            )}
          </div>

          <section
            aria-label="This Computer (Host)"
            className="rounded-xl border border-border bg-panel p-4 shadow-elevation-1 xl:sticky xl:top-6"
          >
            <h2 className="mb-2 flex items-center gap-2 text-[14px] font-semibold text-foreground">
              <ScreenShare aria-hidden="true" className="size-4 text-muted-foreground" />
              This Computer (Host)
            </h2>
            <RemoteDesktopHostSection embedded />
          </section>
        </div>
      </div>

      <Dialog open={directOpen} onOpenChange={setDirectOpen}>
        <DialogContent data-testid="rd-direct-connect-dialog" className="max-w-[420px] gap-3 border-border bg-popover p-5 shadow-elevation-4">
          <DialogTitle>Direct connect</DialogTitle>
          <DialogDescription>Pair with a computer using its address and one-time 6-digit PIN.</DialogDescription>
          <div className="space-y-2.5 text-[12px]">
            <label className="block space-y-1">
              <span className="font-medium text-foreground">Host or relay address</span>
              <Input aria-label="Host address" value={directOrigin} onChange={(event) => setDirectOrigin(event.target.value)} placeholder="https://relay.ferryx.dev" />
            </label>
            <label className="block space-y-1">
              <span className="font-medium text-foreground">6-digit PIN</span>
              <Input aria-label="Pairing PIN" value={directPin} onChange={(event) => setDirectPin(event.target.value)} placeholder="123456" inputMode="numeric" className="font-mono tracking-widest" />
            </label>
            <label className="block space-y-1">
              <span className="font-medium text-foreground">Display name (optional)</span>
              <Input aria-label="Display name" value={directLabel} onChange={(event) => setDirectLabel(event.target.value)} placeholder="Studio Mac" />
            </label>
          </div>
          {directError ? <p role="alert" className="text-[12px] text-destructive">{directError}</p> : null}
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" size="sm" disabled={directBusy} onClick={() => setDirectOpen(false)}>Cancel</Button>
            <Button type="button" size="sm" disabled={directBusy} onClick={() => void submitDirectConnect()}>Pair &amp; connect</Button>
          </div>
        </DialogContent>
      </Dialog>

      <Dialog open={wakeTarget !== null} onOpenChange={(open) => { if (!open) setWakeTarget(null); }}>
        <DialogContent data-testid="rd-wake-dialog" className="max-w-[420px] gap-3 border-border bg-popover p-5 shadow-elevation-4">
          <DialogTitle>Wake {wakeTarget?.displayName ?? wakeTarget?.name ?? "computer"}</DialogTitle>
          <DialogDescription>Enter this computer&apos;s MAC address to send a Wake-on-LAN magic packet.</DialogDescription>
          <Input aria-label="MAC address" value={wakeMacDraft} onChange={(event) => setWakeMacDraft(event.target.value)} placeholder="AA:BB:CC:DD:EE:FF" className="font-mono" />
          {wakeStatus?.tone === "error" ? <p role="alert" className="text-[12px] text-destructive">{wakeStatus.text}</p> : null}
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" size="sm" disabled={wakeBusy} onClick={() => setWakeTarget(null)}>Cancel</Button>
            <Button type="button" size="sm" disabled={wakeBusy || !wakeMacDraft.trim()} onClick={() => { if (wakeTarget) void triggerWake(wakeTarget, wakeMacDraft); }}>Send Wake packet</Button>
          </div>
        </DialogContent>
      </Dialog>
    </div>
  );
}

/** Failed and host-ended attempts retain their recovery UI until explicitly dismissed. */
function isOpenSession(session: RemoteDesktopSession): boolean {
  return session.status !== "idle" || session.wireState === "ended";
}

/**
 * Sessions that must be kept mounted: the drawer's tabs, in connect order. Never derived from
 * `remoteDesktopStore.disconnect` - only an explicit user action tears a session down.
 */
export function openRemoteDesktopSessions(state: RemoteDesktopState): RemoteDesktopSession[] {
  return Object.values(state.sessions).filter(isOpenSession);
}

/** The Activity Bar's Remote Desktop badge: machines currently viewing or being dialed. */
export function liveRemoteDesktopSessionCount(state: RemoteDesktopState): number {
  return Object.values(state.sessions).filter((session) => session.status === "connecting" || session.status === "connected").length;
}

export type GlobalRemoteDesktopCanvasProps = {
  /** False while another Activity Bar mode owns the main area; the canvas hides, never unmounts. */
  active: boolean;
  activeHostId: string | null;
  onSelectHost: (hostId: string | null) => void;
  /** Puts a host in a pane beside the focused terminal; omitted where no pane tree exists. */
  onOpenBesideTerminal?: (hostId: string) => void;
};

/**
 * The Remote Desktop main area, mounted exactly once by `App`: one tab per open host and one
 * `RemoteDesktopPane` per tab. Switching tabs or Activity Bar modes only toggles `visible`, so the
 * native session behind a hidden pane survives every switch; only the tab's close button (or the
 * pane's own Disconnect) calls `remoteDesktopStore.disconnect`.
 */
export function GlobalRemoteDesktopCanvas({
  active,
  activeHostId,
  onSelectHost,
  onOpenBesideTerminal,
}: GlobalRemoteDesktopCanvasProps) {
  const state = useSyncExternalStore(remoteDesktopStore.subscribe, remoteDesktopStore.getState, remoteDesktopStore.getState);
  const sessions = useMemo(() => openRemoteDesktopSessions(state), [state]);
  const selectedId = sessions.some((session) => session.hostId === activeHostId) ? activeHostId : null;

  return (
    <section
      data-testid="activity-canvas-remote-desktop"
      data-active={active ? "true" : "false"}
      aria-label="Remote desktop"
      hidden={!active}
      className={cn(
        "h-full min-w-0 flex-1 flex-col overflow-hidden",
        selectedId === null ? "bg-background" : "bg-transparent",
        active ? "flex" : "hidden",
      )}
    >
      <div
        role="tablist"
        aria-label="Remote desktop hosts"
        onKeyDown={(event) => {
          if (event.key !== "ArrowLeft" && event.key !== "ArrowRight" && event.key !== "Home" && event.key !== "End") return;
          const tabs = [...event.currentTarget.querySelectorAll<HTMLButtonElement>('[role="tab"]')];
          const index = tabs.indexOf(document.activeElement as HTMLButtonElement);
          if (index === -1 || tabs.length === 0) return;
          event.preventDefault();
          const nextIndex =
            event.key === "Home"
              ? 0
              : event.key === "End"
                ? tabs.length - 1
                : (index + (event.key === "ArrowRight" ? 1 : -1) + tabs.length) % tabs.length;
          tabs[nextIndex]?.focus();
          tabs[nextIndex]?.click();
        }}
        className="flex h-titlebar shrink-0 items-center gap-1 overflow-x-auto border-b border-border bg-card px-2"
      >
        <button
          type="button"
          role="tab"
          aria-selected={selectedId === null}
          onClick={() => onSelectHost(null)}
          className={cn(
            "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-md px-2.5 text-[12px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            selectedId === null
              ? "bg-accent text-foreground shadow-elevation-1"
              : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
          )}
        >
          <LayoutGrid aria-hidden="true" className="size-3.5 shrink-0" />
          Computers
        </button>

        {sessions.length > 0 ? (
          <span aria-hidden="true" className="mx-0.5 h-3.5 w-px shrink-0 bg-border" />
        ) : null}

        {sessions.map((session) => {
          const selected = session.hostId === selectedId;
          const name = session.label || session.hostId;
          return (
            <span
              key={session.hostId}
              className={cn(
                "flex h-7 shrink-0 items-center gap-1 rounded-md pl-2.5 pr-1 transition-colors",
                selected
                  ? "bg-accent text-foreground shadow-elevation-1"
                  : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              )}
            >
              <span
                aria-hidden="true"
                className={cn("size-1.5 shrink-0 rounded-full", tabStatusDotClass(session.status))}
              />
              <button
                type="button"
                role="tab"
                aria-selected={selected}
                data-testid={`rd-tab-${session.hostId}`}
                data-rd-tab-status={session.status}
                onClick={() => onSelectHost(session.hostId)}
                className="inline-flex h-7 max-w-[180px] items-center gap-1 rounded px-0.5 text-[12px] font-medium focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <span className="truncate">{name}</span>{" "}
                <RdMicIndicator
                  rdSessionId={session.rdSessionId}
                  connected={session.status === "connected"}
                  testId={`rd-tab-mic-${session.hostId}`}
                />
              </button>
              {onOpenBesideTerminal ? (
                <button
                  type="button"
                  aria-label={`Open ${name} beside terminal`}
                  title={`Open ${name} beside terminal`}
                  data-testid={`rd-tab-open-beside-${session.hostId}`}
                  onClick={() => onOpenBesideTerminal(session.hostId)}
                  className="inline-flex size-6 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-background/60 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <PanelRight aria-hidden="true" className="size-3" />
                </button>
              ) : null}
              <button
                type="button"
                aria-label={`Open ${name} in fullscreen`}
                title={`Open ${name} in fullscreen`}
                data-testid={`rd-tab-fullscreen-${session.hostId}`}
                onClick={() => {
                  remoteDesktopStore.requestFullscreen(session.hostId);
                  onSelectHost(session.hostId);
                }}
                className="inline-flex size-6 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-background/60 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <Maximize2 aria-hidden="true" className="size-3" />
              </button>
              <button
                type="button"
                aria-label={`Disconnect ${name}`}
                data-testid={`rd-tab-close-${session.hostId}`}
                onClick={() => {
                  if (selected) onSelectHost(null);
                  void remoteDesktopStore.disconnect(session.hostId);
                }}
                className="inline-flex size-6 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-background/60 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <X aria-hidden="true" className="size-3" />
              </button>
            </span>
          );
        })}
      </div>

      <div className="relative min-h-0 flex-1">
        {selectedId === null ? (
          <ComputerLibrary onSelectHost={onSelectHost} />
        ) : null}
        {sessions.map((session) => {
          const selected = session.hostId === selectedId;
          return (
            <div
              key={session.hostId}
              data-testid={`rd-view-${session.hostId}`}
              hidden={!selected}
              className={cn("absolute inset-0", selected ? "block" : "hidden")}
            >
              <RemoteDesktopPane
                hostId={session.hostId}
                label={session.label || session.hostId}
                visible={selected && active}
              />
            </div>
          );
        })}
      </div>
    </section>
  );
}
