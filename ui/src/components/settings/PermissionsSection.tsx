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
import { SETUP_PROGRESS_HINT_STORAGE_KEY } from "../../lib/storageKeys";
import {
  getSystemPermissionsStatus,
  openPermissionsSystemSettings,
  requestAccessibilityPermission,
  requestNotificationPermission,
} from "../../lib/tauri";
import type { PermissionItemStatus, SystemPermissionsStatus } from "../../lib/types";
import { Alert, AlertDescription } from "../ui/alert";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { toast } from "../ui/sonner";
import { SettingRow } from "./primitives";

function StatusBadge({ item }: { item?: PermissionItemStatus }) {
  if (!item) {
    return (
      <Badge variant="outline" className="text-muted-foreground border-border">
        Loading…
      </Badge>
    );
  }
  if (item.status === "unsupported") {
    return (
      <Badge variant="outline" className="text-muted-foreground border-border text-xs">
        Not applicable
      </Badge>
    );
  }
  if (item.status === "unknown") {
    return (
      <Badge variant="outline" className="text-muted-foreground border-border text-xs">
        Managed by OS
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
  const [requestError, setRequestError] = useState<string | null>(null);
  const isMountedRef = useRef(true);
  // Host platform, not the browser's: the remote web client can run on a Mac while the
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
    } catch {
      if (isMountedRef.current) {
        setStatus(null);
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
    setRefreshing(true);
    void fetchStatus();
  }, [fetchStatus]);

  const handleOpenSettings = useCallback(async (target: string) => {
    try {
      const res = await openPermissionsSystemSettings(target);
      if (!res.opened && res.reason) {
        toast.error(`Could not open system settings: ${res.reason}`);
      }
    } catch {
      setStatus(null);
    }
  }, []);

  const handleRequestAccessibility = useCallback(async () => {
    try {
      await requestAccessibilityPermission();
      void fetchStatus();
    } catch {
      setStatus(null);
    }
  }, [fetchStatus]);

  const handleRequestNotifications = useCallback(async () => {
    setRequestError(null);
    try {
      const result = await requestNotificationPermission();
      if (result?.error) setRequestError(result.error);
      void fetchStatus();
    } catch (err) {
      setRequestError(err instanceof Error ? err.message : "Notification permission request failed.");
    }
  }, [fetchStatus]);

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

  return (
    <div className="space-y-6">
      <div className="flex items-start justify-between">
        <div>
          <h2 className="text-lg font-semibold tracking-tight text-foreground flex items-center gap-2">
            <Shield className="size-5 text-primary" />
            System Permissions
          </h2>
          <p className="text-sm text-muted-foreground">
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
          className="gap-2"
        >
          <RefreshCw className={`size-3.5 ${refreshing ? "animate-spin" : ""}`} />
          Refresh Status
        </Button>
      </div>

      {allGranted ? (
        <Alert className="border-status-success-border bg-status-success-container text-status-success-on">
          <CheckCircle2 className="size-4 text-status-success" />
          <AlertDescription className="text-xs">
            All system permissions granted. Ferryx has full access for terminal commands, subagents, and alerts.
          </AlertDescription>
        </Alert>
      ) : status?.platform === "macos" ? (
        <Alert className="border-status-warning-border bg-status-warning-container text-status-warning-on">
          <AlertTriangle className="size-4 text-status-warning" />
          <AlertDescription className="text-xs">
            Granting Full Disk Access stops macOS from showing alerts such as &ldquo;Ferryx would like to access your Photo Library&rdquo; or folder access prompts when subagents and terminal tools inspect files.
          </AlertDescription>
        </Alert>
      ) : null}

      <div className="space-y-4">
        {status?.platform === "macos" && (
        <Card className="p-4 bg-card/60 border-border">
          <div className="flex items-start justify-between gap-4">
            <div className="space-y-1">
              <div className="flex items-center gap-2">
                <span className="font-medium text-sm text-foreground">Full Disk Access</span>
                <StatusBadge item={status?.fullDiskAccess} />
              </div>
              <p className="text-xs text-muted-foreground leading-relaxed">
                {status?.fullDiskAccess.description ||
                  (loading ? "Checking permission status…" : "Allows terminal tools and git worktrees to inspect project files without folder access prompts.")}
              </p>
              {isMacHost && !status?.fullDiskAccess.granted && (
                <div className="pt-1 flex items-center gap-1.5 text-[11.5px] text-status-warning">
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
                className="gap-1.5 text-xs"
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
                <span className="font-medium text-sm text-foreground">Accessibility</span>
                <StatusBadge item={status?.accessibility} />
              </div>
              <p className="text-xs text-muted-foreground leading-relaxed">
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
                  className="gap-1.5 text-xs"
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
                className="gap-1.5 text-xs"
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
                <span className="font-medium text-sm text-foreground">Desktop Notifications</span>
                <StatusBadge item={status?.notifications} />
              </div>
              <p className="text-xs text-muted-foreground leading-relaxed">
                {status?.notifications.description ||
                  (loading ? "Checking permission status…" : "Allows desktop alerts for agent task completions and updates.")}
              </p>
              {requestError ? (
                <p role="alert" className="text-xs text-status-warning">
                  {requestError}
                </p>
              ) : null}
            </div>
            {status ? (
              <div className="shrink-0 flex items-center gap-2">
                {status.platform === "macos" && !status.notifications.granted ? (
                  status.notifications.canRequest ? (
                    <Button
                      variant="outline"
                      size="sm"
                      data-testid="request-notifications"
                      onClick={handleRequestNotifications}
                      className="gap-1.5 text-xs"
                    >
                      Enable Notifications
                    </Button>
                  ) : (
                    <Button
                      variant="secondary"
                      size="sm"
                      data-testid="open-notifications-settings"
                      disabled={!status.notifications.canOpenSettings}
                      onClick={() => handleOpenSettings("notifications")}
                      className="gap-1.5 text-xs"
                    >
                      <ExternalLink className="size-3.5" />
                      Open System Settings
                    </Button>
                  )
                ) : null}
                {status.platform === "windows" && status.notifications.canOpenSettings ? (
                  <Button
                    variant="secondary"
                    size="sm"
                    data-testid="open-notifications-settings"
                    onClick={() => handleOpenSettings("notifications")}
                    className="gap-1.5 text-xs"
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
            className="h-7 text-[11.5px]"
            data-testid="rerun-permissions-onboarding"
            onClick={handleRerunOnboarding}
          >
            Show Welcome Setup
          </Button>
        </SettingRow>
      )}

      {isMacHost && (
        <div className="rounded-lg border border-border/70 bg-muted/20 p-4 text-xs text-muted-foreground space-y-2">
          <p className="font-medium text-foreground">How to grant permissions in macOS:</p>
          <ol className="list-decimal pl-4 space-y-1">
            <li>Click &ldquo;Open System Settings&rdquo; next to the permission you wish to grant.</li>
            <li>In the macOS System Settings pane that opens, find Ferryx in the list and toggle the switch to ON.</li>
            <li>If Ferryx is not listed, click the &ldquo;+&rdquo; button and select Ferryx from Applications.</li>
            <li>Return to Ferryx and click &ldquo;Refresh Status&rdquo; to confirm the permission is granted.</li>
          </ol>
        </div>
      )}
    </div>
  );
}
