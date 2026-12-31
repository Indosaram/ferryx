import { useMemo, useState, useSyncExternalStore } from "react";
import { LayoutGrid, Maximize2, Monitor, Moon, PanelRight, ScreenShare, Search, X } from "lucide-react";

import { cn } from "../../lib/cn";
import { rdWakeOnLan } from "../../lib/remoteDesktop";
import { loadRdHostMacs, saveRdHostMac } from "../../lib/remoteDesktopPrefs";
import { toIpcError } from "../../lib/tauri";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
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
import { ErrorNote } from "../ui/ErrorNote";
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
  const [hostMacs, setHostMacs] = useState<Record<string, string>>(() => loadRdHostMacs());
  const [wakeTarget, setWakeTarget] = useState<HostEndpoint | null>(null);
  const [wakeMacDraft, setWakeMacDraft] = useState("");
  const [wakeBusy, setWakeBusy] = useState(false);
  const [wakeStatus, setWakeStatus] = useState<{ tone: "info"; text: string } | { tone: "error"; error: PlainError } | null>(null);
  const { hosts: sshHosts } = useSshHosts();
  const hosts = mergeSshHostsForRemoteDesktop(selectHostList(inventory), sshHosts);
  const filtered = hosts.filter((host) => (!availableOnly || host.online) &&
    `${host.displayName ?? host.name} ${host.address}`.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase()));
  const hasFilters = Boolean(query.trim()) || availableOnly;

  const triggerWake = async (target: HostEndpoint, mac: string) => {
    setWakeBusy(true);
    setWakeStatus(null);
    const targetName = target.displayName ?? target.name;
    try {
      await rdWakeOnLan(mac);
      setHostMacs(saveRdHostMac(target.hostId, mac));
      setWakeTarget(null);
      setWakeStatus({
        tone: "info",
        text: tr(`Sent Wake-on-LAN packet to ${targetName}.`, `${targetName}에 Wake-on-LAN 패킷을 보냈습니다.`),
      });
    } catch (err: unknown) {
      setWakeStatus({
        tone: "error",
        error: plainError(toIpcError(err), tr("Couldn't send the Wake-on-LAN packet.", "Wake-on-LAN 패킷을 보내지 못했습니다.")),
      });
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
              <div className="flex min-w-0 items-center gap-2.5">
                <h1 className="text-[24px] font-semibold leading-tight tracking-[-0.02em] text-foreground">
                  {tr("Computers", "컴퓨터")}
                </h1>
                <span
                  aria-label={tr(
                    `${filtered.length} ${filtered.length === 1 ? "computer" : "computers"}`,
                    `컴퓨터 ${filtered.length}대`,
                  )}
                  className="inline-flex h-5 min-w-5 shrink-0 items-center justify-center rounded-full border border-border bg-panel px-2 text-[12px] font-medium tabular-nums text-muted-foreground md:text-[11px]"
                >
                  {filtered.length}
                </span>
              </div>
              <p className="max-w-[62ch] text-pretty text-[12.5px] leading-relaxed text-muted-foreground">
                {tr(
                  "Connect to paired or SSH-reachable desktops, or share this machine with your devices.",
                  "연결된 컴퓨터나 SSH로 접속할 수 있는 데스크톱에 연결하거나, 이 컴퓨터를 다른 기기와 공유하세요.",
                )}
              </p>
            </header>

            {wakeStatus ? (
              wakeStatus.tone === "error" ? (
                <ErrorNote
                  error={wakeStatus.error}
                  data-testid="rd-wake-status"
                  className="rounded-lg border border-destructive/30 bg-destructive/10 px-3 py-2 text-[12.5px] leading-snug md:text-[12px]"
                />
              ) : (
                <p
                  role="status"
                  data-testid="rd-wake-status"
                  className="break-words rounded-lg border border-border bg-panel px-3 py-2 text-[12.5px] leading-snug text-foreground md:text-[12px]"
                >
                  {wakeStatus.text}
                </p>
              )
            ) : null}

            <div className="flex flex-wrap items-center gap-2">
              <div className="relative min-w-0 flex-1 basis-[170px]">
                <Search aria-hidden="true" className="pointer-events-none absolute left-2.5 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground" />
                <Input
                  type="search"
                  aria-label={tr("Search computers", "컴퓨터 검색")}
                  placeholder={tr("Search computers by name or address…", "이름 또는 주소로 컴퓨터 검색…")}
                  value={query}
                  onChange={(event) => setQuery(event.target.value)}
                  className="h-9 bg-panel pl-8 pr-9 text-[13px] md:h-8 md:pr-8 md:text-[12.5px]"
                />
                {query ? (
                  <button
                    type="button"
                    aria-label={tr("Clear search", "검색어 지우기")}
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
                {tr("Available only", "연결 가능한 컴퓨터만")}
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
                    {hosts.length === 0
                      ? tr("No paired computers yet", "연결된 컴퓨터가 아직 없습니다")
                      : tr("No computers match these filters", "필터와 일치하는 컴퓨터가 없습니다")}
                  </p>
                  <p className="mx-auto max-w-md text-pretty text-[12.5px] leading-relaxed text-muted-foreground">
                    {hosts.length === 0
                      ? tr(
                          "Sign in with your Ferryx account on both computers, or add an SSH host in Settings > Remote.",
                          "두 컴퓨터에서 Ferryx 계정에 로그인하거나 설정 > 원격에서 SSH 호스트를 추가하세요.",
                        )
                      : query.trim() && availableOnly
                        ? tr(
                            `No online computers match “${query.trim()}”. Clear your search or include offline machines.`,
                            `“${query.trim()}”와 일치하는 온라인 컴퓨터가 없습니다. 검색어를 지우거나 오프라인 컴퓨터를 포함해 보세요.`,
                          )
                        : query.trim()
                          ? tr(
                              `No computers match “${query.trim()}”. Try another name or address, or reset your search.`,
                              `“${query.trim()}”와 일치하는 컴퓨터가 없습니다. 다른 이름이나 주소를 입력하거나 검색을 초기화하세요.`,
                            )
                          : tr(
                              "All paired computers are currently offline. Show offline computers to view or wake them.",
                              "연결된 컴퓨터가 모두 오프라인입니다. 오프라인 컴퓨터를 표시해 확인하거나 깨워 보세요.",
                            )}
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
                    {tr("Reset filters", "필터 초기화")}
                  </Button>
                ) : null}
              </div>
            ) : (
              <div className="space-y-6">
                {[true, false].map((online) => {
                  const group = filtered.filter((host) => host.online === online);
                  return group.length ? (
                    <section
                      key={String(online)}
                      aria-label={online ? tr("Available computers", "사용 가능한 컴퓨터") : tr("Offline computers", "오프라인 컴퓨터")}
                      className="min-w-0 space-y-2.5"
                    >
                      <div className="flex items-center gap-2">
                        <span
                          aria-hidden="true"
                          className={cn("size-1.5 rounded-full", online ? "bg-status-success" : "bg-status-idle")}
                        />
                        <h2 className="text-[12px] font-semibold uppercase tracking-[0.06em] text-muted-foreground md:text-[11px]">
                          {online ? tr("Available", "사용 가능") : tr("Offline", "오프라인")}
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
            aria-label={tr("This Computer (Host)", "이 컴퓨터 (호스트)")}
            className="min-w-0 rounded-xl border border-border bg-panel p-4 shadow-elevation-1 xl:sticky xl:top-6"
          >
            <h2 className="mb-2 flex items-center gap-2 text-[15px] font-semibold tracking-[-0.01em] text-foreground">
              <ScreenShare aria-hidden="true" className="size-4 shrink-0 text-muted-foreground" />
              <span className="truncate">{tr("This Computer (Host)", "이 컴퓨터 (호스트)")}</span>
            </h2>
            <RemoteDesktopHostSection embedded />
          </section>
        </div>
      </div>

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
                {tr(
                  `Wake ${wakeTarget?.displayName ?? wakeTarget?.name ?? "computer"}`,
                  `${wakeTarget?.displayName ?? wakeTarget?.name ?? "컴퓨터"} 깨우기`,
                )}
              </DialogTitle>
              <DialogDescription className="text-pretty text-[12.5px] leading-relaxed text-muted-foreground">
                {tr(
                  "Enter this computer's MAC address to send a Wake-on-LAN magic packet.",
                  "Wake-on-LAN 매직 패킷을 보내려면 이 컴퓨터의 MAC 주소를 입력하세요.",
                )}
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
              <span className="block text-[12px] font-medium text-foreground">{tr("MAC address", "MAC 주소")}</span>
              <Input
                aria-label={tr("MAC address", "MAC 주소")}
                value={wakeMacDraft}
                onChange={(event) => setWakeMacDraft(event.target.value)}
                placeholder="AA:BB:CC:DD:EE:FF"
                autoCapitalize="characters"
                spellCheck={false}
                className="h-9 bg-background/70 font-mono text-[13px] tracking-[0.06em] md:h-8 md:text-[12.5px]"
              />
            </label>
            {wakeStatus?.tone === "error" ? (
              <ErrorNote
                error={wakeStatus.error}
                className="rounded-md border border-destructive/30 bg-destructive/10 px-3 py-2 text-[12px] leading-snug"
              />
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
                {tr("Cancel", "취소")}
              </Button>
              <Button
                type="submit"
                size="sm"
                className="h-9 px-3.5 text-[12.5px] md:h-8 md:px-3 md:text-[12px]"
                disabled={wakeBusy || !wakeMacDraft.trim()}
              >
                {tr("Send Wake packet", "깨우기 패킷 보내기")}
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
      aria-label={tr("Remote desktop", "원격 데스크톱")}
      hidden={!active}
      className={cn(
        "h-full min-w-0 flex-1 flex-col overflow-hidden",
        selectedId === null ? "bg-background" : "bg-transparent",
        active ? "flex" : "hidden",
      )}
    >
      <div
        role="tablist"
        aria-label={tr("Remote desktop hosts", "원격 데스크톱 컴퓨터")}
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
          {tr("Computers", "컴퓨터")}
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
                className="inline-flex h-9 max-w-[160px] items-center gap-1 rounded px-0.5 text-[12.5px] font-medium focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring md:h-full md:max-w-[180px] md:text-[12px]"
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
                  aria-label={tr(`Open ${name} beside terminal`, `터미널 옆에 ${name} 열기`)}
                  title={tr(`Open ${name} beside terminal`, `터미널 옆에 ${name} 열기`)}
                  data-testid={`rd-tab-open-beside-${session.hostId}`}
                  onClick={() => onOpenBesideTerminal(session.hostId)}
                  className={tabIconClass}
                >
                  <PanelRight aria-hidden="true" className="size-3.5 md:size-3" />
                </button>
              ) : null}
              <button
                type="button"
                aria-label={tr(`Open ${name} in fullscreen`, `전체 화면으로 ${name} 열기`)}
                title={tr(`Open ${name} in fullscreen`, `전체 화면으로 ${name} 열기`)}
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
                aria-label={tr(`Disconnect ${name}`, `${name} 연결 끊기`)}
                title={tr(`Disconnect ${name}`, `${name} 연결 끊기`)}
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
                autoFocus={selected && active}
              />
            </div>
          );
        })}
      </div>
    </section>
  );
}
