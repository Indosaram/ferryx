import type { ReactNode } from "react";
import { MoreHorizontal } from "lucide-react";
import { DEFAULT_MACHINE_LABEL } from "../../../lib/pairedHostInventory";
import {
  MACHINE_STATUS_EXPLANATIONS,
  pairedMachineStatus,
  sshMachineStatus,
  type MachineState,
  type MachineStatus,
} from "../../../lib/machineStatus";
import { usePairedHostReachability } from "../../../lib/pairedHostReachability";
import { pairedPathLabel, usePairedHostRoute } from "../../../lib/pairedHostRoute";
import type { SshHost, SshTargetSummary } from "../../../lib/sshHosts";
import { plainError, type PlainError } from "../../../lib/userFacingError";
import { tr } from "../../../mail/app/i18n/language";
import type { HostEndpoint } from "../../../state/remoteHostStore";
import { Button } from "../../ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "../../ui/dropdown-menu";
import { ErrorNote } from "../../ui/ErrorNote";
import { MicroButton } from "../primitives";

export interface PairedStatusInput {
  host: HostEndpoint;
  nativeReady: boolean;
  accountEnrolled: boolean;
  check?: { generation: string; code: string };
  canOpenProject: boolean;
}

/**
 * Unified paired status. A host that is neither enrolled on the account nor capability-checked for
 * its current generation stays UNCHECKED, exactly as before the redesign: Add Project unlocks only
 * after "Check capabilities" succeeds.
 */
export function usePairedRowStatus({ host, nativeReady, accountEnrolled, check, canOpenProject }: PairedStatusInput): MachineStatus {
  const reachability = usePairedHostReachability(host.hostId);
  const status = pairedMachineStatus({ host, nativeReady, accountEnrolled, reachability, check, canOpenProject });
  const checked = Boolean(check && check.generation === host.generation);
  if (!accountEnrolled && !checked && status.code === "READY") {
    return { ...status, state: "settingUp", code: "UNCHECKED", label: "Unchecked", primaryEnabled: false, reason: MACHINE_STATUS_EXPLANATIONS.UNCHECKED };
  }
  return status;
}

export function pairedDisplayName(host: HostEndpoint): string {
  return host.name === DEFAULT_MACHINE_LABEL && host.machineId ? `${host.name} · ${host.machineId.slice(-8)}` : host.name;
}

/** An account `lastSeenAt` (Unix seconds) as a short local date. */
export function formatLastSeen(lastSeenAtSecs: number): string {
  return new Date(lastSeenAtSecs * 1000).toLocaleDateString("en-US", { year: "numeric", month: "short", day: "numeric" });
}

const DOT_CLASS: Record<MachineState, string> = {
  connected: "bg-status-success",
  offline: "bg-muted-foreground/50",
  checking: "bg-status-working animate-pulse motion-reduce:animate-none",
  needsAccess: "bg-status-warning",
  settingUp: "bg-status-warning",
  error: "bg-destructive",
  disabled: "bg-muted-foreground/30",
};

const LABEL_CLASS: Record<MachineState, string> = {
  connected: "text-status-success",
  offline: "text-muted-foreground",
  checking: "text-muted-foreground",
  needsAccess: "text-status-warning",
  settingUp: "text-status-warning",
  error: "text-destructive",
  disabled: "text-muted-foreground",
};

/** Status dot plus label; the element carrying role=status keeps the pre-redesign data-code contract. */
export function MachineStatusLabel({ status, title, testId = "machine-status" }: { status: MachineStatus; title?: string; testId?: string }) {
  return (
    <span className="flex shrink-0 items-center gap-1.5">
      <span aria-hidden="true" data-state={status.state} className={`size-2 shrink-0 rounded-full ${DOT_CLASS[status.state]}`} />
      <span
        role="status"
        data-testid={testId}
        data-code={status.code}
        title={title ?? MACHINE_STATUS_EXPLANATIONS[status.code]}
        className={`text-[12px] font-medium ${LABEL_CLASS[status.state]}`}
      >
        {status.label}
      </span>
    </span>
  );
}

export interface MenuItemSpec {
  label: string;
  onSelect: () => void;
  disabled?: boolean;
  destructive?: boolean;
}

