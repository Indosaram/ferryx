import { useCallback, useEffect, useRef, useState } from "react";
import {
  AlertTriangle,
  Bell,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  ExternalLink,
  RefreshCw,
  RotateCcw,
} from "lucide-react";

import { Alert, AlertDescription } from "../ui/alert";
import type { AlertLoudness, LoudnessOverrides, NotificationDiagnostics, NotificationSettings } from "../../lib/attentionTypes";
import {
  DEFAULT_NOTIFICATION_SETTINGS,
  normalizeNotificationSettings,
  useNotificationSettings,
} from "../../lib/notificationSettings";
import {
  disablePhoneAlerts,
  enablePhoneAlerts,
  readPhoneAlertState,
  sendPhoneTestAlert,
  updatePhoneAlertPreferences,
  type LoudnessOverridesPatch,
  type PhoneAlertPreferences,
  type PhoneAlertState,
  type PhoneFinishedMode,
  type PushRequest,
} from "../../lib/pushSubscription";
import {
  getNotificationDiagnostics,
  getNotificationPermissionStatus,
  openNotificationSystemSettings,
  pickNotificationAudio,
  playNotificationSound,
  probeNotificationDelivery,
  requestNotificationPermission,
} from "../../lib/tauri";
import type { NotificationPermissionStatus } from "../../lib/types";
import { toastError } from "../../lib/toastError";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { localized, tr } from "../../mail/app/i18n/language";

import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { ErrorNote } from "../ui/ErrorNote";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "../ui/select";
import { Slider } from "../ui/slider";
import { Switch } from "../ui/switch";
import { SettingRow, SettingsGroup, SettingsHeading } from "./primitives";

type TestResult =
  | { tone: "success" | "warning"; message: string }
  | { tone: "error"; error: PlainError | string };

function describeProbeOutcome(outcome: string | undefined): TestResult {
  switch (outcome) {
    case "submitted":
      return {
        tone: "success",
        message: tr(
          "Test notification sent. If no banner appeared, Focus or Do Not Disturb is suppressing it.",
          "테스트 알림을 보냈습니다. 배너가 보이지 않으면 집중 모드 또는 방해 금지 모드가 차단하고 있을 수 있습니다.",
        ),
      };
    case "permission-required":
      return {
        tone: "warning",
        message: tr(
          "Notification permission has not been granted, so nothing was delivered. Allow notifications to receive alerts.",
          "알림 권한이 허용되지 않아 전송되지 않았습니다. 알림을 받으려면 권한을 허용하세요.",
        ),
      };
    case "blocked-by-system":
      return {
        tone: "warning",
        message: tr(
          "Notifications are blocked by system settings, so nothing was delivered.",
          "시스템 설정에서 알림이 차단되어 전송되지 않았습니다.",
        ),
      };
    case "unsupported":
      return {
        tone: "error",
        error: tr("This system does not support notifications.", "이 시스템은 알림을 지원하지 않습니다."),
      };
    case "failed":
      return {
        tone: "error",
        error: tr("The system rejected the notification.", "시스템에서 알림을 거부했습니다."),
      };
    default:
      return {
        tone: "warning",
        message: tr("Notification delivery could not be confirmed.", "알림 전달 여부를 확인하지 못했습니다."),
      };
  }
}

const PHONE_ALERT_NOTICE = localized<Partial<Record<PhoneAlertState, string>>>({
  en: {
    unsupported: "Phone alerts are only available in the Ferryx mobile app.",
    error: "Phone alerts could not be turned on. Try again.",
  },
  ko: {
    unsupported: "휴대폰 알림은 Ferryx 모바일 앱에서만 사용할 수 있습니다.",
    error: "휴대폰 알림을 켜지 못했습니다. 다시 시도하세요.",
  },
});

const FINISHED_MODE_LABEL: Record<PhoneFinishedMode, string> = {
  off: "Off",
  longTurns: "Long turns only",
  everyTurn: "Every turn",
};

const LOUDNESS_LABEL: Record<"default" | AlertLoudness, string> = {
  default: "Default",
  passive: "Passive",
  active: "Active",
  timeSensitive: "Time Sensitive",
};

const PHONE_ALERT_PREFS_STORAGE_PREFIX = "ferryx.remote.phoneAlertPrefs.";

export type HostPhoneAlertPreferences = Pick<
  NotificationSettings,
  "phoneNeedsInput" | "phoneFinishedMode" | "phoneErrorEnabled" | "phoneLoudness"
>;

export function phoneAlertPrefsStorageKey(hostId: string): string {
  return `${PHONE_ALERT_PREFS_STORAGE_PREFIX}${hostId}`;
}

