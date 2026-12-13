import { useCallback, useEffect, useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  Download,
  MonitorCog,
  RotateCcw,
  RotateCw,
  Server,
  TerminalSquare,
  X,
} from "lucide-react";

import {
  loadRevealOnWorktreeCreate,
  loadSidebarOpenStartup,
  saveRevealOnWorktreeCreate,
  saveSidebarOpenStartup,
  useGeneralSettings,
} from "../../lib/generalSettings";
import {
  applyStagedUpdate,
  cancelUpdateDownload,
  checkForUpdate,
  downloadAndInstallUpdate,
  getBackgroundUpdateDownload,
  getCurrentVersion,
  getUpdateStatus,
  relaunchApp,
  getUpdateChannel,
  setBackgroundUpdateDownload,
  setUpdateChannel,
  subscribeUpdateStatus,
  updatesManagedExternally,
  type UpdateChannel,
  type UpdateStatus,
} from "../../lib/updater";
import {
  getCliLauncherStatus,
  getDaemonSupervisor,
  installCliLauncher,
  isTauriRuntime,
  setDaemonSupervisor,
} from "../../lib/tauri";
import {
  listPredecessors,
  retirePredecessor,
  type ListPredecessorsResult,
  type PredecessorInfo,
  type RetireSessionResult,
} from "../../lib/daemonPredecessors";
import { listWorkspaceSnapshots } from "../../state/workspaceSnapshotCache";
import { classifyNavigatorPlatform } from "../../lib/platform";
import { saveAdvancedFeatures, useAdvancedFeatures } from "../../lib/advancedFeatures";
import { applyStarNagEnabled } from "../../lib/starNag";
import { isTerminalTab, type CliLauncherStatus, type LayoutState } from "../../lib/types";

import { SettingRow, SettingsHeading } from "./primitives";
import { Alert, AlertDescription } from "../ui/alert";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { Progress } from "../ui/progress";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "../ui/select";
import { Switch } from "../ui/switch";

function updateStatusMessage(status: UpdateStatus): string {
  switch (status.state) {
    case "checking":
      return "Checking for updates…";
    case "available":
      if (status.lastFailure === "stalled") {
        return `Download of version ${status.version} stalled. Nothing was installed; retry when ready.`;
      }
      if (status.lastFailure === "cancelled") {
        return `Download of version ${status.version} was cancelled. Nothing was installed.`;
      }
      return `Version ${status.version} is available.`;
    case "downloading":
      if (status.installing) return `Installing version ${status.version}…`;
      if (status.cancelRequested) return "Cancelling download…";
      return `Downloading version ${status.version}…`;
    case "staged":
      return `Version ${status.version} is downloaded and ready to restart.`;
    case "downloaded":
      return `Version ${status.version} is ready to install.`;
    case "error":
      return `Update failed: ${status.error}`;
    case "idle":
      return "Ferryx is up to date.";
  }
}

type ExternallyManagedHost = "windows" | "linux" | "unknown";

/**
 * Host platform of the running desktop shell. `updatesManagedExternally()` answers with one
 * boolean for two different owners — the Microsoft Store on Windows and the distribution
 * package manager on a Linux deb/rpm install — so the card has to name the owner this host
 * actually has. The remote web client never reaches that branch: outside the desktop runtime
 * the probe fails and reports `false`, so the webview platform is the host platform here.
 */
function externallyManagedHost(): ExternallyManagedHost {
  if (typeof navigator === "undefined") return "unknown";
  const platform = classifyNavigatorPlatform(navigator);
  return platform === "windows" || platform === "linux" ? platform : "unknown";
}

function externallyManagedUpdateMessage(host: ExternallyManagedHost): string {
  if (host === "windows") return "Updates are managed by the Microsoft Store.";
  if (host === "linux") return "Updates are managed by your system package manager.";
  return "Updates for this install are managed outside the app.";
}