interface MachineRowProps {
  rowKey: string;
  name: string;
  /** Name used in the accessible action labels; matches the pre-redesign templates. */
  actionName: string;
  kindLabel: string;
  pathChip: string;
  status: MachineStatus;
  statusTitle?: string;
  selected: boolean;
  /** The row's one primary action: its label and whether it can be pressed right now. */
  primary: { label: string; disabled: boolean; onClick: () => void } | null;
  disabledReason: string | null;
  note?: ReactNode;
  menuItems: MenuItemSpec[];
  onDetails: () => void;
  rowRef: (node: HTMLDivElement | null) => void;
  detailsRef: (node: HTMLButtonElement | null) => void;
  /** The "More actions" trigger; a drawer opened from the menu returns focus here. */
  menuTriggerRef?: (node: HTMLButtonElement | null) => void;
}

export function MachineRow({
  rowKey,
  name,
  actionName,
  kindLabel,
  pathChip,
  status,
  statusTitle,
  selected,
  primary,
  disabledReason,
  note,
  menuItems,
  onDetails,
  rowRef,
  detailsRef,
  menuTriggerRef,
}: MachineRowProps) {
  const reasonId = `machine-reason-${rowKey.replace(/[^a-zA-Z0-9_-]/g, "-")}`;
  const destructive = menuItems.filter(item => item.destructive);
  const regular = menuItems.filter(item => !item.destructive);
  return (
    <div
      role="listitem"
      tabIndex={-1}
      ref={rowRef}
      data-machine-id={rowKey}
      data-selected={selected}
      className={`space-y-1.5 px-4 py-3 first:rounded-t-[9px] last:rounded-b-[9px] transition-colors ${
        selected ? "bg-accent/35" : "hover:bg-accent/15"
      }`}
    >
      <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <div className="min-w-0 space-y-0.5">
          <div className="flex min-w-0 flex-wrap items-center gap-2">
            <span className="truncate text-[13px] font-medium text-foreground">{name}</span>
            <MachineStatusLabel status={status} title={statusTitle} />
          </div>
          <div className="flex flex-wrap items-center gap-1.5 text-[12px] text-muted-foreground">
            <span>{kindLabel}</span>
            <span aria-hidden="true" className="opacity-45">·</span>
            <span>{pathChip}</span>
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          {primary ? (
            <MicroButton
              type="button"
              variant={primary.disabled ? "outline" : "default"}
              aria-label={`${primary.label} on ${actionName}`}
              disabled={primary.disabled}
              aria-describedby={primary.disabled && disabledReason ? reasonId : undefined}
              onClick={primary.onClick}
            >
              {primary.label}
            </MicroButton>
          ) : null}
          <MicroButton
            type="button"
            variant="ghost"
            ref={detailsRef}
            aria-label={`Details for ${actionName}`}
            aria-haspopup="dialog"
            className="text-muted-foreground hover:text-foreground"
            onClick={onDetails}
          >
            Details
          </MicroButton>
          {/* Non-modal: "Details" opens a Radix Dialog (the drawer) straight from a menu item, and a
              modal menu closing while that Dialog mounts can leave body pointer-events:none. */}
          <DropdownMenu modal={false}>
            <DropdownMenuTrigger asChild>
              <Button type="button" variant="ghost" size="sm" className="size-7 p-0 text-muted-foreground hover:text-foreground" ref={menuTriggerRef} aria-label={`More actions for ${actionName}`}>
                <MoreHorizontal className="size-4" aria-hidden="true" />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end">
              {regular.map(item => (
                <DropdownMenuItem key={item.label} disabled={item.disabled} onSelect={item.onSelect}>{item.label}</DropdownMenuItem>
              ))}
              {destructive.length > 0 ? <DropdownMenuSeparator /> : null}
              {destructive.map(item => (
                <DropdownMenuItem key={item.label} variant="destructive" disabled={item.disabled} onSelect={item.onSelect}>{item.label}</DropdownMenuItem>
              ))}
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      </div>
      {primary?.disabled !== false && disabledReason ? (
        <p id={reasonId} data-testid="machine-disabled-reason" className="break-words text-[12px] text-muted-foreground">{disabledReason}</p>
      ) : null}
      {note}
    </div>
  );
}

export interface CloudMachineRowProps {
  /** The catalog name the operator used; the CLI's handle for this machine. */
  name: string;
  /** Registry key of the provider hosting it (`e2b`, `daytona`, ...). */
  provider: string;
  /** Normalized lifecycle state the catalog last recorded, e.g. `ready`. */
  state: string;
  sandboxId: string;
  /** How agent traffic reaches it: `ssh` (forwarded socket) or `relay`. */
  transport?: "ssh" | "relay";
  onDelete?: () => void;
  deleting?: boolean;
}

