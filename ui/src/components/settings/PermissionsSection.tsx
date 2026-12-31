import { useCallback, useEffect, useRef, useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  ExternalLink,
  Info,
  RefreshCw,
  Shield,
} from "lucide-react";

import { OPEN_ONBOARDING_EVENT, resetOnboarding } from "../../lib/onboarding";
import { showPermissionPreGuidance } from "../../lib/permissionPreGuidance";
import { SETUP_PROGRESS_HINT_STORAGE_KEY } from "../../lib/storageKeys";
import {
  getSystemPermissionsStatus,
  openPermissionsSystemSettings,
  requestAccessibilityPermission,
  requestNotificationPermission,
  requestScreenRecordingPermission,
} from "../../lib/tauri";
import type { PermissionItemStatus, SystemPermissionsStatus } from "../../lib/types";
import { toastError } from "../../lib/toastError";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { Alert, AlertDescription } from "../ui/alert";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { ErrorNote } from "../ui/ErrorNote";
import { SettingRow } from "./primitives";

function StatusBadge({ item, unknownLabel = "Managed by OS" }: { item?: PermissionItemStatus; unknownLabel?: string }) {
  if (!item) {
    return (
      <Badge variant="outline" className="text-muted-foreground border-border">
        Loading…
      </Badge>
    );
  }
  if (item.status === "unsupported") {
    return (
      <Badge variant="outline" className="text-muted-foreground border-border text-[12px]">
        Not applicable
      </Badge>
    );
  }
  if (item.status === "unknown") {
    return (
      <Badge variant="outline" className="text-muted-foreground border-border text-[12px]">
        {unknownLabel}
      </Badge>
    );
  }
  if (item.granted) {
    return (
      <Badge variant="secondary" className="bg-status-success-container text-status-success-on border-status-success-border">
        Granted
      </Badge>
    );
  }
  return (
    <Badge variant="destructive" className="bg-status-warning-container text-status-warning-on border-status-warning-border">
      Required
    </Badge>
  );
}

