import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { createPairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import type { DiscoveredRepositories, DiscoveredRepository } from "../lib/pairedDaemonContracts";
import type { MachineProjectTarget } from "../lib/machineNavigation";
import type { DirectorySource } from "../lib/remoteDirectories";
import type { RegisteredProject } from "../lib/tauri";
import { remoteHostStore, type HostEndpoint } from "../state/remoteHostStore";
import { safeRandomUUID } from "../lib/uuid";
import { RemoteDirectoryPicker } from "./RemoteDirectoryPicker";
import { useModalDialog } from "./useModalDialog";
import { pairedMachineStatus } from "../lib/machineStatus";
import { getPairedHostReachability, subscribePairedHostReachability } from "../lib/pairedHostReachability";
import { plainError, type PlainError } from "../lib/userFacingError";
import { tr } from "../mail/app/i18n/language";
import { ErrorNote } from "./ui/ErrorNote";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "./ui/select";

function unavailable(host: HostEndpoint | undefined, nativeReady: boolean): string | null {
  if (!nativeReady) return tr("Remote computers aren't available yet. Update Ferryx on this computer and try again.", "원격 컴퓨터에 아직 연결할 수 없습니다. 이 컴퓨터의 Ferryx를 업데이트한 뒤 다시 시도하세요.");
  if (!host) return tr("Add a computer in Settings > Remote, then choose it here.", "설정 > 원격에서 컴퓨터를 추가한 뒤 여기에서 선택하세요.");
  // Signing in pairs every machine of the account, so an unpaired row is mid-pairing, not a
  // state the user has to register. Never point at a manual connect step that no longer exists.
  if (host.authStatus !== "paired" || host.grantScope !== "machine") return tr("This computer is still pairing with your Ferryx account. It becomes available on its own.", "이 컴퓨터가 Ferryx 계정에 연결되는 중입니다. 잠시 후 자동으로 사용할 수 있습니다.");
  if (!host.generation || !host.machineId) return tr("Update Ferryx on this computer and that computer, then pair it again.", "이 컴퓨터와 그 컴퓨터의 Ferryx를 업데이트한 뒤 다시 연결하세요.");
  const status = pairedMachineStatus({ host, nativeReady, accountEnrolled: false,
    reachability: getPairedHostReachability(host.hostId) });
  return status.primaryEnabled ? null : status.reason;
}

export function PairedDaemonProjectForm({ onBack, onClose, onRegistered, initialTarget, initialHostId }: {
  initialTarget?: Extract<MachineProjectTarget, { kind: "pairedDaemon" }>;
  initialHostId?: string;
  onBack: () => void; onClose: () => void; onRegistered: (project: RegisteredProject) => void;
}) {
  const state = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  const [registering, setRegistering] = useState(false);
  // Escape must not dismiss mid-registration, or onRegistered is skipped for a project that did register.
  const { dialogRef } = useModalDialog({ onEscape: onClose, dismissible: !registering });
  // The select portals into this dialog so it stays inside the dialog's focus scope.
  const [dialogContainer, setDialogContainer] = useState<HTMLDivElement | null>(null);
  const setDialogNode = useCallback((node: HTMLDivElement | null) => {
    dialogRef(node);
    setDialogContainer(node);
  }, [dialogRef]);
  // Machine access needs both native readiness and the machine feature gate: an inventory that
  // reports ready while features are disabled must fail closed, not offer a dead picker.
  const nativeReady = state.nativeStatus === "ready" && state.machineFeaturesEnabled === true;
  const hosts = Object.values(state.hosts);
  const reachabilitySnapshot = useSyncExternalStore(subscribePairedHostReachability,
    () => JSON.stringify(hosts.map(row => getPairedHostReachability(row.hostId))));
  const [selectedHostId, setHostId] = useState(initialHostId ?? "");
  useEffect(() => {
    if (initialTarget || selectedHostId) return;
    const eligible = hosts.find(row => unavailable(row, nativeReady) === null);
    if (eligible) setHostId(eligible.hostId);
  }, [hosts, initialTarget, selectedHostId, nativeReady, reachabilitySnapshot]);
  const hostId = initialTarget?.hostId ?? selectedHostId;
  const host = state.hosts[hostId];
  const issue = initialTarget && host?.generation !== initialTarget.generation
    ? tr("This computer's sign-in changed. Go to Settings > Remote and check it again.", "이 컴퓨터의 연결 정보가 바뀌었습니다. 설정 > 원격에서 다시 확인하세요.")
    : unavailable(host, nativeReady);
  const key = JSON.stringify([hostId, host?.generation, issue]);
  // Remounting discards selected paths, cached listings, negotiated capabilities and pending UI adoption.
  return <div className="fixed inset-0 z-40 flex items-center justify-center bg-black/45 p-6" role="presentation">
    <div ref={setDialogNode} role="dialog" aria-modal="true" aria-label={tr("Add Project from Computer", "연결된 컴퓨터 프로젝트 추가")} className="w-full max-w-[480px] space-y-3 rounded-lg border border-border bg-popover p-3 shadow-elevation-4">
      <h2 className="text-[13px] font-medium">{tr("Add Project from Computer", "컴퓨터에서 프로젝트 추가")}</h2>
      <p className="text-xs text-muted-foreground">{tr("Browse folders on that computer without SSH. Add or manage computers in Settings > Remote.", "SSH 없이 그 컴퓨터의 폴더를 탐색합니다. 설정 > 원격에서 컴퓨터를 추가하거나 관리하세요.")}</p>
      <PairedFolder key={key} host={host} issue={issue} onClose={onClose} onBack={onBack} onRegistered={onRegistered} onBusyChange={setRegistering}
        hostSelector={(busy) => <label className="block text-xs">{tr("Paired machine", "연결된 컴퓨터")}
          <Select value={hostId} disabled={busy || !!initialTarget} onValueChange={setHostId}>
            <SelectTrigger aria-label={tr("Paired machine", "연결된 컴퓨터")} className="mt-1 h-8 text-xs">
              <SelectValue placeholder={tr("Select a paired computer", "연결된 컴퓨터 선택")}>{host?.displayName ?? host?.name}</SelectValue>
            </SelectTrigger>
            <SelectContent container={dialogContainer}>
              {hosts.map(row => <SelectItem key={row.hostId} value={row.hostId}
                disabled={unavailable(row, nativeReady) !== null}>{row.displayName ?? row.name}</SelectItem>)}
            </SelectContent>
          </Select>
        </label>} />
    </div>
  </div>;
}

function PairedFolder({ host, issue, hostSelector, onClose, onBack, onRegistered, onBusyChange }: {
  host: HostEndpoint | undefined; issue: string | null; hostSelector: (busy: boolean) => React.ReactNode;
  onClose: () => void; onBack: () => void; onRegistered: (project: RegisteredProject) => void;
  onBusyChange: (busy: boolean) => void;
}) {
  const adapter = useMemo(() => host && !issue ? createPairedDaemonProjectAdapter({ hostId: host.hostId, generation: host.generation! }) : null, [host?.hostId, host?.generation, issue]);
  const [ready, setReady] = useState(false);
  const [discovery, setDiscovery] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);
  const [path, setPath] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const alive = useRef(false);
  const submitting = useRef(false);
  const select = useCallback((value: string | null) => setPath(value), []);
  useEffect(() => {
    onBusyChange(busy);
    return () => onBusyChange(false);
  }, [busy, onBusyChange]);
  useEffect(() => {
    alive.current = true;
    if (adapter) void adapter.capabilities().then(result => {
      if (!alive.current) return;
      if (!result.capabilities.includes("directoryBrowseV1") || !result.capabilities.includes("machineWorkspaceV1")) {
        setError(tr("Update Ferryx on that computer to browse folders and add projects.", "폴더를 탐색하고 프로젝트를 추가하려면 그 컴퓨터의 Ferryx를 업데이트하세요."));
      } else {
        setDiscovery(result.capabilities.includes("repoDiscoveryV1"));
        setReady(true);
      }
    }).catch(cause => { if (alive.current) setError(plainError(cause, tr("Couldn't reach that computer.", "그 컴퓨터에 연결하지 못했습니다."))); });
    return () => { alive.current = false; };
  }, [adapter]);
  const source = useMemo<DirectorySource | undefined>(() => adapter ? {
    key: JSON.stringify(adapter.context), directories: (value, hidden) => adapter.directories(value ?? undefined, hidden),
  } : undefined, [adapter]);
  // Stable per adapter so the list scans once per captured host generation.
  const discover = useMemo(() => adapter ? () => adapter.discoverRepos() : undefined, [adapter]);
  const openDiscovered = async (repo: DiscoveredRepository) => {
    if (!adapter || !ready || submitting.current) return;
    if (repo.registeredWorkspaceId !== null && repo.remoteWorkspaceId !== null) {
      onRegistered({ workspaceId: repo.registeredWorkspaceId, repoRoot: repo.repoRoot, gitBranch: repo.branch,
        gitCommonDir: repo.gitCommonDir, target: repo.target, remoteWorkspaceId: repo.remoteWorkspaceId });
      onClose();
      return;
    }
    submitting.current = true; setBusy(true); setError(null);
    try {
      const project = await adapter.registerProject({ requestId: safeRandomUUID(), repoPath: repo.repoRoot });
      if (!alive.current) return;
      onRegistered(project);
      onClose();
    } catch (cause) {
      if (alive.current) setError(plainError(cause, tr("Couldn't add the project.", "프로젝트를 추가하지 못했습니다.")));
    } finally { submitting.current = false; if (alive.current) setBusy(false); }
  };
  const visibleError = issue ?? error;
  return <form className="space-y-3" onSubmit={async event => {
    event.preventDefault();
    if (!adapter || !ready || !path || submitting.current) return;
    submitting.current = true; setBusy(true); setError(null);
    try {
      const project = await adapter.registerProject({ requestId: safeRandomUUID(), repoPath: path });
      if (!alive.current) return;
      onRegistered(project);
      onClose();
    } catch (cause) {
      if (alive.current) setError(plainError(cause, tr("Couldn't add the project.", "프로젝트를 추가하지 못했습니다.")));
    } finally { submitting.current = false; if (alive.current) setBusy(false); }
  }}>
    {hostSelector(busy)}
    {visibleError ? <ErrorNote error={visibleError} className="text-xs" /> : null}
    {!issue && !ready && !error ? <p role="status" className="text-xs">{tr("Checking that computer…", "컴퓨터를 확인하는 중…")}</p> : null}
    {ready && discovery && discover ? <DiscoveredRepositoriesList discover={discover} disabled={busy} onOpen={openDiscovered} /> : null}
    {ready && source ? <RemoteDirectoryPicker source={source} disabled={busy} onSelect={select} /> : null}
    <div className="flex justify-end gap-2 border-t border-border pt-2">
      <button type="button" disabled={busy} onClick={onBack} className="rounded border px-3 py-1 text-xs">{tr("Back", "뒤로")}</button>
      <button type="button" disabled={busy} onClick={onClose} className="rounded border px-3 py-1 text-xs disabled:opacity-50">{tr("Cancel", "취소")}</button>
      <button type="submit" data-testid="add-project-confirm-paired" disabled={busy || !ready || !path || !!issue}
        className="rounded bg-primary px-3 py-1 text-xs text-primary-foreground disabled:opacity-50">{busy ? tr("Adding…", "추가하는 중…") : tr("Add Project", "프로젝트 추가")}</button>
    </div>
  </form>;
}