export function CloudMachineRow({ name, provider, state, sandboxId, transport, onDelete, deleting }: CloudMachineRowProps) {
  const stateClass = state === "ready" ? "text-status-success" : state === "error" ? "text-status-warning" : "text-muted-foreground";
  const dotClass = state === "ready" ? "bg-status-success" : state === "error" ? "bg-status-warning" : "bg-muted-foreground/50";
  return (
    <div
      role="listitem"
      data-machine-id={`cloud:${name}`}
      data-cloud-provider={provider}
      className="flex items-center justify-between gap-3 px-4 py-3 first:rounded-t-[9px] last:rounded-b-[9px]"
    >
      <div className="min-w-0 space-y-0.5">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <span className="truncate text-[13px] font-medium text-foreground">{name}</span>
          <span className="flex shrink-0 items-center gap-1.5">
            <span aria-hidden="true" className={`size-2 shrink-0 rounded-full ${dotClass}`} />
            <span role="status" data-code={state} className={`text-[12px] font-medium ${stateClass}`}>
              {state}
            </span>
          </span>
        </div>
        <div className="flex min-w-0 flex-wrap items-center gap-1.5 text-[12px] text-muted-foreground">
          <span data-testid="cloud-provider-badge">{`cloud:${provider}`}</span>
          {transport ? (
            <>
              <span aria-hidden="true" className="opacity-45">·</span>
              <span>{transport}</span>
            </>
          ) : null}
          <span aria-hidden="true" className="opacity-45">·</span>
          <span className="truncate font-mono">{sandboxId}</span>
        </div>
      </div>
      {onDelete ? (
        <MicroButton
          type="button"
          variant="ghost"
          aria-label={`Delete cloud box ${name}`}
          disabled={deleting}
          className="shrink-0 text-muted-foreground hover:bg-destructive/10 hover:text-destructive"
          onClick={onDelete}
        >
          {deleting ? "Deleting..." : "Delete"}
        </MicroButton>
      ) : null}
    </div>
  );
}

export interface PairedMachineRowProps extends PairedStatusInput {
  selected: boolean;
  busy: boolean;
  /** Retained for callers; pairing no longer depends on the sign-in flag. */
  signedIn?: boolean;
  onAddProject: () => void;
  onDetails: () => void;
  /** Details chosen from the "More actions" menu; defaults to onDetails. */
  onMenuDetails?: () => void;
  onCheck: () => void;
  onForget: () => void;
  /** Present only when this build supports remote desktop; adds "Open remote desktop". */
  onOpenRemoteDesktop?: () => void;
  /** Rows of the saved SSH logins that reach this same machine, nested under it. */
  aliases?: ReactNode;
  /** Account `lastSeenAt` in Unix seconds; only account machines carry it. */
  lastSeenAt?: number | null;
  /** Present only for an offline account machine other than this one. */
  onRemoveFromAccount?: () => void;
  rowRef: (node: HTMLDivElement | null) => void;
  detailsRef: (node: HTMLButtonElement | null) => void;
  menuTriggerRef?: (node: HTMLButtonElement | null) => void;
}

export function PairedMachineRow(props: PairedMachineRowProps) {
  const { host, busy, nativeReady, canOpenProject } = props;
  const status = usePairedRowStatus(props);
  const route = usePairedHostRoute(host.hostId);
  const name = pairedDisplayName(host);
  const disabled = busy || status.code !== "READY" || !canOpenProject;
  const reason = busy ? "Another action is in progress." : status.reason ?? MACHINE_STATUS_EXPLANATIONS[status.code] ?? null;
  return (
    <MachineRow
      rowKey={`paired:${host.hostId}`}
      name={name}
      actionName={host.name}
      kindLabel={props.aliases ? "Paired · SSH" : "Paired"}
      pathChip={pairedPathLabel(host.transport, route)}
      status={status}
      selected={props.selected}
      primary={{ label: "Add Project", disabled, onClick: props.onAddProject }}
      disabledReason={reason}
      note={props.lastSeenAt || props.aliases ? (
        <>
          {props.lastSeenAt ? (
            <p data-testid="machine-last-seen" className="text-[12px] text-muted-foreground">Last seen {formatLastSeen(props.lastSeenAt)}</p>
          ) : null}
          {props.aliases}
        </>
      ) : null}
      menuItems={[
        { label: "Details", onSelect: props.onMenuDetails ?? props.onDetails },
        ...(props.onOpenRemoteDesktop
          ? [{ label: "Open remote desktop", onSelect: props.onOpenRemoteDesktop, disabled: busy || host.authStatus !== "paired" }]
          : []),
        { label: tr("Check connection", "연결 확인"), onSelect: props.onCheck, disabled: busy || !host.generation || !nativeReady },
        { label: tr("Forget computer…", "연결 해제…"), onSelect: props.onForget, disabled: busy || !host.generation, destructive: true },
        ...(props.onRemoveFromAccount
          ? [{ label: "Remove from account…", onSelect: props.onRemoveFromAccount, disabled: busy, destructive: true }]
          : []),
      ]}
      onDetails={props.onDetails}
      rowRef={props.rowRef}
      detailsRef={props.detailsRef}
      menuTriggerRef={props.menuTriggerRef}
    />
  );
}

