import { useState, type FormEvent } from "react";
import { AlertCircle, ChevronDown, ChevronRight, Trash2 } from "lucide-react";
import { MACHINE_STATUS_EXPLANATIONS } from "../../../lib/machineStatus";
import { useAutoForwardLocalhost } from "../../../lib/remoteLocalhostForward";
import type { SshAuthMethod, SshHost, SshRemoteEnvironment, SshTargetSummary } from "../../../lib/sshHosts";
import type { HostFormData } from "../AddMachineModal";
import { applySshTarget, hostnamePasteHandler, SshCommandField } from "./SshCommandField";
import type { ParsedSshTarget } from "../../../lib/sshTarget";
import type { PlainError } from "../../../lib/userFacingError";
import { Button } from "../../ui/button";
import { ErrorNote } from "../../ui/ErrorNote";
import { Input } from "../../ui/input";
import { Label } from "../../ui/label";
import { Select, SelectContent, SelectItem, SelectValue } from "../../ui/select";
import { Sheet, SheetContent, SheetDescription, SheetTitle } from "../../ui/sheet";
import { FieldSelectTrigger } from "../primitives";
import { useModalDialog } from "../../useModalDialog";
import { SshTunnelsEditor, type SshTunnelsEditorHandlers } from "./SshTunnelsEditor";
import type { SshPasswordFeedback } from "./useSshActions";
import { formatLastSeen, MachineStatusLabel, pairedDisplayName, sshRowStatus, usePairedRowStatus, type PairedStatusInput } from "./MachineRow";

export interface SshTestState {
  testing: boolean;
  reachable?: boolean;
  error?: PlainError | string | null;
  environment?: SshRemoteEnvironment | null;
  stage?: string;
}

function Field({ label, value, mono }: { label: string; value: string; mono?: boolean }) {
  return (
    <div className="min-w-0">
      <dt className="text-[13px] font-semibold text-foreground/80">{label}</dt>
      <dd className={`break-all text-[13px] text-muted-foreground ${mono ? "font-mono" : ""}`}>{value}</dd>
    </div>
  );
}

function ConfirmGroup({ label, message, confirmLabel, confirmAria, cancelAria, busy, onConfirm, onCancel }: {
  label: string; message: string; confirmLabel: string; confirmAria: string; cancelAria: string; busy: boolean; onConfirm: () => void; onCancel: () => void;
}) {
  return (
    <div role="group" aria-label={label} className="space-y-2 rounded border border-border/80 bg-accent/20 p-3">
      <p className="text-[13px] text-status-warning">{message}</p>
      <div className="flex gap-2">
        <Button type="button" variant="destructive" size="sm" disabled={busy} aria-label={confirmAria} onClick={onConfirm}>{confirmLabel}</Button>
        <Button type="button" variant="outline" size="sm" disabled={busy} aria-label={cancelAria} onClick={onCancel}>Cancel</Button>
      </div>
    </div>
  );
}

export interface PairedDetailsProps extends PairedStatusInput {
  busy: boolean;
  /** Re-pairing goes through the Ferryx account, so it needs a signed-in session. */
  signedIn: boolean;
  repairRequested: boolean;
  /** A re-pair pass is in flight; the button stays disabled until it settles. */
  repairBusy?: boolean;
  /** What the last re-pair pass did, so the drawer never claims success it cannot show. */
  repairFeedback?: RepairFeedback | null;
  confirmingForget: boolean;
  onCheck: () => void;
  onRepair: () => void;
  onForget: () => void;
  onConfirmForget: () => void;
  onCancelForget: () => void;
  /** Account `lastSeenAt` in Unix seconds; only account machines carry it. */
  lastSeenAt?: number | null;
  /** Present only for an offline account machine other than this one. */
  onRemoveFromAccount?: () => void;
  confirmingRemove?: boolean;
  onConfirmRemove?: () => void;
  onCancelRemove?: () => void;
}

