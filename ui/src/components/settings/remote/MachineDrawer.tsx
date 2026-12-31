import { useState, type FormEvent } from "react";
import { AlertCircle, ChevronDown, ChevronRight, Trash2 } from "lucide-react";
import { MACHINE_STATUS_EXPLANATIONS } from "../../../lib/machineStatus";
import type { SshAuthMethod, SshHost, SshRemoteEnvironment, SshTargetSummary } from "../../../lib/sshHosts";
import type { HostFormData } from "../AddMachineModal";
import { applySshTarget, hostnamePasteHandler, SshCommandField } from "./SshCommandField";
import type { ParsedSshTarget } from "../../../lib/sshTarget";
import type { PlainError } from "../../../lib/userFacingError";
import { tr } from "../../../mail/app/i18n/language";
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
        <Button type="button" variant="outline" size="sm" disabled={busy} aria-label={cancelAria} onClick={onCancel}>{tr("Cancel", "취소")}</Button>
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
  const name = host.name;
  const displayName = pairedDisplayName(host);
  return (
    <div className="space-y-4">
      <MachineStatusLabel status={status} testId="machine-drawer-status" />
      {status.code !== "READY" && MACHINE_STATUS_EXPLANATIONS[status.code] ? (
        <p className="text-[13px] text-muted-foreground">{MACHINE_STATUS_EXPLANATIONS[status.code]}</p>
      ) : null}
      <dl className="grid grid-cols-1 gap-2 sm:grid-cols-2">
        <Field label={tr("Machine ID", "컴퓨터 ID")} value={host.machineId ?? ""} mono />
        <Field label={tr("Relay", "릴레이")} value={host.relayOrigin ?? ""} mono />
        <Field label={tr("Connection", "연결 방식")} value={host.transport} />
        <Field label={tr("Pairing version", "연결 버전")} value={host.generation ?? tr("Unknown", "알 수 없음")} />
        <Field label={tr("Access level", "접근 권한")} value={host.grantScope ?? tr("Unknown", "알 수 없음")} />
        <Field label={tr("Access status", "접근 상태")} value={host.authStatus} />
        {props.lastSeenAt ? <Field label={tr("Last seen", "마지막 확인")} value={formatLastSeen(props.lastSeenAt)} /> : null}
      </dl>
      <div className="flex flex-wrap gap-2">
        <Button type="button" variant="outline" size="sm" aria-label={tr(`Check capabilities for ${name}`, `${name} 연결 확인`)} disabled={busy || !host.generation || !nativeReady} onClick={props.onCheck}>
          {tr("Check connection", "연결 확인")}
        </Button>
        <Button
          type="button"
          variant="outline"
          size="sm"
          aria-label={tr(`Re-pair ${name}`, `${name} 다시 연결`)}
          disabled={busy || props.repairBusy || !props.signedIn}
          aria-describedby={props.signedIn ? undefined : "machine-drawer-repair-reason"}
          onClick={props.onRepair}
        >
          {props.repairBusy ? tr("Re-pairing…", "다시 연결하는 중…") : tr("Pair again", "다시 연결")}
        </Button>
        <Button type="button" variant="outline" size="sm" aria-label={tr(`Forget ${name}`, `${name} 연결 해제`)} disabled={busy || !host.generation} onClick={props.onForget}>
          {tr("Forget computer", "연결 해제")}
        </Button>
        {props.onRemoveFromAccount ? (
          <Button type="button" variant="outline" size="sm" aria-label={tr(`Remove ${name} from account`, `계정에서 ${name} 제거`)} disabled={busy} onClick={props.onRemoveFromAccount}>
            {tr("Remove from account", "계정에서 제거")}
          </Button>
        ) : null}
      </div>
      {!props.signedIn ? (
        <p id="machine-drawer-repair-reason" data-testid="machine-drawer-repair-reason" className="text-[13px] text-muted-foreground">
          {tr("Sign in to add this machine again.", "이 컴퓨터를 다시 추가하려면 로그인하세요.")}
        </p>
      ) : null}
      {props.repairRequested ? (
        <p role="status" data-code="REPAIR_REQUIRES_ENROLLMENT" className="text-[13px] text-muted-foreground">
          {props.signedIn
            ? tr(
              "This computer isn't added to your Ferryx account yet, so it can't be paired again from here. Sign in on that computer under Settings › Remote and it will pair automatically. Nothing was changed.",
              "이 컴퓨터는 아직 Ferryx 계정에 등록되지 않아 여기에서 다시 연결할 수 없습니다. 그 컴퓨터의 설정 › 원격에서 로그인하면 자동으로 연결됩니다. 변경된 내용은 없습니다.",
            )
            : tr(
              "Sign in above and this computer will pair again automatically. Nothing was changed.",
              "위에서 로그인하면 이 컴퓨터가 자동으로 다시 연결됩니다. 변경된 내용은 없습니다.",
            )}
        </p>
      ) : null}
      {props.repairBusy ? (
        <p role="status" data-code="REPAIR_IN_PROGRESS" className="text-[13px] text-muted-foreground">
          {tr("Pairing this computer again…", "이 컴퓨터를 다시 연결하는 중…")}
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
          label={tr("Confirm forgetting computer", "연결 해제 확인")}
          message={tr(
            `Forget ${displayName} on this computer? Saved project references and files stay where they are. This does not remove projects, close remote sessions, or disconnect other devices. Pair it again to reconnect.`,
            `이 컴퓨터에서 ${displayName}의 연결을 해제할까요? 저장된 프로젝트와 파일은 그대로 유지됩니다. 프로젝트가 삭제되거나 원격 세션이 닫히지 않으며 다른 기기에도 영향을 주지 않습니다. 다시 연결하려면 페어링하세요.`,
          )}
          confirmLabel={tr("Confirm forget", "연결 해제")}
          confirmAria={tr(`Confirm forget ${name}`, `${name} 연결 해제 확인`)}
          cancelAria={tr("Cancel forget", "연결 해제 취소")}
          busy={busy}
          onConfirm={props.onConfirmForget}
          onCancel={props.onCancelForget}
        />
      ) : null}
      {props.confirmingRemove && props.onConfirmRemove && props.onCancelRemove ? (
        <ConfirmGroup
          label={tr("Confirm account removal", "계정 제거 확인")}
          message={tr(
            `Remove ${displayName} from your account? It loses access to your account and its other computers. If it is still signed in, it will rejoin on its next check; sign out on that computer to remove it for good.`,
            `계정에서 ${displayName}을(를) 제거할까요? 계정과 다른 컴퓨터에 접근할 수 없게 됩니다. 그 컴퓨터에 아직 로그인되어 있다면 다음 확인 시 다시 연결되므로, 완전히 제거하려면 그 컴퓨터에서 로그아웃하세요.`,
          )}
          confirmLabel={tr("Remove from account", "계정에서 제거")}
          confirmAria={tr(`Confirm remove ${name} from account`, `계정에서 ${name} 제거 확인`)}
          cancelAria={tr("Cancel account removal", "계정 제거 취소")}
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
        {input(tr("Label", "이름"), "label", form.hostname.trim() || undefined)}
        {input(tr("Hostname", "호스트 이름"), "hostname", undefined, true)}
      </div>
      <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
        {input(tr("Username", "사용자 이름"), "username")}
        {input(tr("Port", "포트"), "port")}
      </div>
      <button type="button" className="flex items-center gap-1 text-[13px] font-medium text-muted-foreground hover:text-foreground" onClick={edit.onToggleAdvanced}>
        {edit.showAdvanced ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
        {edit.showAdvanced
          ? tr("Hide Advanced Options", "고급 옵션 숨기기")
          : tr("Show Advanced Options (Key, Agent, Jump Host)", "고급 옵션 보기 (키, 에이전트, 점프 호스트)")}
      </button>
      {edit.showAdvanced ? (
        <div className="space-y-2 border-t border-border/50 pt-1">
          <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
            <div className="space-y-1">
              <Label className="text-[13px]">{tr("Auth Method", "인증 방식")}</Label>
              <Select value={form.authMethod} onValueChange={(val: SshAuthMethod) => edit.onChange(f => ({ ...f, authMethod: val }))}>
                <FieldSelectTrigger className="w-full" aria-label={tr("Auth Method", "인증 방식")}>
                  <SelectValue />
                </FieldSelectTrigger>
                <SelectContent container={selectContainer}>
                  <SelectItem value="agent">{tr("SSH Agent", "SSH 에이전트")}</SelectItem>
                  <SelectItem value="key">{tr("Key File", "키 파일")}</SelectItem>
                  <SelectItem value="password">{tr("Password", "비밀번호")}</SelectItem>
                </SelectContent>
              </Select>
              {form.authMethod === "password" ? (
                <div className="space-y-1 pt-2">
                  <Label htmlFor="edit-ssh-password" className="text-[13px]">{tr("SSH password", "SSH 비밀번호")}</Label>
                  <Input id="edit-ssh-password" type="password" autoComplete="off" value={edit.password}
                    onChange={e => edit.onPasswordChange(e.target.value)} placeholder={tr("Enter password to authenticate again", "다시 인증할 비밀번호를 입력하세요")} />
                </div>
              ) : null}
            </div>
            {input(tr("Identity File", "인증 키 파일"), "identityFile", "~/.ssh/id_ed25519")}
          </div>
          {input(tr("Jump Host", "점프 호스트"), "jumpHost", "bastion.corp.net")}
          {input(tr("Shell", "셸"), "shell", tr("pwsh, cmd, wsl, zsh — or an absolute path", "pwsh, cmd, wsl, zsh 또는 절대 경로"))}
        </div>
      ) : null}
      <div className="flex justify-end gap-2 pt-1">
        <Button type="button" variant="outline" size="sm" onClick={edit.onCancel}>{tr("Cancel", "취소")}</Button>
        <Button type="submit" size="sm" disabled={busy}>{tr("Save Changes", "변경 사항 저장")}</Button>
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
        <Field label={tr("Hostname", "호스트 이름")} value={host.hostname} mono />
        <Field label={tr("Port", "포트")} value={String(host.port ?? 22)} />
        <Field label={tr("Username", "사용자 이름")} value={host.username ?? tr("(default)", "(기본값)")} />
        <Field label={tr("Auth method", "인증 방식")} value={host.authMethod} />
        {host.identityFile ? <Field label={tr("Identity file", "인증 키 파일")} value={host.identityFile} mono /> : null}
        {host.jumpHost ? <Field label={tr("Jump host", "점프 호스트")} value={host.jumpHost} /> : null}
        {host.shell ? <Field label={tr("Shell", "셸")} value={host.shell} mono /> : null}
      </dl>
      {test?.error ? <ErrorNote error={test.error} className="text-[13px]" /> : null}
      {test?.environment ? (
        <div
          data-testid={`ssh-runtime-${host.id}`}
          data-platform={test.environment.platform}
          data-git={String(test.environment.git)}
          className="space-y-0.5 break-all rounded border border-border/60 bg-muted/20 p-2 text-[13px]"
        >
          <div><span className="font-semibold">{tr("Platform:", "플랫폼:")}</span> {test.environment.platform} ({test.environment.executor})</div>
          <div><span className="font-semibold">{tr("Git:", "Git:")}</span> {test.environment.git ? tr("Installed", "설치됨") : tr("Not installed", "설치되지 않음")}</div>
          <div><span className="font-semibold">{tr("Home:", "홈:")}</span> {test.environment.home}</div>
        </div>
      ) : null}
      <div className="flex flex-wrap gap-2">
        <Button type="button" variant="outline" size="sm" aria-label={tr(`Test connection to ${host.label}`, `${host.label} 연결 테스트`)} disabled={busy || test?.testing} onClick={props.onTest}>
          {tr("Test connection", "연결 테스트")}
        </Button>
        {props.agentIntegrationEnabled ? (
          <Button type="button" variant="outline" size="sm" aria-label={tr(`Prepare agent integration on ${host.label}`, `${host.label}에 에이전트 연동 준비`)} disabled={busy || Boolean(host.disabled)} onClick={props.onPrepare}>
            {tr("Prepare agent integration", "에이전트 연동 준비")}
          </Button>
        ) : null}
        <Button type="button" variant="outline" size="sm" aria-label={tr(`Remove agent integration on ${host.label}`, `${host.label}에서 에이전트 연동 제거`)} disabled={busy || Boolean(host.disabled)} onClick={props.onRemoveIntegration}>
          {tr("Remove integration", "연동 제거")}
        </Button>
        {props.removalResult ? <span className="self-center text-[13px] text-muted-foreground">{props.removalResult}</span> : null}
        <Button type="button" variant="outline" size="sm" aria-label={tr(`Edit ${host.label}`, `${host.label} 편집`)} disabled={busy} onClick={props.onEdit}>{tr("Edit", "편집")}</Button>
        {host.authMethod === "password" ? (
          <Button type="button" variant="outline" size="sm" aria-label={tr(`Clear saved password for ${host.label}`, `${host.label}의 저장된 비밀번호 삭제`)} disabled={busy} onClick={props.onClearPassword}>
            {tr("Clear saved password", "저장된 비밀번호 삭제")}
          </Button>
        ) : null}
        <Button type="button" variant="outline" size="sm" aria-label={tr(`Toggle disable ${host.label}`, `${host.label} 사용 전환`)} disabled={busy} onClick={props.onToggleDisable}>
          {host.disabled ? tr("Enable", "사용") : tr("Disable", "사용 안 함")}
        </Button>
        <Button type="button" variant="outline" size="sm" aria-label={tr(`Delete ${host.label}`, `${host.label} 삭제`)} disabled={busy} onClick={props.onDelete}>{tr("Delete", "삭제")}</Button>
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
          label={tr("Confirm machine deletion", "컴퓨터 삭제 확인")}
          message={tr(
            `Delete ${host.label}? This removes the saved SSH computer from Ferryx.`,
            `${host.label}을(를) 삭제할까요? 저장된 SSH 컴퓨터가 Ferryx에서 제거됩니다.`,
          )}
          confirmLabel={tr("Confirm delete", "삭제 확인")}
          confirmAria={tr(`Confirm delete ${host.label}`, `${host.label} 삭제 확인`)}
          cancelAria={tr("Cancel delete", "삭제 취소")}
          busy={busy}
          onConfirm={props.onConfirmDelete}
          onCancel={props.onCancelDelete}
        />
      ) : null}
      {props.tunnels ? <SshTunnelsEditor host={host} busy={busy} {...props.tunnels} /> : null}
    </div>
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
          <SheetDescription>{content?.kind === "paired" ? tr("Paired machine", "연결된 컴퓨터") : tr("SSH machine", "SSH 컴퓨터")}</SheetDescription>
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
  const title = tr(`Remove agent integration from ${hostLabel}?`, `${hostLabel}에서 에이전트 연동을 제거할까요?`);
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
            {tr(
              "Ferryx will remove the agent state hooks it installed on this computer. Files you modified after installation are kept.",
              "Ferryx가 이 컴퓨터에 설치한 에이전트 상태 훅을 제거합니다. 설치 이후 직접 수정한 파일은 그대로 유지됩니다.",
            )}
          </p>
          <div className="flex justify-end gap-2">
            <button type="button" onClick={onCancel} className="rounded-md px-3 py-2 text-muted-foreground hover:bg-accent hover:text-foreground">
              {tr("Cancel", "취소")}
            </button>
            <button type="button" onClick={onConfirm} className="rounded-md bg-destructive px-3 py-2 font-semibold text-destructive-foreground">
              {tr("Remove", "제거")}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