export function PermissionsSection() {
  const [status, setStatus] = useState<SystemPermissionsStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [requestError, setRequestError] = useState<PlainError | null>(null);
  const isMountedRef = useRef(true);
  // Host platform, not the browser's: the mobile app can run on a Mac while the
  // host it is paired to is Windows or Linux.
  const isMacHost = status?.platform === "macos";

  useEffect(() => {
    isMountedRef.current = true;
    return () => {
      isMountedRef.current = false;
    };
  }, []);

  const fetchStatus = useCallback(async () => {
    try {
      const res = await getSystemPermissionsStatus();
      if (isMountedRef.current) {
        setStatus(res);
      }
    } catch (err) {
      if (isMountedRef.current) {
        setRequestError(
          plainError(
            err,
            "Couldn't load system permissions status.",
          ),
        );
      }
    } finally {
      if (isMountedRef.current) {
        setLoading(false);
        setRefreshing(false);
      }
    }
  }, []);

  useEffect(() => {
    void fetchStatus();
  }, [fetchStatus]);

  useEffect(() => {
    const handleFocus = () => {
      void fetchStatus();
    };
    window.addEventListener("focus", handleFocus);
    return () => {
      window.removeEventListener("focus", handleFocus);
    };
  }, [fetchStatus]);

  const handleRefresh = useCallback(() => {
    setRequestError(null);
    setRefreshing(true);
    void fetchStatus();
  }, [fetchStatus]);

  const handleOpenSettings = useCallback(async (target: string) => {
    try {
      const res = await openPermissionsSystemSettings(target);
      if (!res.opened && res.reason) {
        toastError(res.reason, "Couldn't open system settings.");
      }
    } catch (err) {
      toastError(err, "Couldn't open system settings.");
    }
  }, []);

  const handleRequestAccessibility = useCallback(async () => {
    try {
      showPermissionPreGuidance("accessibility", { repeat: status?.accessibility.status === "denied" });
      await requestAccessibilityPermission();
      void fetchStatus();
    } catch (err) {
      toastError(
        err,
        "Couldn't request Accessibility permission.",
      );
    }
  }, [fetchStatus, status?.accessibility.status]);

  const handleRequestScreenRecording = useCallback(async () => {
    try {
      showPermissionPreGuidance("screenRecording", { repeat: status?.screenRecording?.status === "denied" });
      await requestScreenRecordingPermission();
      void fetchStatus();
    } catch (err) {
      toastError(
        err,
        "Couldn't request Screen Recording permission.",
      );
    }
  }, [fetchStatus, status?.screenRecording?.status]);

  const handleRequestNotifications = useCallback(async () => {
    setRequestError(null);
    try {
      showPermissionPreGuidance("notifications", { repeat: status?.notifications.status === "denied" });
      const result = await requestNotificationPermission();
      if (result?.error) {
        setRequestError(
          plainError(
            result.error,
            "Couldn't request notification permission.",
          ),
        );
      }
      void fetchStatus();
    } catch (err) {
      setRequestError(
        plainError(
          err,
          "Couldn't request notification permission.",
        ),
      );
    }
  }, [fetchStatus, status?.notifications.status]);

  const handleRerunOnboarding = useCallback(() => {
    resetOnboarding();
    // A dismissed setup panel is otherwise permanent: resetting the wizard has to restore it,
    // or the panel can never come back once dismissed.
    try {
      window.localStorage.removeItem(SETUP_PROGRESS_HINT_STORAGE_KEY);
    } catch {
      // Storage unavailable: the wizard still reopens, only the panel stays dismissed.
    }
    window.dispatchEvent(new CustomEvent(OPEN_ONBOARDING_EVENT));
  }, []);

  const allGranted = status?.allGranted ?? false;
  const daemonUnavailable = status?.daemonTccSource === "daemon_unavailable";
  const daemonLabel = status?.daemonBundleName || "Ferryx Daemon";

  return (
    <div className="space-y-6">
      <div className="flex items-start justify-between">
        <div>
          <h2 className="text-[20px] font-semibold leading-7 tracking-[-0.015em] text-foreground flex items-center gap-2">
            <Shield className="size-5 text-primary" />
            System Permissions
          </h2>
          <p className="text-[14px] leading-[21px] text-muted-foreground">
            {isMacHost
              ? "Configure macOS permissions for terminal execution, file system access, and notifications."
              : "Windows and Linux manage these permissions at the OS level; adjust them in your system settings."}
          </p>
        </div>
        <Button
          variant="outline"
          size="sm"
          onClick={handleRefresh}
          disabled={loading || refreshing}
          className="gap-2 text-[13px]"
        >
          <RefreshCw className={`size-3.5 ${refreshing ? "animate-spin" : ""}`} />
          Refresh Status
        </Button>
      </div>

      {allGranted ? (
        <Alert className="border-status-success-border bg-status-success-container text-status-success-on">
          <CheckCircle2 className="size-4 text-status-success" />
          <AlertDescription className="text-[13px]">
            All system permissions granted. Ferryx has full access for terminal commands, subagents, and alerts.
          </AlertDescription>
        </Alert>
      ) : daemonUnavailable ? (
        <Alert className="border-status-warning-border bg-status-warning-container text-status-warning-on">
          <AlertTriangle className="size-4 text-status-warning" />
          <AlertDescription className="space-y-2 text-[13px]">
            <p>
              Could not check the permissions of <strong>{daemonLabel}</strong>, so Full Disk Access, Accessibility, and Screen Recording are unknown. If Ferryx was just updated, wait for the update to finish, then retry.
            </p>
            <Button
              variant="outline"
              size="sm"
              data-testid="retry-daemon-permissions"
              onClick={handleRefresh}
              disabled={loading || refreshing}
              className="text-[13px]"
            >
              Retry
            </Button>
          </AlertDescription>
        </Alert>
      ) : status?.platform === "macos" ? (
        <Alert className="border-status-warning-border bg-status-warning-container text-status-warning-on">
          <AlertTriangle className="size-4 text-status-warning" />
          <AlertDescription className="text-[13px]">
            Full Disk Access, Accessibility, and Screen Recording are owned by <strong>{daemonLabel}</strong> (the background service that runs terminals, subagents, and Remote Desktop), while Desktop Notifications are owned by <strong>Ferryx</strong>.
          </AlertDescription>
        </Alert>
      ) : null}

      <div className="space-y-4">
        {status?.platform === "macos" && (
        <Card className="p-4 bg-card/60 border-border">
          <div className="flex items-start justify-between gap-4">
            <div className="space-y-1">
              <div className="flex items-center gap-2">
                <span className="font-medium text-[14px] leading-5 text-foreground">Full Disk Access</span>
                <StatusBadge item={status?.fullDiskAccess} unknownLabel="Not checked" />
              </div>
              <p className="text-[13px] text-muted-foreground leading-relaxed">
                {status?.fullDiskAccess.description ||
                  (loading ? "Checking permission status…" : "Allows terminal tools and git worktrees to inspect project files without folder access prompts.")}
              </p>
              {isMacHost && !daemonUnavailable && !status?.fullDiskAccess.granted && (
                <div className="pt-1 flex items-center gap-1.5 text-[13px] text-status-warning">
                  <Info className="size-3.5 shrink-0" />
                  <span>
                    Prevents &ldquo;Ferryx would like to access your Photo Library&rdquo; and Documents/Downloads prompts.
                  </span>
                </div>
              )}
            </div>
            <div className="shrink-0">
              <Button
                variant="secondary"
                size="sm"
                data-testid="open-fda-settings"
                disabled={status?.fullDiskAccess.status === "unsupported"}
                onClick={() => handleOpenSettings("full_disk_access")}
                className="gap-1.5 text-[13px]"
              >
                <ExternalLink className="size-3.5" />
                Open System Settings
              </Button>
            </div>
          </div>
        </Card>
        )}

        {status?.platform === "macos" && (
        <Card className="p-4 bg-card/60 border-border">
          <div className="flex items-start justify-between gap-4">
            <div className="space-y-1">
              <div className="flex items-center gap-2">
                <span className="font-medium text-[14px] leading-5 text-foreground">Accessibility</span>
                <StatusBadge item={status?.accessibility} unknownLabel="Not checked" />
              </div>
              <p className="text-[13px] text-muted-foreground leading-relaxed">
                {status?.accessibility.description ||
                  (loading ? "Checking permission status…" : "Allows global keyboard shortcuts and native terminal focus management.")}
              </p>
            </div>
            <div className="shrink-0 flex items-center gap-2">
              {status?.accessibility.canRequest && !status.accessibility.granted ? (
                <Button
                  variant="outline"
                  size="sm"
                  onClick={handleRequestAccessibility}
                  className="gap-1.5 text-[13px]"
                >
                  Request Access
                </Button>
              ) : null}
              <Button
                variant="secondary"
                size="sm"
                data-testid="open-accessibility-settings"
                disabled={status?.accessibility.status === "unsupported"}
                onClick={() => handleOpenSettings("accessibility")}
                className="gap-1.5 text-[13px]"
              >
                <ExternalLink className="size-3.5" />
                Open System Settings
              </Button>
            </div>
          </div>
        </Card>
        )}

        {status?.platform === "macos" && status.screenRecording && (
        <Card className="p-4 bg-card/60 border-border">
          <div className="flex items-start justify-between gap-4">
            <div className="space-y-1">
              <div className="flex items-center gap-2">
                <span className="font-medium text-[14px] leading-5 text-foreground">Screen Recording</span>
                <StatusBadge item={status.screenRecording} unknownLabel="Not checked" />
              </div>
              <p className="text-[13px] text-muted-foreground leading-relaxed">
                {status.screenRecording.description ||
                  "Allows Ferryx Daemon to capture the display and system audio during Remote Desktop sessions."}
              </p>
              {!daemonUnavailable && !status.screenRecording.granted && (
                <div className="pt-1 flex items-center gap-1.5 text-[13px] text-status-warning">
                  <Info className="size-3.5 shrink-0" />
                  <span>
                    Enable &ldquo;{daemonLabel}&rdquo; and restart Ferryx Daemon for macOS to apply Screen Recording access.
                  </span>
                </div>
              )}
            </div>
            <div className="shrink-0 flex items-center gap-2">
              {status.screenRecording.canRequest && !status.screenRecording.granted ? (
                <Button
                  variant="outline"
                  size="sm"
                  data-testid="request-screen-recording"
                  onClick={handleRequestScreenRecording}
                  className="gap-1.5 text-[13px]"
                >
                  Request Access
                </Button>
              ) : null}
              <Button
                variant="secondary"
                size="sm"
                data-testid="open-screen-recording-settings"
                disabled={status.screenRecording.status === "unsupported"}
                onClick={() => handleOpenSettings("screen_recording")}
                className="gap-1.5 text-[13px]"
              >
                <ExternalLink className="size-3.5" />
                Open System Settings
              </Button>
            </div>
          </div>
        </Card>
        )}

        <Card className="p-4 bg-card/60 border-border">
          <div className="flex items-start justify-between gap-4">
            <div className="space-y-1">
              <div className="flex items-center gap-2">
                <span className="font-medium text-[14px] leading-5 text-foreground">Desktop Notifications</span>
                <StatusBadge item={status?.notifications} />
              </div>
              <p className="text-[13px] text-muted-foreground leading-relaxed">
                {status?.notifications.description ||
                  (loading ? "Checking permission status…" : "Allows desktop alerts for agent task completions and updates.")}
              </p>
              {requestError ? (
                <ErrorNote error={requestError} className="text-[13px] text-status-warning" />
              ) : null}
            </div>
            {status ? (
              <div className="shrink-0 flex items-center gap-2">
                {status.platform === "macos" ? (
                  <>
                    {!status.notifications.granted && status.notifications.canRequest ? (
                      <Button
                        variant="outline"
                        size="sm"
                        data-testid="request-notifications"
                        onClick={handleRequestNotifications}
                        className="gap-1.5 text-[13px]"
                      >
                        Enable Notifications
                      </Button>
                    ) : null}
                    {status.notifications.canOpenSettings ? (
                      <Button
                        variant="secondary"
                        size="sm"
                        data-testid="open-notifications-settings"
                        onClick={() => handleOpenSettings("notifications")}
                        className="gap-1.5 text-[13px]"
                      >
                        <ExternalLink className="size-3.5" />
                        Open System Settings
                      </Button>
                    ) : null}
                  </>
                ) : null}
                {status.platform === "windows" && status.notifications.canOpenSettings ? (
                  <Button
                    variant="secondary"
                    size="sm"
                    data-testid="open-notifications-settings"
                    onClick={() => handleOpenSettings("notifications")}
                    className="gap-1.5 text-[13px]"
                  >
                    <ExternalLink className="size-3.5" />
                    Open Windows Settings
                  </Button>
                ) : null}
              </div>
            ) : null}
          </div>
        </Card>
      </div>

      {status !== null && status.platform !== "web" && (
        <SettingRow
          label="Welcome setup"
          description="Walk through agents, the command-line tool, and your first project again."
        >
          <Button
            variant="secondary"
            size="sm"
            className="h-7 text-[13px]"
            data-testid="rerun-permissions-onboarding"
            onClick={handleRerunOnboarding}
          >
            Show Welcome Setup
          </Button>
        </SettingRow>
      )}

      {isMacHost && (
        <div className="rounded-lg border border-border/70 bg-muted/20 p-4 text-[13px] text-muted-foreground space-y-2">
          <p className="font-medium text-foreground">How to grant permissions in macOS:</p>
          <ol className="list-decimal pl-4 space-y-1">
            <li>Click &ldquo;Open System Settings&rdquo; next to the permission you wish to grant.</li>
            <li>For Full Disk Access, Accessibility, and Screen Recording, find <strong>{daemonLabel}</strong> in the list and toggle it ON. For Desktop Notifications, enable <strong>Ferryx</strong>.</li>
            <li>If {daemonLabel} is not listed yet, click &ldquo;Request Access&rdquo; first, or click &ldquo;+&rdquo; and choose Ferryx Daemon inside Applications &gt; Ferryx.app &gt; Contents &gt; Helpers.</li>
            <li>Restart Ferryx (or Ferryx Daemon) after granting Full Disk Access or Screen Recording, then click &ldquo;Refresh Status&rdquo;.</li>
          </ol>
        </div>
      )}
    </div>
  );
}