export function SoftwareUpdateCard() {
  const [status, setStatus] = useState<UpdateStatus>(() => getUpdateStatus());
  const [channel, setChannel] = useState<UpdateChannel>(() => getUpdateChannel());
  const [currentVersion, setCurrentVersion] = useState<string | null>(null);
  const [managedExternally, setManagedExternally] = useState<boolean>(false);
  const [backgroundDownload, setBackgroundDownload] = useState<boolean>(() => getBackgroundUpdateDownload());

  useEffect(() => subscribeUpdateStatus(setStatus), []);

  useEffect(() => {
    let active = true;
    void getCurrentVersion().then((version) => {
      if (active) setCurrentVersion(version);
    });
    void updatesManagedExternally().then((managed) => {
      if (active) setManagedExternally(managed);
    });
    return () => {
      active = false;
    };
  }, []);

  if (managedExternally) {
    return (
      <Card className="rounded-lg border border-border bg-card p-4">
        <h3 className="text-[12px] font-semibold">Software Update</h3>
        <p className="mt-1 text-[12px] leading-5 text-muted-foreground">
          Current version {currentVersion ?? "unknown"}. {externallyManagedUpdateMessage(externallyManagedHost())}
        </p>
      </Card>
    );
  }

  const busy = status.state === "checking" || status.state === "downloading";
  const isAvailable = status.state === "available";
  const isStaged = status.state === "staged";
  const isDownloaded = status.state === "downloaded";
  const isActionable = isAvailable || isDownloaded;
  const isReadyToRestart = isStaged || isDownloaded;
  // Installation is not cancellable, so Cancel exists only while bytes are still downloading.
  const isCancellable = status.state === "downloading" && !status.installing;
  const percent = Math.round((status.downloadProgress ?? 0) * 100);

  let statusClassName = "text-foreground";
  if (isReadyToRestart) statusClassName = "flex items-center gap-1.5 font-medium text-status-success";
  if (status.state === "error" || status.lastFailure === "stalled") statusClassName = "text-destructive";

  const handleInstallAndRelaunch = () => {
    if (isAvailable) {
      // The button promises install AND relaunch, so finish the job once the download stages;
      // otherwise the card sits on "ready to install" waiting for an identical second click.
      void downloadAndInstallUpdate().then(() => {
        if (getUpdateStatus().state === "downloaded") return relaunchApp();
      });
      return;
    }
    if (isDownloaded) void relaunchApp();
  };

  return (
    <Card className="rounded-lg border border-border bg-card p-4">
      <h3 className="text-[12px] font-semibold">Software Update</h3>
      <p className="mt-1 text-[12px] leading-5 text-muted-foreground">
        Current version {currentVersion ?? "unknown"}. Updates are signed and verified before they install.
      </p>
      <p className="mt-1 text-[11px] leading-4 text-muted-foreground">
        Ferryx restarts, but active agents and terminal sessions continue in the background.
      </p>
      <div className="mt-3 flex items-center justify-between gap-3">
        <div>
          <p className="text-[12px] font-medium">Update channel</p>
          <p className="text-[11px] leading-4 text-muted-foreground">
            Beta gets pre-release builds first. Switching back to Stable waits for the next stable release.
          </p>
        </div>
        <Select
          value={channel}
          disabled={busy || isDownloaded}
          onValueChange={(value) => {
            const next: UpdateChannel = value === "beta" ? "beta" : "stable";
            setChannel(next);
            void setUpdateChannel(next);
          }}
        >
          <SelectTrigger aria-label="Update channel" className="h-8 w-[140px] text-[12px]">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="stable">Stable</SelectItem>
            <SelectItem value="beta">Beta</SelectItem>
          </SelectContent>
        </Select>
      </div>
      <div className="mt-1">
        <SettingRow
          label="Download updates in background"
          description="Fetch an available update without installing it, so restarting is all that is left. Sessions keep running until you restart."
        >
          <Switch
            id="general-background-update-download"
            aria-label="Download updates in background"
            checked={backgroundDownload}
            disabled={isReadyToRestart}
            onCheckedChange={(checked) => {
              setBackgroundDownload(checked);
              setBackgroundUpdateDownload(checked);
            }}
          />
        </SettingRow>
      </div>
      <p
        data-testid="settings-update-status"
        aria-live="polite"
        className={`mt-2 text-[12px] leading-5 ${statusClassName}`}
      >
        {isReadyToRestart ? <CheckCircle2 className="size-3.5 shrink-0" /> : null}
        <span>{updateStatusMessage(status)}</span>
      </p>
      {status.state === "downloading" || isReadyToRestart ? (
        <Progress
          value={percent}
          aria-label="Update download progress"
          className={`mt-2 h-1.5 w-full bg-accent ${
            isReadyToRestart ? "[&>div]:bg-status-success" : "[&>div]:bg-foreground"
          }`}
        />
      ) : null}
      <div className="mt-3 flex flex-wrap items-center gap-2">
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => void checkForUpdate()}
          disabled={busy || isReadyToRestart}
          className="no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md border border-border px-2 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
        >
          <RotateCw className="size-3" />
          Check for Updates
        </Button>
        {isStaged ? (
          <Button
            type="button"
            variant="default"
            size="sm"
            onClick={() => void applyStagedUpdate()}
            data-variant="primary"
            className="no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md bg-primary px-2 text-[11px] font-medium text-primary-foreground shadow-sm transition-colors hover:bg-primary/90"
          >
            <RotateCcw className="size-3" />
            Restart to update
          </Button>
        ) : (
          <Button
            type="button"
            variant={isActionable ? "default" : "outline"}
            size="sm"
            onClick={handleInstallAndRelaunch}
            disabled={!isActionable}
            data-variant={isActionable ? "primary" : "secondary"}
            className={`no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md px-2 text-[11px] font-medium transition-colors ${
              isActionable
                ? "bg-primary text-primary-foreground hover:bg-primary/90 shadow-sm"
                : "border border-border text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
            }`}
          >
            <RotateCcw className="size-3" />
            {isAvailable && status.lastFailure ? "Retry Install and Relaunch" : "Install and Relaunch"}
          </Button>
        )}
        {isCancellable ? (
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void cancelUpdateDownload()}
            disabled={status.cancelRequested === true}
            className="no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md border border-border px-2 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
          >
            <X className="size-3" />
            Cancel
          </Button>
        ) : null}
      </div>
    </Card>
  );
}

