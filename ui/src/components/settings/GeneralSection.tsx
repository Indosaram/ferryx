import { useCallback, useEffect, useState } from "react";
import {
  CheckCircle2,
  Download,
  FileArchive,
  MonitorCog,
  RotateCcw,
  RotateCw,
  TerminalSquare,
  X,
} from "lucide-react";

import {
  loadRevealOnWorktreeCreate,
  loadSidebarOpenStartup,
  saveRevealOnWorktreeCreate,
  saveSidebarOpenStartup,
  saveSidebarShowWorktrees,
  useSidebarShowWorktrees,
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
  exportDiagnostics,
  getCliLauncherStatus,
  getDaemonSupervisor,
  installCliLauncher,
  revealPath,
  setDaemonSupervisor,
  type DaemonSupervisorStatus,
  type DiagnosticBundle,
} from "../../lib/tauri";
import { classifyNavigatorPlatform } from "../../lib/platform";
import { saveAdvancedFeatures, useAdvancedFeatures } from "../../lib/advancedFeatures";
import { applyStarNagEnabled } from "../../lib/starNag";
import type { CliLauncherStatus } from "../../lib/types";
import { plainError, type PlainError } from "../../lib/userFacingError";

import { SettingRow, SettingsGroup, SettingsHeading } from "./primitives";
import { SettingsTransferCard } from "./SettingsTransferCard";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { ErrorNote } from "../ui/ErrorNote";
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
      return "Couldn't complete the update.";
    case "idle":
      return "Ferryx is up to date.";
  }
}

type ExternallyManagedHost = "windows" | "linux" | "unknown";