function DiscoveredRepositoriesList({ discover, disabled, onOpen }: {
  discover: () => Promise<DiscoveredRepositories>; disabled: boolean; onOpen: (repo: DiscoveredRepository) => void;
}) {
  const [result, setResult] = useState<DiscoveredRepositories | null>(null);
  const [failed, setFailed] = useState<PlainError | null>(null);
  useEffect(() => {
    let current = true;
    void discover().then(value => { if (current) setResult(value); })
      .catch(cause => { if (current) setFailed(plainError(cause, tr("Couldn't scan for repositories.", "저장소를 찾지 못했습니다."))); });
    return () => { current = false; };
  }, [discover]);
  return <section aria-label={tr("Discovered repositories", "발견된 저장소")} className="space-y-1">
    <h3 className="text-xs font-medium">{tr("Discovered repositories", "발견된 저장소")}</h3>
    {failed ? <ErrorNote error={failed} className="text-xs text-muted-foreground" />
      : !result ? <p role="status" className="text-xs text-muted-foreground">{tr("Scanning for repositories…", "저장소를 찾는 중…")}</p>
      : result.repos.length === 0 ? <p className="text-xs text-muted-foreground">{tr(`No repositories found under ${result.path}.`, `${result.path}에서 저장소를 찾지 못했습니다.`)}</p>
      : <ul className="max-h-40 space-y-1 overflow-y-auto">
        {result.repos.map(repo => <li key={repo.repoRoot} data-testid="discovered-repo" className="flex items-center gap-2 rounded border border-border px-2 py-1 text-xs">
          <span className="min-w-0 flex-1 truncate" title={repo.repoRoot}>{repo.repoRoot}</span>
          {repo.branch ? <span className="shrink-0 text-muted-foreground">{repo.branch}</span> : null}
          {repo.isLinkedWorktree ? <span className="shrink-0 rounded border border-border px-1 text-[10px]">{tr("worktree", "워크트리")}</span> : null}
          <button type="button" disabled={disabled} onClick={() => onOpen(repo)} className="shrink-0 rounded border px-2 py-0.5 disabled:opacity-50">
            {repo.registeredWorkspaceId ? tr("Open", "열기") : tr("Add & open", "추가하고 열기")}
          </button>
        </li>)}
      </ul>}
    {result?.truncated ? <p className="text-xs text-muted-foreground">{tr("Showing partial results; browse below for other folders.", "일부 결과만 표시됩니다. 다른 폴더는 아래에서 찾아보세요.")}</p> : null}
  </section>;
}