export function CliLauncherCard() {
  const [status, setStatus] = useState<CliLauncherStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [installing, setInstalling] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const refreshStatus = useCallback(async () => {
    try {
      setError(null);
      setStatus(await getCliLauncherStatus());
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to retrieve CLI launcher status");
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refreshStatus();
  }, [refreshStatus]);

  const handleInstall = async () => {
    setInstalling(true);
    setError(null);
    try {
      setStatus(await installCliLauncher());
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to install CLI launcher");
    } finally {
      setInstalling(false);
    }
  };

  return (
    <Card className="rounded-lg border border-border bg-card p-4">
      <div className="flex items-center gap-2">
        <TerminalSquare className="size-4 text-muted-foreground" />
        <h3 className="text-[12px] font-semibold">Ferryx CLI</h3>
      </div>
      {status?.isSupported !== false ? (
        <p className="mt-1 text-[12px] leading-5 text-muted-foreground">
          Ferryx does not alter shell profiles or PATH. Ensure{" "}
          <code className="rounded bg-muted px-1 py-0.5 font-mono text-[11px] text-foreground">~/.local/bin</code> is on
          PATH, then open a new terminal.
        </p>
      ) : null}

      {error ? (
        <Alert
          variant="destructive"
          className="mt-3 flex items-start gap-2 rounded-md border border-destructive/20 bg-destructive/10 p-2.5 text-[11px] text-destructive [&>svg]:static [&>svg~*]:pl-0"
        >
          <AlertTriangle className="mt-0.5 size-3.5 shrink-0" />
          <AlertDescription className="text-[11px] leading-normal">{error}</AlertDescription>
        </Alert>
      ) : null}

      <div className="mt-3 flex flex-col gap-2 border-t border-border pt-3 sm:flex-row sm:items-center sm:justify-between">
        <div className="space-y-0.5 text-[11px]">
          {status?.isSupported !== false ? (
            <div className="text-muted-foreground">
              Launcher location:{" "}
              <code className="selectable font-mono text-foreground">{status?.launcherPath ?? "~/.local/bin/ferryx"}</code>
            </div>
          ) : null}
          {status?.currentTarget ? (
            <div className="truncate font-mono text-[11px] text-muted-foreground">
              Target: {status.currentTarget}
            </div>
          ) : null}
        </div>

        <div className="flex items-center gap-2">
          {status?.isSupported === false && (
            <span className="text-[11px] text-muted-foreground">Available in the Ferryx desktop app on Unix-like systems.</span>
          )}
          {status?.isSupported !== false && (status?.isInstalled ? (
            <Badge variant="outline" className="inline-flex items-center gap-1 border-transparent px-0 text-[11px] font-medium text-status-success shadow-none">
              <CheckCircle2 className="size-3.5" />
              Installed
            </Badge>
          ) : (
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => void handleInstall()}
              disabled={installing || loading}
              className="no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md border border-border px-2.5 text-[11px] font-medium text-foreground hover:bg-accent disabled:opacity-50 transition-colors"
            >
              {installing ? (
                <>
                  <RotateCw className="size-3 animate-spin" />
                  Installing Ferryx CLI…
                </>
              ) : (
                <>
                  <Download className="size-3" />
                  Install Ferryx CLI
                </>
              )}
            </Button>
          ))}
        </div>
      </div>
    </Card>
  );
}