export interface SshMachineRowProps {
  host: SshHost;
  target?: SshTargetSummary;
  discoveryRefreshing: boolean;
  test?: { testing?: boolean; reachable?: boolean; error?: PlainError | string | null };
  prepared: boolean;
  canOpenProject: boolean;
  selected: boolean;
  busy: boolean;
  onAddProject: () => void;
  /** Re-runs the connection test; the row's primary action while the machine is unverified. */
  onRetry?: () => void;
  /** Opens this machine's setup/details drawer while it still needs configuration. */
  onSetUp?: () => void;
  onDetails: () => void;
  /** Details chosen from the "More actions" menu; defaults to onDetails. */
  onMenuDetails?: () => void;
  onEdit: () => void;
  onToggleDisable: () => void;
  onDelete: () => void;
  /** Further SSH logins to the same address, nested under this one. */
  aliases?: ReactNode;
  rowRef: (node: HTMLDivElement | null) => void;
  detailsRef: (node: HTMLButtonElement | null) => void;
  menuTriggerRef?: (node: HTMLButtonElement | null) => void;
}

export function sshRowStatus(props: Pick<SshMachineRowProps, "host" | "target" | "discoveryRefreshing" | "test" | "prepared" | "canOpenProject">): MachineStatus {
  return sshMachineStatus({
    host: props.host,
    tailscaleTarget: props.target,
    discoveryRefreshing: props.discoveryRefreshing,
    test: props.test ? { testing: props.test.testing, reachable: props.test.reachable } : undefined,
    prepared: props.prepared,
    canOpenProject: props.canOpenProject,
  });
}

export function SshMachineRow(props: SshMachineRowProps) {
  const { host, target, busy } = props;
  const status = sshRowStatus(props);
  const disabled = busy || Boolean(host.disabled) || !props.canOpenProject;
  const reason = busy ? "Another action is in progress." : host.disabled ? "Machine is disabled." : !props.canOpenProject ? "Opening projects is not available here." : status.reason;
  // The row offers the one action the machine's state actually calls for: a verified machine
  // opens a project, an unverified one retries the test, and a peer that still needs its helper
  // opens its own setup drawer instead of re-running discovery for the whole tailnet.
  const action = (() => {
    switch (status.primary) {
      case "openProject":
        return { label: "Add Project", disabled: disabled || !status.primaryEnabled, onClick: props.onAddProject };
      case "retry":
        return { label: "Retry", disabled: busy || !status.primaryEnabled, onClick: props.onRetry ?? props.onAddProject };
      case "setUp":
        return { label: "Set up", disabled: busy || !status.primaryEnabled, onClick: props.onSetUp ?? props.onAddProject };
      default:
        return null;
    }
  })();
  const testErrorText = typeof props.test?.error === "string" ? props.test.error : props.test?.error?.text;
  return (
    <MachineRow
      rowKey={`ssh:${host.id}`}
      name={host.label}
      actionName={host.label}
      kindLabel={host.source === "tailscale" ? "Tailscale · SSH" : "SSH"}
      pathChip={host.jumpHost ? "Jump host" : "Direct"}
      status={status}
      statusTitle={testErrorText || status.label}
      selected={props.selected}
      primary={action}
      disabledReason={reason}
      note={target?.diagnostic || props.aliases ? (
        <>
          {target?.diagnostic ? (
            <ErrorNote
              error={plainError(
                target.diagnostic,
                tr("Couldn't reach this SSH machine.", "이 SSH 컴퓨터에 연결하지 못했습니다."),
              )}
              className="text-[12px] text-muted-foreground"
            />
          ) : null}
          {props.aliases}
        </>
      ) : null}
      menuItems={[
        { label: "Details", onSelect: props.onMenuDetails ?? props.onDetails },
        { label: "Edit…", onSelect: props.onEdit, disabled: busy },
        { label: host.disabled ? "Enable" : "Disable", onSelect: props.onToggleDisable, disabled: busy },
        { label: "Delete machine…", onSelect: props.onDelete, disabled: busy, destructive: true },
      ]}
      onDetails={props.onDetails}
      rowRef={props.rowRef}
      detailsRef={props.detailsRef}
      menuTriggerRef={props.menuTriggerRef}
    />
  );
}