/** Outcome of a re-pair pass, keyed by a sanitized code so the UI never parses prose. */
export interface RepairFeedback {
  /** `neutral` is a pass that finished without saying what it changed; it claims nothing. */
  tone: "success" | "error" | "neutral";
  code: string;
  message: string;
}

function PairedDetails(props: PairedDetailsProps) {
  const { host, busy, nativeReady } = props;
  const status = usePairedRowStatus(props);
  const [autoForwardLocalhost, setAutoForwardLocalhost] = useAutoForwardLocalhost(host.hostId);
  const name = host.name;
  const displayName = pairedDisplayName(host);
  return (
    <div className="space-y-4">
      <MachineStatusLabel status={status} testId="machine-drawer-status" />
      {status.code !== "READY" && MACHINE_STATUS_EXPLANATIONS[status.code] ? (
        <p className="text-[13px] text-muted-foreground">{MACHINE_STATUS_EXPLANATIONS[status.code]}</p>
      ) : null}
      <dl className="grid grid-cols-1 gap-2 sm:grid-cols-2">
        <Field label="Machine ID" value={host.machineId ?? ""} mono />
        <Field label="Relay" value={host.relayOrigin ?? ""} mono />
        <Field label="Connection" value={host.transport} />
        <Field label="Pairing version" value={host.generation ?? "Unknown"} />
        <Field label="Access level" value={host.grantScope ?? "Unknown"} />
        <Field label="Access status" value={host.authStatus} />
        {props.lastSeenAt ? <Field label="Last seen" value={formatLastSeen(props.lastSeenAt)} /> : null}
      </dl>
      <label className="flex cursor-pointer items-start gap-2 rounded border border-border/60 bg-accent/15 p-2.5 text-[12px]">
        <input
          type="checkbox"
          data-testid={`auto-forward-localhost-${host.hostId}`}
          checked={autoForwardLocalhost}
          onChange={(event) => setAutoForwardLocalhost(event.currentTarget.checked)}
          className="mt-0.5 size-3.5 accent-foreground"
        />
        <span>
          <span className="font-medium text-foreground">Auto-forward remote localhost links</span>
          <span className="block text-[11px] text-muted-foreground">
            Click localhost URLs in terminals on this host to open via an ephemeral local port forward in a split CEF tab.
          </span>
        </span>
      </label>
      <div className="flex flex-wrap gap-2">
        <Button type="button" variant="outline" size="sm" aria-label={`Check capabilities for ${name}`} disabled={busy || !host.generation || !nativeReady} onClick={props.onCheck}>
          Check connection
        </Button>
        <Button
          type="button"
          variant="outline"
          size="sm"
          aria-label={`Re-pair ${name}`}
          disabled={busy || props.repairBusy || !props.signedIn}
          aria-describedby={props.signedIn ? undefined : "machine-drawer-repair-reason"}
          onClick={props.onRepair}
        >
          {props.repairBusy ? "Re-pairing…" : "Pair again"}
        </Button>
        <Button type="button" variant="outline" size="sm" aria-label={`Forget ${name}`} disabled={busy || !host.generation} onClick={props.onForget}>
          Forget computer
        </Button>
        {props.onRemoveFromAccount ? (
          <Button type="button" variant="outline" size="sm" aria-label={`Remove ${name} from account`} disabled={busy} onClick={props.onRemoveFromAccount}>
            Remove from account
          </Button>
        ) : null}
      </div>
      {!props.signedIn ? (
        <p id="machine-drawer-repair-reason" data-testid="machine-drawer-repair-reason" className="text-[13px] text-muted-foreground">
          Sign in to add this machine again.
        </p>
      ) : null}
      {props.repairRequested ? (
        <p role="status" data-code="REPAIR_REQUIRES_ENROLLMENT" className="text-[13px] text-muted-foreground">
          {props.signedIn
            ? "This computer isn't added to your Ferryx account yet, so it can't be paired again from here. Sign in on that computer under Settings › Remote and it will pair automatically. Nothing was changed."
            : "Sign in above and this computer will pair again automatically. Nothing was changed."}
        </p>
      ) : null}
      {props.repairBusy ? (
        <p role="status" data-code="REPAIR_IN_PROGRESS" className="text-[13px] text-muted-foreground">
          Pairing this computer again…
        </p>
      ) : props.repairFeedback ? (
        <p
          role={props.repairFeedback.tone === "error" ? "alert" : "status"}
          data-code={props.repairFeedback.code}
          className={`text-[13px] ${props.repairFeedback.tone === "error" ? "text-destructive" : "text-muted-foreground"}`}
        >
          {props.repairFeedback.message}
        </p>
      ) : null}
      {props.confirmingForget ? (
        <ConfirmGroup
          label="Confirm forgetting computer"
          message={`Forget ${displayName} on this computer? Saved project references and files stay where they are. This does not remove projects, close remote sessions, or disconnect other devices. Pair it again to reconnect.`}
          confirmLabel="Confirm forget"
          confirmAria={`Confirm forget ${name}`}
          cancelAria="Cancel forget"
          busy={busy}
          onConfirm={props.onConfirmForget}
          onCancel={props.onCancelForget}
        />
      ) : null}
      {props.confirmingRemove && props.onConfirmRemove && props.onCancelRemove ? (
        <ConfirmGroup
          label="Confirm account removal"
          message={`Remove ${displayName} from your account? It loses access to your account and its other computers. If it is still signed in, it will rejoin on its next check; sign out on that computer to remove it for good.`}
          confirmLabel="Remove from account"
          confirmAria={`Confirm remove ${name} from account`}
          cancelAria="Cancel account removal"
          busy={busy}
          onConfirm={props.onConfirmRemove}
          onCancel={props.onCancelRemove}
        />
      ) : null}
    </div>
  );
}

