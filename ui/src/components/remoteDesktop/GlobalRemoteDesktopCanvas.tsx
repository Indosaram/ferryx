import { useMemo, useState, useSyncExternalStore } from "react";
import { LayoutGrid, Maximize2, Monitor, Moon, PanelRight, PlugZap, ScreenShare, Search, X } from "lucide-react";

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

function ComputerLibrary({
  onSelectHost,
  onOpenBesideTerminal,
}: Pick<GlobalRemoteDesktopCanvasProps, "onSelectHost" | "onOpenBesideTerminal">) {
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
    <div data-testid="remote-desktop-library" className="h-full min-w-0 overflow-y-auto px-4 py-5 sm:px-6 sm:py-6">
      <div className="mx-auto w-full min-w-0 max-w-6xl">
        <div className="grid grid-cols-1 items-start gap-6 xl:grid-cols-[minmax(0,1fr)_340px]">
          <div className="min-w-0 space-y-5">
            <header className="space-y-1.5">
              <div className="flex flex-wrap items-center justify-between gap-3">
                <div className="flex min-w-0 items-center gap-2.5">
                  <h1 className="text-[24px] font-semibold leading-tight tracking-[-0.02em] text-foreground">
                    Computers
                  </h1>
                  <span
                    aria-label={`${filtered.length} ${filtered.length === 1 ? "computer" : "computers"}`}
                    className="inline-flex h-5 min-w-5 shrink-0 items-center justify-center rounded-full border border-border bg-panel px-2 text-[12px] font-medium tabular-nums text-muted-foreground md:text-[11px]"
                  >
                    {filtered.length}
                  </span>
                </div>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  className="h-9 shrink-0 gap-1.5 px-3.5 text-[12.5px] shadow-elevation-1 md:h-8 md:px-3 md:text-[12px]"
                  data-testid="rd-direct-connect-open"
                  onClick={() => { setDirectError(null); setDirectOpen(true); }}
                >
                  <PlugZap aria-hidden="true" className="size-3.5" />
                  Direct connect
                </Button>
              </div>
              <p className="max-w-[62ch] text-pretty text-[12.5px] leading-relaxed text-muted-foreground">
                Connect to paired or SSH-reachable desktops, or share this machine with your devices.
              </p>
            </header>

            {wakeStatus ? (
              <p
                role={wakeStatus.tone === "error" ? "alert" : "status"}
                data-testid="rd-wake-status"
                className={cn(
                  "break-words rounded-lg border px-3 py-2 text-[12.5px] leading-snug md:text-[12px]",
                  wakeStatus.tone === "error"
                    ? "border-destructive/30 bg-destructive/10 text-destructive"
                    : "border-border bg-panel text-foreground",
                )}
              >
                {wakeStatus.text}
              </p>
            ) : null}

            <div className="flex flex-wrap items-center gap-2">
              <div className="relative min-w-0 flex-1 basis-[170px]">
                <Search aria-hidden="true" className="pointer-events-none absolute left-2.5 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground" />
                <Input
                  type="search"
                  aria-label="Search computers"
                  placeholder="Search computers by name or address…"
                  value={query}
                  onChange={(event) => setQuery(event.target.value)}
                  className="h-9 bg-panel pl-8 pr-9 text-[13px] md:h-8 md:pr-8 md:text-[12.5px]"
                />
                {query ? (
                  <button
                    type="button"
                    aria-label="Clear search"
                    onClick={() => setQuery("")}
                    className="absolute right-0 top-1/2 inline-flex size-9 -translate-y-1/2 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:right-1 md:size-6"
                  >
                    <X aria-hidden="true" className="size-3.5 md:size-3" />
                  </button>
                ) : null}
              </div>
              <button
                type="button"
                aria-pressed={availableOnly}
                onClick={() => setAvailableOnly((value) => !value)}
                className={cn(
                  "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-md border px-3 text-[12.5px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-8 md:text-[12px]",
                  availableOnly
                    ? "border-border bg-accent text-foreground shadow-elevation-1"
                    : "border-border bg-panel text-foreground/80 shadow-sm hover:bg-surface-hover hover:text-foreground",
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
                className="flex min-w-0 flex-col items-center gap-4 rounded-xl border border-border bg-panel px-6 py-10 text-center shadow-elevation-1 sm:px-8 sm:py-12"
              >
                <span className="flex size-11 items-center justify-center rounded-xl border border-border/80 bg-background text-foreground shadow-elevation-1">
                  {hosts.length === 0 ? (
                    <Monitor aria-hidden="true" className="size-5" />
                  ) : (
                    <Search aria-hidden="true" className="size-5 text-muted-foreground" />
                  )}
                </span>
                <div className="space-y-1.5">
                  <p className="text-[15px] font-semibold tracking-[-0.01em] text-foreground">
                    {hosts.length === 0 ? "No paired computers yet" : "No computers match these filters"}
                  </p>
                  <p className="mx-auto max-w-md text-pretty text-[12.5px] leading-relaxed text-muted-foreground">
                    {hosts.length === 0
                      ? "Pair a machine with Direct connect using a 6-digit PIN, or configure an SSH host in Settings > Remote."
                      : query.trim() && availableOnly
                        ? `No online computers match “${query.trim()}”. Clear your search or include offline machines.`
                        : query.trim()
                          ? `No computers match “${query.trim()}”. Try another name or address, or reset your search.`
                          : "All paired computers are currently offline. Show offline computers to view or wake them."}
                  </p>
                </div>
                {hasFilters ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    className="h-9 px-3.5 text-[12.5px] md:h-8 md:px-3 md:text-[12px]"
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
                    className="h-9 gap-1.5 px-4 text-[12.5px] md:h-8 md:px-3.5 md:text-[12px]"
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
                    <section key={String(online)} aria-label={online ? "Available computers" : "Offline computers"} className="min-w-0 space-y-2.5">
                      <div className="flex items-center gap-2">
                        <span
                          aria-hidden="true"
                          className={cn("size-1.5 rounded-full", online ? "bg-status-success" : "bg-status-idle")}
                        />
                        <h2 className="text-[12px] font-semibold uppercase tracking-[0.06em] text-muted-foreground md:text-[11px]">
                          {online ? "Available" : "Offline"}
                        </h2>
                        <span className="text-[12px] font-medium tabular-nums text-muted-foreground md:text-[11px]">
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
                            onOpenBesideTerminal={onOpenBesideTerminal}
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
            className="min-w-0 rounded-xl border border-border bg-panel p-4 shadow-elevation-1 xl:sticky xl:top-6"
          >
            <h2 className="mb-2 flex items-center gap-2 text-[15px] font-semibold tracking-[-0.01em] text-foreground">
              <ScreenShare aria-hidden="true" className="size-4 shrink-0 text-muted-foreground" />
              <span className="truncate">This Computer (Host)</span>
            </h2>
            <RemoteDesktopHostSection embedded />
          </section>
        </div>
      </div>

      <Dialog open={directOpen} onOpenChange={setDirectOpen}>
        <DialogContent
          data-testid="rd-direct-connect-dialog"
          closeDisabled={directBusy}
          className="w-[calc(100vw-2rem)] max-w-[430px] gap-5 border-border bg-popover p-5 shadow-elevation-4 sm:p-6"
        >
          <div className="flex items-start gap-3 pr-7">
            <span className="flex size-9 shrink-0 items-center justify-center rounded-lg border border-border/70 bg-background/70 text-foreground">
              <PlugZap aria-hidden="true" className="size-4" />
            </span>
            <div className="min-w-0 space-y-1">
              <DialogTitle className="text-[15px] font-semibold leading-snug tracking-[-0.01em] text-foreground">
                Direct connect
              </DialogTitle>
              <DialogDescription className="text-pretty text-[12.5px] leading-relaxed text-muted-foreground">
                Pair with a computer using its address and one-time 6-digit PIN.
              </DialogDescription>
            </div>
          </div>
          <form
            className="flex flex-col gap-3.5"
            onSubmit={(event) => {
              event.preventDefault();
              if (!directBusy) void submitDirectConnect();
            }}
          >
            <label className="block space-y-1.5">
              <span className="block text-[12px] font-medium text-foreground">Host or relay address</span>
              <Input
                aria-label="Host address"
                value={directOrigin}
                onChange={(event) => setDirectOrigin(event.target.value)}
                placeholder="https://relay.ferryx.dev"
                className="h-9 bg-background/70 text-[13px] md:h-8 md:text-[12.5px]"
              />
            </label>
            <label className="block space-y-1.5">
              <span className="block text-[12px] font-medium text-foreground">6-digit PIN</span>
              <Input
                aria-label="Pairing PIN"
                value={directPin}
                onChange={(event) => setDirectPin(event.target.value)}
                placeholder="123456"
                inputMode="numeric"
                autoComplete="one-time-code"
                className="h-9 bg-background/70 font-mono text-[14px] tracking-[0.22em] tabular-nums placeholder:tracking-[0.22em] md:h-8 md:text-[13.5px]"
              />
            </label>
            <label className="block space-y-1.5">
              <span className="block text-[12px] font-medium text-foreground">Display name (optional)</span>
              <Input
                aria-label="Display name"
                value={directLabel}
                onChange={(event) => setDirectLabel(event.target.value)}
                placeholder="Studio Mac"
                className="h-9 bg-background/70 text-[13px] md:h-8 md:text-[12.5px]"
              />
            </label>
            {directError ? (
              <p
                role="alert"
                className="rounded-md border border-destructive/30 bg-destructive/10 px-3 py-2 text-[12px] leading-snug text-destructive"
              >
                {directError}
              </p>
            ) : null}
            <div className="mt-1 flex items-center justify-end gap-2 border-t border-border/60 pt-4">
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="h-9 px-3.5 text-[12.5px] md:h-8 md:px-3 md:text-[12px]"
                disabled={directBusy}
                onClick={() => setDirectOpen(false)}
              >
                Cancel
              </Button>
              <Button
                type="submit"
                size="sm"
                className="h-9 px-3.5 text-[12.5px] md:h-8 md:px-3 md:text-[12px]"
                disabled={directBusy}
              >
                Pair &amp; connect
              </Button>
            </div>
          </form>
        </DialogContent>
      </Dialog>

      <Dialog open={wakeTarget !== null} onOpenChange={(open) => { if (!open) setWakeTarget(null); }}>
        <DialogContent
          data-testid="rd-wake-dialog"
          closeDisabled={wakeBusy}
          className="w-[calc(100vw-2rem)] max-w-[430px] gap-5 border-border bg-popover p-5 shadow-elevation-4 sm:p-6"
        >
          <div className="flex items-start gap-3 pr-7">
            <span className="flex size-9 shrink-0 items-center justify-center rounded-lg border border-border/70 bg-background/70 text-foreground">
              <Moon aria-hidden="true" className="size-4" />
            </span>
            <div className="min-w-0 space-y-1">
              <DialogTitle className="truncate text-[15px] font-semibold leading-snug tracking-[-0.01em] text-foreground">
                Wake {wakeTarget?.displayName ?? wakeTarget?.name ?? "computer"}
              </DialogTitle>
              <DialogDescription className="text-pretty text-[12.5px] leading-relaxed text-muted-foreground">
                Enter this computer&apos;s MAC address to send a Wake-on-LAN magic packet.
              </DialogDescription>
            </div>
          </div>
          <form
            className="flex flex-col gap-3.5"
            onSubmit={(event) => {
              event.preventDefault();
              if (wakeTarget && wakeMacDraft.trim() && !wakeBusy) {
                void triggerWake(wakeTarget, wakeMacDraft);
              }
            }}
          >
            <label className="block space-y-1.5">
              <span className="block text-[12px] font-medium text-foreground">MAC address</span>
              <Input
                aria-label="MAC address"
                value={wakeMacDraft}
                onChange={(event) => setWakeMacDraft(event.target.value)}
                placeholder="AA:BB:CC:DD:EE:FF"
                autoCapitalize="characters"
                spellCheck={false}
                className="h-9 bg-background/70 font-mono text-[13px] tracking-[0.06em] md:h-8 md:text-[12.5px]"
              />
            </label>
            {wakeStatus?.tone === "error" ? (
              <p
                role="alert"
                className="rounded-md border border-destructive/30 bg-destructive/10 px-3 py-2 text-[12px] leading-snug text-destructive"
              >
                {wakeStatus.text}
              </p>
            ) : null}
            <div className="mt-1 flex items-center justify-end gap-2 border-t border-border/60 pt-4">
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="h-9 px-3.5 text-[12.5px] md:h-8 md:px-3 md:text-[12px]"
                disabled={wakeBusy}
                onClick={() => setWakeTarget(null)}
              >
                Cancel
              </Button>
              <Button
                type="submit"
                size="sm"
                className="h-9 px-3.5 text-[12.5px] md:h-8 md:px-3 md:text-[12px]"
                disabled={wakeBusy || !wakeMacDraft.trim()}
              >
                Send Wake packet
              </Button>
            </div>
          </form>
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
        className="flex h-11 min-w-0 shrink-0 items-center gap-1 overflow-x-auto border-b border-border bg-card px-2 md:h-titlebar"
      >
        <button
          type="button"
          role="tab"
          aria-selected={selectedId === null}
          onClick={() => onSelectHost(null)}
          className={cn(
            "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-md border px-3 text-[12.5px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-7 md:px-2.5 md:text-[12px]",
            selectedId === null
              ? "border-border/80 bg-accent text-foreground shadow-elevation-1"
              : "border-transparent text-muted-foreground hover:bg-surface-hover hover:text-foreground",
          )}
        >
          <LayoutGrid aria-hidden="true" className="size-3.5 shrink-0" />
          Computers
        </button>

        {sessions.length > 0 ? (
          <span aria-hidden="true" className="mx-1 h-4 w-px shrink-0 bg-border/80" />
        ) : null}

        {sessions.map((session) => {
          const selected = session.hostId === selectedId;
          const name = session.label || session.hostId;
          const tabIconClass = cn(
            "inline-flex size-9 shrink-0 items-center justify-center rounded text-muted-foreground transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:size-6",
            selected
              ? "hover:bg-background/70 hover:text-foreground"
              : "hover:bg-surface-hover hover:text-foreground",
          );
          return (
            <span
              key={session.hostId}
              className={cn(
                "flex h-[38px] shrink-0 items-center gap-0.5 rounded-md border pl-2.5 pr-0.5 transition-colors md:h-7 md:gap-1 md:pr-1",
                selected
                  ? "border-border/80 bg-accent text-foreground shadow-elevation-1"
                  : "border-transparent text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              )}
            >
              <span
                aria-hidden="true"
                className={cn("mr-1 size-1.5 shrink-0 rounded-full md:mr-0.5", tabStatusDotClass(session.status))}
              />
              <button
                type="button"
                role="tab"
                aria-selected={selected}
                data-testid={`rd-tab-${session.hostId}`}
                data-rd-tab-status={session.status}
                onClick={() => onSelectHost(session.hostId)}
                className="inline-flex h-9 max-w-[160px] items-center truncate rounded px-0.5 text-[12.5px] font-medium focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-full md:max-w-[180px] md:text-[12px]"
              >
                {name}
              </button>
              {onOpenBesideTerminal ? (
                <button
                  type="button"
                  aria-label={`Open ${name} beside terminal`}
                  title={`Open ${name} beside terminal`}
                  data-testid={`rd-tab-open-beside-${session.hostId}`}
                  onClick={() => onOpenBesideTerminal(session.hostId)}
                  className={tabIconClass}
                >
                  <PanelRight aria-hidden="true" className="size-3.5 md:size-3" />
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
                className={tabIconClass}
              >
                <Maximize2 aria-hidden="true" className="size-3.5 md:size-3" />
              </button>
              <button
                type="button"
                aria-label={`Disconnect ${name}`}
                title={`Disconnect ${name}`}
                data-testid={`rd-tab-close-${session.hostId}`}
                onClick={() => {
                  if (selected) onSelectHost(null);
                  void remoteDesktopStore.disconnect(session.hostId);
                }}
                className="inline-flex size-9 shrink-0 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-destructive/15 hover:text-destructive focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:size-6"
              >
                <X aria-hidden="true" className="size-3.5 md:size-3" />
              </button>
            </span>
          );
        })}
      </div>

      <div className="relative min-h-0 min-w-0 flex-1">
        {selectedId === null ? (
          <ComputerLibrary
            onSelectHost={onSelectHost}
            onOpenBesideTerminal={onOpenBesideTerminal}
          />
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