/** What each `RetirePredecessor` refusal means for the owner. Keyed on the structured code only. */
export const PREDECESSOR_REFUSAL_COPY: Readonly<Record<string, string>> = {
  RETAINED_RECORD_MISSING:
    "Some of these tabs have no saved connection this version can restore, so nothing was retired.",
  PREDECESSOR_HAS_LOCAL_SESSIONS:
    "This service still runs local terminals that would close with it. Close them first; nothing was retired.",
  PREDECESSOR_IDENTITY:
    "This is no longer the service that was listed (it restarted or its process id was reused). Nothing was retired.",
  PREDECESSOR_STILL_ALIVE:
    "The service did not stop within 15 seconds and was not forced to quit. Tabs not listed below keep running on it.",
  PREDECESSOR_RESPAWNED:
    "The service started again right after it stopped, so its remaining tabs were not moved.",
  PREDECESSOR_NOT_FOUND: "This service is no longer running.",
  PREDECESSOR_UNREACHABLE: "Ferryx could not reach this service. Nothing was retired.",
  PREDECESSOR_SESSION_INHERITED:
    "Some of these tabs run on an even older service. Retire that one first; nothing was retired.",
  PREDECESSOR_SESSION_SHARED:
    "Another background service still uses some of these tabs. Retire it first; nothing was retired.",
  PREDECESSOR_SIGNAL_FAILED: "Ferryx could not ask the service to stop. Nothing was retired.",
  HOST_UNAVAILABLE: "A remote connection needed to move these tabs is unavailable. Nothing was retired.",
  HANDOVER_BUSY: "Ferryx is busy finishing an update right now. Nothing was retired; try again shortly.",
};

/** A retire request that may have reached the daemon but got no answer: the outcome is unknown. */
export const PREDECESSOR_UNKNOWN_OUTCOME =
  "No answer came back, so the result is unknown: the service may or may not have stopped. The list below was refreshed.";

function predecessorRefusalMessage(code: string): string {
  return Object.prototype.hasOwnProperty.call(PREDECESSOR_REFUSAL_COPY, code)
    ? PREDECESSOR_REFUSAL_COPY[code]
    : `The service could not be retired (${code}). Nothing is reported as moved.`;
}

function formatMemory(bytes: number | null): string {
  if (bytes === null) return "-";
  const mib = bytes / (1024 * 1024);
  return mib >= 1024 ? `${(mib / 1024).toFixed(1)} GB` : `${Math.round(mib)} MB`;
}

