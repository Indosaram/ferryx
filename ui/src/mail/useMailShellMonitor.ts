import { useCallback, useEffect, useRef, useState } from "react";
import { dispatchNotification } from "@/lib/tauri";
import {
  callMail,
  DEFAULT_MAIL_SHELL_PREFS,
  fetchMailUnreadSummary,
  getMailStatus,
  loadMailShellPrefs,
  onMailEvent,
  setShellOwnsMailAlerts,
  type MailBackendEvent,
  type MailOpenTarget,
  type MailShellPrefs,
} from "./shellTransport";
import { setMailUnreadCount } from "./unreadStore";

export interface ActiveMailOtp {
  readonly accountId: string;
  readonly emailId: string;
  readonly sender: string;
  readonly subject: string;
  readonly code: string;
  readonly expiresAtMs: number;
}

export interface UseMailShellMonitorOptions {
  /** True only in desktop runtime (or remote runtime with mailV1). */
  readonly enabled: boolean;
  /** True for the primary window (coordinates OS notifications & Web Lock ownership). */
  readonly isPrimary: boolean;
  /** Invoked when the user clicks "Open email" on the OTP banner. */
  readonly onOpenEmail?: (target: MailOpenTarget) => void;
}

export interface UseMailShellMonitorResult {
  readonly activeOtp: ActiveMailOtp | null;
  readonly dismissOtp: () => void;
  readonly openOtpEmail: () => void;
}

const MAX_SEEN_IDS = 256;
const ALERT_LOCK_NAME = "ferryx.mail.alert-owner";

async function withAlertLock(run: () => Promise<void>): Promise<void> {
  const locks = typeof navigator !== "undefined" ? navigator.locks : undefined;
  if (!locks?.request) {
    await run();
    return;
  }
  try {
    await locks.request(ALERT_LOCK_NAME, { ifAvailable: true }, async (lock) => {
      if (!lock) return;
      await run();
    });
  } catch {
    await run();
  }
}

async function isThreadMuted(accountId: string, messageId: string): Promise<boolean> {
  if (!messageId) return false;
  try {
    const res = await callMail("FilterMutedMessageIds", [accountId, JSON.stringify([messageId])]);
    if (!res.ok) return false;
    const unmuted = JSON.parse(res.resultJson) as unknown;
    return Array.isArray(unmuted) && unmuted.length === 0;
  } catch {
    return false;
  }
}

/**
 * Always-on shell monitor for Ferryx Mail.
 *
 * Mounts in the app shell without importing `MailRoot`:
 * - Subscribes passively (`cmd_mail_watch_passive`), so machines that never configured Mail
 *   never create `mail.db` or trigger an OS keystore prompt.
 * - Keeps the activity rail unread badge live from startup.
 * - Dispatches native OS notifications for new unmuted mail, reminders, and returned snoozes
 *   (respecting `mail_behavior_prefs` and deduplicated across windows via Web Locks).
 * - Surfaces freshly detected verification codes (`otpDetected`) for `MailOtpBanner`.
 */
