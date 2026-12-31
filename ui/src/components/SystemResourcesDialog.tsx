import {
  Suspense,
  lazy,
  memo,
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import {
  Activity,
  AlertCircle,
  ArrowUpCircle,
  ChevronDown,
  ChevronRight,
  Cloud,
  Cpu,
  FolderGit2,
  Info,
  Laptop,
  Layers,
  LoaderCircle,
  RefreshCw,
  Search,
  Server,
  Shield,
  Terminal,
  UserRound,
  X,
} from "lucide-react";

import {
  PLACEMENT_REJECT_LABEL,
  RESOURCE_SAMPLE_INTERVAL_MS,
  SSH_RESOURCE_SAMPLE_INTERVAL_MS,
  appendHistory,
  buildSessionProcessTree,
  displaySafeText,
  fetchPairedProcesses,
  fetchPairedResources,
  fetchSshProcesses,
  fetchSshResources,
  fetchSystemProcesses,
  fetchSystemResources,
  filterAndSortProcesses,
  formatBytes,
  formatDuration,
  formatPercent,
  formatProcessKillError,
  formatScore,
  groupSessionsByWorktree,
  killPairedProcess,
  killSshProcess,
  killSystemProcess,
  placementMetrics,
  resourceHosts,
  sortProcesses,
  unavailableLabel,
  usageRatio,
  type CloudPoolLease,
  type HostResourceSnapshot,
  type MemoryPressureLevel,
  type PairedProcessListResult,
  type PairedResourceResult,
  type PlacementMetrics,
  type ProcessResourceInfo,
  type ProcessResourceUsage,
  type ResourceHistory,
  type ResourceSort,
  type SessionResourceUsage,
} from "../lib/systemResources";
import {
  PROVIDER_LABEL,
  useFleetAccountToggles,
  type AgentAccountProfile,
  type FleetToggleSummary,
  type HostAccountToggle,
} from "../lib/agentAccounts";
import { closeTerminal } from "../lib/tauri";
import { listSshHosts, type SshHost } from "../lib/sshHosts";
import { isTailscaleProvisioned, useTailscaleTargetsByHost } from "../lib/tailscaleDiscovery";
import { groupMachines, type MachineGroup } from "../lib/machineGroups";
import { remoteHostStore, type HostEndpoint } from "../state/remoteHostStore";
import { cn } from "../lib/cn";
import { isSupervisorConnectionFailure } from "../lib/supervisorConnection";
import { errorDetail, plainError, userFacingError, type PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { SupervisorReconnecting } from "./supervisorPanel/SupervisorReconnecting";
import { ErrorNote } from "./ui/ErrorNote";
import { StatusDot } from "./ui/StatusDot";
import { floatingSurface } from "../lib/surface";
import { IconButton } from "./ui/IconButton";
import { Switch } from "./ui/switch";

// Recharts stays out of the initial bundle: it loads the first time a history view is opened.
const ResourceHistoryChart = lazy(() => import("./charts/ResourceHistoryChart"));
const HISTORY_CHART_HEIGHT = 140;

const LOCAL_KEY = "local";
/** SSH samples share the pane with paired ones, so their keys are namespaced apart. */
const SSH_KEY_PREFIX = "ssh:";
const PROCESS_INITIAL_VISIBLE_LIMIT = 150;

type MachineOrigin = "local" | "paired" | "ssh";
type MachineStatus = "sampled" | "loading" | "unreachable" | "update-required" | "repair-required" | "error";

type ProcessKillTarget = {
  readonly machineKey: string;
  readonly machineTitle: string;
  readonly origin: MachineOrigin;
  readonly pairedTarget?: { readonly hostId: string; readonly generation: string } | null;
  readonly sshHostId?: string | null;
  readonly process: ProcessResourceInfo;
};

/**
 * These hosts answer the same way until someone updates or re-adds them, so ask less often, but keep
 * asking: the panel recovers on its own once they do.
 */
function awaitsUserFix(result: PairedResourceResult | PairedProcessListResult): boolean {
  return result.status === "update-required" || result.status === "repair-required";
}

/** Keeps Tab and Shift+Tab inside a confirmation: focus wraps around its enabled buttons. */
function wrapTabWithin(event: KeyboardEvent, container: HTMLElement) {
  const buttons = Array.from(container.querySelectorAll<HTMLButtonElement>("button:not([disabled])"));
  const index = buttons.findIndex((button) => button === document.activeElement);
  const next = event.shiftKey ? (index <= 0 ? buttons.length - 1 : index - 1) : (index + 1) % buttons.length;
  event.preventDefault();
  (buttons[next] ?? container).focus();
}

type MachineEntry = {
  readonly machineKey: string;
  readonly title: string;
  readonly origin: MachineOrigin;
  readonly status: MachineStatus;
  readonly snapshot: HostResourceSnapshot | null;
  readonly history: ResourceHistory | undefined;
  readonly notice: string | null;
  readonly onKill: ((session: SessionResourceUsage) => void) | null;
  readonly placement: PlacementMetrics | null;
  /** SSH logins that reach this machine besides the one it is sampled through. */
  readonly sshAliasLabels: readonly string[];
  readonly pairedTarget?: { readonly hostId: string; readonly generation: string } | null;
  readonly sshHostId?: string | null;
};

const ORIGIN_LABEL: Record<MachineOrigin, string> = {
  local: "Local",
  paired: "Paired",
  ssh: "SSH",
};

const KNOWN_PROCESS_KILL_CODES: ReadonlySet<string> = new Set([
  "PROCESS_PROTECTED",
  "PROCESS_NOT_FOUND",
  "PROCESS_IDENTITY_MISMATCH",
  "PERMISSION_DENIED",
  "FORBIDDEN",
  "UNAUTHORIZED",
  "TOKEN_EXPIRED",
  "STALE_GENERATION",
  "UNSUPPORTED",
  "DAEMON_UPGRADE_REQUIRED",
  "PAIRED_HOST_CAPABILITY_UNAVAILABLE",
  "REPAIR_REQUIRED",
  "INVALID_REQUEST",
  "INVALID_ARGUMENT",
  "HOST_UNAVAILABLE",
  "TIMEOUT",
  "MACHINE_SERVICE_UNAVAILABLE",
  "STREAM_CLOSED",
  "SOCKET_CLOSED",
  "TUNNEL_CLOSED",
  "TRANSPORT_ERROR",
  "EOF",
]);

function plainProcessKillError(cause: unknown): PlainError {
  const code = cause && typeof cause === "object" && "code" in cause
    ? (cause as { code?: unknown }).code
    : null;
  if (typeof code === "string" && KNOWN_PROCESS_KILL_CODES.has(code)) {
    return { text: formatProcessKillError(cause), detail: errorDetail(cause) };
  }
  return plainError(cause, tr("Couldn't stop that process.", "프로세스를 종료하지 못했습니다."));
}

function formatCpu(percent: number | null | undefined): string {
  return percent === null || percent === undefined || !Number.isFinite(percent)
    ? "—"
    : `${percent.toFixed(1)}%`;
}

function hostLabel(host: HostEndpoint): string {
  return host.displayName?.trim() || host.name;
}

function meterFillClass(ratio: number | null): string {
  if (ratio === null) return "bg-muted-foreground/40";
  if (ratio >= 0.9) return "bg-destructive";
  if (ratio >= 0.7) return "bg-status-warning";
  return "bg-status-success";
}

function Meter({
  label,
  detail,
  ratio,
  hint,
}: {
  label: string;
  detail: string;
  ratio: number | null;
  /** Secondary diagnostic shown only as a tooltip. */
  hint?: string;
}) {
  const clamped = ratio === null ? 0 : Math.min(100, Math.max(0, Math.round(ratio * 100)));
  return (
    <div className="px-4 py-2.5">
      <div className="flex items-baseline justify-between gap-2">
        <span className="flex items-center gap-1 text-[10.5px] font-medium text-muted-foreground">
          {label}
          {hint ? (
            <span title={hint} aria-label={hint} role="img" data-testid={`meter-hint-${label.toLowerCase()}`}>
              <Info aria-hidden="true" className="size-3 text-muted-foreground/70" />
            </span>
          ) : null}
        </span>
        <span className="text-[13px] font-semibold tabular-nums text-foreground">
          {ratio === null ? "—" : `${clamped}%`}
        </span>
      </div>
      <div className="mt-1.5 h-1.5 overflow-hidden rounded-full bg-muted">
        <div
          className={cn(
            "h-full w-full origin-left rounded-full transition-transform duration-base ease-out-expo motion-reduce:transition-none",
            meterFillClass(ratio),
          )}
          style={{ transform: `scaleX(${clamped / 100})` }}
          data-testid={`meter-${label.toLowerCase().replace(/\s+/g, "-")}`}
        />
      </div>
      <div className="mt-1 truncate text-[10.5px] tabular-nums text-muted-foreground">{detail}</div>
    </div>
  );
}

function Sparkline({
  label,
  samples,
  valueText,
  tone,
}: {
  label: string;
  samples: readonly (number | null)[];
  valueText?: string;
  tone: "cpu" | "memory";
}) {
  const width = 52;
  const height = 16;
  const step = samples.length > 1 ? width / (samples.length - 1) : 0;
  const runs: string[] = [];
  let current: string[] = [];
  samples.forEach((sample, index) => {
    if (sample === null) {
      if (current.length > 0) runs.push(current.join(" "));
      current = [];
      return;
    }
    const y = height - Math.min(1, Math.max(0, sample)) * (height - 2) - 1;
    if (samples.length === 1) {
      runs.push(`0.0,${y.toFixed(1)} ${width.toFixed(1)},${y.toFixed(1)}`);
      return;
    }
    current.push(`${(index * step).toFixed(1)},${y.toFixed(1)}`);
  });
  if (current.length > 0) runs.push(current.join(" "));
  return (
    <span className="inline-flex items-center gap-1.5" title={`${label} history`}>
      <span className="text-[10px] font-medium text-muted-foreground">{label}</span>
      <svg
        width={width}
        height={height}
        viewBox={`0 0 ${width} ${height}`}
        aria-hidden="true"
        data-testid={`sparkline-${label.toLowerCase()}`}
      >
        {runs.map((points) => (
          <polyline
            key={points}
            points={points.includes(" ") ? points : `${points} ${points}`}
            fill="none"
            strokeWidth={1.25}
            strokeLinecap="round"
            strokeLinejoin="round"
            className={tone === "cpu" ? "stroke-status-working" : "stroke-status-success"}
          />
        ))}
      </svg>
      {valueText ? (
        <span className="w-8 text-right text-[11px] font-medium tabular-nums text-foreground">
          {valueText}
        </span>
      ) : null}
    </span>
  );
}

function MachineStatusDot({ status }: { status: MachineStatus }) {
  if (status === "sampled") {
    return <span aria-hidden="true" className="size-2 shrink-0 rounded-full bg-status-success" />;
  }
  if (status === "update-required" || status === "repair-required") {
    return <span aria-hidden="true" className="size-2 shrink-0 rounded-full bg-status-warning" />;
  }
  if (status === "loading") {
    return <span aria-hidden="true" className="size-2 shrink-0 rounded-full bg-status-idle" />;
  }
  return <StatusDot state="stale" />;
}

function MachineStatusPill({ status }: { status: MachineStatus }) {
  if (status === "sampled") return null;
  if (status === "update-required") {
    return (
      <span className="shrink-0 rounded-xs bg-status-warning-container px-1.5 py-0.5 text-[10px] font-medium text-status-warning-on">
        Update needed
      </span>
    );
  }
  if (status === "repair-required") {
    return (
      <span className="shrink-0 rounded-xs bg-status-warning-container px-1.5 py-0.5 text-[10px] font-medium text-status-warning-on">
        Re-pair needed
      </span>
    );
  }
  if (status === "loading") {
    return (
      <span className="shrink-0 rounded-xs bg-status-idle-container px-1.5 py-0.5 text-[10px] font-medium text-status-idle-on">
        Reading
      </span>
    );
  }
  return (
    <span className="shrink-0 rounded-xs bg-status-idle-container px-1.5 py-0.5 text-[10px] font-medium text-status-idle-on">
      Offline
    </span>
  );
}

type PillTone = "success" | "warning" | "critical" | "idle" | "working";

const PILL_TONE: Record<PillTone, string> = {
  success: "bg-status-success-container text-status-success-on",
  warning: "bg-status-warning-container text-status-warning-on",
  critical: "bg-destructive/10 text-destructive",
  idle: "bg-status-idle-container text-status-idle-on",
  working: "bg-status-working-container text-status-working-on",
};

function Pill({ tone, children, title, testId }: { tone: PillTone; children: ReactNode; title?: string; testId?: string }) {
  return (
    <span
      title={title}
      data-testid={testId}
      className={cn("inline-flex shrink-0 items-center rounded-xs px-1.5 py-0.5 text-[10px] font-medium leading-none", PILL_TONE[tone])}
    >
      {children}
    </span>
  );
}

const PRESSURE_TONE: Record<MemoryPressureLevel | "Unavailable", PillTone> = {
  Nominal: "success",
  Warning: "warning",
  Critical: "critical",
  Unavailable: "idle",
};

function PlacementStat({ label, children }: { label: string; children: ReactNode }) {
  return (
    <span className="inline-flex items-baseline gap-1">
      <span className="text-muted-foreground">{label}</span>
      <span className="font-medium tabular-nums text-foreground">{children}</span>
    </span>
  );
}

function PlacementStrip({ placement, diskFreeBytes }: { placement: PlacementMetrics; diskFreeBytes: number | null }) {
  return (
    <div
      data-testid="resource-placement"
      className="flex flex-wrap items-center gap-x-4 gap-y-1.5 border-b border-border bg-background/40 px-4 py-2 text-[11px]"
    >
      <PlacementStat label="CPU idle">{formatPercent(placement.idleRatio)}</PlacementStat>
      <span className="inline-flex items-center gap-1">
        <span className="text-muted-foreground">Memory pressure</span>
        <Pill tone={PRESSURE_TONE[placement.memoryPressure]} testId="memory-pressure">
          {placement.memoryPressure}
        </Pill>
      </span>
      <PlacementStat label="Disk free">
        <span className={placement.diskBelowFloor === false ? undefined : "text-destructive"} data-testid="disk-vs-floor">
          {formatBytes(diskFreeBytes)} / floor {formatBytes(placement.diskFloorBytes)}
        </span>
      </PlacementStat>
      <PlacementStat label="Seats">
        <span data-testid="placement-seats">
          {placement.working} / {placement.seatCap}
        </span>
      </PlacementStat>
      <PlacementStat label="Score">
        <span data-testid="placement-score">{formatScore(placement.score)}</span>
      </PlacementStat>
      {placement.reject ? (
        <Pill tone={placement.reject === "STALE_SAMPLE" ? "idle" : "warning"} testId="placement-reject">
          {PLACEMENT_REJECT_LABEL[placement.reject]}
        </Pill>
      ) : null}
      {placement.heavyWindow ? (
        <Pill
          tone="working"
          testId="heavy-window"
          title="A heavy workload window is active: quiet windows are paused and these cores are held from placement."
        >
          Heavy window · {placement.heldCores} cores held
        </Pill>
      ) : null}
      {placement.stale ? (
        <Pill tone="idle" testId="stale-sample" title="Samples older than 90 s are not used for placement.">
          Stale · {Math.round(placement.ageMs / 1000)} s old
        </Pill>
      ) : null}
    </div>
  );
}

function HostAccountSwitches({
  hostId,
  hostTitle,
  accounts,
  enabledOn,
  isPending,
  onToggle,
}: {
  hostId: string;
  hostTitle: string;
  accounts: readonly AgentAccountProfile[];
  enabledOn: (hostId: string, profile: AgentAccountProfile) => boolean;
  isPending: (hostId: string, accountId: string) => boolean;
  onToggle: (hostIds: readonly string[], profile: AgentAccountProfile, enabled: boolean) => void;
}) {
  return (
    <div data-testid="host-account-switches" className="flex flex-wrap items-center gap-x-4 gap-y-2 border-b border-border bg-background/40 px-4 py-2">
      <span className="inline-flex items-center gap-1 text-[11px] font-medium text-muted-foreground">
        <UserRound aria-hidden="true" className="size-3.5" />
        Accounts
      </span>
      {accounts.map((profile) => (
        <label key={profile.id} className="inline-flex items-center gap-1.5 text-[11px] text-foreground">
          <Switch
            aria-label={`${profile.label} on ${hostTitle}`}
            checked={enabledOn(hostId, profile)}
            disabled={isPending(hostId, profile.id)}
            onCheckedChange={(checked) => onToggle([hostId], profile, checked)}
          />
          <span className="truncate">{profile.label}</span>
          <span className="text-muted-foreground">{PROVIDER_LABEL[profile.provider]}</span>
        </label>
      ))}
    </div>
  );
}

function FleetToggleSummaryBanner({
  summary,
  titleOf,
  onDismiss,
}: {
  summary: FleetToggleSummary;
  titleOf: (hostId: string) => string;
  onDismiss: () => void;
}) {
  return (
    <div role="alert" data-testid="fleet-toggle-summary" className="rounded-lg bg-status-warning-container px-3.5 py-2.5 text-xs text-status-warning-on">
      <div className="flex items-start gap-2">
        <AlertCircle aria-hidden="true" className="mt-0.5 size-3.5 shrink-0" />
        <div className="min-w-0 flex-1 space-y-1">
          <p className="font-medium">
            {summary.enabled
              ? tr(
                  `Enabling ${summary.accountId} failed on ${summary.failed.length} of ${summary.failed.length + summary.succeeded.length} hosts; only those hosts were reverted.`,
                  `컴퓨터 ${summary.failed.length + summary.succeeded.length}대 중 ${summary.failed.length}대에서 ${summary.accountId}을(를) 켜지 못해 해당 컴퓨터만 되돌렸습니다.`,
                )
              : tr(
                  `Disabling ${summary.accountId} failed on ${summary.failed.length} of ${summary.failed.length + summary.succeeded.length} hosts; only those hosts were reverted.`,
                  `컴퓨터 ${summary.failed.length + summary.succeeded.length}대 중 ${summary.failed.length}대에서 ${summary.accountId}을(를) 끄지 못해 해당 컴퓨터만 되돌렸습니다.`,
                )}
          </p>
          {summary.succeeded.length > 0 ? (
            <p data-testid="fleet-toggle-succeeded">
              {tr(
                `Updated: ${summary.succeeded.map(titleOf).join(", ")}`,
                `업데이트됨: ${summary.succeeded.map(titleOf).join(", ")}`,
              )}
            </p>
          ) : null}
          <ul className="space-y-0.5">
            {summary.failed.map((failure) => (
              <li key={failure.hostId} data-testid="fleet-toggle-failure" data-host-id={failure.hostId} data-code={failure.code}>
                {titleOf(failure.hostId)}: {userFacingError({ code: failure.code })}
              </li>
            ))}
          </ul>
        </div>
        <button
          type="button"
          onClick={onDismiss}
          className="min-h-6 shrink-0 rounded-sm px-1.5 text-[11px] font-medium hover:bg-surface-hover/40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          Dismiss
        </button>
      </div>
    </div>
  );
}

function CloudPoolSnapshot({ leases }: { leases: readonly CloudPoolLease[] }) {
  return (
    <section
      aria-label="Cloud host pool"
      data-testid="cloud-pool"
      className="rounded-xl border border-border bg-panel px-4 py-3 shadow-elevation-1"
    >
      <div className="flex items-center gap-2">
        <Cloud aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
        <h3 className="text-xs font-semibold text-foreground">Cloud host pool</h3>
        <span className="text-[11px] tabular-nums text-muted-foreground">
          {leases.length === 1
            ? tr("1 active cloud host · read-only", "활성 클라우드 호스트 1개 · 읽기 전용")
            : tr(`${leases.length} active cloud hosts · read-only`, `활성 클라우드 호스트 ${leases.length}개 · 읽기 전용`)}
        </span>
      </div>
      {leases.length === 0 ? (
        <p className="mt-1.5 text-[11px] text-muted-foreground">
          {tr("No cloud host is in use right now.", "지금 사용 중인 클라우드 호스트가 없습니다.")}
        </p>
      ) : (
        <ul className="mt-1.5 flex flex-wrap gap-1.5">
          {leases.map((lease) => (
            <li
              key={lease.leaseId}
              data-testid="cloud-pool-lease"
              className="rounded-md bg-muted px-2 py-1 text-[11px] text-foreground"
            >
              <span className="font-medium">{displaySafeText(lease.machine)}</span>
              {lease.taskId ? (
                <span className="text-muted-foreground"> · {displaySafeText(lease.taskId)}</span>
              ) : null}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

function SortButton({
  value,
  sort,
  onSort,
  children,
}: {
  value: ResourceSort;
  sort: ResourceSort;
  onSort: (value: ResourceSort) => void;
  children: string;
}) {
  const active = sort === value;
  return (
    <button
      type="button"
      aria-pressed={active}
      onClick={() => onSort(value)}
      className={cn(
        "min-h-6 rounded-sm px-2 text-[11px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
        active
          ? "bg-popover text-foreground shadow-elevation-1"
          : "text-muted-foreground hover:text-foreground",
      )}
    >
      {children}
    </button>
  );
}

const CPU_COL = "w-14 shrink-0 text-right";
const MEM_COL = "w-16 shrink-0 text-right sm:w-20";
const ACTION_COL = "flex w-6 shrink-0 justify-end";

function MachineRailItem({
  entry,
  selected,
  onSelect,
}: {
  entry: MachineEntry;
  selected: boolean;
  onSelect: () => void;
}) {
  const HardwareIcon = entry.origin === "local" ? Laptop : Server;
  const memRatio = entry.snapshot
    ? usageRatio(entry.snapshot.memoryUsedBytes, entry.snapshot.memoryTotalBytes)
    : null;
  const sessionCount = entry.snapshot?.sessions.length ?? 0;

  let summary: string;
  if (entry.snapshot) {
    summary = `CPU ${formatPercent(entry.snapshot.cpuUtilization)} · Mem ${formatPercent(memRatio)}`;
  } else if (entry.status === "loading") {
    summary = "Reading…";
  } else if (entry.status === "update-required") {
    summary = "Update needed";
  } else if (entry.status === "repair-required") {
    summary = "Re-pair needed";
  } else {
    summary = "Offline";
  }

  return (
    <button
      type="button"
      onClick={onSelect}
      aria-current={selected ? "true" : undefined}
      data-testid="resource-machine-nav-item"
      data-machine-key={entry.machineKey}
      className={cn(
        "flex w-full flex-col gap-0.5 rounded-lg px-2.5 py-2 text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
        selected
          ? "bg-accent text-foreground"
          : "text-muted-foreground hover:bg-surface-hover/50 hover:text-foreground",
      )}
    >
      <span className="flex w-full items-center gap-1.5">
        <MachineStatusDot status={entry.status} />
        <HardwareIcon aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
        <span className={cn("min-w-0 flex-1 truncate text-xs font-medium", selected ? "text-foreground" : "text-foreground/90")}>
          {entry.title}
        </span>
        {entry.snapshot ? (
          <span
            className="shrink-0 rounded-full bg-muted px-1.5 py-0.5 text-[10px] leading-none tabular-nums text-muted-foreground"
            title={`${sessionCount} ${sessionCount === 1 ? "session" : "sessions"}`}
          >
            {sessionCount}
          </span>
        ) : null}
      </span>
      <span className="block truncate pl-3.5 text-[10.5px] tabular-nums text-muted-foreground">
        {summary}
      </span>
    </button>
  );
}

const MachineSection = memo(function MachineSection({
  machineKey,
  title,
  origin,
  status,
  snapshot,
  history,
  notice,
  onKill,
  placement,
  sshAliasLabels,
  pairedTarget,
  sshHostId,
  sort,
  collapsed,
  onToggle,
  onKillProcess,
  processRefreshNonce,
  accountSwitches,
}: MachineEntry & {
  sort: ResourceSort;
  collapsed: ReadonlySet<string>;
  onToggle: (key: string) => void;
  onKillProcess: (target: ProcessKillTarget) => void;
  processRefreshNonce: number;
  accountSwitches?: ReactNode;
}) {
  const isCollapsed = collapsed.has(machineKey);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [activeTab, setActiveTab] = useState<"sessions" | "processes">("sessions");
  const [expandedSessions, setExpandedSessions] = useState<ReadonlySet<string>>(() => new Set());
  const [hostProcesses, setHostProcesses] = useState<PairedProcessListResult | null>(null);
  const [hostProcessesLoading, setHostProcessesLoading] = useState(false);
  const [sessionProcesses, setSessionProcesses] = useState<Readonly<Record<string, PairedProcessListResult>>>({});
  const [processQuery, setProcessQuery] = useState("");
  const [showAllProcesses, setShowAllProcesses] = useState(false);
  const historyId = useId();
  const hasSnapshot = snapshot !== null;
  const groups = useMemo(
    () => (snapshot ? groupSessionsByWorktree(snapshot.sessions, sort) : []),
    [snapshot, sort],
  );
  const topProcesses = useMemo(
    () => (snapshot?.topProcesses?.length ? sortProcesses(snapshot.topProcesses, sort) : []),
    [snapshot, sort],
  );
  const toggleSessionProcesses = useCallback((sessionId: string) => {
    setExpandedSessions((prev) => {
      const next = new Set(prev);
      if (next.has(sessionId)) next.delete(sessionId);
      else next.add(sessionId);
      return next;
    });
  }, []);

  const sampleProcessesOnce = useCallback(
    async (sessionId?: string): Promise<PairedProcessListResult> => {
      if (origin === "local") {
        try {
          const data = await fetchSystemProcesses(sessionId ?? null);
          if (!data || !Array.isArray(data.processes)) {
            return { status: "unreachable" };
          }
          return { status: "sampled", snapshot: data };
        } catch (cause) {
          const code =
            cause && typeof cause === "object" && "code" in cause
              ? (cause as { code?: unknown }).code
              : null;
          if (code === "DAEMON_UPGRADE_REQUIRED") return { status: "update-required" };
          if (code === "UNSUPPORTED") return { status: "unsupported" };
          return { status: "unreachable" };
        }
      }
      if (origin === "paired" && pairedTarget) {
        return await fetchPairedProcesses(pairedTarget, sessionId ?? null);
      }
      if (origin === "ssh" && sshHostId) {
        return await fetchSshProcesses({ id: sshHostId });
      }
      return { status: "unreachable" };
    },
    [origin, pairedTarget?.hostId, pairedTarget?.generation, sshHostId],
  );

  // Drop stale expanded session state once a session exits so background pollers cannot linger.
  const liveSessionIds = useMemo(
    () => new Set((snapshot?.sessions ?? []).map((entry) => entry.sessionId)),
    [snapshot],
  );
  useEffect(() => {
    setExpandedSessions((prev) => {
      let changed = false;
      for (const sid of prev) {
        if (!liveSessionIds.has(sid)) {
          changed = true;
          break;
        }
      }
      if (!changed) return prev;
      const next = new Set<string>();
      for (const sid of prev) {
        if (liveSessionIds.has(sid)) next.add(sid);
      }
      return next;
    });
    setSessionProcesses((prev) => {
      let changed = false;
      for (const sid of Object.keys(prev)) {
        if (!liveSessionIds.has(sid)) {
          changed = true;
          break;
        }
      }
      if (!changed) return prev;
      const next: Record<string, PairedProcessListResult> = {};
      for (const [sid, value] of Object.entries(prev)) {
        if (liveSessionIds.has(sid)) next[sid] = value;
      }
      return next;
    });
  }, [liveSessionIds]);

  const visibleExpandedSessionIds = useMemo(() => {
    if (!snapshot || expandedSessions.size === 0) return [] as string[];
    const ids: string[] = [];
    for (const session of snapshot.sessions) {
      if (!expandedSessions.has(session.sessionId)) continue;
      const groupKey = `${machineKey}\u0000${session.worktreePath ?? ""}`;
      if (collapsed.has(groupKey)) continue;
      ids.push(session.sessionId);
    }
    ids.sort();
    return ids;
  }, [snapshot, expandedSessions, machineKey, collapsed]);

  // Host-wide process polling runs only while Processes tab is open (or a visible SSH session is expanded).
  const needsHostProcessPoll =
    !isCollapsed &&
    hasSnapshot &&
    (activeTab === "processes" || (origin === "ssh" && visibleExpandedSessionIds.length > 0));

  useEffect(() => {
    if (!needsHostProcessPoll) return;
    let cancelled = false;
    let stopped = false;
    let inFlight = false;
    let timer: number | undefined;
    const intervalMs = origin === "ssh" ? SSH_RESOURCE_SAMPLE_INTERVAL_MS : RESOURCE_SAMPLE_INTERVAL_MS;
    const isHidden = () => typeof document !== "undefined" && document.hidden;
    const clear = () => {
      if (timer !== undefined) {
        window.clearTimeout(timer);
        timer = undefined;
      }
    };
    const poll = async () => {
      if (cancelled || stopped || inFlight || isHidden()) return;
      inFlight = true;
      setHostProcessesLoading(true);
      let result: PairedProcessListResult | null = null;
      try {
        result = await sampleProcessesOnce();
        if (!cancelled) setHostProcesses(result);
      } finally {
        inFlight = false;
        if (!cancelled) setHostProcessesLoading(false);
      }
      if (cancelled || isHidden()) return;
      if (result?.status === "unsupported") {
        stopped = true;
        return;
      }
      clear();
      timer = window.setTimeout(() => {
        timer = undefined;
        void poll();
      }, result && awaitsUserFix(result) ? SSH_RESOURCE_SAMPLE_INTERVAL_MS : intervalMs);
    };
    const onVisibilityChange = () => {
      if (cancelled || stopped) return;
      if (isHidden()) {
        clear();
        return;
      }
      if (timer === undefined && !inFlight) void poll();
    };
    if (!isHidden()) void poll();
    if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      cancelled = true;
      clear();
      setHostProcessesLoading(false);
      if (typeof document !== "undefined") document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [needsHostProcessPoll, origin, sampleProcessesOnce, processRefreshNonce]);

  // On-demand per-session process polling for visible expanded local/paired sessions.
  const expandedSessionKey = useMemo(
    () => visibleExpandedSessionIds.join("\u0000"),
    [visibleExpandedSessionIds],
  );
  const needsSessionProcessPoll =
    !isCollapsed &&
    hasSnapshot &&
    origin !== "ssh" &&
    activeTab === "sessions" &&
    expandedSessionKey !== "";

  useEffect(() => {
    if (!needsSessionProcessPoll) return;
    let cancelled = false;
    let stopped = false;
    let inFlight = false;
    let timer: number | undefined;
    const sessionIds = expandedSessionKey.split("\u0000");
    const isHidden = () => typeof document !== "undefined" && document.hidden;
    const clear = () => {
      if (timer !== undefined) {
        window.clearTimeout(timer);
        timer = undefined;
      }
    };
    const poll = async () => {
      if (cancelled || stopped || inFlight || isHidden()) return;
      inFlight = true;
      let results: PairedProcessListResult[] = [];
      try {
        const entries = await Promise.all(
          sessionIds.map(async (sid) => [sid, await sampleProcessesOnce(sid)] as const),
        );
        if (cancelled) return;
        results = entries.map(([, result]) => result);
        setSessionProcesses((prev) => {
          const next = { ...prev };
          for (const [sid, res] of entries) next[sid] = res;
          return next;
        });
      } finally {
        inFlight = false;
      }
      if (cancelled || isHidden()) return;
      if (results.every((result) => result.status === "unsupported")) {
        stopped = true;
        return;
      }
      const waiting = results.every((result) => result.status === "unsupported" || awaitsUserFix(result));
      clear();
      timer = window.setTimeout(() => {
        timer = undefined;
        void poll();
      }, waiting ? SSH_RESOURCE_SAMPLE_INTERVAL_MS : RESOURCE_SAMPLE_INTERVAL_MS);
    };
    const onVisibilityChange = () => {
      if (cancelled || stopped) return;
      if (isHidden()) {
        clear();
        return;
      }
      if (timer === undefined && !inFlight) void poll();
    };
    if (!isHidden()) void poll();
    if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      cancelled = true;
      clear();
      if (typeof document !== "undefined") document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [needsSessionProcessPoll, expandedSessionKey, sampleProcessesOnce, processRefreshNonce]);

  const requestProcessKill = useCallback(
    (process: ProcessResourceInfo) => {
      if (process.protected) return;
      onKillProcess({
        machineKey,
        machineTitle: title,
        origin,
        pairedTarget,
        sshHostId,
        process,
      });
    },
    [onKillProcess, machineKey, title, origin, pairedTarget, sshHostId],
  );

  const filteredProcesses = useMemo(() => {
    if (hostProcesses?.status !== "sampled") return [];
    return filterAndSortProcesses(hostProcesses.snapshot.processes, processQuery, sort);
  }, [hostProcesses, processQuery, sort]);

  const displayedProcesses = showAllProcesses
    ? filteredProcesses
    : filteredProcesses.slice(0, PROCESS_INITIAL_VISIBLE_LIMIT);

  const processTabCount =
    hostProcesses?.status === "sampled"
      ? hostProcesses.snapshot.totalCount
      : snapshot?.processCount ?? null;

  const renderProcessNotice = (result: PairedProcessListResult) => {
    if (result.status === "update-required") {
      return (
        <p className="flex items-center gap-2 px-4 py-3 text-xs text-muted-foreground" data-testid="process-list-notice">
          <ArrowUpCircle aria-hidden="true" className="size-3.5 shrink-0 text-status-warning" />
          <span>
            {origin === "local"
              ? tr(
                  "Restart or update the local Ferryx background service to inspect and terminate processes.",
                  "프로세스를 확인하고 종료하려면 이 컴퓨터의 Ferryx 백그라운드 서비스를 다시 시작하거나 업데이트하세요.",
                )
              : tr(
                  `Update Ferryx on ${title} to inspect and terminate processes.`,
                  `프로세스를 확인하고 종료하려면 ${title}의 Ferryx를 업데이트하세요.`,
                )}
          </span>
        </p>
      );
    }
    if (result.status === "repair-required") {
      return (
        <p className="flex items-center gap-2 px-4 py-3 text-xs text-muted-foreground" data-testid="process-list-notice">
          <Shield aria-hidden="true" className="size-3.5 shrink-0 text-status-warning" />
          <span>
            {tr(
              `${title} was added with a method Ferryx no longer supports. Add it again with your Ferryx account.`,
              `${title}은(는) Ferryx가 더 이상 지원하지 않는 방식으로 추가되었습니다. Ferryx 계정으로 다시 추가하세요.`,
            )}
          </span>
        </p>
      );
    }
    if (result.status === "unsupported") {
      return (
        <p className="flex items-center gap-2 px-4 py-3 text-xs text-muted-foreground" data-testid="process-list-notice">
          <AlertCircle aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
          <span>
            {tr(
              `Process inspection is not supported on ${title}.`,
              `${title}에서는 프로세스 확인을 지원하지 않습니다.`,
            )}
          </span>
        </p>
      );
    }
    return (
      <p className="flex items-center gap-2 px-4 py-3 text-xs text-muted-foreground" data-testid="process-list-notice">
        <AlertCircle aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
        <span>
          {tr(`Couldn't load processes for ${title}.`, `${title}의 프로세스 목록을 불러오지 못했습니다.`)}
        </span>
      </p>
    );
  };
  const note = snapshot ? unavailableLabel(snapshot.unavailable) : null;
  const HardwareIcon = origin === "local" ? Laptop : Server;
  const memRatio = snapshot ? usageRatio(snapshot.memoryUsedBytes, snapshot.memoryTotalBytes) : null;
  const swapRatio = snapshot ? usageRatio(snapshot.swapUsedBytes, snapshot.swapTotalBytes) : null;
  const diskRatio = snapshot
    ? usageRatio(
        snapshot.diskTotalBytes === null || snapshot.diskFreeBytes === null
          ? null
          : snapshot.diskTotalBytes - snapshot.diskFreeBytes,
        snapshot.diskTotalBytes,
      )
    : null;

  return (
    <section
      className="overflow-hidden rounded-xl border border-border bg-panel shadow-elevation-1"
      data-testid="resource-machine"
      data-machine-level="host"
      aria-label={title}
    >
      <div
        className={cn(
          "flex flex-wrap items-center gap-x-3 gap-y-2 bg-muted/35 px-4 py-3",
          (!isCollapsed || (history && historyOpen)) && "border-b border-border",
        )}
      >
        <button
          type="button"
          onClick={() => onToggle(machineKey)}
          aria-expanded={!isCollapsed}
          aria-label={`${isCollapsed ? "Expand" : "Collapse"} ${title}`}
          className="-ml-1 flex min-h-7 min-w-0 max-w-full items-center gap-2 rounded-md px-1 text-left transition-colors hover:bg-surface-hover/40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          {isCollapsed ? (
            <ChevronRight aria-hidden="true" className="size-4 shrink-0 text-muted-foreground" />
          ) : (
            <ChevronDown aria-hidden="true" className="size-4 shrink-0 text-muted-foreground" />
          )}
          <span className="flex size-7 shrink-0 items-center justify-center rounded-md bg-background text-foreground">
            <HardwareIcon aria-hidden="true" className="size-3.5" />
          </span>
          <span className="min-w-0">
            <span className="flex items-center gap-1.5">
              <span className="truncate text-sm font-semibold leading-tight text-foreground">{title}</span>
              <span className="shrink-0 rounded-xs bg-muted px-1.5 py-0.5 text-[10px] font-medium leading-none text-muted-foreground">
                {ORIGIN_LABEL[origin]}
              </span>
              <MachineStatusPill status={status} />
            </span>
            {snapshot ? (
              <span className="mt-0.5 block truncate text-[11px] tabular-nums text-muted-foreground">
                {snapshot.platform} · {snapshot.cpuCount} {snapshot.cpuCount === 1 ? "core" : "cores"} · up{" "}
                {formatDuration(snapshot.uptimeSeconds)}
              </span>
            ) : null}
            {sshAliasLabels.length > 0 ? (
              <span
                className="mt-0.5 block truncate text-[11px] text-muted-foreground"
                data-testid="resource-machine-aliases"
              >
                Also via SSH: {sshAliasLabels.join(", ")}
              </span>
            ) : null}
          </span>
        </button>

        {history ? (
          <button
            type="button"
            onClick={() => setHistoryOpen((open) => !open)}
            aria-expanded={historyOpen}
            aria-controls={historyId}
            aria-label={`${historyOpen ? "Hide" : "Show"} CPU and memory history for ${title}`}
            className="ml-auto flex min-h-7 shrink-0 items-center gap-3.5 rounded-md px-1 transition-colors hover:bg-surface-hover/40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            <Sparkline
              label="CPU"
              samples={history.cpu}
              tone="cpu"
              valueText={snapshot ? formatPercent(snapshot.cpuUtilization) : undefined}
            />
            <Sparkline
              label="Mem"
              samples={history.memory}
              tone="memory"
              valueText={snapshot ? formatPercent(memRatio) : undefined}
            />
          </button>
        ) : null}
      </div>

      {history && historyOpen ? (
        <div
          id={historyId}
          role="region"
          aria-label={`${title} CPU and memory history`}
          data-testid="resource-history"
          className={cn(
            "animate-enter bg-background/40 px-4 py-3 motion-reduce:animate-none",
            !isCollapsed && "border-b border-border",
          )}
        >
          <div className="mb-2 flex items-center gap-3 text-[10.5px] text-muted-foreground">
            <span className="flex items-center gap-1.5">
              <span aria-hidden="true" className="h-0.5 w-3 rounded-full bg-status-working" />
              CPU
            </span>
            <span className="flex items-center gap-1.5">
              <span aria-hidden="true" className="h-0.5 w-3 rounded-full bg-status-success" />
              Memory
            </span>
            <span className="ml-auto tabular-nums">
              Last {history.cpu.length} {history.cpu.length === 1 ? "sample" : "samples"}
            </span>
          </div>
          <div style={{ height: HISTORY_CHART_HEIGHT }}>
            <Suspense fallback={null}>
              <ResourceHistoryChart history={history} height={HISTORY_CHART_HEIGHT} />
            </Suspense>
          </div>
        </div>
      ) : null}

      {isCollapsed ? null : (
        <div>
          {notice ? (
            <p
              className="mx-4 my-3 flex items-center gap-2 rounded-lg bg-muted/40 px-3 py-2 text-xs text-muted-foreground"
              data-testid="resource-machine-notice"
            >
              {status === "loading" ? (
                <LoaderCircle aria-hidden="true" className="size-3.5 shrink-0 animate-spin motion-reduce:animate-none" />
              ) : status === "update-required" ? (
                <ArrowUpCircle aria-hidden="true" className="size-3.5 shrink-0 text-status-warning" />
              ) : status === "repair-required" ? (
                <Shield aria-hidden="true" className="size-3.5 shrink-0 text-status-warning" />
              ) : (
                <AlertCircle aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
              )}
              <span>{notice}</span>
            </p>
          ) : null}

          {snapshot ? (
            <>
              <div className="grid grid-cols-2 divide-y divide-border/60 border-b border-border bg-background/40 sm:grid-cols-4 sm:divide-x sm:divide-y-0">
                <Meter
                  label="CPU"
                  ratio={snapshot.cpuUtilization}
                  detail={`${formatPercent(placement?.idleRatio ?? null)} idle`}
                  hint={
                    snapshot.loadAverage1m === null
                      ? undefined
                      : `Load average (1 min) ${snapshot.loadAverage1m.toFixed(2)} — diagnostic only — not used for placement`
                  }
                />
                <Meter
                  label="Memory"
                  ratio={memRatio}
                  detail={`${formatBytes(snapshot.memoryUsedBytes)} / ${formatBytes(snapshot.memoryTotalBytes)}`}
                />
                <Meter
                  label="Swap"
                  ratio={swapRatio}
                  detail={`${formatBytes(snapshot.swapUsedBytes)} / ${formatBytes(snapshot.swapTotalBytes)}`}
                />
                <Meter
                  label="Disk"
                  ratio={diskRatio}
                  detail={
                    snapshot.diskFreeBytes === null
                      ? "—"
                      : `${formatBytes(snapshot.diskFreeBytes)} free of ${formatBytes(snapshot.diskTotalBytes)}`
                  }
                />
              </div>

              {placement ? <PlacementStrip placement={placement} diskFreeBytes={snapshot.diskFreeBytes} /> : null}
              {accountSwitches}

              <div className="bg-background/65" data-testid="resource-sessions-region">
                <div className="flex items-center gap-2 border-b border-border/60 bg-muted/20 px-4 py-1.5">
                  <div
                    role="tablist"
                    aria-label={`${title} views`}
                    className="inline-flex items-center gap-1 rounded-md bg-muted/60 p-0.5"
                  >
                    <button
                      type="button"
                      role="tab"
                      aria-selected={activeTab === "sessions"}
                      onClick={() => setActiveTab("sessions")}
                      className={cn(
                        "inline-flex min-h-6 items-center gap-1.5 whitespace-nowrap rounded-sm px-2 text-[11px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                        activeTab === "sessions"
                          ? "bg-popover text-foreground shadow-elevation-1"
                          : "text-muted-foreground hover:text-foreground",
                      )}
                    >
                      <Terminal aria-hidden="true" className="size-3 shrink-0" />
                      Sessions ({snapshot.sessions.length})
                    </button>
                    <button
                      type="button"
                      role="tab"
                      aria-selected={activeTab === "processes"}
                      onClick={() => {
                        setActiveTab("processes");
                        setShowAllProcesses(false);
                      }}
                      className={cn(
                        "inline-flex min-h-6 items-center gap-1.5 whitespace-nowrap rounded-sm px-2 text-[11px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                        activeTab === "processes"
                          ? "bg-popover text-foreground shadow-elevation-1"
                          : "text-muted-foreground hover:text-foreground",
                      )}
                    >
                      <Cpu aria-hidden="true" className="size-3 shrink-0" />
                      {processTabCount !== null ? `Processes (${processTabCount})` : "Processes"}
                    </button>
                  </div>

                  {(activeTab === "sessions" && groups.length > 0) ||
                  (activeTab === "processes" && displayedProcesses.length > 0) ? (
                    <>
                      <span className={cn(CPU_COL, "ml-auto text-[10px] font-medium uppercase tracking-wider text-muted-foreground")}>
                        CPU
                      </span>
                      <span className={cn(MEM_COL, "text-[10px] font-medium uppercase tracking-wider text-muted-foreground")}>
                        Memory
                      </span>
                      <span className={ACTION_COL} aria-hidden="true" />
                    </>
                  ) : null}
                </div>

                {activeTab === "sessions" ? (
                  <>
                    {origin === "ssh" && groups.length === 0 && topProcesses.length > 0 ? null : groups.length === 0 ? (
                      <p className="px-4 py-3 text-xs text-muted-foreground">
                        No terminal sessions are running on this machine.
                      </p>
                    ) : (
                      <div className="py-1">
                        {groups.map((group) => {
                          const groupKey = `${machineKey}\u0000${group.key}`;
                          const groupCollapsed = collapsed.has(groupKey);
                          return (
                            <div
                              key={group.key}
                              className="border-t border-border/50 first:border-t-0"
                              data-testid="resource-worktree-group"
                              data-resource-level="worktree"
                            >
                              <div className="flex items-center gap-2 px-4 py-1.5 transition-colors hover:bg-surface-hover/35">
                                <button
                                  type="button"
                                  onClick={() => onToggle(groupKey)}
                                  aria-expanded={!groupCollapsed}
                                  aria-label={`${groupCollapsed ? "Expand" : "Collapse"} ${group.label}`}
                                  className="flex min-h-6 min-w-0 flex-1 items-center gap-1.5 rounded-sm text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                >
                                  {groupCollapsed ? (
                                    <ChevronRight aria-hidden="true" className="size-3 shrink-0 text-muted-foreground" />
                                  ) : (
                                    <ChevronDown aria-hidden="true" className="size-3 shrink-0 text-muted-foreground" />
                                  )}
                                  <FolderGit2 aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
                                  <span
                                    className="truncate text-xs font-medium text-foreground"
                                    title={group.key || undefined}
                                  >
                                    {group.label}
                                  </span>
                                  <span className="shrink-0 text-[11px] tabular-nums text-muted-foreground">
                                    · {group.sessions.length}
                                  </span>
                                </button>
                                <span className={cn(CPU_COL, "text-xs font-medium tabular-nums text-foreground")}>
                                  {formatCpu(group.cpuPercent)}
                                </span>
                                <span className={cn(MEM_COL, "text-xs font-medium tabular-nums text-foreground")}>
                                  {formatBytes(group.residentBytes)}
                                </span>
                                <span className={ACTION_COL} aria-hidden="true" />
                              </div>

                              {groupCollapsed ? null : (
                                <div className="mb-1.5 ml-[23px] space-y-0.5 border-l border-border/75 pl-2.5 pr-4">
                                  {group.sessions.map((session) => {
                                    const processLabel = session.processName ? displaySafeText(session.processName) : "";
                                    const sessionProcs: ProcessResourceUsage[] = session.processes?.length
                                      ? sortProcesses(session.processes, sort)
                                      : [];
                                    const canExpandProcs =
                                      sessionProcs.length > 0 ||
                                      (session.pid !== null && (session.processCount ?? 0) > 0);
                                    const procsExpanded = canExpandProcs && expandedSessions.has(session.sessionId);
                                    const sessionResult =
                                      origin === "ssh"
                                        ? hostProcesses
                                        : sessionProcesses[session.sessionId] ?? null;
                                    const liveTreeNodes =
                                      procsExpanded && sessionResult?.status === "sampled"
                                        ? buildSessionProcessTree(
                                            sessionResult.snapshot.processes,
                                            session.pid,
                                            { includeOrphans: origin !== "ssh" },
                                          )
                                        : null;
                                    const otherNames = processLabel
                                      ? sessionProcs
                                          .map((proc) => displaySafeText(proc.name))
                                          .filter((name, index, arr) => name && name !== processLabel && arr.indexOf(name) === index)
                                          .slice(0, 2)
                                      : [];
                                    return (
                                      <div key={session.sessionId}>
                                        <div
                                          className="group/session flex min-h-7 items-center gap-2 rounded-md pl-2 transition-colors hover:bg-surface-hover/45"
                                          data-testid="resource-session-row"
                                          data-resource-level="session"
                                        >
                                          {canExpandProcs ? (
                                            <button
                                              type="button"
                                              onClick={() => toggleSessionProcesses(session.sessionId)}
                                              aria-expanded={procsExpanded}
                                              aria-label={`${procsExpanded ? "Hide" : "Show"} processes for ${processLabel || session.sessionId}`}
                                              className="-ml-1 flex size-5 shrink-0 items-center justify-center rounded-sm text-muted-foreground transition-colors hover:bg-surface-hover/60 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                            >
                                              {procsExpanded ? (
                                                <ChevronDown aria-hidden="true" className="size-3" />
                                              ) : (
                                                <ChevronRight aria-hidden="true" className="size-3" />
                                              )}
                                            </button>
                                          ) : (
                                            <Terminal aria-hidden="true" className="size-3 shrink-0 text-muted-foreground/70" />
                                          )}
                                          <span
                                            className="flex min-w-0 flex-1 flex-col overflow-hidden sm:flex-row sm:items-baseline sm:gap-2"
                                            title={
                                              processLabel
                                                ? `${processLabel} (${session.sessionId})`
                                                : session.sessionId
                                            }
                                          >
                                            {processLabel ? (
                                              <span
                                                className="truncate text-xs font-medium leading-tight text-foreground"
                                                data-testid="resource-session-process-name"
                                              >
                                                {processLabel}
                                                {otherNames.length > 0 ? (
                                                  <span className="font-normal text-muted-foreground">
                                                    {" "}
                                                    + {otherNames.join(", ")}
                                                  </span>
                                                ) : null}
                                              </span>
                                            ) : (
                                              <span className="truncate font-mono text-[11px] leading-tight text-foreground/85">
                                                {session.sessionId}
                                              </span>
                                            )}
                                            <span className="truncate text-[10.5px] leading-tight tabular-nums text-muted-foreground sm:shrink-0">
                                              pid {session.pid ?? "—"} · {session.processCount ?? "—"} procs
                                              {processLabel ? (
                                                <span className="font-mono"> · {session.sessionId}</span>
                                              ) : null}
                                            </span>
                                          </span>
                                          <span
                                            className={cn(
                                              CPU_COL,
                                              "text-[11px] tabular-nums",
                                              session.cpuPercent !== null && session.cpuPercent >= 10
                                                ? "font-medium text-foreground"
                                                : "text-muted-foreground",
                                            )}
                                          >
                                            {formatCpu(session.cpuPercent)}
                                          </span>
                                          <span className={cn(MEM_COL, "text-[11px] tabular-nums text-muted-foreground")}>
                                            {formatBytes(session.residentBytes)}
                                          </span>
                                          <span className={ACTION_COL}>
                                            {onKill ? (
                                              <IconButton
                                                label={`Kill session ${session.sessionId}`}
                                                size="sm"
                                                className="size-6 opacity-0 hover:text-destructive focus-visible:opacity-100 group-hover/session:opacity-100"
                                                onClick={() => onKill(session)}
                                              >
                                                <X className="size-3" />
                                              </IconButton>
                                            ) : null}
                                          </span>
                                        </div>

                                        {procsExpanded ? (
                                          <div
                                            className="mb-1 ml-4 space-y-0.5 border-l border-border/60 pl-2.5"
                                            data-testid="resource-session-processes"
                                          >
                                            {liveTreeNodes !== null ? (
                                              liveTreeNodes.length === 0 ? (
                                                <p className="py-1 text-[11px] text-muted-foreground">
                                                  No active processes found for this session.
                                                </p>
                                              ) : (
                                                liveTreeNodes.map(({ process: proc, depth }) => {
                                                  const safeName = displaySafeText(proc.name) || `pid-${proc.pid}`;
                                                  const isProtected = Boolean(proc.protected);
                                                  return (
                                                    <div
                                                      key={proc.pid}
                                                      data-testid="resource-session-process"
                                                      className="group/proc flex min-h-6 items-center gap-2 rounded-sm px-1.5 text-[11px] transition-colors hover:bg-surface-hover/40"
                                                    >
                                                      <span
                                                        className="flex min-w-0 flex-1 items-center gap-1.5"
                                                        style={{ paddingLeft: `${Math.min(depth, 6) * 14}px` }}
                                                      >
                                                        <span className="truncate font-medium text-foreground/90" title={safeName}>
                                                          {safeName}
                                                        </span>
                                                        <span className="shrink-0 text-[10.5px] tabular-nums text-muted-foreground">
                                                          pid {proc.pid}
                                                        </span>
                                                        {isProtected ? (
                                                          <span
                                                            data-testid="process-protected-badge"
                                                            className="shrink-0 rounded-xs bg-status-idle-container px-1.5 py-0.5 text-[9.5px] font-medium leading-none text-status-idle-on"
                                                          >
                                                            Protected
                                                          </span>
                                                        ) : null}
                                                      </span>
                                                      <span className={cn(CPU_COL, "text-[10.5px] tabular-nums text-muted-foreground")}>
                                                        {formatCpu(proc.cpuPercent)}
                                                      </span>
                                                      <span className={cn(MEM_COL, "text-[10.5px] tabular-nums text-muted-foreground")}>
                                                        {formatBytes(proc.residentBytes)}
                                                      </span>
                                                      <span className={ACTION_COL}>
                                                        <IconButton
                                                          label={`Kill process ${safeName} (${proc.pid})`}
                                                          size="sm"
                                                          disabled={isProtected}
                                                          className={cn(
                                                            "size-6 focus-visible:opacity-100",
                                                            isProtected
                                                              ? "opacity-40"
                                                              : "opacity-0 hover:text-destructive group-hover/proc:opacity-100",
                                                          )}
                                                          onClick={() =>
                                                            requestProcessKill(
                                                              proc.sessionId
                                                                ? proc
                                                                : { ...proc, sessionId: session.sessionId },
                                                            )
                                                          }
                                                        >
                                                          <X className="size-3" />
                                                        </IconButton>
                                                      </span>
                                                    </div>
                                                  );
                                                })
                                              )
                                            ) : sessionProcs.length > 0 ? (
                                              sessionProcs.map((proc) => (
                                                <div
                                                  key={proc.pid}
                                                  data-testid="resource-session-process"
                                                  className="flex min-h-6 items-center gap-2 rounded-sm px-1.5 text-[11px]"
                                                >
                                                  <span className="min-w-0 flex-1 truncate font-medium text-foreground/90">
                                                    {displaySafeText(proc.name)}
                                                  </span>
                                                  <span className="shrink-0 text-[10.5px] tabular-nums text-muted-foreground">
                                                    pid {proc.pid}
                                                  </span>
                                                  <span className={cn(CPU_COL, "text-[10.5px] tabular-nums text-muted-foreground")}>
                                                    {formatCpu(proc.cpuPercent ?? null)}
                                                  </span>
                                                  <span className={cn(MEM_COL, "text-[10.5px] tabular-nums text-muted-foreground")}>
                                                    {formatBytes(proc.residentBytes ?? null)}
                                                  </span>
                                                  <span className={ACTION_COL} aria-hidden="true" />
                                                </div>
                                              ))
                                            ) : !sessionResult ? (
                                              <p className="flex items-center gap-1.5 py-1 text-[11px] text-muted-foreground">
                                                <LoaderCircle aria-hidden="true" className="size-3 animate-spin motion-reduce:animate-none" />
                                                Loading processes…
                                              </p>
                                            ) : (
                                              renderProcessNotice(sessionResult)
                                            )}
                                          </div>
                                        ) : null}
                                      </div>
                                    );
                                  })}
                                </div>
                              )}
                            </div>
                          );
                        })}
                      </div>
                    )}

                    {topProcesses.length > 0 ? (
                      <div
                        className="border-t border-border/60 bg-background/65"
                        data-testid="resource-top-processes"
                      >
                        <div className="flex items-center gap-2 border-b border-border/60 bg-muted/20 px-4 py-1.5">
                          <Cpu aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
                          <h3 className="shrink-0 whitespace-nowrap text-[11px] font-semibold text-foreground">
                            Top processes ({topProcesses.length})
                          </h3>
                          {origin === "ssh" && snapshot.processCount !== null ? (
                            <span className="min-w-0 truncate text-[11px] tabular-nums text-muted-foreground">
                              · {snapshot.processCount} processes on this host
                            </span>
                          ) : null}
                          <span className={cn(CPU_COL, "ml-auto text-[10px] font-medium uppercase tracking-wider text-muted-foreground")}>
                            CPU
                          </span>
                          <span className={cn(MEM_COL, "text-[10px] font-medium uppercase tracking-wider text-muted-foreground")}>
                            Memory
                          </span>
                          <span className={ACTION_COL} aria-hidden="true" />
                        </div>
                        <div className="divide-y divide-border/40 px-4 py-1">
                          {topProcesses.map((proc) => (
                            <div
                              key={proc.pid}
                              data-testid="resource-top-process-row"
                              className="flex min-h-7 items-center gap-2 text-[11px]"
                            >
                              <span className="min-w-0 flex-1 truncate font-medium text-foreground/90">
                                {displaySafeText(proc.name)}
                              </span>
                              <span className="shrink-0 text-[10.5px] tabular-nums text-muted-foreground">
                                pid {proc.pid}
                              </span>
                              <span
                                className={cn(
                                  CPU_COL,
                                  "text-[11px] tabular-nums",
                                  proc.cpuPercent !== null && proc.cpuPercent !== undefined && proc.cpuPercent >= 10
                                    ? "font-medium text-foreground"
                                    : "text-muted-foreground",
                                )}
                              >
                                {formatCpu(proc.cpuPercent ?? null)}
                              </span>
                              <span className={cn(MEM_COL, "text-[11px] tabular-nums text-muted-foreground")}>
                                {formatBytes(proc.residentBytes ?? null)}
                              </span>
                              <span className={ACTION_COL} aria-hidden="true" />
                            </div>
                          ))}
                        </div>
                      </div>
                    ) : null}
                  </>
                ) : (
                  <div data-testid="resource-processes-region">
                    <div className="flex flex-wrap items-center gap-2 border-b border-border/50 px-4 py-2">
                      <div className="relative flex min-w-[180px] flex-1 items-center">
                        <Search
                          aria-hidden="true"
                          className="pointer-events-none absolute left-2.5 size-3.5 text-muted-foreground"
                        />
                        <input
                          type="search"
                          role="searchbox"
                          aria-label="Filter processes"
                          data-process-search="true"
                          value={processQuery}
                          onChange={(event) => {
                            setProcessQuery(event.target.value);
                            setShowAllProcesses(false);
                          }}
                          onKeyDown={(event) => {
                            if (event.key === "Escape" && processQuery !== "") {
                              event.preventDefault();
                              event.stopPropagation();
                              setProcessQuery("");
                              setShowAllProcesses(false);
                            }
                          }}
                          placeholder="Filter processes by name or PID"
                          className="h-7 w-full rounded-md border border-input bg-background pl-8 pr-2 text-xs text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                        />
                      </div>
                      {hostProcesses?.status === "sampled" ? (
                        <span className="text-[11px] tabular-nums text-muted-foreground">
                          {processQuery.trim() !== ""
                            ? hostProcesses.snapshot.truncated
                              ? `${filteredProcesses.length} matching (in top ${hostProcesses.snapshot.processes.length} of ${hostProcesses.snapshot.totalCount})`
                              : `${filteredProcesses.length} of ${hostProcesses.snapshot.processes.length} matching`
                            : hostProcesses.snapshot.truncated
                              ? `Showing top ${hostProcesses.snapshot.processes.length} of ${hostProcesses.snapshot.totalCount} processes`
                              : `${filteredProcesses.length} ${filteredProcesses.length === 1 ? "process" : "processes"}`}
                        </span>
                      ) : null}
                    </div>

                    {!hostProcesses ? (
                      <p className="flex items-center gap-2 px-4 py-3 text-xs text-muted-foreground">
                        <LoaderCircle
                          aria-hidden="true"
                          className={cn("size-3.5 shrink-0", hostProcessesLoading && "animate-spin motion-reduce:animate-none")}
                        />
                        Loading processes…
                      </p>
                    ) : hostProcesses.status !== "sampled" ? (
                      renderProcessNotice(hostProcesses)
                    ) : displayedProcesses.length === 0 ? (
                      <p className="px-4 py-3 text-xs text-muted-foreground">
                        {processQuery.trim() ? "No matching processes." : "No processes reported on this machine."}
                      </p>
                    ) : (
                      <div className="divide-y divide-border/40 py-1">
                        {displayedProcesses.map((proc) => {
                          const safeName = displaySafeText(proc.name) || `pid-${proc.pid}`;
                          const isProtected = Boolean(proc.protected);
                          return (
                            <div
                              key={proc.pid}
                              data-testid="resource-process-row"
                              className="group/proc flex min-h-7 items-center gap-2 px-4 py-1 transition-colors hover:bg-surface-hover/45"
                            >
                              <span className="flex min-w-0 flex-1 items-baseline gap-2 overflow-hidden">
                                <span className="truncate font-mono text-[11px] text-foreground/90" title={safeName}>
                                  {safeName}
                                </span>
                                <span className="shrink-0 text-[10.5px] tabular-nums text-muted-foreground">
                                  pid {proc.pid}
                                </span>
                                {proc.sessionId ? (
                                  <span
                                    className="hidden max-w-[140px] truncate rounded-xs bg-muted px-1.5 py-0.5 font-mono text-[9.5px] text-muted-foreground sm:inline"
                                    title={`Session ${proc.sessionId}`}
                                  >
                                    {proc.sessionId}
                                  </span>
                                ) : null}
                                {isProtected ? (
                                  <span
                                    data-testid="process-protected-badge"
                                    className="shrink-0 rounded-xs bg-status-idle-container px-1.5 py-0.5 text-[9.5px] font-medium leading-none text-status-idle-on"
                                  >
                                    Protected
                                  </span>
                                ) : null}
                              </span>
                              <span
                                className={cn(
                                  CPU_COL,
                                  "text-[11px] tabular-nums",
                                  proc.cpuPercent !== null && proc.cpuPercent >= 10
                                    ? "font-medium text-foreground"
                                    : "text-muted-foreground",
                                )}
                              >
                                {formatCpu(proc.cpuPercent)}
                              </span>
                              <span className={cn(MEM_COL, "text-[11px] tabular-nums text-muted-foreground")}>
                                {formatBytes(proc.residentBytes)}
                              </span>
                              <span className={ACTION_COL}>
                                <IconButton
                                  label={`Kill process ${safeName} (${proc.pid})`}
                                  size="sm"
                                  disabled={isProtected}
                                  className={cn(
                                    "size-6 focus-visible:opacity-100",
                                    isProtected
                                      ? "opacity-40"
                                      : "opacity-0 hover:text-destructive group-hover/proc:opacity-100",
                                  )}
                                  onClick={() => requestProcessKill(proc)}
                                >
                                  <X className="size-3" />
                                </IconButton>
                              </span>
                            </div>
                          );
                        })}
                        {!showAllProcesses && filteredProcesses.length > PROCESS_INITIAL_VISIBLE_LIMIT ? (
                          <div className="px-4 py-2">
                            <button
                              type="button"
                              onClick={() => setShowAllProcesses(true)}
                              className="min-h-7 rounded-md border border-border px-2.5 text-xs font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                            >
                              Show all {filteredProcesses.length}
                            </button>
                          </div>
                        ) : null}
                      </div>
                    )}

                    {hostProcesses?.status === "sampled" && unavailableLabel(hostProcesses.snapshot.unavailable) ? (
                      <p className="border-t border-border/50 px-4 py-2 text-[10.5px] text-muted-foreground">
                        {unavailableLabel(hostProcesses.snapshot.unavailable)}
                      </p>
                    ) : null}
                  </div>
                )}
              </div>

              {activeTab === "sessions" && note ? (
                <p className="border-t border-border/50 bg-background/65 px-4 py-2 text-[10.5px] text-muted-foreground">
                  {note}
                </p>
              ) : null}
            </>
          ) : null}
        </div>
      )}
    </section>
  );
});

function closeAndRemovePanes(backendSessionId: string) {
  return closeTerminal(backendSessionId, { removePanes: true });
}

export function SystemResourcesDialog({
  onClose,
  killSession = closeAndRemovePanes,
  now = Date.now,
  workingAgents,
  diskFreeMinGb,
  accounts,
  toggleAccountOnHost,
  cloudPool,
}: {
  onClose: () => void;
  killSession?: (backendSessionId: string) => Promise<void>;
  /** Clock for the stale-sample badge; injected by tests. */
  now?: () => number;
  /** Working agents per machine key; a machine without an entry counts its sessions. */
  workingAgents?: Readonly<Record<string, number>>;
  /** Free-disk floor placement applies, in GiB (hub default 50). */
  diskFreeMinGb?: number;
  /** Account profiles offered as per-host switches; nothing renders without `toggleAccountOnHost`. */
  accounts?: readonly AgentAccountProfile[];
  toggleAccountOnHost?: HostAccountToggle;
  /** Active cloud-host pool leases (`cloud_host::pool`), shown read-only when known. */
  cloudPool?: readonly CloudPoolLease[] | null;
}) {
  const [snapshot, setSnapshot] = useState<HostResourceSnapshot | null>(null);
  const [error, setError] = useState<PlainError | null>(null);
  const [reconnecting, setReconnecting] = useState(false);
  const [loading, setLoading] = useState(true);
  const [paired, setPaired] = useState<Readonly<Record<string, PairedResourceResult>>>({});
  const [sshHosts, setSshHosts] = useState<readonly SshHost[]>([]);
  const [sshResults, setSshResults] = useState<Readonly<Record<string, PairedResourceResult>>>({});
  const [history, setHistory] = useState<Readonly<Record<string, ResourceHistory>>>({});
  const [sort, setSort] = useState<ResourceSort>("memory");
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(() => new Set());
  const [offlineOpen, setOfflineOpen] = useState(false);
  const [selectedMachine, setSelectedMachine] = useState<string | null>(null);
  const [machineQuery, setMachineQuery] = useState("");
  const [killTarget, setKillTarget] = useState<SessionResourceUsage | null>(null);
  const [killing, setKilling] = useState(false);
  const [killError, setKillError] = useState<PlainError | null>(null);
  const [processKillTarget, setProcessKillTarget] = useState<ProcessKillTarget | null>(null);
  const [killingProcess, setKillingProcess] = useState(false);
  const [processKillError, setProcessKillError] = useState<PlainError | null>(null);
  const [processRefreshNonce, setProcessRefreshNonce] = useState<Readonly<Record<string, number>>>({});
  const alive = useRef(true);
  const killingRef = useRef(false);
  const killingProcessRef = useRef(false);
  const killCancelRef = useRef<HTMLButtonElement>(null);
  const processKillCancelRef = useRef<HTMLButtonElement>(null);
  /** The open kill confirmation, session or process. */
  const confirmRef = useRef<HTMLDivElement>(null);
  /** What asked for the confirmation; focus returns there when it closes. */
  const confirmOpenerRef = useRef<HTMLElement | null>(null);
  const localReqIdRef = useRef(0);
  const pairedReqIdRef = useRef<Map<string, number>>(new Map());
  const sshReqIdRef = useRef<Map<string, number>>(new Map());
  const fleet = useFleetAccountToggles(toggleAccountOnHost);
  const fleetAccounts = toggleAccountOnHost && accounts && accounts.length > 0 ? accounts : null;
  const dialogRef = useRef<HTMLDivElement>(null);
  // The dialog plays its exit animation before the parent unmounts it. With no running
  // animation (reduced motion, or an environment without the Web Animations API) it closes at once.
  const [closing, setClosing] = useState(false);
  const requestClose = useCallback(() => {
    const dialog = dialogRef.current;
    const animates =
      dialog !== null &&
      typeof dialog.getAnimations === "function" &&
      !window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;
    if (animates) setClosing(true);
    else onClose();
  }, [onClose]);
  useEffect(() => {
    if (!closing) return;
    const dialog = dialogRef.current;
    if (!dialog || dialog.getAnimations().length === 0) onClose();
  }, [closing, onClose]);

  const hostMap = useSyncExternalStore(remoteHostStore.subscribe, () => remoteHostStore.getState().hosts);
  const tailscaleTargets = useTailscaleTargetsByHost();
  const hosts = resourceHosts(hostMap);
  // `resourceHosts` returns a fresh array every render, so group keys are derived by value: a memo
  // on the array identity would rebuild every render and re-arm the sampling effects forever.
  // Include displayName, sshHostId, and publishedOrigins so newly learned links or origins merge
  // duplicate SSH rows while the dialog stays open.
  const hostKey = hosts
    .map((host) =>
      [
        host.hostId,
        host.generation,
        host.online ? 1 : 0,
        host.displayName ?? host.name,
        host.sshHostId ?? "",
        (host.publishedOrigins ?? [])
          .map((origin) => origin.origin)
          .sort()
          .join(","),
      ].join("\u0000"),
    )
    .join("\n");
  // Observed host addresses and hostnames from live resource samples let relay-mode paired hosts
  // (whose publishedOrigins are empty) and this machine deduplicate SSH rows by IP/hostname.
  const observedIdentityKey = [
    `local:${(snapshot?.hostAddresses ?? []).join(",")}:${snapshot?.hostName ?? ""}`,
    ...Object.entries(paired)
      .sort(([a], [b]) => a.localeCompare(b))
      .map(([hostId, result]) =>
        result.status === "sampled"
          ? `${hostId}:${(result.snapshot.hostAddresses ?? []).join(",")}:${result.snapshot.hostName ?? ""}`
          : "",
      )
      .filter(Boolean),
  ].join("\n");
  const provisionedTailscaleKey = sshHosts
    .filter((host) => host.source === "tailscale" && isTailscaleProvisioned(tailscaleTargets.get(host.id)))
    .map((host) => host.id)
    .sort()
    .join("\n");
  const groups = useMemo(() => {
    const pairedAddressesByHostId = new Map<string, readonly string[]>();
    const pairedHostNamesByHostId = new Map<string, string>();
    for (const [hostId, result] of Object.entries(paired)) {
      if (result.status !== "sampled") continue;
      if (result.snapshot.hostAddresses?.length) {
        pairedAddressesByHostId.set(hostId, result.snapshot.hostAddresses);
      }
      if (result.snapshot.hostName) {
        pairedHostNamesByHostId.set(hostId, result.snapshot.hostName);
      }
    }
    const provisionedTailscaleIds = new Set(
      provisionedTailscaleKey ? provisionedTailscaleKey.split("\n") : [],
    );
    return groupMachines(hosts, sshHosts, {
      nowMs: now(),
      pairedAddressesByHostId: pairedAddressesByHostId.size > 0 ? pairedAddressesByHostId : undefined,
      pairedHostNamesByHostId: pairedHostNamesByHostId.size > 0 ? pairedHostNamesByHostId : undefined,
      localAddresses: snapshot?.hostAddresses,
      localHostNames: snapshot?.hostName ? [snapshot.hostName] : undefined,
      isUnprovisionedSsh: (host) =>
        host.source === "tailscale" && !provisionedTailscaleIds.has(host.id),
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps -- all group inputs are keyed by value above.
  }, [hostKey, sshHosts, observedIdentityKey, provisionedTailscaleKey, now]);
  // A stale group is offline without a usable last-seen reading; sampling it would only redial a
  // dead address, so it renders collapsed under its own section and is never sampled.
  const activeGroups = useMemo(() => groups.filter((group) => !group.stale), [groups]);
  const staleGroups = useMemo(() => groups.filter((group) => group.stale), [groups]);
  const sshSampleGroupByAliasId = useMemo(() => {
    const map = new Map<string, MachineGroup>();
    for (const group of activeGroups) {
      if (group.paired) continue;
      const first = group.sshAliases[0];
      if (first) map.set(first.id, group);
    }
    return map;
  }, [activeGroups]);
  // Value-based key of SSH-only alias ids so unrelated paired/local identity updates never reset
  // or redial surviving SSH machines.
  const sshSampleKey = [...sshSampleGroupByAliasId.keys()].sort().join("\n");
  // Only non-stale paired machines are dialed; a stale machine's address would just be retried
  // into a void. Keyed by value for the same reason as hostKey.
  const pairedSampleKey = activeGroups
    .filter((group) => group.paired)
    .map((group) => `${group.paired!.hostId}\u0000${group.paired!.generation}`)
    .join("\n");

  const refresh = useCallback(async () => {
    const reqId = ++localReqIdRef.current;
    try {
      const next = await fetchSystemResources();
      if (!alive.current || reqId < localReqIdRef.current) return;
      setSnapshot(next);
      setHistory((prev) => ({ ...prev, [LOCAL_KEY]: appendHistory(prev[LOCAL_KEY], next) }));
      setError(null);
      setReconnecting(false);
    } catch (cause) {
      if (!alive.current || reqId < localReqIdRef.current) return;
      if (isSupervisorConnectionFailure(cause)) {
        setReconnecting(true);
        setError(null);
      } else {
        setReconnecting(false);
        setError(plainError(cause, tr("Couldn't read system resources.", "시스템 리소스를 불러오지 못했습니다.")));
      }
    } finally {
      if (alive.current && reqId >= localReqIdRef.current) setLoading(false);
    }
  }, []);

  useEffect(() => {
    alive.current = true;
    let cancelled = false;
    let inFlight = false;
    let timer: number | undefined;
    const isHidden = () => typeof document !== "undefined" && document.hidden;
    const clear = () => {
      if (timer !== undefined) {
        window.clearTimeout(timer);
        timer = undefined;
      }
    };
    // The daemon samples only when asked, so this panel owns the cadence: it re-asks while it is
    // open and visible, stops on unmount or when the document is hidden, and schedules the next
    // ask only after the previous one settles so slow samples never pile up.
    const sample = async () => {
      if (cancelled || inFlight || isHidden()) return;
      inFlight = true;
      try {
        await refresh();
      } finally {
        inFlight = false;
      }
      if (cancelled || isHidden()) return;
      clear();
      timer = window.setTimeout(() => {
        timer = undefined;
        void sample();
      }, RESOURCE_SAMPLE_INTERVAL_MS);
    };
    const onVisibilityChange = () => {
      if (cancelled) return;
      if (isHidden()) {
        clear();
        return;
      }
      if (timer === undefined && !inFlight) void sample();
    };
    if (!isHidden()) void sample();
    if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      cancelled = true;
      alive.current = false;
      clear();
      if (typeof document !== "undefined") document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [refresh]);

  const nextPairedReqId = useCallback((hostId: string) => {
    const next = (pairedReqIdRef.current.get(hostId) ?? 0) + 1;
    pairedReqIdRef.current.set(hostId, next);
    return next;
  }, []);

  const applyPairedResult = useCallback((hostId: string, reqId: number, result: PairedResourceResult) => {
    if (!alive.current || reqId < (pairedReqIdRef.current.get(hostId) ?? 0)) return;
    setPaired((prev) => ({ ...prev, [hostId]: result }));
    if (result.status === "sampled") {
      setHistory((prev) => ({ ...prev, [hostId]: appendHistory(prev[hostId], result.snapshot) }));
    }
  }, []);

  useEffect(() => {
    if (pairedSampleKey === "") return;
    let cancelled = false;
    const timers = new Map<string, number>();
    const inFlight = new Set<string>();
    const isHidden = () => typeof document !== "undefined" && document.hidden;
    const targets = pairedSampleKey.split("\n").map((entry) => {
      const [hostId, generation] = entry.split("\u0000");
      return { hostId: hostId!, generation: generation! };
    });
    const clearAll = () => {
      timers.forEach((timer) => window.clearTimeout(timer));
      timers.clear();
    };
    const sample = async (target: { hostId: string; generation: string }) => {
      if (cancelled || inFlight.has(target.hostId) || isHidden()) return;
      inFlight.add(target.hostId);
      const reqId = nextPairedReqId(target.hostId);
      let result: PairedResourceResult | null = null;
      try {
        result = await fetchPairedResources(target);
        if (cancelled) return;
        applyPairedResult(target.hostId, reqId, result);
      } finally {
        inFlight.delete(target.hostId);
      }
      if (cancelled || isHidden()) return;
      const intervalMs = result && awaitsUserFix(result) ? SSH_RESOURCE_SAMPLE_INTERVAL_MS : RESOURCE_SAMPLE_INTERVAL_MS;
      const existing = timers.get(target.hostId);
      if (existing !== undefined) window.clearTimeout(existing);
      timers.set(
        target.hostId,
        window.setTimeout(() => {
          timers.delete(target.hostId);
          void sample(target);
        }, intervalMs),
      );
    };
    const onVisibilityChange = () => {
      if (cancelled) return;
      if (isHidden()) {
        clearAll();
        return;
      }
      targets.forEach((target) => {
        if (!timers.has(target.hostId) && !inFlight.has(target.hostId)) {
          void sample(target);
        }
      });
    };
    if (!isHidden()) targets.forEach((target) => void sample(target));
    if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      cancelled = true;
      clearAll();
      if (typeof document !== "undefined") document.removeEventListener("visibilitychange", onVisibilityChange);
      setPaired({});
      setHistory((prev) => {
        const local = prev[LOCAL_KEY];
        const next: Record<string, ResourceHistory> = {};
        if (local) next[LOCAL_KEY] = local;
        return next;
      });
    };
  }, [pairedSampleKey, nextPairedReqId, applyPairedResult]);

  useEffect(() => {
    let cancelled = false;
    void listSshHosts().then((next) => {
      if (!cancelled) setSshHosts(next);
    }).catch(() => {
      // A host store that cannot be read leaves the pane with the machines it does know.
    });
    return () => {
      cancelled = true;
    };
  }, []);

  const sshPollersRef = useRef<
    Map<string, { cancel: () => void; pause: () => void; resume: () => void }>
  >(new Map());

  const nextSshReqId = useCallback((aliasId: string) => {
    const next = (sshReqIdRef.current.get(aliasId) ?? 0) + 1;
    sshReqIdRef.current.set(aliasId, next);
    return next;
  }, []);

  const applySshResult = useCallback((aliasId: string, reqId: number, result: PairedResourceResult) => {
    if (
      !alive.current ||
      reqId < (sshReqIdRef.current.get(aliasId) ?? 0) ||
      !sshPollersRef.current.has(aliasId)
    ) {
      return;
    }
    setSshResults((prev) => ({ ...prev, [aliasId]: result }));
    if (result.status === "sampled") {
      setHistory((prev) => ({
        ...prev,
        [`${SSH_KEY_PREFIX}${aliasId}`]: appendHistory(
          prev[`${SSH_KEY_PREFIX}${aliasId}`],
          result.snapshot,
        ),
      }));
    }
  }, []);

  useEffect(() => {
    const desiredIds = new Set(sshSampleKey ? sshSampleKey.split("\n") : []);
    const pollers = sshPollersRef.current;
    const isHidden = () => typeof document !== "undefined" && document.hidden;

    // Cancel pollers for SSH aliases that disappeared (e.g. merged into a paired/local machine).
    for (const [aliasId, poller] of pollers) {
      if (!desiredIds.has(aliasId)) {
        poller.cancel();
        pollers.delete(aliasId);
      }
    }

    // Prune stale SSH results without wiping surviving SSH machines.
    setSshResults((prev) => {
      let changed = false;
      const next: Record<string, PairedResourceResult> = {};
      for (const [aliasId, result] of Object.entries(prev)) {
        if (desiredIds.has(aliasId)) next[aliasId] = result;
        else changed = true;
      }
      return changed ? next : prev;
    });

    // Start independent pollers only for newly added SSH-only groups.
    for (const aliasId of desiredIds) {
      if (pollers.has(aliasId)) continue;
      let cancelled = false;
      let inFlight = false;
      let timer: number | undefined;
      const clearTimer = () => {
        if (timer !== undefined) {
          window.clearTimeout(timer);
          timer = undefined;
        }
      };
      const sample = async () => {
        if (cancelled || inFlight || isHidden()) return;
        inFlight = true;
        const reqId = nextSshReqId(aliasId);
        try {
          const result = await fetchSshResources({ id: aliasId });
          if (cancelled) return;
          applySshResult(aliasId, reqId, result);
        } finally {
          inFlight = false;
        }
        if (cancelled || isHidden()) return;
        clearTimer();
        timer = window.setTimeout(() => {
          timer = undefined;
          void sample();
        }, SSH_RESOURCE_SAMPLE_INTERVAL_MS);
      };
      pollers.set(aliasId, {
        cancel: () => {
          cancelled = true;
          clearTimer();
        },
        pause: clearTimer,
        resume: () => {
          if (!cancelled && timer === undefined && !inFlight) void sample();
        },
      });
      if (!isHidden()) void sample();
    }
  }, [sshSampleKey, nextSshReqId, applySshResult]);

  useEffect(() => {
    const pollers = sshPollersRef.current;
    const isHidden = () => typeof document !== "undefined" && document.hidden;
    const onVisibilityChange = () => {
      if (isHidden()) {
        pollers.forEach((poller) => poller.pause());
      } else {
        pollers.forEach((poller) => poller.resume());
      }
    };
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onVisibilityChange);
    }
    return () => {
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", onVisibilityChange);
      }
      pollers.forEach((poller) => poller.cancel());
      pollers.clear();
      setSshResults({});
    };
  }, []);

  const refreshAll = useCallback(() => {
    void refresh();
    const bumpKeys = [LOCAL_KEY];
    for (const group of activeGroups) {
      const host = group.paired;
      if (host) {
        bumpKeys.push(host.hostId);
        const reqId = nextPairedReqId(host.hostId);
        void fetchPairedResources(host).then((result) => {
          applyPairedResult(host.hostId, reqId, result);
        });
      }
    }
    sshSampleGroupByAliasId.forEach((_group, aliasId) => {
      bumpKeys.push(`${SSH_KEY_PREFIX}${aliasId}`);
      const reqId = nextSshReqId(aliasId);
      void fetchSshResources({ id: aliasId }).then((result) => {
        applySshResult(aliasId, reqId, result);
      });
    });
    setProcessRefreshNonce((prev) => {
      const next = { ...prev };
      for (const key of bumpKeys) next[key] = (next[key] ?? 0) + 1;
      return next;
    });
  }, [refresh, activeGroups, sshSampleGroupByAliasId, nextPairedReqId, applyPairedResult, nextSshReqId, applySshResult]);

  const toggle = useCallback((key: string) => {
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  }, []);

  const rememberConfirmOpener = useCallback(() => {
    const active = document.activeElement;
    confirmOpenerRef.current =
      active instanceof HTMLElement && dialogRef.current?.contains(active) ? active : null;
  }, []);

  const handleRequestKill = useCallback((session: SessionResourceUsage) => {
    if (killingRef.current || killingProcessRef.current) return;
    rememberConfirmOpener();
    setKillError(null);
    setKillTarget(session);
  }, [rememberConfirmOpener]);

  const handleRequestKillProcess = useCallback((target: ProcessKillTarget) => {
    if (target.process.protected || killingRef.current || killingProcessRef.current) return;
    rememberConfirmOpener();
    setProcessKillError(null);
    setProcessKillTarget(target);
  }, [rememberConfirmOpener]);

  const confirming = killTarget !== null || processKillTarget !== null;
  useEffect(() => {
    if (!confirming) return;
    return () => {
      const opener = confirmOpenerRef.current;
      confirmOpenerRef.current = null;
      if (opener?.isConnected) opener.focus();
      else dialogRef.current?.focus();
    };
  }, [confirming]);

  useEffect(() => {
    if (killTarget) killCancelRef.current?.focus();
  }, [killTarget]);

  useEffect(() => {
    if (processKillTarget) processKillCancelRef.current?.focus();
  }, [processKillTarget]);

  const confirmProcessKill = useCallback(async () => {
    if (!processKillTarget || processKillTarget.process.protected || killingProcessRef.current) return;
    killingProcessRef.current = true;
    setKillingProcess(true);
    setProcessKillError(null);
    const target = processKillTarget;
    try {
      if (target.origin === "local") {
        await killSystemProcess(target.process.pid, target.process.startedAt ?? null);
      } else if (target.origin === "paired" && target.pairedTarget) {
        await killPairedProcess(target.pairedTarget, target.process.pid, target.process.startedAt ?? null);
      } else if (target.origin === "ssh" && target.sshHostId) {
        await killSshProcess({ id: target.sshHostId }, target.process.pid, target.process.startedAt ?? null);
      } else {
        throw { code: "HOST_UNAVAILABLE", message: "Host target unavailable." };
      }
      if (!alive.current) return;
      // The killed row is about to leave the list, so focus goes to the dialog instead.
      confirmOpenerRef.current = null;
      setProcessKillTarget(null);
      setProcessRefreshNonce((prev) => ({
        ...prev,
        [target.machineKey]: (prev[target.machineKey] ?? 0) + 1,
      }));
      if (target.origin === "local") {
        void refresh();
      } else if (target.origin === "paired" && target.pairedTarget) {
        const pairedHost = target.pairedTarget;
        const reqId = nextPairedReqId(pairedHost.hostId);
        void fetchPairedResources(pairedHost).then((result) => {
          applyPairedResult(pairedHost.hostId, reqId, result);
        });
      } else if (target.origin === "ssh" && target.sshHostId) {
        const aliasId = target.sshHostId;
        const reqId = nextSshReqId(aliasId);
        void fetchSshResources({ id: aliasId }).then((result) => {
          applySshResult(aliasId, reqId, result);
        });
      }
    } catch (cause) {
      if (alive.current) setProcessKillError(plainProcessKillError(cause));
    } finally {
      killingProcessRef.current = false;
      if (alive.current) setKillingProcess(false);
    }
  }, [processKillTarget, refresh, nextPairedReqId, applyPairedResult, nextSshReqId, applySshResult]);

  const confirmKill = useCallback(async () => {
    if (!killTarget || killingRef.current) return;
    killingRef.current = true;
    setKilling(true);
    setKillError(null);
    try {
      await killSession(killTarget.sessionId);
      if (!alive.current) return;
      confirmOpenerRef.current = null;
      setKillTarget(null);
      void refresh();
    } catch (cause) {
      if (alive.current) {
        setKillError(plainError(cause, tr("Couldn't close that session.", "세션을 종료하지 못했습니다.")));
      }
    } finally {
      killingRef.current = false;
      if (alive.current) setKilling(false);
    }
  }, [killSession, killTarget, refresh]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Tab" && confirmRef.current) {
        wrapTabWithin(event, confirmRef.current);
        return;
      }
      if (event.key !== "Escape") return;
      if (processKillTarget) {
        event.preventDefault();
        event.stopPropagation();
        if (!killingProcessRef.current) setProcessKillTarget(null);
        return;
      }
      if (killTarget) {
        event.preventDefault();
        event.stopPropagation();
        if (!killingRef.current) setKillTarget(null);
        return;
      }
      if (event.target instanceof HTMLInputElement && event.target.value !== "") {
        if (event.target.dataset.processSearch === "true") {
          return;
        }
        event.preventDefault();
        setMachineQuery("");
        return;
      }
      event.preventDefault();
      requestClose();
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [requestClose, killTarget, processKillTarget]);

  const nowMs = now();
  const placementOf = (machineKey: string, sample: HostResourceSnapshot | null): PlacementMetrics | null =>
    sample
      ? placementMetrics(sample, {
          nowMs,
          working: workingAgents?.[machineKey] ?? sample.sessions.length,
          diskFreeMinGb,
        })
      : null;

  const localEntry: MachineEntry = {
    machineKey: LOCAL_KEY,
    title: "This machine",
    origin: "local",
    status: snapshot ? "sampled" : loading ? "loading" : "error",
    snapshot,
    history: history[LOCAL_KEY],
    notice: loading && !snapshot ? "Reading host resources from the background service…" : null,
    onKill: handleRequestKill,
    placement: placementOf(LOCAL_KEY, snapshot),
    sshAliasLabels: [],
  };

  const groupEntry = (group: MachineGroup): MachineEntry => {
    const host = group.paired;
    if (host) {
      // A stale machine is never sampled, so there is no reading to wait for: it is offline.
      if (group.stale) {
        return {
          machineKey: host.hostId,
          title: hostLabel(host),
          origin: "paired",
          status: "unreachable",
          snapshot: null,
          history: undefined,
          notice: "Offline; not sampled.",
          onKill: null,
          placement: null,
          sshAliasLabels: group.sshAliases.map((alias) => alias.label),
        };
      }
      const result = paired[host.hostId];
      const label = hostLabel(host);
      const notice = !result
        ? tr(`Reading ${label}…`, `${label} 정보를 읽는 중…`)
        : result.status === "unreachable"
          ? tr(`Couldn't reach ${label}; its resources are unknown.`, `${label}에 연결하지 못해 리소스를 확인할 수 없습니다.`)
          : result.status === "update-required"
            ? tr(`Update Ferryx on ${label} to see its resources.`, `리소스를 보려면 ${label}의 Ferryx를 업데이트하세요.`)
            : result.status === "repair-required"
              ? tr(
                  `${label} was added with a method Ferryx no longer supports. Add it again with your Ferryx account.`,
                  `${label}은(는) Ferryx가 더 이상 지원하지 않는 방식으로 추가되었습니다. Ferryx 계정으로 다시 추가하세요.`,
                )
              : null;
      const sample = result?.status === "sampled" ? result.snapshot : null;
      return {
        machineKey: host.hostId,
        title: label,
        origin: "paired",
        status: result ? result.status : "loading",
        snapshot: sample,
        history: history[host.hostId],
        notice,
        onKill: null,
        placement: placementOf(host.hostId, sample),
        sshAliasLabels: group.sshAliases.map((alias) => alias.label),
        pairedTarget: host.generation ? { hostId: host.hostId, generation: host.generation } : null,
      };
    }
    const first = group.sshAliases[0]!;
    const machineKey = `${SSH_KEY_PREFIX}${first.id}`;
    const result = sshResults[first.id];
    const label = first.label;
    const notice = !result
      ? tr(`Reading ${label}…`, `${label} 정보를 읽는 중…`)
      : result.status === "unreachable"
        ? tr(`Couldn't sample ${label} over SSH; its resources are unknown.`, `SSH로 ${label}의 리소스를 읽지 못했습니다.`)
        : result.status === "update-required"
          ? tr(`Update Ferryx on ${label} to see its resources.`, `리소스를 보려면 ${label}의 Ferryx를 업데이트하세요.`)
          : null;
    const sample = result?.status === "sampled" ? result.snapshot : null;
    return {
      machineKey,
      title: label,
      origin: "ssh",
      status: result ? result.status : "loading",
      snapshot: sample,
      history: history[machineKey],
      notice,
      onKill: null,
      placement: placementOf(machineKey, sample),
      sshAliasLabels: group.sshAliases.slice(1).map((alias) => alias.label),
      sshHostId: first.id,
    };
  };

  // Paired groups first (groupMachines already sorts by label, like resourceHosts did), then the
  // SSH-only groups. Stale groups leave the fleet for their own collapsed section.
  const remoteMachines: MachineEntry[] = [
    ...activeGroups.filter((group) => group.paired).map(groupEntry),
    ...activeGroups
      .filter((group) => !group.paired)
      .map(groupEntry)
      .sort((a, b) => a.title.localeCompare(b.title)),
  ];
  const staleMachines: MachineEntry[] = staleGroups.map(groupEntry);
  const machines: MachineEntry[] = [localEntry, ...remoteMachines];
  const sampledMachines: MachineEntry[] = [localEntry, ...remoteMachines, ...staleMachines];

  const machineTitle = (machineKey: string) =>
    sampledMachines.find((entry) => entry.machineKey === machineKey)?.title ?? machineKey;
  const toggleFleetAccount = (hostIds: readonly string[], profile: AgentAccountProfile, enabled: boolean) => {
    void fleet.toggle(hostIds, profile, enabled);
  };

  const totalMachines = sampledMachines.length;
  const totalSessions = machines.reduce((sum, entry) => sum + (entry.snapshot?.sessions.length ?? 0), 0);
  const effectiveSelected =
    selectedMachine !== null && sampledMachines.some((entry) => entry.machineKey === selectedMachine)
      ? selectedMachine
      : null;

  const trimmedQuery = machineQuery.trim().toLowerCase();
  const railMachines = trimmedQuery
    ? sampledMachines.filter((entry) => entry.title.toLowerCase().includes(trimmedQuery))
    : sampledMachines;

  const staleSectionSelected =
    effectiveSelected !== null && staleMachines.some((entry) => entry.machineKey === effectiveSelected);
  const visibleStaleMachines = staleSectionSelected
    ? staleMachines.filter((entry) => entry.machineKey === effectiveSelected)
    : staleMachines;
  const showStaleSection = staleMachines.length > 0 && effectiveSelected === null;

  const visibleMachines = effectiveSelected
    ? machines.filter((entry) => entry.machineKey === effectiveSelected)
    : machines;

  const allCollapsed =
    visibleMachines.length > 0 && visibleMachines.every((entry) => collapsed.has(entry.machineKey));

  const toggleAllMachines = () => {
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (allCollapsed) {
        visibleMachines.forEach((entry) => next.delete(entry.machineKey));
      } else {
        visibleMachines.forEach((entry) => next.add(entry.machineKey));
      }
      return next;
    });
  };

  const selectMachine = (machineKey: string | null) => {
    setSelectedMachine(machineKey);
    if (machineKey !== null) {
      setCollapsed((prev) => {
        if (!prev.has(machineKey)) return prev;
        const next = new Set(prev);
        next.delete(machineKey);
        return next;
      });
    }
  };

  const focusedEntry = effectiveSelected
    ? sampledMachines.find((entry) => entry.machineKey === effectiveSelected) ?? null
    : null;

  return (
    <div
      className={cn(
        "fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4",
        closing
          ? "pointer-events-none animate-out fade-out-0 fill-mode-forwards duration-quick motion-reduce:animate-none"
          : "animate-in fade-in-0 duration-base ease-out-expo motion-reduce:animate-none",
      )}
      onMouseDown={() => {
        if (killingProcessRef.current || killingRef.current) return;
        if (processKillTarget) {
          setProcessKillTarget(null);
          return;
        }
        if (killTarget) {
          setKillTarget(null);
          return;
        }
        requestClose();
      }}
    >
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-label="System resources"
        data-testid="system-resources-dialog"
        tabIndex={-1}
        className={floatingSurface(
          cn(
            "relative flex outline-none h-[82vh] max-h-[760px] w-full max-w-5xl flex-col overflow-hidden rounded-xl motion-reduce:animate-none",
            closing
              ? "animate-out fade-out-0 zoom-out-[0.96] fill-mode-forwards duration-quick ease-out-expo"
              : "animate-in fade-in-0 zoom-in-[0.96] duration-base ease-out-expo",
          ),
        )}
        onMouseDown={(event) => event.stopPropagation()}
        onAnimationEnd={(event) => {
          if (closing && event.target === event.currentTarget) onClose();
        }}
      >
        <header className="flex shrink-0 items-center gap-2.5 border-b border-border bg-card px-4 py-3">
          <Activity aria-hidden="true" className="size-4 shrink-0 text-status-success" />
          <h1 className="text-sm font-semibold text-foreground">System resources</h1>
          <span className="rounded-full bg-muted px-2 py-0.5 text-[11px] font-medium tabular-nums text-muted-foreground">
            {totalMachines} {totalMachines === 1 ? "machine" : "machines"}
          </span>
          <span className="ml-auto flex items-center gap-1">
            <IconButton label="Refresh now" size="sm" onClick={refreshAll}>
              <RefreshCw className="size-3.5" />
            </IconButton>
            <IconButton label="Close system resources" size="sm" onClick={requestClose}>
              <X className="size-3.5" />
            </IconButton>
          </span>
        </header>

        <div className="flex min-h-0 flex-1 flex-col md:flex-row">
          {totalMachines > 1 ? (
            <div className="flex shrink-0 items-center gap-2 border-b border-border bg-card px-3 py-2 md:hidden">
              <label htmlFor="resource-machine-select" className="shrink-0 text-[11px] font-medium text-muted-foreground">
                Machine
              </label>
              <select
                id="resource-machine-select"
                aria-label="Select machine"
                value={effectiveSelected ?? ""}
                onChange={(event) => selectMachine(event.target.value === "" ? null : event.target.value)}
                className="h-8 min-w-0 flex-1 rounded-md border border-input bg-background px-2 text-xs text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <option value="">All machines ({totalMachines})</option>
                {sampledMachines.map((entry) => {
                  const statusText = entry.snapshot
                    ? `CPU ${formatPercent(entry.snapshot.cpuUtilization)}`
                    : entry.status === "loading"
                      ? "Reading…"
                      : entry.status === "update-required"
                        ? "Update needed"
                        : entry.status === "repair-required"
                          ? "Re-pair needed"
                          : "Offline";
                  return (
                    <option key={entry.machineKey} value={entry.machineKey}>
                      {entry.title} — {statusText}
                    </option>
                  );
                })}
              </select>
            </div>
          ) : null}

          <aside
            data-testid="resource-machine-rail"
            className="hidden min-h-0 w-60 shrink-0 flex-col border-r border-border bg-card md:flex"
          >
            {totalMachines > 4 ? (
              <div className="shrink-0 border-b border-border/60 p-2">
                <div className="relative flex items-center">
                  <Search
                    aria-hidden="true"
                    className="pointer-events-none absolute left-2.5 size-3.5 text-muted-foreground"
                  />
                  <input
                    type="search"
                    role="searchbox"
                    aria-label="Filter machines"
                    value={machineQuery}
                    onChange={(event) => setMachineQuery(event.target.value)}
                    placeholder="Filter machines"
                    className="h-7 w-full rounded-md border border-input bg-background pl-8 pr-2 text-xs text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  />
                </div>
              </div>
            ) : null}

            <nav aria-label="Machines" className="min-h-0 flex-1 space-y-1 overflow-y-auto p-2 scrollbar-sleek">
              <button
                type="button"
                onClick={() => selectMachine(null)}
                aria-current={effectiveSelected === null ? "true" : undefined}
                data-testid="resource-machine-nav-all"
                className={cn(
                  "flex min-h-9 w-full items-center gap-2 rounded-lg px-2.5 py-1.5 text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  effectiveSelected === null
                    ? "bg-accent text-foreground"
                    : "text-muted-foreground hover:bg-surface-hover/50 hover:text-foreground",
                )}
              >
                <Layers aria-hidden="true" className="size-3.5 shrink-0" />
                <span className="min-w-0 flex-1 truncate text-xs font-medium">All machines</span>
                <span className="shrink-0 text-[10.5px] tabular-nums text-muted-foreground">
                  {totalSessions} {totalSessions === 1 ? "session" : "sessions"}
                </span>
              </button>

              <div className="my-1.5 border-t border-border/60" role="separator" />

              {railMachines.length === 0 ? (
                <p className="px-2.5 py-3 text-xs text-muted-foreground">No matching machines.</p>
              ) : (
                railMachines.map((entry) => (
                  <MachineRailItem
                    key={entry.machineKey}
                    entry={entry}
                    selected={effectiveSelected === entry.machineKey}
                    onSelect={() => selectMachine(entry.machineKey)}
                  />
                ))
              )}
            </nav>
          </aside>

          <div className="flex min-h-0 min-w-0 flex-1 flex-col bg-background">
            <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-border bg-card/50 px-4 py-2">
              <div className="flex min-w-0 items-center gap-2">
                <span className="truncate text-xs font-medium text-foreground">
                  {focusedEntry ? focusedEntry.title : "All machines"}
                </span>
                {focusedEntry ? (
                  <button
                    type="button"
                    onClick={() => selectMachine(null)}
                    className="min-h-6 rounded-sm px-1.5 text-[11px] text-muted-foreground transition-colors hover:bg-surface-hover/50 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    Show all
                  </button>
                ) : totalMachines > 1 ? (
                  <button
                    type="button"
                    onClick={toggleAllMachines}
                    className="min-h-6 rounded-sm px-1.5 text-[11px] text-muted-foreground transition-colors hover:bg-surface-hover/50 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    {allCollapsed ? "Expand all" : "Collapse all"}
                  </button>
                ) : null}
              </div>

              <div className="flex items-center gap-2" role="group" aria-label="Sort">
                <span className="text-[11px] text-muted-foreground">Sort</span>
                <div className="inline-flex items-center gap-0.5 rounded-md bg-muted/60 p-0.5">
                  <SortButton value="memory" sort={sort} onSort={setSort}>Memory</SortButton>
                  <SortButton value="cpu" sort={sort} onSort={setSort}>CPU</SortButton>
                  <SortButton value="name" sort={sort} onSort={setSort}>Name</SortButton>
                </div>
              </div>
            </div>

            <div
              data-testid="resource-inspector-body"
              className="selectable min-h-0 flex-1 space-y-4 overflow-y-auto p-4 scrollbar-sleek"
            >
              {reconnecting ? (
                <SupervisorReconnecting className="rounded-lg bg-muted/40 px-3.5 py-2.5" />
              ) : error ? (
                <ErrorNote
                  error={error}
                  className="rounded-lg bg-destructive/10 px-3.5 py-2.5"
                />
              ) : null}

              {fleet.summary ? (
                <FleetToggleSummaryBanner summary={fleet.summary} titleOf={machineTitle} onDismiss={fleet.dismissSummary} />
              ) : null}

              {fleetAccounts ? (
                <section
                  aria-label="Fleet accounts"
                  data-testid="fleet-accounts"
                  className="rounded-xl border border-border bg-panel px-4 py-3 shadow-elevation-1"
                >
                  <h3 className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
                    <UserRound aria-hidden="true" className="size-3.5 text-muted-foreground" />
                    Fleet accounts
                  </h3>
                  <ul className="mt-2 space-y-1.5">
                    {fleetAccounts.map((profile) => (
                      <li key={profile.id} className="flex flex-wrap items-center gap-2 text-xs">
                        <span className="min-w-0 flex-1 truncate text-foreground">
                          {profile.label}{" "}
                          <span className="text-muted-foreground">{PROVIDER_LABEL[profile.provider]}</span>
                        </span>
                        {([true, false] as const).map((enabled) => (
                          <button
                            key={String(enabled)}
                            type="button"
                            onClick={() => toggleFleetAccount(machines.map((entry) => entry.machineKey), profile, enabled)}
                            className="min-h-6 rounded-md border border-border px-2 text-[11px] font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                          >
                            {enabled ? "Enable" : "Disable"} {profile.label} on all
                          </button>
                        ))}
                      </li>
                    ))}
                  </ul>
                </section>
              ) : null}

              {cloudPool ? <CloudPoolSnapshot leases={cloudPool} /> : null}

              {visibleMachines.map((entry) => (
                <MachineSection
                  key={entry.machineKey}
                  {...entry}
                  sort={sort}
                  collapsed={collapsed}
                  onToggle={toggle}
                  onKillProcess={handleRequestKillProcess}
                  processRefreshNonce={processRefreshNonce[entry.machineKey] ?? 0}
                  accountSwitches={
                    fleetAccounts && entry.snapshot && (entry.origin === "local" || (entry.origin === "paired" && entry.sshAliasLabels.length === 0)) ? (
                      <HostAccountSwitches
                        hostId={entry.machineKey}
                        hostTitle={entry.title}
                        accounts={fleetAccounts}
                        enabledOn={fleet.enabledOn}
                        isPending={fleet.isPending}
                        onToggle={toggleFleetAccount}
                      />
                    ) : undefined
                  }
                />
              ))}

              {showStaleSection ? (
                <section
                  aria-label="Offline machines"
                  data-testid="resource-offline-section"
                  className="overflow-hidden rounded-xl border border-border bg-panel shadow-elevation-1"
                >
                  <button
                    type="button"
                    onClick={() => setOfflineOpen((open) => !open)}
                    aria-expanded={offlineOpen}
                    className="flex w-full items-center gap-2 bg-muted/35 px-4 py-3 text-left transition-colors hover:bg-surface-hover/40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    {offlineOpen ? (
                      <ChevronDown aria-hidden="true" className="size-4 shrink-0 text-muted-foreground" />
                    ) : (
                      <ChevronRight aria-hidden="true" className="size-4 shrink-0 text-muted-foreground" />
                    )}
                    <span className="text-sm font-semibold text-foreground">Offline ({staleMachines.length})</span>
                    <span className="truncate text-[11px] text-muted-foreground">
                      {staleMachines.map((entry) => entry.title).join(", ")}
                    </span>
                  </button>
                  {offlineOpen ? (
                    <div className="space-y-4 border-t border-border p-4">
                      {visibleStaleMachines.map((entry) => (
                        <MachineSection
                          key={entry.machineKey}
                          {...entry}
                          sort={sort}
                          collapsed={collapsed}
                          onToggle={toggle}
                          onKillProcess={handleRequestKillProcess}
                          processRefreshNonce={processRefreshNonce[entry.machineKey] ?? 0}
                        />
                      ))}
                    </div>
                  ) : null}
                </section>
              ) : null}

              {staleSectionSelected
                ? visibleStaleMachines.map((entry) => (
                    <MachineSection
                      key={entry.machineKey}
                      {...entry}
                      sort={sort}
                      collapsed={collapsed}
                      onToggle={toggle}
                      onKillProcess={handleRequestKillProcess}
                      processRefreshNonce={processRefreshNonce[entry.machineKey] ?? 0}
                    />
                  ))
                : null}
            </div>
          </div>
        </div>

        {killTarget ? (
          <div className="absolute inset-0 z-10 flex items-center justify-center bg-black/50 p-6">
            <div
              ref={confirmRef}
              role="alertdialog"
              aria-modal="true"
              aria-label="Kill session"
              tabIndex={-1}
              className={floatingSurface("w-full max-w-sm rounded-xl p-4 outline-none")}
            >
              <h2 className="truncate text-sm font-semibold text-foreground">
                Kill{" "}
                {killTarget.processName
                  ? `${displaySafeText(killTarget.processName)} (${killTarget.sessionId})`
                  : killTarget.sessionId}
                ?
              </h2>
              <p className="mt-1.5 text-xs leading-relaxed text-muted-foreground">
                Force-quits this terminal and every process in it. Unsaved work in the pane is lost. This can't be undone.
              </p>
              {killError ? <ErrorNote error={killError} className="mt-2" /> : null}
              <div className="mt-4 flex justify-end gap-2">
                <button
                  ref={killCancelRef}
                  type="button"
                  disabled={killing}
                  onClick={() => setKillTarget(null)}
                  className="min-h-8 rounded-md border border-border px-3 py-1.5 text-xs font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
                >
                  Cancel
                </button>
                <button
                  type="button"
                  disabled={killing}
                  onClick={() => void confirmKill()}
                  className="min-h-8 min-w-[96px] rounded-md bg-destructive px-3 py-1.5 text-xs font-medium text-destructive-foreground transition-opacity hover:opacity-90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
                >
                  {killing ? "Killing…" : "Kill session"}
                </button>
              </div>
            </div>
          </div>
        ) : null}

        {processKillTarget ? (
          <div className="absolute inset-0 z-10 flex items-center justify-center bg-black/50 p-6">
            <div
              ref={confirmRef}
              role="alertdialog"
              aria-modal="true"
              aria-label="Kill process"
              tabIndex={-1}
              className={floatingSurface("w-full max-w-sm rounded-xl p-4 outline-none")}
            >
              <h2 className="truncate text-sm font-semibold text-foreground">
                Kill {displaySafeText(processKillTarget.process.name) || `pid-${processKillTarget.process.pid}`} (PID {processKillTarget.process.pid})?
              </h2>
              {processKillTarget.origin !== "local" ? (
                <p className="mt-1 text-[11px] font-medium text-muted-foreground">
                  Host: {processKillTarget.machineTitle}
                </p>
              ) : null}
              {processKillTarget.process.sessionId ? (
                <p className="mt-1 text-[11px] text-muted-foreground">
                  Belongs to terminal session <span className="font-mono">{processKillTarget.process.sessionId}</span>.
                </p>
              ) : null}
              <p className="mt-1.5 text-xs leading-relaxed text-muted-foreground">
                Sends a force-termination signal immediately. Unsaved work in this process will be lost. This can&apos;t be undone.
              </p>
              {processKillError ? <ErrorNote error={processKillError} className="mt-2" /> : null}
              <div className="mt-4 flex justify-end gap-2">
                <button
                  ref={processKillCancelRef}
                  type="button"
                  disabled={killingProcess}
                  onClick={() => setProcessKillTarget(null)}
                  className="min-h-8 rounded-md border border-border px-3 py-1.5 text-xs font-medium text-foreground transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
                >
                  Cancel
                </button>
                <button
                  type="button"
                  disabled={killingProcess}
                  onClick={() => void confirmProcessKill()}
                  className="min-h-8 min-w-[96px] rounded-md bg-destructive px-3 py-1.5 text-xs font-medium text-destructive-foreground transition-opacity hover:opacity-90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
                >
                  {killingProcess ? "Killing…" : "Kill process"}
                </button>
              </div>
            </div>
          </div>
        ) : null}
      </div>
    </div>
  );
}