function layoutTabTitle(layout: LayoutState, frontendSessionId: string): string | null {
  for (const tab of layout.tabs) {
    const panes = layout.layoutsByTabId?.[tab.id];
    const shown = panes
      ? Object.values(panes.sessionIdsByLeafId).includes(frontendSessionId)
      : isTerminalTab(tab) && tab.sessionId === frontendSessionId;
    if (shown) return (isTerminalTab(tab) && tab.customLabel) || tab.label;
  }
  return null;
}

/** The tab showing a daemon session in this window, by its backendSessionId; the id when unknown. */
function sessionTabTitle(backendSessionId: string): string {
  for (const [, state] of listWorkspaceSnapshots()) {
    const session = Object.values(state.sessions).find((candidate) => candidate.backendSessionId === backendSessionId);
    if (!session) continue;
    for (const layout of [state.layout, ...Object.values(state.worktreeLayouts ?? {})]) {
      const title = layoutTabTitle(layout, session.id);
      if (title) return title;
    }
  }
  return backendSessionId;
}

function retireOutcomeText(result: RetireSessionResult): string {
  if (result.outcome === "drained") return "moved to this version";
  if (result.outcome === "restored") return "reconnected on this version";
  return `could not be reconnected (${result.code ?? "unknown"})`;
}

function retireResultsFrom(details: Record<string, unknown> | undefined): RetireSessionResult[] {
  const results = details?.results;
  return Array.isArray(results)
    ? results.filter(
        (result): result is RetireSessionResult =>
          typeof result === "object" && result !== null && typeof (result as RetireSessionResult).sessionId === "string",
      )
    : [];
}

type RetireReport = { pid: number; failed: boolean; message: string; results: RetireSessionResult[] };

const PREDECESSOR_UNAVAILABLE_NOTICE =
  "The running background service no longer supports retiring older services. Nothing was retired.";

const RETIRE_CONFIRM_TEXT =
  "Remote programs keep running. These tabs reconnect on the current version. Output older than the remote buffer may be lost.";

const ROW_BUTTON_CLASS =
  "no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md border border-border px-2.5 text-[11px] font-medium text-foreground transition-colors hover:bg-accent";

/**
 * Background services from earlier Ferryx versions that still serve tabs (or idle with none).
 * Shown only in the desktop app, and only when the running service can list them: Windows and
 * older services do not advertise the capability, and the group is hidden there.
 */