export function useMailShellMonitor({
  enabled,
  isPrimary,
  onOpenEmail,
}: UseMailShellMonitorOptions): UseMailShellMonitorResult {
  const [activeOtp, setActiveOtp] = useState<ActiveMailOtp | null>(null);
  const prefsRef = useRef<MailShellPrefs>(DEFAULT_MAIL_SHELL_PREFS);
  const lastUnreadRef = useRef<number>(0);
  const seenAlertKeysRef = useRef<Set<string>>(new Set());
  const onOpenEmailRef = useRef(onOpenEmail);
  onOpenEmailRef.current = onOpenEmail;

  const dismissOtp = useCallback(() => {
    setActiveOtp(null);
  }, []);

  const openOtpEmail = useCallback(() => {
    if (!activeOtp) return;
    const target: MailOpenTarget = {
      accountId: activeOtp.accountId,
      emailId: activeOtp.emailId,
    };
    setActiveOtp(null);
    onOpenEmailRef.current?.(target);
  }, [activeOtp]);

  // Auto-clear OTP banner once its expiry timestamp elapses.
  useEffect(() => {
    if (!activeOtp) return;
    const remainingMs = activeOtp.expiresAtMs - Date.now();
    if (remainingMs <= 0) {
      setActiveOtp(null);
      return;
    }
    const timer = window.setTimeout(() => {
      setActiveOtp((current) =>
        current && current.emailId === activeOtp.emailId && current.code === activeOtp.code ? null : current,
      );
    }, remainingMs);
    return () => window.clearTimeout(timer);
  }, [activeOtp]);

  useEffect(() => {
    if (!enabled) return;
    let cancelled = false;
    if (isPrimary) {
      setShellOwnsMailAlerts(true);
    }

    const rememberAlertKey = (key: string): boolean => {
      const seen = seenAlertKeysRef.current;
      if (seen.has(key)) return false;
      if (seen.size >= MAX_SEEN_IDS) {
        const oldest = seen.values().next().value;
        if (oldest !== undefined) seen.delete(oldest);
      }
      seen.add(key);
      return true;
    };

    const publishUnread = (count: number) => {
      lastUnreadRef.current = count;
      setMailUnreadCount(prefsRef.current.unreadBadgeEnabled ? count : 0);
    };

    const refreshSummaryAndPrefs = async () => {
      const [prefs, summary] = await Promise.all([loadMailShellPrefs(), fetchMailUnreadSummary()]);
      if (cancelled) return;
      prefsRef.current = prefs;
      if (summary) {
        publishUnread(summary.total_unread);
      } else if (!prefs.unreadBadgeEnabled) {
        setMailUnreadCount(0);
      }
    };

    const handleEvent = (event: MailBackendEvent) => {
      if (cancelled) return;
      switch (event.kind) {
        case "unreadChanged":
          publishUnread(event.totalUnread);
          break;
        case "lifecycle":
          if (event.state === "ready") {
            void refreshSummaryAndPrefs();
          }
          break;
        case "accountsChanged":
          void refreshSummaryAndPrefs();
          break;
        case "behaviorPrefsChanged":
          void loadMailShellPrefs().then((prefs) => {
            if (cancelled) return;
            prefsRef.current = prefs;
            setMailUnreadCount(prefs.unreadBadgeEnabled ? lastUnreadRef.current : 0);
          });
          break;
        case "otpDetected":
          if (event.expiresAtMs > Date.now() && event.code.trim()) {
            setActiveOtp({
              accountId: event.accountId,
              emailId: event.emailId,
              sender: event.sender,
              subject: event.subject,
              code: event.code,
              expiresAtMs: event.expiresAtMs,
            });
          }
          break;
        case "newMail": {
          if (!isPrimary) break;
          const dedupKey = `new:${event.emailId || event.messageId}`;
          if (!rememberAlertKey(dedupKey)) break;
          void withAlertLock(async () => {
            if (cancelled || !prefsRef.current.desktopNotifications) return;
            if (await isThreadMuted(event.accountId, event.messageId)) return;
            if (cancelled) return;
            await dispatchNotification({
              source: "mailArrival",
              sound: prefsRef.current.soundEnabled ? "system" : "silent",
              mailSender: event.sender,
              mailSubject: event.subject,
              mailPreview: prefsRef.current.notificationPreview,
              target: {
                workspaceId: "",
                sessionId: "",
                mail: {
                  accountId: event.accountId,
                  emailId: event.emailId,
                },
              },
            }).catch(() => undefined);
          });
          break;
        }
        case "scheduler": {
          if (!isPrimary) break;
          if (event.event !== "reminderTriggered" && event.event !== "snoozeTriggered") break;
          const emailId = event.emailId ?? event.itemId;
          const dedupKey = `sched:${event.event}:${event.itemId}:${emailId}`;
          if (!rememberAlertKey(dedupKey)) break;
          void withAlertLock(async () => {
            if (cancelled || !prefsRef.current.desktopNotifications) return;
            await dispatchNotification({
              source: event.event === "reminderTriggered" ? "mailReminder" : "mailSnooze",
              sound: prefsRef.current.soundEnabled ? "system" : "silent",
              mailPreview: prefsRef.current.notificationPreview,
              target: event.accountId && emailId
                ? {
                    workspaceId: "",
                    sessionId: "",
                    mail: {
                      accountId: event.accountId,
                      emailId,
                    },
                  }
                : undefined,
            }).catch(() => undefined);
          });
          break;
        }
        default:
          break;
      }
    };

    const unsubscribe = onMailEvent(handleEvent, { passive: true });

    // Only query unread/prefs if mail is already configured on this machine.
    void getMailStatus().then((status) => {
      if (cancelled) return;
      if (status.configured || status.opened) {
        void refreshSummaryAndPrefs();
      }
    });

    return () => {
      cancelled = true;
      unsubscribe();
      if (isPrimary) {
        setShellOwnsMailAlerts(false);
      }
    };
  }, [enabled, isPrimary]);

  return {
    activeOtp,
    dismissOtp,
    openOtpEmail,
  };
}