export interface SshEditState {
  form: HostFormData;
  password: string;
  showAdvanced: boolean;
  onChange: (update: (form: HostFormData) => HostFormData) => void;
  onPasswordChange: (value: string) => void;
  onToggleAdvanced: () => void;
  onSubmit: (event: FormEvent) => void;
  onCancel: () => void;
}

function SshEditForm({ edit, busy }: { edit: SshEditState; busy: boolean }) {
  // The select portals into this form (inside the sheet) so it stays within the sheet's focus scope.
  const [selectContainer, setSelectContainer] = useState<HTMLFormElement | null>(null);
  const { form } = edit;
  const fill = (target: ParsedSshTarget) => {
    edit.onChange(f => applySshTarget(f, target));
    if ((target.jumpHost || target.identityFile) && !edit.showAdvanced) edit.onToggleAdvanced();
  };
  const input = (label: string, key: keyof HostFormData, placeholder?: string, required?: boolean) => (
    <div className="space-y-1">
      <Label className="text-[13px]">{label}</Label>
      <Input aria-label={label} value={form[key]} placeholder={placeholder} required={required} className="h-7 text-[13px]"
        autoComplete="off" spellCheck={false}
        onPaste={key === "hostname" ? hostnamePasteHandler(fill) : undefined}
        onChange={e => { const value = e.target.value; edit.onChange(f => ({ ...f, [key]: value })); }} />
    </div>
  );
  return (
    <form ref={setSelectContainer} onSubmit={edit.onSubmit} className="space-y-3 rounded border border-border bg-muted/30 p-3">
      <SshCommandField compact disabled={busy} onParsed={fill} />
      <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
        {input("Label", "label", form.hostname.trim() || undefined)}
        {input("Hostname", "hostname", undefined, true)}
      </div>
      <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
        {input("Username", "username")}
        {input("Port", "port")}
      </div>
      <button type="button" className="flex items-center gap-1 text-[13px] font-medium text-muted-foreground hover:text-foreground" onClick={edit.onToggleAdvanced}>
        {edit.showAdvanced ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
        {edit.showAdvanced
          ? "Hide Advanced Options"
          : "Show Advanced Options (Key, Agent, Jump Host)"}
      </button>
      {edit.showAdvanced ? (
        <div className="space-y-2 border-t border-border/50 pt-1">
          <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
            <div className="space-y-1">
              <Label className="text-[13px]">Auth Method</Label>
              <Select value={form.authMethod} onValueChange={(val: SshAuthMethod) => edit.onChange(f => ({ ...f, authMethod: val }))}>
                <FieldSelectTrigger className="w-full" aria-label="Auth Method">
                  <SelectValue />
                </FieldSelectTrigger>
                <SelectContent container={selectContainer}>
                  <SelectItem value="agent">SSH Agent</SelectItem>
                  <SelectItem value="key">Key File</SelectItem>
                  <SelectItem value="password">Password</SelectItem>
                </SelectContent>
              </Select>
              {form.authMethod === "password" ? (
                <div className="space-y-1 pt-2">
                  <Label htmlFor="edit-ssh-password" className="text-[13px]">SSH password</Label>
                  <Input id="edit-ssh-password" type="password" autoComplete="off" value={edit.password}
                    onChange={e => edit.onPasswordChange(e.target.value)} placeholder="Enter password to authenticate again" />
                </div>
              ) : null}
            </div>
            {input("Identity File", "identityFile", "~/.ssh/id_ed25519")}
          </div>
          {input("Jump Host", "jumpHost", "bastion.corp.net")}
          {input("Shell", "shell", "pwsh, cmd, wsl, zsh — or an absolute path")}
        </div>
      ) : null}
      <div className="flex justify-end gap-2 pt-1">
        <Button type="button" variant="outline" size="sm" onClick={edit.onCancel}>Cancel</Button>
        <Button type="submit" size="sm" disabled={busy}>Save Changes</Button>
      </div>
    </form>
  );
}

export interface SshDetailsProps {
  host: SshHost;
  target?: SshTargetSummary;
  discoveryRefreshing: boolean;
  test?: SshTestState;
  prepared: boolean;
  canOpenProject: boolean;
  busy: boolean;
  agentIntegrationEnabled: boolean;
  removalResult?: string;
  /** Last outcome of "Clear saved password", shown beside the button. */
  passwordFeedback?: SshPasswordFeedback | null;
  edit: SshEditState | null;
  /**
   * Saved tunnel definitions of the section, produced once by `useSshActions`. `null` means
   * this caller predates the section and renders nothing — never a request.
   */
  tunnels: SshTunnelsEditorHandlers | null;
  confirmingDelete: boolean;
  onTest: () => void;
  onPrepare: () => void;
  onRemoveIntegration: () => void;
  /** Removes the stored SSH password; only password-auth hosts show the button. */
  onClearPassword: () => void;
  onEdit: () => void;
  onToggleDisable: () => void;
  onDelete: () => void;
  onConfirmDelete: () => void;
  onCancelDelete: () => void;
}

function SshDetails(props: SshDetailsProps) {
  const { host, test, busy } = props;
  const status = sshRowStatus(props);
  if (props.edit) return <SshEditForm edit={props.edit} busy={busy} />;
  const testErrorText = typeof test?.error === "string" ? test.error : test?.error?.text;
  return (
    <div className="space-y-4">
      <MachineStatusLabel status={status} title={testErrorText || status.label} testId="machine-drawer-status" />
      <dl className="grid grid-cols-1 gap-2 sm:grid-cols-2">
        <Field label="Hostname" value={host.hostname} mono />
        <Field label="Port" value={String(host.port ?? 22)} />
        <Field label="Username" value={host.username ?? "(default)"} />
        <Field label="Auth method" value={host.authMethod} />
        {host.identityFile ? <Field label="Identity file" value={host.identityFile} mono /> : null}
        {host.jumpHost ? <Field label="Jump host" value={host.jumpHost} /> : null}
        {host.shell ? <Field label="Shell" value={host.shell} mono /> : null}
      </dl>
      {test?.error ? <ErrorNote error={test.error} className="text-[13px]" /> : null}
      {test?.environment ? (
        <div
          data-testid={`ssh-runtime-${host.id}`}
          data-platform={test.environment.platform}
          data-git={String(test.environment.git)}
          className="space-y-0.5 break-all rounded border border-border/60 bg-muted/20 p-2 text-[13px]"
        >
          <div><span className="font-semibold">Platform:</span> {test.environment.platform} ({test.environment.executor})</div>
          <div><span className="font-semibold">Git:</span> {test.environment.git ? "Installed" : "Not installed"}</div>
          <div><span className="font-semibold">Home:</span> {test.environment.home}</div>
        </div>
      ) : null}
      <div className="flex flex-wrap gap-2">
        <Button type="button" variant="outline" size="sm" aria-label={`Test connection to ${host.label}`} disabled={busy || test?.testing} onClick={props.onTest}>
          Test connection
        </Button>
        {props.agentIntegrationEnabled ? (
          <Button type="button" variant="outline" size="sm" aria-label={`Prepare agent integration on ${host.label}`} disabled={busy || Boolean(host.disabled)} onClick={props.onPrepare}>
            Prepare agent integration
          </Button>
        ) : null}
        <Button type="button" variant="outline" size="sm" aria-label={`Remove agent integration on ${host.label}`} disabled={busy || Boolean(host.disabled)} onClick={props.onRemoveIntegration}>
          Remove integration
        </Button>
        {props.removalResult ? <span className="self-center text-[13px] text-muted-foreground">{props.removalResult}</span> : null}
        <Button type="button" variant="outline" size="sm" aria-label={`Edit ${host.label}`} disabled={busy} onClick={props.onEdit}>Edit</Button>
        {host.authMethod === "password" ? (
          <Button type="button" variant="outline" size="sm" aria-label={`Clear saved password for ${host.label}`} disabled={busy} onClick={props.onClearPassword}>
            Clear saved password
          </Button>
        ) : null}
        <Button type="button" variant="outline" size="sm" aria-label={`Toggle disable ${host.label}`} disabled={busy} onClick={props.onToggleDisable}>
          {host.disabled ? "Enable" : "Disable"}
        </Button>
        <Button type="button" variant="outline" size="sm" aria-label={`Delete ${host.label}`} disabled={busy} onClick={props.onDelete}>Delete</Button>
      </div>
      {props.passwordFeedback ? (
        props.passwordFeedback.tone === "error" ? (
          <div data-testid={`ssh-password-feedback-${host.id}`} data-tone="error">
            <ErrorNote
              error={
                props.passwordFeedback.detail
                  ? { text: props.passwordFeedback.message, detail: props.passwordFeedback.detail }
                  : props.passwordFeedback.message
              }
              className="text-[13px]"
            />
          </div>
        ) : (
          <p
            role="status"
            data-testid={`ssh-password-feedback-${host.id}`}
            data-tone={props.passwordFeedback.tone}
            className="text-[13px] text-muted-foreground"
          >
            {props.passwordFeedback.message}
          </p>
        )
      ) : null}
      {props.confirmingDelete ? (
        <ConfirmGroup
          label="Confirm machine deletion"
          message={`Delete ${host.label}? This removes the saved SSH computer from Ferryx.`}
          confirmLabel="Confirm delete"
          confirmAria={`Confirm delete ${host.label}`}
          cancelAria="Cancel delete"
          busy={busy}
          onConfirm={props.onConfirmDelete}
          onCancel={props.onCancelDelete}
        />
      ) : null}
      <SshAutoForwardLocalhostToggle hostId={host.id} />
      {props.tunnels ? <SshTunnelsEditor host={host} busy={busy} {...props.tunnels} /> : null}
    </div>
  );
}

function SshAutoForwardLocalhostToggle({ hostId }: { hostId: string }) {
  const [enabled, setEnabled] = useAutoForwardLocalhost(hostId);
  return (
    <label className="flex cursor-pointer items-start gap-2 rounded border border-border/60 bg-accent/15 p-2.5 text-[12px]">
      <input
        type="checkbox"
        data-testid={`auto-forward-localhost-${hostId}`}
        checked={enabled}
        onChange={(event) => setEnabled(event.currentTarget.checked)}
        className="mt-0.5 size-3.5 accent-foreground"
      />
      <span>
        <span className="font-medium text-foreground">Auto-forward remote localhost links</span>
        <span className="block text-[11px] text-muted-foreground">
          Click localhost URLs in terminals on this host to open via an ephemeral local port forward in a split CEF tab.
        </span>
      </span>
    </label>
  );
}

export type MachineDrawerContent =
  | ({ kind: "paired" } & PairedDetailsProps)
  | ({ kind: "ssh" } & SshDetailsProps);

/**
 * Details live in a right-anchored Sheet that overlays the list, so opening it never reflows the
 * rows. On close, focus goes to the control the parent returns from returnFocusTo: the row's Details
 * button, or its "More actions" trigger when the drawer was opened from that menu.
 */
export function MachineDrawer({ content, error, errorKind = null, onClose, returnFocusTo }: {
  content: MachineDrawerContent | null;
  /** The section's action error; shown here while the drawer covers the list. */
  error: PlainError | string | null;
  /** The structured reason behind `error`, so callers assert a token instead of the sentence. */
  errorKind?: string | null;
  onClose: () => void;
  returnFocusTo: () => HTMLElement | null | undefined;
}) {
  const title = content ? (content.kind === "paired" ? pairedDisplayName(content.host) : content.host.label) : "";
  return (
    <Sheet open={content !== null} onOpenChange={open => { if (!open) onClose(); }}>
      <SheetContent
        onEscapeKeyDown={event => {
          // Escape closes only the drawer, never the Settings dialog underneath it.
          event.stopPropagation();
        }}
        onCloseAutoFocus={event => {
          const target = returnFocusTo();
          if (target && target.isConnected) {
            event.preventDefault();
            target.focus({ preventScroll: true });
          }
        }}
      >
        <div className="space-y-1 pr-6">
          <SheetTitle>{title}</SheetTitle>
          <SheetDescription>{content?.kind === "paired" ? "Paired machine" : "SSH machine"}</SheetDescription>
        </div>
        {error ? (
          <div data-testid="machine-drawer-error" data-error-kind={errorKind ?? undefined} className="flex items-start gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-2.5 text-[13px] text-destructive">
            <AlertCircle className="mt-0.5 size-4 shrink-0" />
            <ErrorNote error={error} className="min-w-0 flex-1 text-[13px]" />
          </div>
        ) : null}
        {content?.kind === "paired" ? <PairedDetails {...content} /> : content?.kind === "ssh" ? <SshDetails {...content} /> : null}
      </SheetContent>
    </Sheet>
  );
}

export function RemoveSshIntegrationDialog({ hostLabel, onCancel, onConfirm }: {
  hostLabel: string;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const { dialogRef } = useModalDialog({ onEscape: onCancel });
  const title = `Remove agent integration from ${hostLabel}?`;
  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 p-4 backdrop-blur-sm"
      onMouseDown={event => {
        event.stopPropagation();
        onCancel();
      }}
    >
      <div
        ref={dialogRef}
        role="dialog"
        aria-label={title}
        aria-modal="true"
        className="w-full max-w-md animate-enter overflow-hidden rounded-xl border border-border bg-popover shadow-elevation-4"
        onMouseDown={event => event.stopPropagation()}
      >
        <header className="flex items-center gap-2 border-b border-border px-4 py-3 text-[15px] font-semibold text-foreground">
          <Trash2 className="size-4 text-destructive" />
          {title}
        </header>
        <div className="space-y-4 p-4 text-[13px]">
          <p className="text-muted-foreground">
            Ferryx will remove the agent state hooks it installed on this computer. Files you modified after installation are kept.
          </p>
          <div className="flex justify-end gap-2">
            <button type="button" onClick={onCancel} className="rounded-md px-3 py-2 text-muted-foreground hover:bg-accent hover:text-foreground">
              Cancel
            </button>
            <button type="button" onClick={onConfirm} className="rounded-md bg-destructive px-3 py-2 font-semibold text-destructive-foreground">
              Remove
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