export function OlderBackgroundServicesCard() {
  const [predecessors, setPredecessors] = useState<PredecessorInfo[]>([]);
  const [confirming, setConfirming] = useState<PredecessorInfo | null>(null);
  const [retiring, setRetiring] = useState<number | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [report, setReport] = useState<RetireReport | null>(null);
  const [listError, setListError] = useState<string | null>(null);

  const refresh = useCallback(async (): Promise<ListPredecessorsResult> => {
    const listed = await listPredecessors();
    setPredecessors(listed.status === "ok" ? listed.predecessors : []);
    if (listed.status === "error") {
      console.warn("Listing older background services failed", listed.error.code, listed.error);
      setListError(listed.error.code);
    } else {
      setListError(null);
    }
    return listed;
  }, []);

  useEffect(() => {
    if (!isTauriRuntime()) return;
    void refresh();
  }, [refresh]);

  const retire = async (predecessor: PredecessorInfo) => {
    setRetiring(predecessor.pid);
    setNotice(null);
    setReport(null);
    try {
      const outcome = await retirePredecessor(predecessor.pid, predecessor.start, predecessor.sessionIds);
      setConfirming(null);
      if (outcome.status === "sessionsChanged") {
        const listed = await refresh();
        if (listed.status !== "ok") {
          setNotice(
            listed.status === "error"
              ? `The tabs on this service changed, and listing the services again failed (${listed.error.code}). Nothing was retired.`
              : PREDECESSOR_UNAVAILABLE_NOTICE,
          );
          return;
        }
        const reopened = listed.predecessors.find(
          (candidate) => candidate.pid === predecessor.pid && candidate.start === predecessor.start,
        );
        if (reopened) {
          setConfirming(reopened);
          setNotice("The tabs on this service changed. Nothing was retired; check the list and confirm again.");
        } else {
          setNotice(PREDECESSOR_REFUSAL_COPY.PREDECESSOR_NOT_FOUND);
        }
        return;
      }
      if (outcome.status === "unsupported") {
        setPredecessors([]);
        setNotice(PREDECESSOR_UNAVAILABLE_NOTICE);
        return;
      }
      if (outcome.status === "unknown") {
        setReport({ pid: predecessor.pid, failed: true, message: PREDECESSOR_UNKNOWN_OUTCOME, results: [] });
      } else if (outcome.status === "refused") {
        setReport({
          pid: predecessor.pid,
          failed: true,
          message: predecessorRefusalMessage(outcome.error.code),
          results: retireResultsFrom(outcome.error.details),
        });
      } else {
        const failed = outcome.results.some((result) => result.outcome === "failed");
        setReport({
          pid: predecessor.pid,
          failed,
          message: failed
            ? "The service was retired, but some tabs could not be reconnected."
            : "The service was retired.",
          results: outcome.results,
        });
      }
      await refresh();
    } finally {
      setRetiring(null);
    }
  };

  if (predecessors.length === 0 && !report && !notice && !listError) return null;

  return (
    <Card data-testid="settings-older-background-services" className="rounded-lg border border-border bg-card p-4">
      <div className="flex items-center gap-2">
        <Server className="size-4 text-muted-foreground" />
        <h3 className="text-[12px] font-semibold">Older background services</h3>
      </div>
      <p className="mt-1 text-[12px] leading-5 text-muted-foreground">
        Services from earlier Ferryx versions that still hold tabs or use memory. Retiring one moves
        its tabs to the current version.
      </p>
      {listError ? (
        <p role="status" data-testid="older-background-services-list-error" className="mt-2 text-[12px] leading-5 text-destructive">
          Ferryx could not list older background services ({listError}).
        </p>
      ) : null}
      {notice ? (
        <p role="status" className="mt-2 text-[12px] leading-5 text-status-warning">
          {notice}
        </p>
      ) : null}
      {report ? (
        <div role="status" data-testid="retire-predecessor-report" className="mt-2 text-[12px] leading-5">
          <p className={report.failed ? "text-destructive" : "flex items-center gap-1.5 font-medium text-status-success"}>
            {report.failed ? null : <CheckCircle2 className="size-3.5 shrink-0" />}
            <span>{report.message}</span>
          </p>
          {report.results.length > 0 ? (
            <ul className="mt-1 space-y-0.5 text-[11px] text-muted-foreground">
              {report.results.map((result) => (
                <li key={result.sessionId}>
                  {sessionTabTitle(result.sessionId)}: {retireOutcomeText(result)}
                </li>
              ))}
            </ul>
          ) : null}
        </div>
      ) : null}
      {predecessors.length > 0 ? (
        <ul className="mt-3 divide-y divide-border border-t border-border">
          {predecessors.map((predecessor) => {
            const version = predecessor.version ?? "unknown version";
            const count = predecessor.sessionIds.length;
            const isConfirming = confirming?.pid === predecessor.pid && confirming.start === predecessor.start;
            return (
              <li key={`${predecessor.pid}:${predecessor.start}`} data-testid="older-background-service" className="py-3">
                <div className="flex items-center justify-between gap-3">
                  <div className="min-w-0">
                    <p className="text-[12px] font-medium">{version}</p>
                    <p className="text-[11px] leading-4 text-muted-foreground">
                      PID {predecessor.pid} · {count} {count === 1 ? "tab" : "tabs"} · Memory {formatMemory(predecessor.rssBytes)}
                    </p>
                  </div>
                  {retiring === predecessor.pid ? (
                    <span className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
                      <RotateCw className="size-3 animate-spin" />
                      Retiring…
                    </span>
                  ) : isConfirming || retiring !== null ? null : (
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      className={ROW_BUTTON_CLASS}
                      onClick={() => {
                        setNotice(null);
                        setReport(null);
                        setConfirming(predecessor);
                      }}
                    >
                      Retire
                    </Button>
                  )}
                </div>
                {isConfirming && retiring === null ? (
                  <div
                    data-testid="retire-predecessor-confirm"
                    className="mt-2 rounded-md border border-border bg-muted/40 p-3"
                  >
                    <p className="text-[12px] font-medium">Retire background service {version}?</p>
                    {count > 0 ? (
                      <ul className="mt-1 list-disc pl-4 text-[11px] leading-4 text-foreground">
                        {predecessor.sessionIds.map((id) => (
                          <li key={id}>{sessionTabTitle(id)}</li>
                        ))}
                      </ul>
                    ) : (
                      <p className="mt-1 text-[11px] leading-4 text-muted-foreground">It holds no tabs.</p>
                    )}
                    <p className="mt-1 text-[11px] leading-4 text-muted-foreground">{RETIRE_CONFIRM_TEXT}</p>
                    <div className="mt-2 flex items-center gap-2">
                      <Button
                        type="button"
                        size="sm"
                        variant="destructive"
                        className="h-7 text-[11px]"
                        data-testid="retire-predecessor-confirm-button"
                        onClick={() => void retire(predecessor)}
                      >
                        Retire {version}
                      </Button>
                      <Button
                        type="button"
                        size="sm"
                        variant="secondary"
                        className="h-7 text-[11px]"
                        onClick={() => setConfirming(null)}
                      >
                        Cancel
                      </Button>
                    </div>
                  </div>
                ) : null}
              </li>
            );
          })}
        </ul>
      ) : null}
    </Card>
  );
}