function extractHostPhonePrefs(settings: NotificationSettings): HostPhoneAlertPreferences {
  return {
    phoneNeedsInput: settings.phoneNeedsInput,
    phoneFinishedMode: settings.phoneFinishedMode,
    phoneErrorEnabled: settings.phoneErrorEnabled,
    phoneLoudness: { ...settings.phoneLoudness },
  };
}

export function readHostPhoneAlertPreferences(
  hostId: string,
  fallback: NotificationSettings = DEFAULT_NOTIFICATION_SETTINGS,
): HostPhoneAlertPreferences {
  const seed = extractHostPhonePrefs(fallback);
  if (typeof window === "undefined" || !window.localStorage) return seed;
  try {
    const raw = window.localStorage.getItem(phoneAlertPrefsStorageKey(hostId));
    if (!raw) return seed;
    const parsed = JSON.parse(raw) as Partial<NotificationSettings> | null;
    const normalized = normalizeNotificationSettings(parsed, fallback);
    return extractHostPhonePrefs(normalized);
  } catch {
    return seed;
  }
}

function writeHostPhoneAlertPreferences(hostId: string, prefs: HostPhoneAlertPreferences): void {
  if (typeof window === "undefined" || !window.localStorage) return;
  try {
    window.localStorage.setItem(phoneAlertPrefsStorageKey(hostId), JSON.stringify(prefs));
  } catch {
    // ignore disabled/full storage
  }
}

/**
 * Phone alerts for the paired mobile app: registers the device's APNs token and keeps the
 * gateway's copy of the alert preferences in step.
 */