/**
 * Host platform of the running desktop shell. `updatesManagedExternally()` answers with one
 * boolean for two different owners — the Microsoft Store on Windows and the distribution
 * package manager on a Linux deb/rpm install — so the card has to name the owner this host
 * actually has. The mobile app never reaches that branch: outside the desktop runtime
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
        <h3 className="text-[15px] font-semibold leading-5 tracking-[-0.01em]">Software Update</h3>
        <p className="mt-1 text-[13px] leading-5 text-muted-foreground">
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
      <h3 className="text-[15px] font-semibold leading-5 tracking-[-0.01em]">Software Update</h3>
      <p className="mt-1 text-[13px] leading-5 text-muted-foreground">
        Current version {currentVersion ?? "unknown"}. Updates are signed and verified before they install.
      </p>
      <p className="mt-1 text-[13px] leading-[19px] text-muted-foreground">
        Ferryx restarts, but active agents and terminal sessions continue in the background.
      </p>
      <div className="mt-3 flex items-center justify-between gap-3">
        <div>
          <p className="text-[14px] font-medium leading-5">Update channel</p>
          <p className="text-[13px] leading-[19px] text-muted-foreground">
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
          <SelectTrigger aria-label="Update channel" className="h-8 w-[140px] text-[13px]">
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
      <div
        data-testid="settings-update-status"
        aria-live="polite"
        className={`mt-2 text-[13px] leading-5 ${status.state === "error" ? "" : statusClassName}`}
      >
        {status.state === "error" ? (
          <ErrorNote
            error={plainError(status.error, "Couldn't complete the update.")}
            className="text-[13px] leading-5"
          />
        ) : (
          <p>
            {isReadyToRestart ? <CheckCircle2 className="size-3.5 shrink-0" /> : null}
            <span>{updateStatusMessage(status)}</span>
          </p>
        )}
      </div>
      {status.state === "downloading" || isReadyToRestart ? (
        <Progress
          value={percent}
          aria-label="Update download progress"
          className={`mt-2 h-1.5 w-full bg-accent ${
            isReadyToRestart ? "[&>div]:bg-status-success" : "[&>div]:bg-foreground"}`}
        />
      ) : null}
      <div className="mt-3 flex flex-wrap items-center gap-2">
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => void checkForUpdate()}
          disabled={busy || isReadyToRestart}
          className="no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md border border-border px-2 text-[13px] text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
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
            className="no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md bg-primary px-2 text-[13px] font-medium text-primary-foreground shadow-sm transition-colors hover:bg-primary/90"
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
            className={`no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md px-2 text-[13px] font-medium transition-colors ${
              isActionable
                ? "bg-primary text-primary-foreground hover:bg-primary/90 shadow-sm"
                : "border border-border text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"}`}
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
            className="no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md border border-border px-2 text-[13px] text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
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
  const [error, setError] = useState<PlainError | null>(null);

  const refreshStatus = useCallback(async () => {
    try {
      setError(null);
      setStatus(await getCliLauncherStatus());
    } catch (err) {
      setError(
        plainError(
          err,
          "Couldn't check the Ferryx CLI status.",
        ),
      );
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
      setError(
        plainError(
          err,
          "Couldn't install the Ferryx CLI.",
        ),
      );
    } finally {
      setInstalling(false);
    }
  };

  return (
    <Card className="rounded-lg border border-border bg-card p-4">
      <div className="flex items-center gap-2">
        <TerminalSquare className="size-4 text-muted-foreground" />
        <h3 className="text-[15px] font-semibold leading-5 tracking-[-0.01em]">Ferryx CLI</h3>
      </div>
      {status?.isSupported !== false ? (
        <p className="mt-1 text-[13px] leading-5 text-muted-foreground">
          Ferryx does not alter shell profiles or PATH. Ensure{" "}
          <code className="rounded bg-muted px-1 py-0.5 font-mono text-[13px] text-foreground">~/.local/bin</code> is on
          PATH, then open a new terminal.
        </p>
      ) : null}

      {error ? (
        <ErrorNote
          error={error}
          className="mt-3 rounded-md border border-destructive/20 bg-destructive/10 p-2.5 text-[13px]"
        />
      ) : null}

      <div className="mt-3 flex flex-col gap-2 border-t border-border pt-3 sm:flex-row sm:items-center sm:justify-between">
        <div className="space-y-0.5 text-[13px]">
          {status?.isSupported !== false ? (
            <div className="text-muted-foreground">
              Launcher location:{" "}
              <code className="selectable font-mono text-foreground">{status?.launcherPath ?? "~/.local/bin/ferryx"}</code>
            </div>
          ) : null}
          {status?.currentTarget ? (
            <div className="truncate font-mono text-[13px] text-muted-foreground">
              Target: {status.currentTarget}
            </div>
          ) : null}
        </div>

        <div className="flex items-center gap-2">
          {status?.isSupported === false && (
            <span className="text-[13px] text-muted-foreground">Available in the Ferryx desktop app on Unix-like systems.</span>
          )}
          {status?.isSupported !== false && (status?.isInstalled ? (
            <Badge variant="outline" className="inline-flex items-center gap-1 border-transparent px-0 text-[12px] font-medium text-status-success shadow-none">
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
              className="no-drag flex h-7 shrink-0 items-center gap-1.5 rounded-md border border-border px-2.5 text-[13px] font-medium text-foreground hover:bg-accent disabled:opacity-50 transition-colors"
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

export function DiagnosticsCard() {
  const [bundle, setBundle] = useState<DiagnosticBundle | null>(null);
  const [exporting, setExporting] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  const handleExport = async () => {
    setExporting(true);
    setError(null);
    setBundle(null);
    try {
      setBundle(await exportDiagnostics());
    } catch (err) {
      setError(plainError(err, "Couldn't export diagnostics."));
    } finally {
      setExporting(false);
    }
  };

  const handleReveal = async (path: string) => {
    setError(null);
    try {
      await revealPath(path);
    } catch (err) {
      setError(plainError(err, "Couldn't show the file."));
    }
  };

  return (
    <Card className="rounded-lg border border-border bg-card p-4">
      <div className="flex items-center gap-2">
        <FileArchive className="size-4 text-muted-foreground" />
        <h3 className="text-[15px] font-semibold leading-5 tracking-[-0.01em]">Diagnostics</h3>
      </div>
      <div className="mt-1 flex items-start justify-between gap-6">
        <p className="max-w-[540px] text-[13px] leading-5 text-muted-foreground">
          Save one zip with logs, session state, and settings to your Downloads folder, ready to attach to a bug
          report. Known passwords, tokens, pairing codes, project paths, and terminal contents are masked. Nothing is
          sent; look through the file before you share it.
        </p>
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => void handleExport()}
          disabled={exporting}
          className="h-7 shrink-0 px-2.5 text-[13px] font-medium"
        >
          {exporting ? "Exporting…" : "Export diagnostics"}
        </Button>
      </div>
      {error ? (
        <ErrorNote
          error={error}
          className="mt-3 rounded-md border border-destructive/20 bg-destructive/10 p-2.5 text-[13px]"
        />
      ) : null}
      {bundle ? (
        <div
          role="status"
          className="mt-3 flex items-start justify-between gap-6 border-t border-border pt-3 text-[13px] leading-5 text-muted-foreground"
        >
          <div className="min-w-0 space-y-0.5">
            <div>
              Saved to{" "}
              <code className="selectable break-all font-mono text-foreground">{bundle.path}</code>
            </div>
            <div>
              Original logs:{" "}
              <code className="selectable break-all font-mono text-foreground">{bundle.logsDir}</code>
            </div>
          </div>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void handleReveal(bundle.path)}
            className="h-7 shrink-0 px-2.5 text-[13px] font-medium"
          >
            Show in folder
          </Button>
        </div>
      ) : null}
    </Card>
  );
}

export function GeneralSection() {
  const { settings, updateSettings } = useGeneralSettings();
  const [managedExternally, setManagedExternally] = useState<boolean>(false);
  const [sidebarOpenStartup, setSidebarOpenStartup] = useState<boolean>(() => loadSidebarOpenStartup());
  const [revealOnWorktreeCreate, setRevealOnWorktreeCreate] = useState<boolean>(() => loadRevealOnWorktreeCreate());
  const [settingsImports, setSettingsImports] = useState(0);
  const sidebarShowWorktrees = useSidebarShowWorktrees();
  const advancedFeatures = useAdvancedFeatures();
  const [supervisor, setSupervisor] = useState<DaemonSupervisorStatus | null>(null);
  const [supervisorBusy, setSupervisorBusy] = useState(false);
  const [supervisorError, setSupervisorError] = useState<PlainError | null>(null);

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
      setSupervisor(await setDaemonSupervisor(enabled));
    } catch (err) {
      setSupervisor(previous);
      setSupervisorError(
        plainError(
          err,
          "Couldn't update the background service setting.",
        ),
      );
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
        <SettingsGroup title="Startup and behavior">
          <SettingRow
            label="Confirm before closing a tab"
            description="Ask before a tab or split pane closes while its shell or agent is still running. Closing several at once always asks."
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
            label="Show worktrees in the sidebar"
            description="List every worktree under its machine. When off, each machine shows only its own checkout plus the open and pinned worktrees, and the rest open from the machine's worktree count."
          >
            <Switch
              id="general-sidebar-show-worktrees"
              aria-label="Show worktrees in the sidebar"
              checked={sidebarShowWorktrees}
              onCheckedChange={saveSidebarShowWorktrees}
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
              <SelectTrigger aria-label="Session Restore Policy" className="h-8 w-[180px] text-[13px]">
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
            description="Show the built-in browser creation entry points, agent run graph, supervisor, and the Browser and Notifications settings. Open browser panes, their settings, and keyboard shortcuts keep working either way."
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
                    <ErrorNote error={supervisorError} className="mt-1 text-[13px]" />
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
          {supervisor?.boot ? (
            <SettingRow
              label="Background service after a restart"
              description={
                supervisor.boot.reason ? (
                  <>
                    {supervisor.boot.reason}
                    {supervisor.boot.fix ? (
                      <code className="mt-1 block select-text">{supervisor.boot.fix}</code>
                    ) : null}
                  </>
                ) : (
                  "Whether terminals can be restored on this computer before you open Ferryx."
                )
              }
            >
              <span data-testid="daemon-boot-start" data-state={supervisor.boot.state}>
                {supervisor.boot.summary}
              </span>
            </SettingRow>
          ) : null}
        </SettingsGroup>
        <CliLauncherCard />
        <SoftwareUpdateCard key={settingsImports} />
        <SettingsTransferCard
          onImported={() => {
            // These switches read their value once; the others follow the stored setting.
            setSidebarOpenStartup(loadSidebarOpenStartup());
            setRevealOnWorktreeCreate(loadRevealOnWorktreeCreate());
            setSettingsImports((count) => count + 1);
          }}
        />
        <DiagnosticsCard />
      </div>
    </section>
  );
}

export { GeneralSection as GeneralSettings };
export default GeneralSection;