export function GeneralSection() {
  const { settings, updateSettings } = useGeneralSettings();
  const [managedExternally, setManagedExternally] = useState<boolean>(false);
  const [sidebarOpenStartup, setSidebarOpenStartup] = useState<boolean>(() => loadSidebarOpenStartup());
  const [revealOnWorktreeCreate, setRevealOnWorktreeCreate] = useState<boolean>(() => loadRevealOnWorktreeCreate());
  const advancedFeatures = useAdvancedFeatures();
  const [supervisor, setSupervisor] = useState<{ supported: boolean; enabled: boolean } | null>(null);
  const [supervisorBusy, setSupervisorBusy] = useState(false);
  const [supervisorError, setSupervisorError] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    void updatesManagedExternally().then((managed) => {
      if (active) setManagedExternally(managed);
    });
    getDaemonSupervisor()
      .then((state) => {
        if (active) setSupervisor(state);
      })
      .catch(() => {
        // Hosts or daemons that cannot report a supervisor do not offer the switch.
        if (active) setSupervisor(null);
      });
    return () => {
      active = false;
    };
  }, []);

  const toggleSupervisor = async (enabled: boolean) => {
    const previous = supervisor;
    if (!previous) return;
    setSupervisor({ ...previous, enabled });
    setSupervisorBusy(true);
    setSupervisorError(null);
    try {
      await setDaemonSupervisor(enabled);
    } catch (err) {
      setSupervisor(previous);
      const message =
        typeof err === "object" && err !== null && "message" in err && typeof err.message === "string"
          ? err.message
          : "Failed to update background service setting";
      setSupervisorError(message);
    } finally {
      setSupervisorBusy(false);
    }
  };

  return (
    <section aria-labelledby="settings-general-heading" aria-label="General">
      <SettingsHeading
        icon={<MonitorCog />}
        title="General"
        description={
          managedExternally
            ? "Tab behavior, startup, and CLI helper."
            : "Tab behavior, startup, CLI helper, and software updates."
        }
      />
      <h2 id="settings-general-heading" className="sr-only">General</h2>
      <div data-testid="settings-general-overview" className="space-y-6">
        <div className="border-y border-border">
          <SettingRow
            label="Confirm before closing a tab"
            description="Ask before closing a terminal or browser tab from the tab bar, menu, or keyboard shortcut."
          >
            <Switch
              id="general-confirm-close-tab"
              aria-label="Confirm before closing a tab"
              checked={settings.confirmCloseTab}
              onCheckedChange={(checked) => updateSettings({ confirmCloseTab: checked })}
            />
          </SettingRow>
          <SettingRow
            label="Show sidebar on startup"
            description="Keep the project sidebar open when Ferryx launches. Changes apply on next app start."
          >
            <Switch
              id="general-show-sidebar-startup"
              aria-label="Show sidebar on startup"
              checked={sidebarOpenStartup}
              onCheckedChange={(checked) => {
                setSidebarOpenStartup(checked);
                saveSidebarOpenStartup(checked);
              }}
            />
          </SettingRow>
          <SettingRow
            label="Reveal new worktrees in the sidebar"
            description="Open the sidebar and expand the project when a worktree is created, so the new row is visible right away. Turn this off to keep the sidebar as it is."
          >
            <Switch
              id="general-reveal-worktree-create"
              aria-label="Reveal new worktrees in the sidebar"
              checked={revealOnWorktreeCreate}
              onCheckedChange={(checked) => {
                setRevealOnWorktreeCreate(checked);
                saveRevealOnWorktreeCreate(checked);
              }}
            />
          </SettingRow>
          <SettingRow
            label="Session Restore Policy"
            description="Choose when plain terminal shells are restarted after Ferryx restarts. Lazy is recommended for lower memory use. Agent conversations in every project always resume automatically."
          >
            <Select
              value={settings.sessionRestorePolicy}
              onValueChange={(value) => updateSettings({ sessionRestorePolicy: value as typeof settings.sessionRestorePolicy })}
            >
              <SelectTrigger aria-label="Session Restore Policy" className="h-8 w-[180px] text-[12px]">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="lazy">Lazy (Recommended)</SelectItem>
                <SelectItem value="activeOnly">Active Only</SelectItem>
                <SelectItem value="eager">Eager (Legacy)</SelectItem>
              </SelectContent>
            </Select>
          </SettingRow>
          <SettingRow
            label="Advanced features"
            description="Show the built-in browser, agent run graph, supervisor, and the Browser and Notifications settings. Open browser panes and keyboard shortcuts keep working either way."
          >
            <Switch
              id="general-advanced-features"
              aria-label="Advanced features"
              checked={advancedFeatures}
              onCheckedChange={(checked) => saveAdvancedFeatures(checked)}
            />
          </SettingRow>
          <SettingRow
            label="Feature tips"
            description="Show a short tip about one Ferryx feature when the app opens. Each tip appears once."
          >
            <Switch
              id="general-feature-tips"
              aria-label="Feature tips"
              checked={settings.featureTipsEnabled}
              onCheckedChange={(checked) => updateSettings({ featureTipsEnabled: checked })}
            />
          </SettingRow>
          <SettingRow
            label="Star prompt"
            description="Occasionally ask for a GitHub star once Ferryx has done real work for you. Turning this off stops the prompt for good."
          >
            <Switch
              id="general-star-prompt"
              aria-label="Star prompt"
              checked={settings.starNagEnabled}
              onCheckedChange={(checked) => {
                updateSettings({ starNagEnabled: checked });
                applyStarNagEnabled(checked);
              }}
            />
          </SettingRow>
          {supervisor?.supported ? (
            <SettingRow
              label="Restart background service automatically"
              description={
                <>
                  Let the operating system restart the Ferryx background service if it stops, so
                  terminal sessions come back without opening the app.
                  {supervisorError ? (
                    <span role="alert" className="mt-1 block text-destructive">
                      {supervisorError}
                    </span>
                  ) : null}
                </>
              }
            >
              <Switch
                id="general-daemon-supervisor"
                aria-label="Restart background service automatically"
                checked={supervisor.enabled}
                disabled={supervisorBusy}
                onCheckedChange={(checked) => void toggleSupervisor(checked)}
              />
            </SettingRow>
          ) : null}
        </div>
        <OlderBackgroundServicesCard />
        <CliLauncherCard />
        <SoftwareUpdateCard />
      </div>
    </section>
  );
}

export { GeneralSection as GeneralSettings };
export default GeneralSection;