export function PhoneAlertsSettings({
  request,
  hostId,
  showPrivacySilence = false,
}: {
  request: PushRequest;
  hostId: string;
  showPrivacySilence?: boolean;
}) {
  const { settings, updateSettings } = useNotificationSettings();
  const [hostPrefs, setHostPrefs] = useState<HostPhoneAlertPreferences>(() =>
    readHostPhoneAlertPreferences(hostId, settings),
  );
  const hostPrefsRef = useRef(hostPrefs);
  hostPrefsRef.current = hostPrefs;
  const committedPrefsRef = useRef(hostPrefs);
  const hostIdRef = useRef(hostId);
  hostIdRef.current = hostId;
  const prefSeqRef = useRef(0);
  const committedSeqRef = useRef(0);
  const [state, setState] = useState<PhoneAlertState | null>(null);
  const [busy, setBusy] = useState(false);
  const [prefError, setPrefError] = useState<string | null>(null);
  const [testResult, setTestResult] = useState<TestResult | null>(null);

  useEffect(() => {
    const loaded = readHostPhoneAlertPreferences(hostId, settings);
    hostPrefsRef.current = loaded;
    committedPrefsRef.current = loaded;
    setHostPrefs(loaded);
    setPrefError(null);
    setTestResult(null);
    prefSeqRef.current += 1;
    // eslint-disable-next-line react-hooks/exhaustive-deps -- re-seed per host only when hostId changes
  }, [hostId]);

  useEffect(() => {
    let cancelled = false;
    void readPhoneAlertState(hostId).then((next) => {
      if (!cancelled) setState(next);
    });
    return () => { cancelled = true; };
  }, [hostId]);

  const enabled = state === "enabled";
  const unavailable = state === "unsupported";

  const handleToggle = async (checked: boolean) => {
    setBusy(true);
    setPrefError(null);
    setTestResult(null);
    try {
      const currentPrefs: PhoneAlertPreferences = {
        phoneNeedsInput: hostPrefsRef.current.phoneNeedsInput,
        phoneFinishedMode: hostPrefsRef.current.phoneFinishedMode,
        phoneErrorEnabled: hostPrefsRef.current.phoneErrorEnabled,
        phoneLoudness: hostPrefsRef.current.phoneLoudness,
      };
      setState(checked
        ? await enablePhoneAlerts(request, currentPrefs, hostId)
        : await disablePhoneAlerts(request, hostId));
    } finally {
      setBusy(false);
    }
  };

  const changePreferences = async (
    partial: Partial<HostPhoneAlertPreferences>,
    wirePatch?: Partial<PhoneAlertPreferences>,
  ) => {
    const next: HostPhoneAlertPreferences = {
      ...hostPrefsRef.current,
      ...partial,
      phoneLoudness:
        partial.phoneLoudness !== undefined
          ? { ...partial.phoneLoudness }
          : { ...hostPrefsRef.current.phoneLoudness },
    };
    setPrefError(null);
    hostPrefsRef.current = next;
    setHostPrefs(next);
    if (!enabled) {
      committedPrefsRef.current = next;
      writeHostPhoneAlertPreferences(hostId, next);
      return;
    }
    const seq = ++prefSeqRef.current;
    const targetHostId = hostId;
    const ok = await updatePhoneAlertPreferences(request, {
      phoneNeedsInput: next.phoneNeedsInput,
      phoneFinishedMode: next.phoneFinishedMode,
      phoneErrorEnabled: next.phoneErrorEnabled,
      phoneLoudness: next.phoneLoudness,
      ...wirePatch,
    });
    if (hostIdRef.current !== targetHostId) return;
    // A superseded change the gateway accepted is still what a later failure rolls back to.
    if (ok && seq > committedSeqRef.current) {
      committedSeqRef.current = seq;
      committedPrefsRef.current = next;
      writeHostPhoneAlertPreferences(targetHostId, next);
    }
    if (!ok && prefSeqRef.current === seq) {
      const rollback = committedPrefsRef.current;
      hostPrefsRef.current = rollback;
      setHostPrefs(rollback);
      setPrefError(
        tr(
          "Could not update phone alert preferences. Try again.",
          "휴대폰 알림 설정을 변경하지 못했습니다. 다시 시도하세요.",
        ),
      );
    }
  };

  const changeLoudness = (kind: "decision" | "finished" | "error", value: "default" | AlertLoudness) => {
    const currentLoudness: LoudnessOverrides = hostPrefsRef.current.phoneLoudness;
    const nextLoudness: { decision?: AlertLoudness; finished?: AlertLoudness; error?: AlertLoudness } = {
      ...currentLoudness,
    };
    const wireLoudness: LoudnessOverridesPatch = { ...currentLoudness };
    if (value === "default") {
      delete nextLoudness[kind];
      wireLoudness[kind] = null;
    } else {
      nextLoudness[kind] = value;
      wireLoudness[kind] = value;
    }
    void changePreferences({ phoneLoudness: nextLoudness }, { phoneLoudness: wireLoudness });
  };

  const handleTest = async () => {
    setBusy(true);
    setTestResult(null);
    try {
      const result = await sendPhoneTestAlert(request);
      setTestResult(
        result.ok
          ? {
              tone: "success",
              message: tr(
                "Test alert sent. It should appear on this phone in a moment.",
                "테스트 알림을 보냈습니다. 잠시 후 이 휴대폰에 표시됩니다.",
              ),
            }
          : {
              tone: "error",
              error: plainError(
                result.message,
                tr(
                  "Couldn't send the test alert to this phone.",
                  "이 휴대폰으로 테스트 알림을 보내지 못했습니다.",
                ),
              ),
            },
      );
    } finally {
      setBusy(false);
    }
  };

  const notice = state ? PHONE_ALERT_NOTICE[state] : undefined;

  return (
    <SettingsGroup title="Phone alerts" description="Alerts on this phone when an agent needs you, even with the app closed.">
      <SettingRow label="Phone alerts" description="Allow this app to receive alerts from this computer.">
        <Switch
          aria-label="Phone alerts"
          data-testid="phone-alerts-toggle"
          checked={enabled}
          disabled={busy || state === null || unavailable}
          onCheckedChange={(checked) => { void handleToggle(checked); }}
        />
      </SettingRow>
      {notice ? (
        <Alert role="alert" variant={state === "error" ? "destructive" : "default"} className="my-2" data-testid="phone-alerts-notice">
          <AlertDescription className="text-[13px] leading-normal">{notice}</AlertDescription>
        </Alert>
      ) : null}
      {prefError ? (
        <Alert role="alert" variant="destructive" className="my-2" data-testid="phone-alerts-pref-error">
          <AlertDescription className="text-[13px] leading-normal">{prefError}</AlertDescription>
        </Alert>
      ) : null}
      <SettingRow label="Needs input" description="Alert when an agent is waiting for an answer.">
        <Switch
          aria-label="Phone alert when an agent needs input"
          checked={hostPrefs.phoneNeedsInput}
          onCheckedChange={(checked) => { void changePreferences({ phoneNeedsInput: checked }); }}
        />
      </SettingRow>
      <SettingRow label="Finished" description="Alert when an agent finishes a turn. Long turns are one minute or more.">
        <Select
          value={hostPrefs.phoneFinishedMode}
          onValueChange={(value) => { void changePreferences({ phoneFinishedMode: value as PhoneFinishedMode }); }}
        >
          <SelectTrigger aria-label="Phone alert when an agent finishes" className="h-8 w-[180px] text-[13px]">
            <SelectValue placeholder="Finished alerts" />
          </SelectTrigger>
          <SelectContent>
            {(Object.keys(FINISHED_MODE_LABEL) as PhoneFinishedMode[]).map((mode) => (
              <SelectItem key={mode} value={mode}>{FINISHED_MODE_LABEL[mode]}</SelectItem>
            ))}
          </SelectContent>
        </Select>
      </SettingRow>
      <SettingRow label="Errors" description="Alert when an agent stops with an error.">
        <Switch
          aria-label="Phone alert on error"
          checked={hostPrefs.phoneErrorEnabled}
          onCheckedChange={(checked) => { void changePreferences({ phoneErrorEnabled: checked }); }}
        />
      </SettingRow>
      <SettingRow label="Alert Loudness" description="Interruption level overrides for phone push alerts.">
        <div className="flex flex-wrap items-center gap-2">
          <Select
            value={hostPrefs.phoneLoudness.decision ?? "default"}
            onValueChange={(val) => changeLoudness("decision", val as "default" | AlertLoudness)}
          >
            <SelectTrigger aria-label="Decision loudness" className="h-8 w-[140px] text-[12px]">
              <SelectValue placeholder="Decision" />
            </SelectTrigger>
            <SelectContent>
              {(Object.keys(LOUDNESS_LABEL) as ("default" | AlertLoudness)[]).map((level) => (
                <SelectItem key={level} value={level}>Decision: {LOUDNESS_LABEL[level]}</SelectItem>
              ))}
            </SelectContent>
          </Select>
          <Select
            value={hostPrefs.phoneLoudness.finished ?? "default"}
            onValueChange={(val) => changeLoudness("finished", val as "default" | AlertLoudness)}
          >
            <SelectTrigger aria-label="Finished loudness" className="h-8 w-[140px] text-[12px]">
              <SelectValue placeholder="Finished" />
            </SelectTrigger>
            <SelectContent>
              {(Object.keys(LOUDNESS_LABEL) as ("default" | AlertLoudness)[]).map((level) => (
                <SelectItem key={level} value={level}>Finished: {LOUDNESS_LABEL[level]}</SelectItem>
              ))}
            </SelectContent>
          </Select>
          <Select
            value={hostPrefs.phoneLoudness.error ?? "default"}
            onValueChange={(val) => changeLoudness("error", val as "default" | AlertLoudness)}
          >
            <SelectTrigger aria-label="Error loudness" className="h-8 w-[140px] text-[12px]">
              <SelectValue placeholder="Error" />
            </SelectTrigger>
            <SelectContent>
              {(Object.keys(LOUDNESS_LABEL) as ("default" | AlertLoudness)[]).map((level) => (
                <SelectItem key={level} value={level}>Error: {LOUDNESS_LABEL[level]}</SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
      </SettingRow>
      {showPrivacySilence ? (
        <SettingRow
          label="Privacy silence"
          description="Hold back lock-screen notification details and chime while screen sharing or away."
        >
          <Switch
            aria-label="Privacy silence"
            data-testid="phone-alerts-privacy-silence"
            checked={settings.privacySilence}
            onCheckedChange={(checked) => updateSettings({ privacySilence: checked })}
          />
        </SettingRow>
      ) : null}
      <SettingRow label="Test" description="Send a test alert from this computer to this phone.">
        <Button
          type="button"
          size="sm"
          data-testid="phone-alerts-test"
          onClick={() => { void handleTest(); }}
          disabled={!enabled || busy}
          className="h-7 shrink-0 px-2.5 text-[13px] font-medium"
        >
          Send test to this phone
        </Button>
      </SettingRow>
      {testResult ? (
        testResult.tone === "error" ? (
          <ErrorNote
            error={testResult.error}
            className="mt-2 rounded-lg border border-destructive/50 px-4 py-3 text-[13px]"
          />
        ) : (
          <Alert role="status" variant="default" className="mt-2">
            <AlertDescription className="text-[13px] leading-normal">{testResult.message}</AlertDescription>
          </Alert>
        )
      ) : null}
    </SettingsGroup>
  );
}

export function NotificationsSection() {
  const { settings, updateSettings, resetSettings } = useNotificationSettings();
  const [permissionStatus, setPermissionStatus] = useState<NotificationPermissionStatus | null>(null);
  const [isTesting, setIsTesting] = useState(false);
  const [testResult, setTestResult] = useState<TestResult | null>(null);
  const [requestNotice, setRequestNotice] = useState<PlainError | string | null>(null);
  const [diagnosticsOpen, setDiagnosticsOpen] = useState(false);
  const [diagnostics, setDiagnostics] = useState<NotificationDiagnostics | null>(null);
  const [diagnosticsLoading, setDiagnosticsLoading] = useState(false);
  const [diagnosticsError, setDiagnosticsError] = useState<PlainError | null>(null);

  const refreshPermission = useCallback(async () => {
    try {
      const status = await getNotificationPermissionStatus();
      setPermissionStatus(status);
    } catch (err) {
      console.error("Failed to retrieve notification permission status:", err);
    }
  }, []);

  const loadDiagnostics = useCallback(async () => {
    setDiagnosticsLoading(true);
    setDiagnosticsError(null);
    try {
      const next = await getNotificationDiagnostics();
      setDiagnostics(next);
    } catch (err) {
      setDiagnosticsError(
        plainError(
          err,
          tr("Couldn't load notification diagnostics.", "알림 진단 정보를 불러오지 못했습니다."),
        ),
      );
    } finally {
      setDiagnosticsLoading(false);
    }
  }, []);

  useEffect(() => {
    void refreshPermission();
    const onFocus = () => { void refreshPermission(); };
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [refreshPermission]);

  const auth = permissionStatus?.supported === false ? "unavailable"
    : permissionStatus?.authoritative === false ? "unknown"
    : permissionStatus?.authorization ?? "unknown";

  const isAuthorized = auth === "authorized" || auth === "provisional";
  const isDenied = auth === "denied";
  const canRequestPermission =
    permissionStatus?.authoritative === true && auth !== "denied" && auth !== "unavailable";

  const authLabel =
    auth === "authorized" || auth === "provisional"
      ? "Granted"
      : auth === "denied"
        ? "Blocked"
        : auth === "not-determined"
          ? "Not requested"
          : auth === "unavailable"
            ? "Unavailable"
            : "Managed by OS";

  const handleRequestPermission = async () => {
    const preClickAuth = auth;
    setRequestNotice(null);
    try {
      const result = await requestNotificationPermission();
      await refreshPermission();
      if (result?.error) {
        setRequestNotice(
          plainError(
            result.error,
            tr("Couldn't request notification permission.", "알림 권한을 요청하지 못했습니다."),
          ),
        );
        return;
      }
      if (preClickAuth === "authorized" || preClickAuth === "provisional") {
        setRequestNotice(
          tr(
            "macOS does not re-prompt apps that already have permission. Badge notifications were registered — enable 'Badge application icon' under System Settings → Notifications → Ferryx if the Dock badge is missing.",
            "macOS는 이미 권한이 있는 앱에 다시 묻지 않습니다. 배지 알림이 등록되었으니 Dock 배지가 보이지 않으면 시스템 설정 → 알림 → Ferryx에서 '응용 프로그램 아이콘에 배지 표시'를 켜세요.",
          ),
        );
      }
    } catch (err) {
      setRequestNotice(
        plainError(
          err,
          tr("Couldn't request notification permission.", "알림 권한을 요청하지 못했습니다."),
        ),
      );
    }
  };

  const handleOpenSettings = async () => {
    try {
      const result = await openNotificationSystemSettings();
      if (result && !result.opened && result.reason) {
        toastError(
          result.reason,
          tr("Couldn't open notification settings.", "알림 설정을 열지 못했습니다."),
        );
      }
    } catch (err) {
      toastError(err, tr("Couldn't open notification settings.", "알림 설정을 열지 못했습니다."));
    }
  };

  const handlePickAudio = async () => {
    try {
      const file = await pickNotificationAudio();
      if (file?.path) {
        updateSettings({
          customSoundId: "custom",
          customSoundPath: file.path,
        });
      }
    } catch (err) {
      console.error("Failed to select custom audio file:", err);
    }
  };

  const handlePreviewSound = async () => {
    try {
      await playNotificationSound({
        soundId: settings.customSoundId,
        customSoundPath: settings.customSoundPath,
        volume: settings.customSoundVolume,
        force: true,
      });
    } catch (err) {
      console.error("Failed to preview sound:", err);
    }
  };

  const handleTestNotification = async () => {
    setIsTesting(true);
    setTestResult(null);
    try {
      let result = await probeNotificationDelivery(true, settings.customSoundId === "system" ? "system" : "silent");
      if (result?.outcome === "permission-required") {
        const requested = await requestNotificationPermission();
        if (requested?.error) {
          await refreshPermission();
          setTestResult({
            tone: "error",
            error: plainError(
              requested.error,
              tr("Couldn't request notification permission.", "알림 권한을 요청하지 못했습니다."),
            ),
          });
          return;
        }
        result = await probeNotificationDelivery(true, settings.customSoundId === "system" ? "system" : "silent");
      }
      await refreshPermission();
      setTestResult(describeProbeOutcome(result?.outcome));
      if (result?.outcome === "submitted" && settings.customSoundId === "custom" && settings.customSoundPath) {
        await handlePreviewSound();
      }
    } catch (err) {
      setTestResult({
        tone: "error",
        error: plainError(
          err,
          tr("Couldn't send the test notification.", "테스트 알림을 보내지 못했습니다."),
        ),
      });
    } finally {
      setIsTesting(false);
    }
  };

  const toggleDiagnostics = () => {
    const next = !diagnosticsOpen;
    setDiagnosticsOpen(next);
    if (next) {
      void loadDiagnostics();
    }
  };

  let permissionBadgeClass =
    "border-status-warning-border bg-status-warning-container text-status-warning-on";
  if (isAuthorized) {
    permissionBadgeClass =
      "border-status-success-border bg-status-success-container text-status-success-on";
  } else if (isDenied) {
    permissionBadgeClass =
      "border-destructive/20 bg-destructive/10 text-destructive";
  } else if (auth === "unknown" || auth === "unavailable") {
    permissionBadgeClass = "border-border text-muted-foreground";
  }

  return (
    <section aria-labelledby="settings-notifications-heading">
      <SettingsHeading
        icon={<Bell />}
        title="Notifications"
        description="Configure desktop alerts, audio feedback, and agent completion triggers."
      />
      <h2 id="settings-notifications-heading" className="sr-only">
        Notifications
      </h2>

      <Card className="mb-6 rounded-lg border border-border bg-card p-4">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2">
            <span className="text-[13px] font-medium text-muted-foreground">
              OS Permission Status:
            </span>
            <Badge
              data-testid="notification-permission-status"
              data-permission-state={auth}
              variant="outline"
              className={`gap-1 px-2 py-0.5 text-[13px] font-medium ${permissionBadgeClass}`}
            >
              {isAuthorized ? <CheckCircle2 className="size-3" /> : null}
              {isDenied ? <AlertTriangle className="size-3" /> : null}
              {authLabel}
            </Badge>
          </div>
          {canRequestPermission ? (
            <Button
              type="button"
              variant="link"
              size="sm"
              onClick={handleRequestPermission}
              className="h-auto p-0 text-[13px] text-primary hover:underline"
            >
              Request Permission
            </Button>
          ) : null}
          {permissionStatus?.canOpenSettings ? (
            <Button
              type="button"
              variant="link"
              size="sm"
              onClick={handleOpenSettings}
              className="flex h-auto items-center gap-1 p-0 text-[13px] text-muted-foreground hover:text-foreground hover:underline"
            >
              Open System Settings
              <ExternalLink className="size-3" />
            </Button>
          ) : null}
        </div>

        {permissionStatus &&
        permissionStatus.supported &&
        permissionStatus.platform === "macos" &&
        permissionStatus.badgesEnabled !== undefined &&
        permissionStatus.badgesEnabled !== null ? (
          <div className="mt-2.5 flex flex-wrap items-center gap-2 border-t border-border/50 pt-2 text-[13px]">
            <Badge
              variant="outline"
              className={`px-2 py-0.5 text-[12px] font-medium ${
                permissionStatus.badgesEnabled
                  ? "border-status-success-border bg-status-success-container text-status-success-on"
                  : "border-status-warning-border bg-status-warning-container text-status-warning-on"
              }`}
            >
              Dock badge: {permissionStatus.badgesEnabled ? "On" : "Off"}
            </Badge>
            {!permissionStatus.badgesEnabled ? (
              <span className="text-muted-foreground">
                Enable 'Badge application icon' under System Settings → Notifications → Ferryx.
              </span>
            ) : null}
          </div>
        ) : null}

        {requestNotice ? (
          typeof requestNotice === "string" ? (
            <Alert role="alert" className="mt-3">
              <AlertDescription className="text-[13px] leading-normal">
                {requestNotice}
              </AlertDescription>
            </Alert>
          ) : (
            <ErrorNote
              error={requestNotice}
              className="mt-3 rounded-lg border border-destructive/50 px-4 py-3 text-[13px]"
            />
          )
        ) : null}
      </Card>

      <SettingsGroup
        title="Alerts & Sounds"
        action={
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={resetSettings}
            className="no-drag h-7 shrink-0 gap-1.5 px-2 text-[13px] text-muted-foreground hover:bg-accent hover:text-foreground"
            title="Reset to defaults"
          >
            <RotateCcw className="size-3" />
            Reset to defaults
          </Button>
        }
      >
        <div className="border-b border-border">
        <SettingRow
          label="Enable Notifications"
          description="Master toggle for all desktop notifications and audio cues."
        >
          <Switch
            aria-label="Enable Notifications"
            checked={settings.enabled}
            onCheckedChange={(checked) => {
              updateSettings({ enabled: checked });
              if (checked && auth === "not-determined") {
                void handleRequestPermission();
              }
            }}
          />
        </SettingRow>

        <SettingRow
          label="Agent Task Complete"
          description="Notify when background agent tasks transition to waiting or done."
        >
          <Switch
            aria-label="Agent Task Complete"
            checked={settings.agentTaskComplete}
            disabled={!settings.enabled}
            onCheckedChange={(checked) =>
              updateSettings({ agentTaskComplete: checked })
            }
          />
        </SettingRow>

        <SettingRow
          label="Pane attention border"
          description="Outline a pane when its agent is blocked or finished and unseen."
        >
          <Switch
            aria-label="Pane attention border"
            checked={settings.attentionFrame}
            onCheckedChange={(checked) =>
              updateSettings({ attentionFrame: checked })
            }
          />
        </SettingRow>

        <SettingRow
          label="Terminal Bell"
          description="Notify when background terminal sessions produce a bell signal."
        >
          <Switch
            aria-label="Terminal Bell"
            checked={settings.terminalBell}
            disabled={!settings.enabled}
            onCheckedChange={(checked) =>
              updateSettings({ terminalBell: checked })
            }
          />
        </SettingRow>

        <SettingRow
          label="Terminal OSC Notifications"
          description="Notify when a terminal emits OSC 9 or OSC 777 desktop notification sequences."
        >
          <Switch
            aria-label="Terminal OSC Notifications"
            checked={settings.oscNotifications}
            disabled={!settings.enabled}
            onCheckedChange={(checked) =>
              updateSettings({ oscNotifications: checked })
            }
          />
        </SettingRow>

        <SettingRow
          label="Include Mail in Dock Badge"
          description="Count unread Mail alerts toward the application Dock and tray badge."
        >
          <Switch
            aria-label="Include Mail in Dock Badge"
            checked={settings.includeMailInDockBadge}
            onCheckedChange={(checked) =>
              updateSettings({ includeMailInDockBadge: checked })
            }
          />
        </SettingRow>

        <SettingRow
          label="Privacy Silence"
          description="Suppress desktop and mobile push alerts while screen sharing or when privacy silence is enabled."
        >
          <Switch
            aria-label="Privacy Silence"
            checked={settings.privacySilence}
            onCheckedChange={(checked) =>
              updateSettings({ privacySilence: checked })
            }
          />
        </SettingRow>

        <SettingRow
          label="Notification Sound"
          description="Audio played when a desktop notification is dispatched."
        >
          <div className="flex flex-col gap-2">
            <Select
              value={settings.customSoundId}
              disabled={!settings.enabled}
              onValueChange={(val) => updateSettings({ customSoundId: val })}
            >
              <SelectTrigger
                aria-label="Notification Sound"
                className="h-8 w-[180px] text-[13px]"
              >
                <SelectValue placeholder="Notification sound" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="system">System Default</SelectItem>
                <SelectItem value="none">None (Mute)</SelectItem>
                <SelectItem value="custom">Custom Audio File</SelectItem>
              </SelectContent>
            </Select>
            {settings.customSoundId === "custom" ? (
              <div className="flex items-center gap-2">
                <span className="max-w-[200px] truncate text-[13px] text-muted-foreground">
                  {settings.customSoundPath
                    ? settings.customSoundPath.split(/[/\\]/).pop()
                    : "No file chosen"}
                </span>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  aria-label="Browse custom audio file"
                  onClick={handlePickAudio}
                  disabled={!settings.enabled}
                  className="no-drag h-7 shrink-0 gap-1.5 px-2 text-[13px] text-muted-foreground hover:bg-accent hover:text-foreground"
                >
                  Browse...
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={handlePreviewSound}
                  disabled={!settings.enabled || !settings.customSoundPath}
                  className="no-drag h-7 shrink-0 gap-1.5 px-2 text-[13px] text-muted-foreground hover:bg-accent hover:text-foreground"
                >
                  Preview
                </Button>
              </div>
            ) : null}
            {settings.customSoundId === "custom" && !settings.customSoundPath ? (
              <span role="alert" className="text-[13px] text-status-warning">
                Choose an audio file to enable the custom sound.
              </span>
            ) : null}
          </div>
        </SettingRow>

        <SettingRow
          label="Volume"
          description="Adjust the playback volume of custom notification audio."
        >
          <div className="flex items-center gap-3">
            <Slider
              aria-label="Volume"
              min={0}
              max={1}
              step={0.05}
              value={[settings.customSoundVolume]}
              disabled={!settings.enabled || settings.customSoundId !== "custom"}
              onValueChange={(val) => {
                if (val[0] !== undefined) {
                  updateSettings({ customSoundVolume: val[0] });
                }
              }}
              className="w-32"
            />
            <span className="w-8 text-[13px] text-muted-foreground">
              {Math.round(settings.customSoundVolume * 100)}%
            </span>
          </div>
        </SettingRow>

        <SettingRow
          label="Test Notification"
          description="Send a sample notification immediately to verify OS delivery."
        >
          <Button
            type="button"
            onClick={handleTestNotification}
            disabled={!settings.enabled || isTesting}
            size="sm"
            className="no-drag h-7 shrink-0 gap-1.5 px-2.5 text-[13px] font-medium shadow-sm transition-colors"
          >
            {isTesting ? "Sending..." : "Send Test Notification"}
          </Button>
        </SettingRow>

        {testResult ? (
          testResult.tone === "error" ? (
            <ErrorNote
              error={testResult.error}
              className="mt-2 rounded-lg border border-destructive/50 px-4 py-3 text-[13px]"
            />
          ) : (
            <Alert
              role="alert"
              variant="default"
              className="mt-2"
            >
              <AlertDescription className="text-[13px] leading-normal">
                {testResult.message}
              </AlertDescription>
            </Alert>
          )
        ) : null}
      </div>
      </SettingsGroup>

      <div className="mt-4">
        <button
          type="button"
          data-testid="notification-diagnostics-toggle"
          aria-expanded={diagnosticsOpen}
          onClick={toggleDiagnostics}
          className="flex items-center gap-1.5 text-[13px] font-medium text-muted-foreground transition-colors hover:text-foreground"
        >
          {diagnosticsOpen ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
          Diagnostics
        </button>

        {diagnosticsOpen ? (
          <Card data-testid="notification-diagnostics-drawer" className="mt-2 rounded-lg border border-border bg-card p-3 text-[12px]">
            <div className="mb-2 flex items-center justify-between gap-2">
              <span className="font-medium text-foreground">Notification Subsystem Diagnostics</span>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => { void loadDiagnostics(); }}
                disabled={diagnosticsLoading}
                className="h-6 gap-1 px-2 text-[12px]"
              >
                <RefreshCw className="size-3" />
                {diagnosticsLoading ? "Refreshing..." : "Refresh"}
              </Button>
            </div>
            {diagnosticsError ? (
              <ErrorNote error={diagnosticsError} />
            ) : diagnostics ? (
              <div className="space-y-2 font-mono text-[12px] text-muted-foreground">
                <div>Permission: <span className="text-foreground">{diagnostics.permissionSummary}</span></div>
                {diagnostics.bundleOrAumid ? (
                  <div>Identity: <span className="text-foreground">{diagnostics.bundleOrAumid}</span></div>
                ) : null}
                <div>
                  Revision: <span className="text-foreground">{diagnostics.revision}</span>
                  {" · "}Dock: <span className="text-foreground">{diagnostics.counts.dockBadge}</span>
                  {" · "}Stage: <span className="text-foreground">{diagnostics.counts.inboxStage}</span>
                  {" · "}Center: <span className="text-foreground">{diagnostics.counts.inboxCenter}</span>
                </div>
                <div>
                  Windows ({Object.keys(diagnostics.presence).length}):{" "}
                  <span className="text-foreground">
                    {Object.entries(diagnostics.presence)
                      .map(([label, p]) => `${label}(${p.focused ? "focused" : "blur"}:${p.activityMode})`)
                      .join(", ") || "none"}
                  </span>
                </div>
                {diagnostics.events.length > 0 ? (
                  <div className="max-h-40 overflow-y-auto rounded border border-border/60 bg-background/60 p-2">
                    {diagnostics.events.slice(-10).reverse().map((ev, idx) => (
                      <div key={`${ev.timestampMs}-${idx}`} className="truncate">
                        [{ev.kind}] {ev.outcome}{ev.detail ? ` — ${ev.detail}` : ""}
                      </div>
                    ))}
                  </div>
                ) : (
                  <div>No recent diagnostic events.</div>
                )}
              </div>
            ) : (
              <p className="text-muted-foreground">Loading diagnostics...</p>
            )}
          </Card>
        ) : null}
      </div>
    </section>
  );
}

export { NotificationsSection as NotificationSettings };
