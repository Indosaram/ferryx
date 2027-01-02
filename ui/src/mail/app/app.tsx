import type React from "react";
import './i18n';
import { MailOnboardingContent } from '../common/mail/mail_onboarding_content';
import { MailOnboardingSidebar } from '../common/mail/mail_onboarding_sidebar';
import type {
  MailAccount,
  MailOnboardingApi,
  MailOnboardingStringLookup,
} from '../common/mail/mail_onboarding_api';
import {
  MAIL_APP_ONBOARDING_CONFIG,
  formatMailOnboardingString,
  parseMailAccounts,
} from '../common/mail/mail_onboarding_api';
import { handler, callbackRouter } from './mojo_client';
import {
  isShellOwningMailAlerts,
  MAIL_SELECT_EMAIL_EVENT,
  takePendingOpenMailEmail,
  pinMailApi,
  MAILTO_COMPOSE_EVENT,
  takePendingMailtoDraft,
  type MailOpenTarget,
} from '../shellTransport';
import { useInboundCompose } from "./hooks/useInboundCompose";
import { useSignInFailure } from "./hooks/useSignInFailure";
import { localizedOAuthError } from "./utils/oauthErrors";
import { storedDraftAttachments } from "./utils/attachmentPolicy";
import { isMailAuthError, isMailNoTrash, isMailRsvpReplyQueued } from './mail_errors';
import { deleteOrConfirmPermanent, discardDraft } from './delete_flow';
import { reconnectMailAccount } from './reconnect';
import { queueUndoableSend, undoQueuedSend, type UndoOutcome } from './undo_send';
import type { UseSettingsReturn } from "./hooks/useSettings";

type Density = "comfortable" | "compact";

import { lazy, memo, Suspense, useCallback, useContext, useEffect, useId, useMemo, useRef, useState } from "react";
import { listen } from "./events";
import { clearStashedDraft, hasStashedDraft, returnDraft, subscribeReturnedDrafts, takeStashedDraft } from "./source_drafts";
import { useTranslation } from "react-i18next";
import "./theme/app.css";
import { useMailClient } from "./hooks/useMailClient";
import { useAuthStatus } from "./hooks/useAuthStatus";
import { useReauthRetryQueue } from "./hooks/useReauthRetryQueue";
import * as api from "./api";
import { Sidebar } from "./components/layout/Sidebar";
import { MobileDrawer } from "./components/mobile/MobileDrawer";
import { EmailList, type EmailStatePatch } from "./components/layout/EmailList";
import { EmailContent } from "./components/layout/EmailContent";
import { AuthExpiredBanner } from "./components/common/AuthExpiredBanner";
import { OutgoingQueuePanel } from "./components/common/OutgoingQueuePanel";
import { ScheduledSendPrompt } from "./components/common/ScheduledSendPrompt";
import { ScheduleHandoffPanel } from "./components/common/ScheduleHandoffPanel";
import { ComposeModal } from "./components/compose/ComposeModal";
const AddAccountModal = lazy(() =>
  import("./components/account/AddAccountModal").then((m) => ({ default: m.AddAccountModal })),
);
import type { ReplyContext, EmailSummary, ComposeEmailRequest, SmartCategory, CalendarEvent, ComposeAttachment, ComposeStateSnapshot, SendRequestedOptions } from "./types";
import { errorToastMessage, useToast, Toaster, type StructuredMessage } from "./components/ui/Toast";
import { UNDO_WINDOW_MS, useDeferredCommits } from "./hooks/useDeferredCommits";
import { useConfirm, ConfirmProvider } from "./components/ui/ConfirmDialog";
import { TooltipProvider } from "./components/ui/Tooltip";
import { ErrorBoundary } from "./components/ui/ErrorBoundary";
import { useAutoSync, type BackfillProgressEvent } from "./hooks/useAutoSync";
import { useOwnsMailAlerts, useOwnsMailSurface } from "./hooks/surfaceOwnership";
import { createArrivalBatcher, hasUnmutedArrival, type ArrivalBatch } from "./hooks/arrivalBatcher";
import { formatHotkeyLabel, mailHotkeyCheatsheet, useHotkeys, type MailHotkey } from "./hooks/useHotkeys";
import { useBackDismiss, useBackDismissEnabled } from "./hooks/useBackDismiss";
import { MailPaneSkeleton } from "@/components/MailPaneSkeleton";
import { useToolbarConfig } from "./hooks/useToolbarConfig";
import { ACTION_REGISTRY, type ActionId } from "./types/toolbar";
import { useSettings } from "./hooks/useSettings";
import { useMailSyncSession } from "../mailSync";
import { useTrayBadge } from "./hooks/useTrayBadge";
import { useNetworkStatus } from "./hooks/useNetworkStatus";
import {
  emitMailUpdated,
  emitMailUpdatedBatch,
  useMailUpdatedListener,
  isPopout,
  getPopoutType,
  getPopoutEmailId,
} from "./hooks/usePopoutWindow";
import { useAppLifecycle } from "./hooks/useAppLifecycle";
import { useNotificationSound } from "./hooks/useNotificationSound";
import { useNotifications } from "./hooks/useNotifications";
import { OnboardingScreen } from "./components/account/OnboardingScreen";
import { SnoozePicker } from "./components/common/SnoozePicker";
import { UndoSendToast } from "./components/common/UndoSendToast";

import { Menu } from "lucide-react";
import { LiveRegion } from "./components/common/LiveRegion";
import { CommandPalette } from "./components/ui/CommandPalette";

// Heavy deferrable Mail modules loaded on demand via React.lazy so opening the
// inbox does not eagerly parse calendar, popout, or tour bundles.
// ComposeModal stays statically imported so compose recovery/undo handlers bind synchronously.
const ComposeWindow = lazy(() =>
  import("./components/compose/ComposeWindow").then((m) => ({ default: m.ComposeWindow })),
);
const ReaderWindow = lazy(() =>
  import("./components/reader/ReaderWindow").then((m) => ({ default: m.ReaderWindow })),
);
const CalendarGrid = lazy(() =>
  import("./components/calendar/CalendarGrid").then((m) => ({ default: m.CalendarGrid })),
);
const CalendarEventDetail = lazy(() =>
  import("./components/calendar/CalendarEventDetail").then((m) => ({ default: m.CalendarEventDetail })),
);
const CreateEventDialog = lazy(() =>
  import("./components/calendar/CreateEventDialog").then((m) => ({ default: m.CreateEventDialog })),
);
const RecurringScopeDialog = lazy(() =>
  import("./components/calendar/RecurringScopeDialog").then((m) => ({ default: m.RecurringScopeDialog })),
);
const OnboardingTour = lazy(() =>
  import("./components/common/OnboardingTour").then((m) => ({ default: m.OnboardingTour })),
);
const ShortcutCheatsheet = lazy(() =>
  import("./components/ui/ShortcutCheatsheet").then((m) => ({ default: m.ShortcutCheatsheet })),
);
import type { PaletteCommand } from "./hooks/useCommandRegistry";
import {
  registerMailPaletteBridge,
  unregisterMailPaletteBridge,
} from "../../lib/commandPalette/mailBridge";
import { cn } from "./lib/utils";
import { parseAddressList } from "./utils/addresses";
import {
  acceptMailLifecycle,
  lifecycleClearsSensitiveState,
  type MailLifecycleSnapshot,
} from "./mail_lifecycle";
import {parseMailRoute} from "./mail_route";
import { loadAccountDisplay } from "./account_display";
import { paneWidthStep, useMailPaneWidth } from "./pane_width";
import { MailSourceContext, MailToasterIdContext, useMailHost, useMailPaneVisible } from "./pane_scope";

const COLLAPSED_SIDEBAR_WIDTH = 72;

/**
 * Self-subscribing leaf banner for `backfill-*` events so high-frequency body-indexing
 * progress ticks never re-render `MailClientShell` or the Sidebar/EmailList/EmailContent tree.
 */
export const BackfillProgressBanner = memo(function BackfillProgressBanner({
  belowMd,
}: {
  belowMd: boolean;
}) {
  const { t } = useTranslation();
  const [status, setStatus] = useState<{ completed: number; total: number } | null>(null);

  useEffect(() => {
    let active = true;
    const unlisteners: Array<() => void> = [];
    const setup = async () => {
      for (const state of ["started", "progress", "completed", "error"] as const) {
        try {
          const unlisten = await listen<BackfillProgressEvent>(`backfill-${state}`, (event) => {
            if (!active) return;
            const ev = event.payload;
            if (state === "completed" || state === "error") {
              setStatus(null);
            } else if (ev && ev.total > 0) {
              setStatus({ completed: ev.completed, total: ev.total });
            }
          });
          if (!active) {
            unlisten();
            return;
          }
          unlisteners.push(unlisten);
        } catch {
          // Ignore event subscription errors in partial test mocks.
        }
      }
    };
    void setup();
    return () => {
      active = false;
      for (const unlisten of unlisteners) {
        unlisten();
      }
    };
  }, []);

  if (!status || status.total <= 0) return null;

  return (
    <div
      role="status"
      aria-live="polite"
      className={cn(
        "flex items-center justify-between gap-2 border-b border-border bg-secondary/40 px-3 py-1 text-muted-foreground",
        belowMd ? "text-xs" : "text-[11px]",
      )}
    >
      <span>{t("app.indexingBodies")}</span>
      <span className="tabular-nums">
        {status.completed}/{status.total}
      </span>
    </div>
  );
});

function setReactInputValue(input: HTMLInputElement, value: string): void {
  const setter = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    "value",
  )?.set;
  if (setter) {
    setter.call(input, value);
  } else {
    input.value = value;
  }
}

function BootingState() {
  const { t } = useTranslation();

  return (
    <main className="relative flex h-full flex-col bg-background text-foreground">
      <div className="absolute inset-x-0 top-0 h-8" data-tauri-drag-region />
      <MailPaneSkeleton label={t("app.loadingAccounts")} />
    </main>
  );
}

function MailClientShell({ settings, density }: { readonly settings: UseSettingsReturn; readonly density: Density }) {
  const { toast, toastAction } = useToast();
  const deferredCommits = useDeferredCommits();
  const confirm = useConfirm();
  const { t } = useTranslation();
  // `mail.error` is reported in one place inside the pane: the list's error card while the list
  // shows it, the banner otherwise.
  const mail = useMailClient();
  const [listErrorCardShown, setListErrorCardShown] = useState(false);
  // The list pane collapses when the mail pane is narrower than 768px (see `[data-mail-width]`).
  const paneWidth = useMailPaneWidth();
  // Keys act only while this pane is shown and focus is inside it.
  const paneVisible = useMailPaneVisible();
  const mailHost = useMailHost();
  const mailSource = useContext(MailSourceContext);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  const shellRef = useRef<HTMLDivElement>(null);
  const [viewportBelowMd, setViewportBelowMd] = useState(() => typeof window !== "undefined" && window.matchMedia("(max-width: 767.98px)").matches);
  // Only the step is kept, so a window resize re-renders the mail app only when it crosses a step.
  const [viewportStep, setViewportStep] = useState(() => paneWidthStep(typeof window !== "undefined" ? window.innerWidth : 1440));
  useEffect(() => {
    const query = window.matchMedia("(max-width: 767.98px)");
    const update = () => setViewportBelowMd(query.matches);
    const updateWidth = () => setViewportStep(paneWidthStep(window.innerWidth));
    query.addEventListener("change", update);
    window.addEventListener("resize", updateWidth);
    return () => {
      query.removeEventListener("change", update);
      window.removeEventListener("resize", updateWidth);
    };
  }, []);
  const belowMd = paneWidth === null ? viewportBelowMd : paneWidth < 768;
  const { authErrors, clearAuthError } = useAuthStatus();
  const { enqueueRetry } = useReauthRetryQueue();

  // Matches the sidebar Inbox badge: Spam, Trash and Archive unread mail must
  // not inflate the window title count.
  const totalUnread = useMemo(
    () => mail.folders.filter((f) => f.folder_type === "Inbox").reduce((sum, f) => sum + f.unread_count, 0),
    [mail.folders],
  );
  const accountIds = useMemo(() => new Set(mail.accounts.map((account) => account.id)), [mail.accounts]);
  useTrayBadge(totalUnread);
  const ownsSurface = useOwnsMailSurface();
  // Sound and OS notifications are raised by one surface across every window (F8).
  const ownsAlerts = useOwnsMailAlerts(ownsSurface);
  const { playSound: playNotificationSound } = useNotificationSound(settings.soundEnabled);
  const playSound = useCallback(() => {
    if (!isShellOwningMailAlerts() && ownsAlerts()) playNotificationSound();
  }, [ownsAlerts, playNotificationSound]);
  const { notify: notifySurface } = useNotifications({
    enabled: settings.desktopNotifications,
  });
  const notify = useCallback(
    (title: string, body: string) => {
      if (!isShellOwningMailAlerts() && ownsAlerts()) void notifySurface(title, body);
    },
    [notifySurface, ownsAlerts],
  );
  useAppLifecycle({
    onForeground: () => {
      if (ownsSurface()) void mail.syncAllFolders();
    },
  });
  const [showCompose, setShowCompose] = useState(false);
  const [showAddAccount, setShowAddAccount] = useState(false);
  const [composeReplyTo, setComposeReplyTo] = useState<ReplyContext | undefined>();
  const [composeForward, setComposeForward] = useState<ReplyContext | undefined>();
  const [composeForwardUid, setComposeForwardUid] = useState<number | undefined>();
  const [composeForwardFolderId, setComposeForwardFolderId] = useState<string | undefined>();
  const [composeDraftBody, setComposeDraftBody] = useState<string | undefined>();
  const [composeDraftBodyHtml, setComposeDraftBodyHtml] = useState<string | undefined>();
  const [composeBodyIsComplete, setComposeBodyIsComplete] = useState(false);
  const [composeRestored, setComposeRestored] = useState(false);
  const [composeAttachments, setComposeAttachments] = useState<ComposeAttachment[]>([]);
  const [composeAccountId, setComposeAccountId] = useState<string | undefined>();
  const [composeInitialTo, setComposeInitialTo] = useState<string | undefined>();
  const [composeInitialDraftId, setComposeInitialDraftId] = useState<string | null>(null);
  const [composeInitialSubject, setComposeInitialSubject] = useState<string | undefined>();
  const [composeInitialCc, setComposeInitialCc] = useState<string | undefined>();
  const [composeInitialBcc, setComposeInitialBcc] = useState<string | undefined>();
  const [composeReadReceipt, setComposeReadReceipt] = useState<boolean>(false);
  const [composeSecurity, setComposeSecurity] = useState<Pick<ComposeStateSnapshot, 'pgpEncrypt' | 'smimeSign' | 'smimeEncrypt'>>({});
  const [composeInReplyTo, setComposeInReplyTo] = useState<string | undefined>();
  const [composeReferences, setComposeReferences] = useState<string | undefined>();
  const [showCheatsheet, setShowCheatsheet] = useState(false);
  const [showCommandPalette, setShowCommandPalette] = useState(false);
  /** The first key of a two-key shortcut (`g`), shown while the second is awaited. */
  const [pendingChord, setPendingChord] = useState<string | null>(null);
  const [syncing, setSyncing] = useState(false);
  const [drawerOpen, setDrawerOpen] = useState(false);
  // The drawer only shows at the narrow and compact steps (theme/app.css). Close it when the pane
  // grows past them, so a hidden drawer cannot keep its focus trap or squeeze the side navigation.
  const drawerStep = paneWidth === null ? viewportStep : paneWidthStep(paneWidth);
  const drawerShown = drawerStep === "narrow" || drawerStep === "compact";
  useEffect(() => {
    if (drawerOpen && !drawerShown) setDrawerOpen(false);
  }, [drawerOpen, drawerShown]);
  // On a phone, back closes the drawer (and, below, the open message) instead of leaving Mail.
  const backDismissEnabled = useBackDismissEnabled();
  const closeDrawer = useCallback(() => setDrawerOpen(false), []);
  useBackDismiss(drawerOpen, closeDrawer, backDismissEnabled);
  useBackDismiss(belowMd && mail.selectedEmail !== null, mail.clearSelectedEmail, backDismissEnabled);
  const [searchRequest, setSearchRequest] = useState<{query: string} | null>(null);
  const [syntheticView, setSyntheticView] = useState<string | null>(null);
  useEffect(() => {
    loadAccountDisplay().catch((error: unknown) => console.warn("[mail] account display settings did not load", error));
  }, []);
  const [syntheticEmails, setSyntheticEmails] = useState<EmailSummary[]>([]);
  const [pinnedIds, setPinnedIds] = useState<ReadonlySet<string>>(() => new Set());
  // Server-side pins are the source of truth; local toggles only patch it.
  useEffect(() => {
    if (mail.accounts.length === 0) return;
    let cancelled = false;
    void api.listPinnedEmails(mail.selectedAccountId ?? undefined).then(
      (emails) => {
        if (!cancelled) setPinnedIds(new Set(emails.map((email) => email.id)));
      },
      (err) => console.warn("[Pins] failed to load pinned emails:", err),
    );
    return () => {
      cancelled = true;
    };
  }, [mail.accounts, mail.selectedAccountId]);
  const [showSnoozePicker, setShowSnoozePicker] = useState(false);
  const [snoozeTargetIds, setSnoozeTargetIds] = useState<string[]>([]);
  const [toggleSelectRequest, setToggleSelectRequest] = useState<{ emailId: string; seq: number } | null>(null);
  const pendingSendsRef = useRef<Map<string, {
    id: string;
    request: ComposeEmailRequest;
    draftId?: string | null;
    composition?: ComposeStateSnapshot;
  }>>(new Map());
  const [pendingSends, setPendingSends] = useState<{
    id: string;
    request: ComposeEmailRequest;
    draftId?: string | null;
    composition?: ComposeStateSnapshot;
  }[]>([]);
  const [recoveredSends, setRecoveredSends] = useState<(typeof pendingSends)[number][]>([]);
  // Ids of scheduled rows queued here as undo-send, so their delivery events read "Email sent"
  // rather than "Scheduled email sent". Delivery itself belongs to the daemon (contract C5), so
  // closing the window or unmounting the pane no longer drops a pending send.
  const undoSendIdsRef = useRef<Set<string>>(new Set());
  const [smartCategory, setSmartCategory] = useState<SmartCategory>("personal");
  const { isOnline, pendingMutationCount, connectionStatus } = useNetworkStatus();
  const [selectedEvent, setSelectedEvent] = useState<CalendarEvent | null>(null);
  const [recurringPrompt, setRecurringPrompt] = useState<{
    event: CalendarEvent;
    mode: "edit" | "delete";
    /** Set when the caller (e.g. the calendar grid) performs the action itself. */
    resolve?: (scope: "single" | "all" | null) => void;
  } | null>(null);
  const [showCreateEvent, setShowCreateEvent] = useState(false);
  const [editEvent, setEditEvent] = useState<CalendarEvent | null>(null);
  const [initialEventSummary, setInitialEventSummary] = useState("");

  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    const accountId = params.get("accountId");
    const emailId = params.get("emailId");
    if (!accountId || !emailId || mail.accountFolders.length === 0) return;
    mail.changeAccount(accountId);
    void mail.selectEmail(emailId);
  }, [mail.accountFolders.length, mail.changeAccount, mail.selectEmail]);

  // Open an email requested by an OS notification click or OTP banner (both live and queued pre-mount).
  useEffect(() => {
    const openTarget = (target: MailOpenTarget) => {
      if (!target.emailId) return;
      setSyntheticView(null);
      if (target.accountId) {
        mail.changeAccount(target.accountId);
      }
      void mail.selectEmail(target.emailId);
    };
    if (mail.accountFolders.length > 0) {
      const pending = takePendingOpenMailEmail();
      if (pending) openTarget(pending);
    }
    const onSelectEvent = (ev: Event) => {
      const detail = (ev as CustomEvent<MailOpenTarget>).detail;
      if (detail?.emailId) {
        // Consume queued copy if present so it won't re-fire on next folder reload.
        takePendingOpenMailEmail();
        openTarget(detail);
      }
    };
    window.addEventListener(MAIL_SELECT_EMAIL_EVENT, onSelectEvent);
    return () => window.removeEventListener(MAIL_SELECT_EMAIL_EVENT, onSelectEvent);
  }, [mail.accountFolders.length, mail.changeAccount, mail.selectEmail]);

  const handleComposeToRecipient = useCallback((email: string) => {
    setComposeReplyTo(undefined);
    setComposeForward(undefined);
    setComposeDraftBody(undefined);
    setComposeInitialTo(email);
    setComposeInitialDraftId(null);
    setComposeInitialSubject(undefined);
    setComposeInitialCc(undefined);
    setComposeInitialBcc(undefined);
    setShowCompose(true);
  }, []);

  // One queued `mailto:` link becomes one draft in the desktop Mail mode surface. It waits for an
  // account and for an open draft to close, so nothing the user is writing is replaced.
  useEffect(() => {
    if (mailHost !== "desktop-mode" || !paneVisible || showCompose || mail.accounts.length === 0) return;
    const openNext = () => {
      const draft = takePendingMailtoDraft();
      if (!draft) return;
      // One draft per effect run: later links wait for this one to close.
      window.removeEventListener(MAILTO_COMPOSE_EVENT, openNext);
      setComposeInitialTo(draft.to.join(", "));
      setComposeInitialCc(draft.cc.join(", "));
      setComposeInitialBcc(draft.bcc.join(", "));
      setComposeInitialSubject(draft.subject);
      setComposeDraftBody(draft.body || undefined);
      setShowCompose(true);
    };
    window.addEventListener(MAILTO_COMPOSE_EVENT, openNext);
    openNext();
    return () => window.removeEventListener(MAILTO_COMPOSE_EVENT, openNext);
  }, [mailHost, paneVisible, showCompose, mail.accounts.length]);

  // Shares and mail links other apps hand to the phone.
  // A composition waiting to reopen goes first, so a share never replaces it.
  const draftWaiting = mailSource !== null && hasStashedDraft(mailSource);
  useInboundCompose(paneVisible && !showCompose && !draftWaiting && mail.accounts.length > 0, (draft) => {
    openCompose();
    setComposeInitialTo(draft.to);
    setComposeInitialCc(draft.cc);
    setComposeInitialBcc(draft.bcc);
    setComposeInitialSubject(draft.subject);
    setComposeDraftBody(draft.body);
    setComposeAttachments(draft.attachments);
    if (draft.refused.length > 0) {
      toast("error", t("compose.sharedFilesRefused", { names: draft.refused.join(", ") }));
    }
  });

  // Cross-window sync: refresh data when popout windows make changes
  useMailUpdatedListener(() => {
    void mail.syncCurrentFolder();
  });

  useEffect(() => {
    if (mail.accounts.length > 0 && mail.accountFolders.length === 0) {
      void mail.loadAllFolders();
    }
  }, [mail.accounts, mail.accountFolders.length, mail.loadAllFolders]);

  useEffect(() => {
    for (const authError of authErrors) {
      if (!accountIds.has(authError.account_id)) {
        clearAuthError(authError.account_id);
      }
    }
  }, [accountIds, authErrors, clearAuthError]);

  // One batch of arrivals -> one mute pass, at most one sound, one folder reload (F8).
  const flushArrivalsRef = useRef<(batch: ArrivalBatch) => Promise<void>>(async () => undefined);
  flushArrivalsRef.current = async (batch: ArrivalBatch) => {
    let shouldNotify = batch.hasUnmatchable;
    if (!shouldNotify) {
      try {
        // Check muted threads in small sequential chunks (4 at a time) with immediate
        // early-exit on the first unmuted message, avoiding a 1,000-IPC storm on reconnect.
        shouldNotify = await hasUnmutedArrival(batch, api, 4);
      } catch {
        // Fail open — still notify
        shouldNotify = true;
      }
    }
    if (shouldNotify) {
      playSound();
    }
    void mail.loadAllFolders();
  };
  const arrivalBatcherRef = useRef<ReturnType<typeof createArrivalBatcher> | null>(null);
  if (arrivalBatcherRef.current === null) {
    arrivalBatcherRef.current = createArrivalBatcher((batch) => flushArrivalsRef.current(batch));
  }
  useEffect(() => () => arrivalBatcherRef.current?.dispose(), []);
  // Accounts with a sync in flight: the indicator stays on until every account finished.
  const syncingAccountsRef = useRef<Set<string>>(new Set());
  // Bumped on scheduler/outbox events so the outgoing panel reloads its queues.
  const [outgoingRefresh, setOutgoingRefresh] = useState(0);
  const scheduledToast = (kind: "success" | "error" | "warning" | "info", message: string | StructuredMessage) => {
    // Every mounted surface hears the same daemon event; one of them reports it.
    if (ownsSurface()) toast(kind, message);
  };

  useAutoSync({
    onNewEmails: (accountId: string, messageIds: string[]) =>
      arrivalBatcherRef.current?.add(accountId, messageIds),
    onSyncStarted: (accountId) => {
      syncingAccountsRef.current.add(accountId ?? "");
      setSyncing(true);
    },
    onSyncCompleted: (accountId) => {
      syncingAccountsRef.current.delete(accountId ?? "");
      if (accountId === null) syncingAccountsRef.current.clear();
      setSyncing(syncingAccountsRef.current.size > 0);
    },
    onSyncError: (event) => {
      syncingAccountsRef.current.delete(event.account_id ?? "");
      setSyncing(syncingAccountsRef.current.size > 0);
      if (!ownsSurface()) return;
      if (event.error_type === "auth") {
        console.info("[AutoSync] auth sync error handled by reconnect banner:", event.account_id, event.error);
        return;
      }

      if (event.error_type === "network") {
        toast("error", errorToastMessage(event.error, t("notifications.connectionError")));
        return;
      }

      // A pass that could not reach the server also reports the account disconnected
      // (connection-status-changed); this toast is the one message for that failure.
      toast("error", errorToastMessage(event.error, t("notifications.syncError")));
    },
    onSnoozeTriggered: (emailIds) => {
      notify(t("app.snoozedEmail"), t("app.snoozedReturned", { count: emailIds.length }));
      void mail.loadAllFolders();
    },
    onReminderTriggered: (items) => {
      for (const [, subject] of items) {
        notify(t("app.reminder"), subject || t("app.defaultReminder"));
      }
    },
    onSendLaterSent: (id) => {
      setOutgoingRefresh((n) => n + 1);
      // An undo-send row reads as a plain send; a user-scheduled one as a scheduled send.
      const wasUndoSend = undoSendIdsRef.current.delete(id);
      scheduledToast("success", wasUndoSend ? t("app.emailSent") : t("app.scheduledSent"));
      void emitMailUpdated("", "send");
    },
    onSendLaterFailed: (data) => {
      setOutgoingRefresh((n) => n + 1);
      undoSendIdsRef.current.delete(data.id);
      scheduledToast("error", errorToastMessage(data.error, t("app.scheduledFailed")));
    },
    onSendLaterUncertain: (data) => {
      setOutgoingRefresh((n) => n + 1);
      undoSendIdsRef.current.delete(data.id);
      scheduledToast("warning", t("app.deliveryUncertain"));
    },
    onAgentSendEvent: () => setOutgoingRefresh((n) => n + 1),
    onMutationFailed: (data) => {
      // A dead-lettered offline change (B5): the server state wins, so reload what the user sees.
      scheduledToast("error", errorToastMessage(data.error, t("app.mutationFailed", { count: data.email_ids.length })));
      void mail.loadAllFolders();
      void mail.syncCurrentFolder();
    },
    onOutboxEvent: (kind, data) => {
      setOutgoingRefresh((n) => n + 1);
      if (kind === "failed" && data.error) {
        scheduledToast("error", errorToastMessage(data.error, t("compose.failedToSend")));
      }
    },
  });

  // The daemon owns sync and the scheduler (contract C2): they keep running with no mail pane
  // mounted, and one pane closing must never stop them for every other window. The UI only
  // pushes the user's interval (idempotent; sync covers every account, so the selected account
  // does not matter) and turns sync off when the user chose manual sync.
  useEffect(() => {
    if (settings.syncInterval === 0) {
      void api.stopAutoSync().catch(() => undefined);
      return;
    }
    void api.startAutoSync(null, settings.syncInterval).catch((error: unknown) => {
      console.warn("[mail] auto sync did not start", error);
    });
  }, [settings.syncInterval]);

  useEffect(() => {
    // Idempotent; only matters for a daemon that predates scheduler ownership in host::open.
    void api.startScheduler().catch(() => undefined);
  }, []);

  // Keyboard navigation and shortcuts act on the list the user sees.
  const visibleEmails = syntheticView ? syntheticEmails : mail.emails;
  const selectedEmailIndex = useMemo(
    () => mail.selectedEmail
      ? visibleEmails.findIndex((email) => email.id === mail.selectedEmail?.email.id)
      : -1,
    [mail.selectedEmail, visibleEmails]
  );
  const selectedEmail = useMemo(
    () => selectedEmailIndex >= 0 ? visibleEmails[selectedEmailIndex] : null,
    [selectedEmailIndex, visibleEmails]
  );
  const archiveFolder = useMemo(
    () => mail.folders.find((folder) => folder.folder_type === "Archive" &&
      folder.account_id === (selectedEmail?.account_id ?? mail.selectedAccountId)),
    [mail.folders, selectedEmail, mail.selectedAccountId]
  );
  const archiveFolders = useMemo(
    () => mail.folders.filter((folder) => folder.folder_type === "Archive"),
    [mail.folders]
  );
  const spamFolders = useMemo(
    () => mail.folders.filter((folder) => folder.folder_type === "Spam"),
    [mail.folders]
  );
  const composeOpen = showCompose;
  const modalsOpen = useMemo(
    () => composeOpen || showAddAccount || showCheatsheet || showCommandPalette,
    [composeOpen, showAddAccount, showCheatsheet, showCommandPalette]
  );
  const desktopSidebarWidth = useMemo(
    () => settings.sidebarCollapsed ? COLLAPSED_SIDEBAR_WIDTH : settings.sidebarWidth,
    [settings.sidebarCollapsed, settings.sidebarWidth]
  );

  const focusMailSearchInput = (prefill?: string) => {
    const apply = () => {
      const search =
        shellRef.current?.querySelector<HTMLInputElement>("[data-mail-search-input]") ??
        document.querySelector<HTMLInputElement>("[data-mail-search-input]");
      if (!search) return false;
      if (prefill !== undefined) {
        setReactInputValue(search, prefill);
        search.dispatchEvent(new Event("input", { bubbles: true }));
      }
      search.focus();
      if (prefill !== undefined) {
        search.setSelectionRange(prefill.length, prefill.length);
      } else {
        search.select();
      }
      return document.activeElement === search;
    };
    if (!apply() && typeof requestAnimationFrame === "function") {
      requestAnimationFrame(() => {
        apply();
      });
    }
  };

  const openSearch = () => {
    focusMailSearchInput();
  };

  const closeCompose = () => {
    // A view that is gone must not forget what its source's newer view is composing.
    if (mailSource !== null && mountedRef.current) clearStashedDraft(mailSource);
    setShowCompose(false);
    setComposeReplyTo(undefined);
    setComposeForward(undefined);
    setComposeForwardUid(undefined);
    setComposeForwardFolderId(undefined);
    setComposeAccountId(undefined);
    setComposeDraftBody(undefined);
    setComposeDraftBodyHtml(undefined);
    setComposeAttachments([]);
    setComposeInitialTo(undefined);
    setComposeInitialDraftId(null);
    setComposeInitialSubject(undefined);
    setComposeInitialCc(undefined);
    setComposeInitialBcc(undefined);
    setComposeReadReceipt(false);
    setComposeSecurity({});
    setComposeBodyIsComplete(false);
    setComposeRestored(false);
    setComposeInReplyTo(undefined);
    setComposeReferences(undefined);
  };

  const openComposeScreen = () => {
    setShowCompose(true);
  };

  const openSettingsPanel = (aiTab?: "agent" | "translation") => {
    // Settings covers the pane; the folder drawer must not stay open (and modal) underneath.
    setDrawerOpen(false);
    const pane = aiTab === "agent" || aiTab === "translation"
      ? "mail-ai"
      : "mail-accounts";
    window.dispatchEvent(new CustomEvent("ferryx:mail-open-settings", { detail: { pane } }));
  };

  const reconnectSelectedAccount = () => {
    const failedEmail = mail.emails.find(
      (email) => email.id === mail.authRecoveryError?.emailId,
    );
    const accountId = failedEmail?.account_id ?? mail.selectedAccountId;
    if (!accountId) {
      setShowAddAccount(true);
      return;
    }
    void reconnectMailAccount(accountId).catch(() => {
      setShowAddAccount(true);
    });
  };

  const openDraftForEditing = async (emailId: string) => {
    try {
      const detail = await api.getEmail(emailId);
      const { email, attachments } = detail;
      let draftFiles: ComposeAttachment[] = [];
      if (email.draft_attachments_json) {
        // A local draft keeps its files inside the encrypted store, not as server attachments.
        draftFiles = storedDraftAttachments(email.draft_attachments_json);
      } else if (attachments && attachments.length > 0) {
        draftFiles = await api.getForwardedAttachments(email.account_id, email.uid, email.folder_id);
      }
      setComposeReplyTo(undefined);
      setComposeForward(undefined);
      setComposeForwardUid(undefined);
      setComposeForwardFolderId(undefined);
      setComposeDraftBody(email.body_text ?? undefined);
      setComposeDraftBodyHtml(email.body_html ?? undefined);
      setComposeBodyIsComplete(true);
      setComposeAttachments(draftFiles);

      const toList = parseAddressList(email.to_addresses);
      const ccList = parseAddressList(email.cc_addresses);
      const bccList = parseAddressList(email.bcc_addresses);
      setComposeInitialTo(toList.join(", "));
      setComposeInitialCc(ccList.join(", "));
      setComposeInitialBcc(bccList.join(", "));
      setComposeInitialSubject(email.subject);
      setComposeInitialDraftId(email.id);
      setComposeAccountId(email.account_id);
      setComposeReadReceipt(Boolean(email.mdn_requested));
      setComposeInReplyTo(email.in_reply_to ?? undefined);
      if (email.account_id) {
        mail.changeAccount(email.account_id);
      }
      openComposeScreen();
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToLoadDraft")));
    }
  };

  const handleSelectEmail = (id: string) => {
    const email = mail.emails.find(e => e.id === id);
    if (email?.is_draft) {
      void openDraftForEditing(id);
      return;
    }

    void mail.selectEmail(id);
  };

  const openEmailAt = (index: number) => {
    const target = visibleEmails[index];
    if (!target) return;
    handleSelectEmail(target.id);
    // Keep keyboard cursor & DOM scroll in sync with j/k selection.
    requestAnimationFrame(() => {
      const row = shellRef.current?.querySelector<HTMLElement>(
        `[data-email-row-id="${CSS.escape(target.id)}"]`,
      );
      row?.scrollIntoView({ block: "nearest" });
    });
  };

  const moveSelection = (delta: number) => {
    if (visibleEmails.length === 0) return;
    const baseIndex = selectedEmailIndex >= 0 ? selectedEmailIndex : delta > 0 ? -1 : 0;
    const nextIndex = Math.min(Math.max(baseIndex + delta, 0), visibleEmails.length - 1);
    openEmailAt(nextIndex);
  };

  /** The account has no Trash folder: deleting would be permanent, so ask (B10). */
  const confirmNoTrashDelete = (count: number) =>
    confirm({
      title: t("app.deleteEmailTitle"),
      message: t("app.noTrashDeleteConfirm", { count }),
      confirmLabel: t("app.deletePermanently"),
      danger: true,
    });

  /**
   * Archive, move-to-Trash and move-to-folder act at once and offer Undo; the server sees them only after the
   * undo window (see useDeferredCommits). A failed commit puts the message back and says why;
   * one that failed on expired sign-in is queued to retry after reconnecting instead.
   * `onRestore` also puts the row back where the list removed it (its search results).
   * `successMessage` replaces the default toast text (a move names its folder).
   */
  const removeWithUndo = (
    emails: readonly EmailSummary[],
    kind: "archive" | "delete" | "move",
    commit: () => Promise<void>,
    failureKey: string,
    onRestore?: () => void,
    successMessage?: string,
  ) => {
    const ids = emails.map((email) => email.id);
    const emailById = new Map<string, EmailSummary>();
    for (const email of emails) emailById.set(email.id, email);
    const listRows: Array<{ email: EmailSummary; index: number }> = [];
    for (let i = 0; i < mail.emails.length; i++) {
      const matched = emailById.get(mail.emails[i].id);
      if (matched) listRows.push({ email: matched, index: i });
    }
    const syntheticRows: Array<{ email: EmailSummary; index: number }> = [];
    for (let i = 0; i < syntheticEmails.length; i++) {
      const matched = emailById.get(syntheticEmails[i].id);
      if (matched) syntheticRows.push({ email: matched, index: i });
    }
    const restore = () => {
      if (listRows.length > 0) mail.restoreEmails(listRows);
      if (syntheticRows.length > 0) {
        setSyntheticEmails((prev) => {
          const existingIds = new Set(prev.map((candidate) => candidate.id));
          const next = [...prev];
          for (const row of syntheticRows) {
            if (existingIds.has(row.email.id)) continue;
            existingIds.add(row.email.id);
            next.splice(Math.min(row.index, next.length), 0, row.email);
          }
          return next;
        });
      }
      onRestore?.();
    };
    const key = `${kind}:${ids.join(",")}`;
    handleEmailsRemoved(ids);
    const message = successMessage ?? (kind === "archive"
      ? t("app.archivedUndoable")
      : kind === "move"
        ? t("app.emailMoved")
        : ids.length > 1 ? t("email.batchDeleted", { count: ids.length }) : t("app.movedToTrashUndoable"));
    deferredCommits.schedule(key, async () => {
      try {
        await commit();
      } catch (err) {
        if (isMailAuthError(err)) {
          enqueueRetry(emails[0].account_id, commit, kind === "move" ? message : t(kind === "archive" ? "app.archive" : "app.delete"));
          return;
        }
        restore();
        toast("error", errorToastMessage(err, t(isMailNoTrash(err) ? "app.noTrashFolder" : failureKey)));
      }
    });
    toastAction("success", message, {
      label: t("common.undo"),
      onClick: () => {
        if (deferredCommits.cancel(key)) restore();
      },
    }, UNDO_WINDOW_MS);
  };

  const archiveWithUndo = (email: EmailSummary, target: { id: string }, onRestore?: () => void) => {
    const source = pinMailApi(api);
    removeWithUndo([email], "archive", async () => {
      await source.moveEmail(email.id, target.id);
      void emitMailUpdated(email.id, "move");
    }, "app.failedToArchive", onRestore);
  };

  const handleArchiveShortcut = async () => {
    if (!selectedEmail || !archiveFolder) return;
    archiveWithUndo(selectedEmail, archiveFolder);
  };

  /** A row's Archive in the list: the message's own account's Archive folder. */
  const handleListArchive = (email: EmailSummary, restoreInList: () => void) => {
    const target = mail.folders.find((folder) => folder.folder_type === "Archive" && folder.account_id === email.account_id)
      ?? archiveFolder;
    if (!target) {
      restoreInList();
      return;
    }
    archiveWithUndo(email, target, restoreInList);
  };

  const handleToggleReadShortcut = async () => {
    if (!selectedEmail) return;
    try {
      if (selectedEmail.is_read) {
        await api.markUnread(selectedEmail.id);
      } else {
        await api.markRead(selectedEmail.id);
      }
      void emitMailUpdated(selectedEmail.id, selectedEmail.is_read ? "markUnread" : "markRead");
      // Patch in place: re-opening the email would re-arm auto-mark-read and
      // undo an explicit "mark unread" two seconds later.
      handleEmailsUpdated([selectedEmail.id], { is_read: !selectedEmail.is_read });
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToUpdateReadState")));
    }
  };

  /** `listEmail` / `onListRestore`: a row the list already took out of its search results. */
  const handleDeleteEmail = async (emailId: string, listEmail?: EmailSummary, onListRestore?: () => void) => {
    const email = listEmail
      ?? mail.emails.find((candidate) => candidate.id === emailId)
      ?? syntheticEmails.find((candidate) => candidate.id === emailId);
    const folderType = email ? mail.folders.find((folder) => folder.id === email.folder_id)?.folder_type : undefined;
    // Only a delete that cannot be undone asks first: one from Trash removes the message for good.
    if (!email || folderType === "Trash") {
      const ok = await confirm({
        title: t("app.deleteEmailTitle"),
        message: t("app.deletePermanentlyConfirm"),
        confirmLabel: t("app.deletePermanently"),
        danger: true,
      });
      if (!ok) {
        onListRestore?.();
        return;
      }
      await mail.deleteEmail(emailId);
      setSyntheticEmails((prev) => prev.filter((candidate) => candidate.id !== emailId));
      return;
    }
    const source = pinMailApi(api);
    removeWithUndo([email], "delete", async () => {
      await deleteOrConfirmPermanent(source, [emailId], confirmNoTrashDelete);
      void emitMailUpdated(emailId, "delete");
    }, "app.failedToDelete", onListRestore);
  };

  /**
   * The list selection's Delete, the same way as one message: to Trash at once with Undo, and a
   * question only when it is permanent (a selection from Trash, or MAIL_NO_TRASH, which
   * deleteOrConfirmPermanent turns into BatchPermanentDelete after a yes).
   */
  const handleListBatchDelete = async (emails: EmailSummary[], restoreInList: () => void) => {
    const ids = emails.map((email) => email.id);
    const source = pinMailApi(api);
    const commit = async () => {
      await deleteOrConfirmPermanent(source, ids, confirmNoTrashDelete);
      void emitMailUpdatedBatch(ids, "delete");
    };
    const trashFolderIds = new Set<string>();
    for (const folder of mail.folders) {
      if (folder.folder_type === "Trash") trashFolderIds.add(folder.id);
    }
    const fromTrash = trashFolderIds.size > 0 && emails.some((email) => trashFolderIds.has(email.folder_id));
    if (!fromTrash) {
      removeWithUndo(emails, "delete", commit, "email.batchFailed", restoreInList);
      return;
    }
    const ok = await confirm({
      title: t("app.deleteEmailTitle"),
      message: t("app.deletePermanentlyConfirm"),
      confirmLabel: t("app.deletePermanently"),
      danger: true,
    });
    if (!ok) {
      restoreInList();
      return;
    }
    try {
      await commit();
      handleEmailsRemoved(ids);
    } catch (err) {
      restoreInList();
      toast("error", errorToastMessage(err, t("email.batchFailed")));
    }
  };

  const syntheticViewTitleKeys: Record<string, string> = {
    pins: "sidebar.pins",
    snoozed: "sidebar.snoozed",
    reminders: "sidebar.reminders",
    starred: "sidebar.starred",
    unread: "app.views.unread",
    smart_inbox: "app.views.smartInbox",
    vip: "app.views.vip",
  };
  const folderTitleKeys: Record<string, string> = {
    Inbox: "sidebar.inbox",
    Sent: "sidebar.sent",
    Drafts: "sidebar.drafts",
    Trash: "sidebar.trash",
    Spam: "sidebar.spam",
    Archive: "sidebar.archive",
  };
  const selectedCustomFolderName = mail.folders.find((folder) => folder.id === mail.selectedFolderId)?.name;
  const mailboxTitle = syntheticView
    ? t(syntheticViewTitleKeys[syntheticView] ?? "sidebar.inbox")
    : mail.selectedFolderType === "Custom" && selectedCustomFolderName
      ? selectedCustomFolderName
      : t(folderTitleKeys[mail.selectedFolderType ?? "Inbox"] ?? "sidebar.inbox");

  const handleEmailsRemoved = (ids: string[]) => {
    mail.removeEmails(ids);
    if (ids.length === 0) return;
    const idSet = new Set(ids);
    setSyntheticEmails((prev) => {
      if (prev.length === 0) return prev;
      const next = prev.filter((email) => !idSet.has(email.id));
      return next.length === prev.length ? prev : next;
    });
  };

  const handleEmailsUpdated = (ids: string[], patch: EmailStatePatch) => {
    mail.patchEmails(ids, patch);
    if (ids.length === 0) return;
    const idSet = new Set(ids);
    setSyntheticEmails((prev) => {
      if (prev.length === 0) return prev;
      let changed = false;
      const next = prev.map((email) => {
        if (!idSet.has(email.id)) return email;
        changed = true;
        return { ...email, ...patch };
      });
      return changed ? next : prev;
    });
  };

  const openCompose = () => {
    setComposeReplyTo(undefined);
    setComposeForward(undefined);
    setComposeForwardUid(undefined);
    setComposeForwardFolderId(undefined);
    setComposeDraftBody(undefined);
    setComposeDraftBodyHtml(undefined);
    setComposeAttachments([]);
    setComposeInitialDraftId(null);
    setComposeInitialSubject(undefined);
    setComposeInitialCc(undefined);
    setComposeInitialBcc(undefined);
    setComposeReadReceipt(false);
    setComposeInReplyTo(undefined);
    setComposeReferences(undefined);
    openComposeScreen();
  };

  // Returned so pull-to-refresh keeps its spinner until the sync finishes.
  const handleManualSync = () => mail.syncAllFolders();

  const handleSelectSynthetic = async (id: string) => {
    setSyntheticView(id);
    try {
      if (id === "pins") {
        const emails = await api.listPinnedEmails(mail.selectedAccountId ?? undefined);
        setSyntheticEmails(emails);
        setPinnedIds(new Set(emails.map((email) => email.id)));
      } else if (id === "snoozed") {
        const emails = await api.listSnoozedEmails(mail.selectedAccountId ?? undefined);
        setSyntheticEmails(emails);
      } else if (id === "unread") {
        const result = await api.searchEmails({
          query: "",
          is_unread: true,
          account_id: mail.selectedAccountId ?? undefined,
          limit: 100,
        });
        setSyntheticEmails(result.emails);
      } else if (id === "reminders") {
        const emails = await api.listReminders(mail.selectedAccountId ?? undefined);
        setSyntheticEmails(emails);
      } else if (id === "smart_inbox") {
        setSmartCategory("personal");
        const emails = await api.listBySmartCategory("personal", mail.selectedAccountId ?? undefined);
        setSyntheticEmails(emails);
      } else if (id === "starred") {
        const result = await api.searchEmails({
          query: "",
          is_starred: true,
          account_id: mail.selectedAccountId ?? undefined,
          limit: 100,
        });
        setSyntheticEmails(result.emails);
      } else if (id === "vip") {
        const accountId = mail.selectedAccountId;
        if (accountId) {
          const vipContacts = await api.listVipContacts(accountId);
          const vipEmailSet = new Set(vipContacts.map((c) => c.email));
          const vipEmails = vipEmailSet.size === 0
            ? []
            : mail.emails.filter((e) => vipEmailSet.has(e.from_address));
          setSyntheticEmails(vipEmails);
        } else {
          setSyntheticEmails([]);
        }
      } else if (id === "calendar") {
        setSyntheticEmails([]);
        setSelectedEvent(null);
      }
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToLoadEmails")));
    }
  };

  useEffect(() => {
    const route = parseMailRoute(window.location.search);
    if (route.kind === 'none') return;
    if (route.kind === 'compose') {
      openCompose();
    } else if (route.kind === 'search') {
      openSearch();
    } else if (route.kind === 'folder') {
      setSyntheticView(null);
      mail.selectAggregate(route.folder);
    } else {
      void handleSelectSynthetic(route.view);
    }
    window.history.replaceState(null, '', window.location.pathname);
  }, [mail.folders.length]);

  // Reports the outcome and rethrows on failure so optimistic callers
  // (the email list) can roll back.
  const handlePinEmail = async (emailId: string, nextPinned: boolean) => {
    try {
      if (nextPinned) {
        await api.pinEmail(emailId);
        toast("success", t("app.emailPinned"));
      } else {
        await api.unpinEmail(emailId);
        toast("success", t("app.emailUnpinned"));
      }
      setPinnedIds((prev) => {
        const next = new Set(prev);
        if (nextPinned) next.add(emailId);
        else next.delete(emailId);
        return next;
      });
    } catch (err) {
      toast("error", errorToastMessage(err, t(nextPinned ? "app.failedToPin" : "app.failedToUnpin")));
      throw err;
    }
  };

  // Fire-and-forget pin for surfaces without optimistic state; the failure
  // was already reported by handlePinEmail.
  const pinEmail = (emailId: string) => {
    handlePinEmail(emailId, true).catch(() => {});
  };

  const handleOpenSnooze = (emailId: string) => {
    setSnoozeTargetIds([emailId]);
    setShowSnoozePicker(true);
  };

  const handleOpenBatchSnooze = (emailIds: string[]) => {
    if (emailIds.length === 0) return;
    setSnoozeTargetIds(emailIds);
    setShowSnoozePicker(true);
  };

  const handleSnooze = async (until: string) => {
    if (snoozeTargetIds.length === 0) return;
    try {
      await Promise.all(
        snoozeTargetIds.map((email_id) => api.snoozeEmail({ email_id, snooze_until: until })),
      );
      handleEmailsRemoved(snoozeTargetIds);
      toast("success", t("app.emailSnoozed"));
      setShowSnoozePicker(false);
      setSnoozeTargetIds([]);
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToSnooze")));
    }
  };

  const handleBlockSelectedSender = async () => {
    const target = selectedEmail ?? mail.selectedEmail?.email ?? null;
    if (!target) return;
    const sender = target.from_address.trim().toLowerCase();
    const ok = await confirm({
      title: t("email.list.blockTitle", { sender }),
      message: t("email.list.blockMessage"),
      confirmLabel: t("email.list.blockConfirm"),
      danger: true,
    });
    if (!ok) return;
    try {
      await api.blockSender(target.account_id, sender, true);
      const removed = visibleEmails
        .filter((e) => e.account_id === target.account_id && e.from_address.trim().toLowerCase() === sender)
        .map((e) => e.id);
      if (removed.length > 0) handleEmailsRemoved(removed);
      toast("success", t("email.list.blocked", { sender }));
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.list.blockFailed", { sender })));
    }
  };

  const handleToggleMuteSelected = async () => {
    const target = selectedEmail ?? mail.selectedEmail?.email ?? null;
    if (!target?.message_id) return;
    try {
      const muted = await api.isThreadMuted(target.account_id, target.message_id);
      if (muted) {
        await api.unmuteThread(target.account_id, target.message_id);
        toast("success", t("mute.unmuted"));
      } else {
        await api.muteThread(target.account_id, target.message_id);
        toast("success", t("mute.muted"));
      }
    } catch (err) {
      toast("error", errorToastMessage(err, t("email.failedToToggleMute")));
    }
  };

  const handleSetReminder = async (emailId: string) => {
    const tomorrow = new Date();
    tomorrow.setDate(tomorrow.getDate() + 1);
    tomorrow.setHours(9, 0, 0, 0);
    try {
      await api.setReminder({ email_id: emailId, reminder_at: tomorrow.toISOString() });
      toast("success", t("app.reminderSet"));
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToSetReminder")));
    }
  };

  const restoreCompositionFromPending = (item: {
    request: ComposeEmailRequest;
    draftId?: string | null;
    composition?: ComposeStateSnapshot;
  }) => {
    setComposeBodyIsComplete(true);
    setComposeRestored(true);
    if (item.composition) {
      setComposeReplyTo(item.composition.replyTo);
      setComposeForward(item.composition.forwardFrom);
      setComposeForwardUid(item.composition.forwardEmailUid);
      setComposeForwardFolderId(item.composition.forwardFolderId);
      setComposeDraftBody(item.composition.body);
      setComposeDraftBodyHtml(item.composition.bodyHtml);
      setComposeAttachments(item.composition.attachments ?? []);
      setComposeInitialTo(item.composition.to);
      setComposeInitialDraftId(item.composition.draftId ?? null);
      setComposeInitialSubject(item.composition.subject);
      setComposeInitialCc(item.composition.cc);
      setComposeInitialBcc(item.composition.bcc);
      setComposeReadReceipt(item.composition.readReceipt ?? false);
      setComposeSecurity(item.composition);
      setComposeInReplyTo(item.composition.inReplyTo);
      setComposeReferences(item.composition.references);
      setComposeAccountId(item.composition.accountId);
      if (item.composition.accountId) {
        mail.changeAccount(item.composition.accountId);
      }
    } else {
      setComposeInitialTo(item.request.to?.join(", "));
      setComposeInitialCc(item.request.cc?.join(", "));
      setComposeInitialBcc(item.request.bcc?.join(", "));
      setComposeInitialSubject(item.request.subject);
      setComposeDraftBody(item.request.body_text);
      setComposeDraftBodyHtml(item.request.body_html);
      setComposeAttachments(item.request.attachments ?? []);
      setComposeInitialDraftId(item.draftId ?? null);
      setComposeReadReceipt(item.request.read_receipt ?? false);
      setComposeInReplyTo(item.request.in_reply_to);
      setComposeReferences(item.request.references);
      setComposeAccountId(item.request.account_id);
      if (item.request.account_id) {
        mail.changeAccount(item.request.account_id);
      }
    }
    openComposeScreen();
  };

  useEffect(() => {
    if (showCompose || recoveredSends.length === 0) return;
    const [item, ...remaining] = recoveredSends;
    restoreCompositionFromPending(item);
    pendingSendsRef.current.delete(item.id);
    setRecoveredSends(remaining);
  }, [showCompose, recoveredSends]);

  // A composition left open when this source was last on screen reopens with it, and so does
  // one whose send failed after its view was gone.
  const [returnedDrafts, setReturnedDrafts] = useState(0);
  useEffect(() => subscribeReturnedDrafts(() => setReturnedDrafts((count) => count + 1)), []);
  useEffect(() => {
    if (mailSource === null || showCompose || mail.accounts.length === 0) return;
    const composition = takeStashedDraft(mailSource);
    // Its account may have been removed while the view was away.
    if (!composition || (composition.accountId && !accountIds.has(composition.accountId))) return;
    restoreCompositionFromPending({
      request: { account_id: composition.accountId, to: [], subject: composition.subject ?? "" },
      composition,
    });
  }, [mailSource, mail.accounts.length, showCompose, returnedDrafts]);

  /** An unsent message goes back to the composer; after a source switch, to its source's stash. */
  const recoverSend = (item: (typeof pendingSends)[number]) => {
    if (mountedRef.current) setRecoveredSends((prev) => [...prev, item]);
    else if (mailSource !== null && item.composition) returnDraft(mailSource, item.composition);
  };

  const handleSendRequested = async (request: ComposeEmailRequest, options?: SendRequestedOptions) => {
    const composition = options?.composition;
    const draftId = options?.draftId ?? null;
    const delaySeconds = settings.undoSendDelay;
    const source = pinMailApi(api);
    if (!delaySeconds || delaySeconds <= 0) {
      await deliverNow({ id: "", request, draftId, composition });
      return;
    }
    // The backend scheduler owns the delayed send (contract C5): it goes out even if this pane
    // unmounts. No plaintext draft copy is written for it (F4): the scheduled row is the source
    // of truth, and the in-memory composition is what Undo restores.
    const scheduledId = await queueUndoableSend(source, request, delaySeconds);
    undoSendIdsRef.current.add(scheduledId);
    if (draftId) {
      // Leaving the autosaved draft behind would let it be sent a second time from Drafts.
      void discardDraft(source, draftId).catch(() => {});
    }
    const entry = {
      id: scheduledId,
      request,
      draftId: null,
      composition: composition ? { ...composition, draftId: null } : undefined,
    };
    pendingSendsRef.current.set(entry.id, entry);
    setPendingSends((prev) => [...prev, entry]);
  };

  const handleUndoSend = async (entryId: string) => {
    const item = pendingSendsRef.current.get(entryId) ?? pendingSends.find((p) => p.id === entryId);
    setPendingSends((prev) => prev.filter((p) => p.id !== entryId));
    let outcome: UndoOutcome;
    const source = pinMailApi(api);
    try {
      outcome = await undoQueuedSend(source, entryId, item?.request.account_id);
    } catch (err) {
      pendingSendsRef.current.delete(entryId);
      toast("error", errorToastMessage(err, t("compose.failedToSend")));
      return;
    }
    pendingSendsRef.current.delete(entryId);
    if (outcome === "tooLate") {
      toast("warning", t("app.undoTooLate"));
      return;
    }
    undoSendIdsRef.current.delete(entryId);
    toast("success", t("app.sendCancelled"));
    if (item) recoverSend(item);
  };

  /** The undo window closed: the daemon delivers the row; its scheduler event reports the result. */
  const handleUndoSendComplete = (entryId: string) => {
    pendingSendsRef.current.delete(entryId);
    setPendingSends((prev) => prev.filter((p) => p.id !== entryId));
  };

  const deliverNow = async (item: (typeof pendingSends)[number]) => {
    const source = pinMailApi(api);
    try {
      const receipt = await source.sendEmail(item.request);
      switch (receipt.status) {
        case "sent":
          toast("success", t("app.emailSent"));
          break;
        case "queued":
          toast("info", t("compose.queuedOffline"));
          break;
        case "uncertain":
          toast("warning", t("app.deliveryUncertain"));
          break;
      }
      if (item.draftId) {
        void discardDraft(source, item.draftId).catch(() => {});
      }
    } catch (err) {
      recoverSend(item);
      toast("error", errorToastMessage(err, t("compose.failedToSend")));
    }
  };

  /**
   * Moves messages to a folder at once with Undo, the same way as Archive (EmailList's bulk and
   * smart-section archive, and dropping a message on a sidebar folder).
   */
  const moveEmailsWithUndo = (
    emails: EmailSummary[],
    target: string | ReadonlyMap<string, readonly string[]>,
    successMessage: string,
    onRestore?: () => void,
  ) => {
    if (emails.length === 0) return;
    // One Undo for the whole move; the server gets one batch per target folder (each account's Archive).
    const idsByTarget: ReadonlyMap<string, readonly string[]> = typeof target === "string"
      ? new Map([[target, emails.map((email) => email.id)]])
      : target;
    const committed = new Set<string>();
    const source = pinMailApi(api);
    removeWithUndo(emails, "move", async () => {
      for (const [targetFolderId, ids] of idsByTarget) {
        if (committed.has(targetFolderId)) continue;
        await source.batchMove({ email_ids: [...ids], target_folder_id: targetFolderId });
        committed.add(targetFolderId);
        void emitMailUpdatedBatch(ids, "move");
      }
    }, "app.failedToMoveEmail", onRestore, successMessage);
  };

  const handleMoveEmail = async (emailId: string, targetFolderId: string) => {
    const email = visibleEmails.find((candidate) => candidate.id === emailId);
    if (email?.folder_id === targetFolderId) return;
    if (email) {
      const folderName = mail.folders.find((folder) => folder.id === targetFolderId)?.name;
      moveEmailsWithUndo([email], targetFolderId, folderName ? t("app.movedToFolder", { folder: folderName }) : t("app.emailMoved"));
      return;
    }
    // A message no longer in the list (it changed underneath the drag) is moved directly.
    try {
      await api.moveEmail(emailId, targetFolderId);
      toast("success", t("app.emailMoved"));
      void emitMailUpdated(emailId, "move");
      void mail.syncCurrentFolder();
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToMoveEmail")));
    }
  };

  const handleToggleStar = async (emailId: string) => {
    await mail.toggleStar(emailId);
  };

  const handleCreateFolder = async (accountId: string, folderName: string) => {
    try {
      await api.createFolder(accountId, folderName);
      toast("success", t("app.folderCreated"));
      void mail.loadAllFolders();
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToCreateFolder")));
    }
  };

  const handleRenameFolder = async (accountId: string, folderId: string, newName: string) => {
    try {
      await api.renameFolder(accountId, folderId, newName);
      toast("success", t("app.folderRenamed"));
      void mail.loadAllFolders();
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToRenameFolder")));
    }
  };

  const handleDeleteFolder = async (accountId: string, folderId: string) => {
    try {
      await api.deleteFolder(accountId, folderId);
      toast("success", t("app.folderDeleted"));
      void mail.loadAllFolders();
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToDeleteFolder")));
    }
  };

  const handleSmartCategoryChange = async (category: SmartCategory) => {
    setSmartCategory(category);
    try {
      const emails = await api.listBySmartCategory(category, mail.selectedAccountId ?? undefined);
      setSyntheticEmails(emails);
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToLoadCategory")));
    }
  };


  const { config: toolbarConfig } = useToolbarConfig();

  const toolbarHotkeys = useMemo(() => {
    const handlers: Partial<Record<ActionId, () => void>> = {
      "archive": () => { void handleArchiveShortcut(); },
      "reply": () => { if (mail.selectedEmail) void handleReply(mail.selectedEmail.email.id); },
      "forward": () => { if (mail.selectedEmail) void handleForward(mail.selectedEmail.email.id); },
      "star": () => { if (mail.selectedEmail) void handleToggleStar(mail.selectedEmail.email.id); },
      "delete": () => { if (mail.selectedEmail) void handleDeleteEmail(mail.selectedEmail.email.id); },
      "pin": () => { if (mail.selectedEmail) pinEmail(mail.selectedEmail.email.id); },
      "snooze": () => { if (mail.selectedEmail) handleOpenSnooze(mail.selectedEmail.email.id); },
      "remind": () => { if (mail.selectedEmail) void handleSetReminder(mail.selectedEmail.email.id); },
    };

    type Combo = { key: string; mod?: boolean; ctrl?: boolean; shift?: boolean; meta?: boolean; alt?: boolean };
    function parseShortcut(s: string | null): Combo | null {
      if (!s) return null;
      const parts = s.split("+");
      const combo: Combo = { key: "" };
      for (const part of parts) {
        // `Mod` is the app registry's Cmd-on-macOS / Ctrl-elsewhere modifier.
        if (part === "Mod") combo.mod = true;
        else if (part === "Ctrl") combo.ctrl = true;
        else if (part === "Shift") combo.shift = true;
        else if (part === "Meta") combo.meta = true;
        else if (part === "Alt") combo.alt = true;
        else combo.key = part;
      }
      return combo.key ? combo : null;
    }

    const seen = new Set<string>();
    const entries: MailHotkey[] = [];
    for (const id of [...toolbarConfig.primary, ...toolbarConfig.overflow] as ActionId[]) {
      const sc = toolbarConfig.shortcuts[id];
      const combo = parseShortcut(sc);
      if (!combo) continue;
      const handler = handlers[id];
      if (!handler) continue;
      const key = JSON.stringify(combo);
      if (seen.has(key)) continue;
      seen.add(key);
      entries.push({
        ...combo,
        handler,
        descriptionKey: ACTION_REGISTRY.find((action) => action.id === id)?.labelKey,
        disabled: modalsOpen || !mail.selectedEmail || syntheticView === "calendar" || drawerOpen,
      });
    }
    return entries;
  }, [toolbarConfig, modalsOpen, mail.selectedEmail, syntheticView, drawerOpen]);

  const mailHotkeysDisabled = modalsOpen || syntheticView === "calendar" || drawerOpen;
  // Mail keys act only while this pane is visible and focus is inside it (see useHotkeys). Mod+K and
  // Mod+, stay the app's command palette and settings (ui/src/lib/shortcuts.ts); the mail palette
  // takes Mod+Shift+K, which the app registry leaves free, and mail settings live in the palette.
  const mailHotkeys: MailHotkey[] = [
    { key: "c", descriptionKey: "app.composeNew", handler: openCompose, disabled: modalsOpen || syntheticView === "calendar" },
    { key: "j", descriptionKey: "app.nextEmail", handler: () => moveSelection(1), disabled: modalsOpen || syntheticView === "calendar" },
    { key: "k", descriptionKey: "app.previousEmail", handler: () => moveSelection(-1), disabled: modalsOpen || syntheticView === "calendar" },
    { key: "Enter", descriptionKey: "app.openSelected", handler: () => { if (selectedEmail) { void mail.selectEmail(selectedEmail.id); } }, disabled: mailHotkeysDisabled || selectedEmail === null },
    { key: "/", descriptionKey: "app.search", handler: openSearch, disabled: mailHotkeysDisabled },
    {
      key: "Escape",
      descriptionKey: "app.closeModal",
      // Only an Escape that closed something is consumed; any other stays with the app.
      handler: () => {
        if (!showAddAccount && !showCheatsheet && !showCommandPalette) return false;
        setShowAddAccount(false); setShowCheatsheet(false); setShowCommandPalette(false);
        return true;
      },
      disabled: composeOpen,
    },
    { key: "R", shift: true, descriptionKey: "app.replyAll", handler: () => { if (mail.selectedEmail) void handleReplyAll(mail.selectedEmail.email.id); }, disabled: mailHotkeysDisabled || !mail.selectedEmail },
    { key: "e", descriptionKey: "app.archive", handler: () => { void handleArchiveShortcut(); }, disabled: modalsOpen || !selectedEmail || syntheticView === "calendar" },
    { key: "u", descriptionKey: "app.toggleRead", handler: () => { void handleToggleReadShortcut(); }, disabled: mailHotkeysDisabled || !selectedEmail },
    { key: "x", descriptionKey: "app.toggleSelect", handler: () => { if (selectedEmail) setToggleSelectRequest((prev) => ({ emailId: selectedEmail.id, seq: (prev?.seq ?? 0) + 1 })); }, disabled: mailHotkeysDisabled || !selectedEmail },
    { key: "p", descriptionKey: "app.togglePinShortcut", handler: () => { if (selectedEmail) void handlePinEmail(selectedEmail.id, !pinnedIds.has(selectedEmail.id)); }, disabled: mailHotkeysDisabled || !selectedEmail },
    { key: "z", descriptionKey: "app.snoozeShortcut", handler: () => { if (selectedEmail) handleOpenSnooze(selectedEmail.id); }, disabled: mailHotkeysDisabled || !selectedEmail },
    { key: "m", descriptionKey: "app.toggleMuteShortcut", handler: () => { void handleToggleMuteSelected(); }, disabled: mailHotkeysDisabled || !selectedEmail },
    { key: "b", descriptionKey: "app.blockSenderShortcut", handler: () => { void handleBlockSelectedSender(); }, disabled: mailHotkeysDisabled || !selectedEmail },
    { key: "i", chordPrefix: "g", descriptionKey: "app.goInboxShortcut", handler: () => { setSyntheticView(null); mail.selectAggregate("Inbox"); }, disabled: modalsOpen || drawerOpen },
    { key: "s", chordPrefix: "g", descriptionKey: "app.goSentShortcut", handler: () => { setSyntheticView(null); mail.selectAggregate("Sent"); }, disabled: modalsOpen || drawerOpen },
    { key: "a", chordPrefix: "g", descriptionKey: "app.goArchiveShortcut", handler: () => { setSyntheticView(null); mail.selectAggregate("Archive"); }, disabled: modalsOpen || drawerOpen },
    { key: "d", chordPrefix: "g", descriptionKey: "app.goDraftsShortcut", handler: () => { setSyntheticView(null); mail.selectAggregate("Drafts"); }, disabled: modalsOpen || drawerOpen },
    { key: "#", descriptionKey: "email.actions.delete", handler: () => { if (mail.selectedEmail) void handleDeleteEmail(mail.selectedEmail.email.id); }, disabled: mailHotkeysDisabled || !mail.selectedEmail },
    { key: "?", descriptionKey: "app.showShortcuts", handler: () => setShowCheatsheet(true) },
    { key: "k", mod: true, shift: true, descriptionKey: "app.commandPaletteShortcut", handler: () => setShowCommandPalette(true), disabled: modalsOpen },
    ...toolbarHotkeys,
  ];
  useHotkeys(mailHotkeys, { scopeRef: shellRef, enabled: paneVisible, onChordChange: setPendingChord });
  const cheatsheetEntries = mailHotkeyCheatsheet(mailHotkeys, t);
  // The palette shows each command's live key, in the same notation as the cheatsheet.
  const hotkeyLabels = new Map<string, string>();
  for (const hotkey of mailHotkeys) {
    if (hotkey.descriptionKey && !hotkeyLabels.has(hotkey.descriptionKey)) {
      hotkeyLabels.set(hotkey.descriptionKey, formatHotkeyLabel(hotkey));
    }
  }
  const hotkeyLabelsSignature = [...hotkeyLabels].map(([key, label]) => `${key}=${label}`).join("|");

  // Below `md` the list pane is hidden while a message is open, so its card cannot be seen then.
  const listPaneHidden = belowMd && !!(mail.selectedEmail || mail.emailLoading || mail.authRecoveryError);
  const errorBanner = mail.error && !(listErrorCardShown && !listPaneHidden && mail.accounts.length > 0 && syntheticView !== "calendar") ? (
      <div
        role="alert"
        style={{ paddingLeft: "calc(1rem + var(--mail-traffic-light-clearance, 0px))" }}
        className="flex items-center justify-between gap-3 border-b border-destructive/30 bg-destructive/10 px-4 py-1 text-sm text-destructive"
      >
        {/* The localized summary leads; the backend's diagnostic stays behind "Details". */}
        <div className="min-w-0 py-1">
          {t("email.syncFailedBody")}
          <details className="mt-0.5 text-xs">
            <summary className="cursor-pointer opacity-80">{t("app.errorDetails")}</summary>
            <span className="select-text break-all opacity-80">{mail.error}</span>
          </details>
        </div>
      <button type="button" onClick={mail.clearError} className={cn("flex min-h-8 shrink-0 items-center rounded-md px-2 font-medium text-destructive hover:bg-destructive/10 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary pointer-coarse:min-h-11", belowMd && "min-h-11")}>
        {t("app.dismiss")}
      </button>
    </div>
  ) : null;

  const offlineBanner = connectionStatus !== "online" ? (
    <div
      role="status"
      style={{ paddingLeft: "calc(1rem + var(--mail-traffic-light-clearance, 0px))" }}
      className="flex items-center justify-center gap-2 border-b border-status-warning/30 bg-status-warning/10 px-4 py-1.5 text-xs text-status-warning-on"
    >
      <span>{connectionStatus === "offline" ? t("offline.banner") : t("offline.partial")}</span>
      {pendingMutationCount > 0 && (
        <span className="rounded-full bg-status-warning/20 px-2 py-0.5">
          {t("offline.pendingChanges", { count: pendingMutationCount })}
        </span>
      )}
    </div>
  ) : null;

  // Rows this surface already shows as undo-send toasts stay out of the outgoing panel.
  const pendingSendIds = useMemo(() => new Set(pendingSends.map((item) => item.id)), [pendingSends]);

  const authBanner = authErrors.length > 0 ? (
    <AuthExpiredBanner authErrors={authErrors} accounts={mail.accounts} />
  ) : null;

  const handleReply = async (emailId: string) => {
    try {
      const ctx = await api.getReplyContext(emailId);
      setComposeReplyTo(ctx);
      setComposeForward(undefined);
      setComposeForwardUid(undefined);
      setComposeForwardFolderId(undefined);
      setComposeDraftBody(undefined);
      openComposeScreen();
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToOpenReply")));
    }
  };

  const handleReplyAll = async (emailId: string) => {
    try {
      const ctx = await api.getReplyContext(emailId);
      setComposeReplyTo({ ...ctx, reply_all: true });
      setComposeForward(undefined);
      setComposeForwardUid(undefined);
      setComposeForwardFolderId(undefined);
      setComposeDraftBody(undefined);
      openComposeScreen();
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToOpenReplyAll")));
    }
  };

  const handleDraftReply = async (emailId: string, draft: string) => {
    try {
      const ctx = await api.getReplyContext(emailId);
      setComposeReplyTo(ctx);
      setComposeForward(undefined);
      setComposeForwardUid(undefined);
      setComposeForwardFolderId(undefined);
      setComposeDraftBody(draft);
      openComposeScreen();
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToLoadDraftReply")));
    }
  };

  const handleForward = async (emailId: string) => {
    try {
      const ctx = await api.getReplyContext(emailId);
      const source = mail.emails.find((email) => email.id === emailId)
        ?? (await api.getEmail(emailId)).email;
      setComposeReplyTo(undefined);
      setComposeForward(ctx);
      setComposeDraftBody(undefined);
      setComposeAccountId(source.account_id);
      setComposeForwardUid(source.has_attachments ? source.uid : undefined);
      setComposeForwardFolderId(source.has_attachments ? source.folder_id : undefined);
      openComposeScreen();
    } catch (err) {
      toast("error", errorToastMessage(err, t("app.failedToOpenForward")));
    }
  };

  // Stable callbacks for EmailList/EmailRow React.memo so unrelated App state
  // updates do not bust row memoization on every render.
  const handleReplyRef = useRef(handleReply);
  handleReplyRef.current = handleReply;
  const handleForwardRef = useRef(handleForward);
  handleForwardRef.current = handleForward;
  const handleReplyRow = useCallback((id: string) => {
    void handleReplyRef.current(id);
  }, []);
  const handleForwardRow = useCallback((id: string) => {
    void handleForwardRef.current(id);
  }, []);

  const paletteCommands: PaletteCommand[] = useMemo(() => {
    const keyFor = (descriptionKey: string) => hotkeyLabels.get(descriptionKey);
    // Message commands stay listed with nothing open, greyed with why, so a search for one explains itself.
    const needsMessage = t('app.commandPalette.needsMessage');
    const commands: PaletteCommand[] = [
      {
        id: 'new-email',
        label: t('app.commands.newEmail'),
        shortcut: keyFor('app.composeNew'),
        category: 'compose',
        handler: openCompose,
      },
      {
        id: 'go-inbox',
        label: t('app.commands.goInbox'),
        shortcut: keyFor('app.goInboxShortcut'),
        category: 'navigate',
        handler: () => {
          setSyntheticView(null);
          mail.selectAggregate('Inbox');
        },
      },
      {
        id: 'go-sent',
        label: t('app.commands.goSent'),
        shortcut: keyFor('app.goSentShortcut'),
        category: 'navigate',
        handler: () => {
          setSyntheticView(null);
          mail.selectAggregate('Sent');
        },
      },
      {
        id: 'go-archive',
        label: t('app.commands.goArchive'),
        shortcut: keyFor('app.goArchiveShortcut'),
        category: 'navigate',
        handler: () => {
          setSyntheticView(null);
          mail.selectAggregate('Archive');
        },
      },
      {
        id: 'go-drafts',
        label: t('app.commands.goDrafts'),
        shortcut: keyFor('app.goDraftsShortcut'),
        category: 'navigate',
        handler: () => {
          setSyntheticView(null);
          mail.selectAggregate('Drafts');
        },
      },
      {
        id: 'go-starred',
        label: t('app.commands.goStarred'),
        category: 'navigate',
        handler: () => void handleSelectSynthetic('starred'),
      },
      {
        id: 'go-pinned',
        label: t('app.commands.goPinned'),
        category: 'navigate',
        handler: () => void handleSelectSynthetic('pins'),
      },
      {
        id: 'next-email',
        label: t('app.commands.nextEmail'),
        shortcut: keyFor('app.nextEmail'),
        category: 'navigate',
        handler: () => moveSelection(1),
      },
      {
        id: 'previous-email',
        label: t('app.commands.previousEmail'),
        shortcut: keyFor('app.previousEmail'),
        category: 'navigate',
        handler: () => moveSelection(-1),
      },
      {
        id: 'search-emails',
        label: t('app.commands.searchEmails'),
        shortcut: keyFor('app.search'),
        category: 'search',
        handler: openSearch,
      },
      {
        id: 'open-settings',
        label: t('app.commands.openSettings'),
        category: 'settings',
        handler: openSettingsPanel,
      },
      {
        id: 'keyboard-shortcuts',
        label: t('app.commands.keyboardShortcuts'),
        shortcut: keyFor('app.showShortcuts'),
        category: 'settings',
        handler: () => setShowCheatsheet(true),
      },
      {
        id: 'smart-search',
        label: t('app.commands.smartSearch'),
        category: 'ai',
        handler: () => {
          focusMailSearchInput("? ");
        },
      },
      {
        id: 'adjust-tone',
        label: t('app.commands.adjustTone'),
        category: 'ai',
        handler: () => {
          window.dispatchEvent(new CustomEvent("maho-adjust-tone"));
        },
        enabled: () => composeOpen,
        disabledReason: t('app.commandPalette.needsCompose'),
      },
    ];

    commands.push(
      {
        id: 'archive',
        label: t('app.commands.archive'),
        shortcut: keyFor('app.archive'),
        category: 'mail',
        handler: handleArchiveShortcut,
        enabled: () => selectedEmail !== null && archiveFolder != null,
        disabledReason: needsMessage,
      },
      {
        id: 'delete',
        label: t('app.commands.delete'),
        shortcut: keyFor('email.actions.delete'),
        category: 'mail',
        handler: () => {
          if (mail.selectedEmail) {
            void handleDeleteEmail(mail.selectedEmail.email.id);
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'toggle-read',
        label: t('app.commands.toggleRead'),
        shortcut: keyFor('app.toggleRead'),
        category: 'mail',
        handler: handleToggleReadShortcut,
        enabled: () => selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'toggle-star',
        label: t('app.commands.toggleStar'),
        shortcut: keyFor('email.actions.star'),
        category: 'mail',
        handler: () => {
          if (mail.selectedEmail) {
            void handleToggleStar(mail.selectedEmail.email.id);
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'pin',
        label: t('app.commands.pin'),
        shortcut: keyFor('app.togglePinShortcut'),
        category: 'mail',
        handler: () => {
          if (mail.selectedEmail) {
            pinEmail(mail.selectedEmail.email.id);
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'snooze',
        label: t('app.commands.snooze'),
        shortcut: keyFor('app.snoozeShortcut'),
        category: 'mail',
        handler: () => {
          if (mail.selectedEmail) {
            handleOpenSnooze(mail.selectedEmail.email.id);
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'mute',
        label: t('app.commands.mute'),
        shortcut: keyFor('app.toggleMuteShortcut'),
        category: 'mail',
        handler: () => {
          void handleToggleMuteSelected();
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'block-sender',
        label: t('app.commands.blockSender'),
        shortcut: keyFor('app.blockSenderShortcut'),
        category: 'mail',
        handler: () => {
          void handleBlockSelectedSender();
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'reply',
        label: t('app.commands.reply'),
        shortcut: keyFor('email.actions.reply'),
        category: 'mail',
        handler: () => {
          if (mail.selectedEmail) {
            void handleReply(mail.selectedEmail.email.id);
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'reply-all',
        label: t('app.commands.replyAll'),
        shortcut: keyFor('app.replyAll'),
        category: 'mail',
        handler: () => {
          if (mail.selectedEmail) {
            void handleReplyAll(mail.selectedEmail.email.id);
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'forward',
        label: t('app.commands.forward'),
        shortcut: keyFor('email.actions.forward'),
        category: 'mail',
        handler: () => {
          if (mail.selectedEmail) {
            void handleForward(mail.selectedEmail.email.id);
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      }
    );

    commands.push(
      {
        id: 'summarize',
        label: t('app.commands.summarize'),
        category: 'ai',
        handler: async () => {
          if (mail.selectedEmail) {
            toast('info', t('app.summarizeStarted'));
            try {
              const res = await api.getEmailSummary(mail.selectedEmail.email.account_id, { email_ids: [mail.selectedEmail.email.id] });
              toast('success', res.summary);
            } catch (err) {
              toast('error', errorToastMessage(err, t('app.failedToSummarize')));
            }
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'draft-reply',
        label: t('app.commands.draftReply'),
        category: 'ai',
        handler: async () => {
          if (mail.selectedEmail) {
            toast('info', t('app.generatingReplyDraft'));
            try {
              const res = await api.getReplyDraft(mail.selectedEmail.email.account_id, { email_id: mail.selectedEmail.email.id });
              void handleDraftReply(mail.selectedEmail.email.id, res.draft);
            } catch (err) {
              toast('error', errorToastMessage(err, t('app.failedToGenerateReplyDraft')));
            }
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      },
      {
        id: 'classify-email',
        label: t('app.commands.classify'),
        category: 'ai',
        handler: async () => {
          if (mail.selectedEmail) {
            toast('info', t('app.classifyingEmail'));
            try {
              const res = await api.classifyEmail(mail.selectedEmail.email.account_id, { email_id: mail.selectedEmail.email.id });
              toast('success', t('app.classifiedAs', { category: res.category }));
            } catch (err) {
              toast('error', errorToastMessage(err, t('app.failedToClassify')));
            }
          }
        },
        enabled: () => mail.selectedEmail !== null,
        disabledReason: needsMessage,
      }
    );

    return commands;
  }, [
    mail.selectedEmail,
    selectedEmail,
    archiveFolder,
    mail.selectAggregate,
    mail.selectedAccountId,
    openSettingsPanel,
    composeOpen,
    hotkeyLabelsSignature,
    t,
    toast,
  ]);

  const mailPaletteBridgeTokenRef = useRef(Symbol("mail-palette-bridge"));
  useEffect(() => {
    registerMailPaletteBridge(
      mailPaletteBridgeTokenRef.current,
      { commands: paletteCommands },
      mailHost === "desktop-mode" ? 2 : 1,
    );
  }, [mailHost, paletteCommands]);

  useEffect(() => {
    const token = mailPaletteBridgeTokenRef.current;
    return () => unregisterMailPaletteBridge(token);
  }, []);

  const sidebarContent = (
    <Sidebar
      accounts={mail.accounts}
      folders={mail.folders}
      selectedFolderId={syntheticView ? null : mail.selectedFolderId}
      selectedFolderType={syntheticView ? null : mail.selectedFolderType}
      selectedSyntheticId={syntheticView}
      onSelectFolder={(folderId) => {
        setDrawerOpen(false);
        setSyntheticView(null);
        mail.changeFolder(folderId);
      }}
      onSelectAggregate={(folderType) => {
        setDrawerOpen(false);
        setSyntheticView(null);
        mail.selectAggregate(folderType);
      }}
      onSelectSynthetic={(id) => {
        setDrawerOpen(false);
        void handleSelectSynthetic(id);
      }}
      onOpenSettings={() => openSettingsPanel()}
      loading={mail.loading || syncing}
      onMoveEmail={(emailId, targetFolderId) => void handleMoveEmail(emailId, targetFolderId)}
      collapsed={drawerOpen ? false : settings.sidebarCollapsed}
      onToggleCollapsed={() => settings.setSidebarCollapsed(!settings.sidebarCollapsed)}
      onCreateFolder={(accountId, folderName) => void handleCreateFolder(accountId, folderName)}
      onRenameFolder={(accountId, folderId, newName) => void handleRenameFolder(accountId, folderId, newName)}
      onDeleteFolder={(accountId, folderId) => void handleDeleteFolder(accountId, folderId)}
      isOnline={isOnline}
      authErrors={authErrors}
      onSearchSelect={(query) => {
        setDrawerOpen(false);
        setSyntheticView(null);
        mail.clearSelectedEmail();
        setSearchRequest({query});
      }}
    />
  );

  if (mail.isBootstrappingAccounts) {
    return <BootingState />;
  }

  if (mail.accounts.length === 0) {
    return (
      <div className="flex h-full flex-col">
        {errorBanner}
        {offlineBanner}
        <div className="min-h-0 flex-1 overflow-y-auto">
          <OnboardingScreen onAccountAdded={mail.loadAccounts} />
        </div>
      </div>
    );
  }

  return (
    <div ref={shellRef} data-mail-density={density} className="relative flex h-full overflow-hidden bg-background text-foreground">
      <a href="#main-content" className="sr-only focus:not-sr-only focus:absolute focus:z-[100] focus:rounded focus:bg-primary focus:px-4 focus:py-2 focus:text-primary-foreground">
        {t("a11y.skipToContent")}
      </a>
      {(mailHost === "desktop-mode" || mailHost === "popout") && (
        <div className="absolute inset-x-0 top-0 z-30 h-titlebar pointer-events-none" data-tauri-drag-region />
      )}
      <LiveRegion message={syncing ? t("a11y.syncInProgress") : ""} />
      {pendingChord && (
        <div
          role="status"
          className="pointer-events-none absolute bottom-4 left-1/2 z-40 -translate-x-1/2 rounded-lg border border-border bg-card px-3 py-1.5 text-xs text-muted-foreground shadow-lg"
        >
          <kbd className="mr-1.5 rounded bg-muted px-1.5 py-0.5 font-sans text-foreground">{pendingChord}</kbd>
          {t("app.chordPending")}
        </div>
      )}

      {/* The banners take their own row above the workspace, so they never cover its header. */}
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
      {(errorBanner || offlineBanner) && (
        <div className="flex shrink-0 flex-col">
          {errorBanner}
          {offlineBanner}
        </div>
      )}
      <div className="flex min-h-0 min-w-0 flex-1">
      {/* A plain container: the sidebar inside carries the one navigation landmark. */}
      <div
        data-mail-sidebar-pane
        style={{
          width: settings.sidebarCollapsed
            ? desktopSidebarWidth
            : `var(--mail-sidebar-width, ${desktopSidebarWidth}px)`,
        }}
        className={cn(
          "mail-navigation mail-wide-only flex-shrink-0",
          !settings.isResizing && "transition-[width] duration-200 ease-out",
        )}
      >
        {sidebarContent}
      </div>

      {!settings.sidebarCollapsed && (
        <div
          role="separator"
          tabIndex={0}
          aria-orientation="vertical"
          aria-valuemin={200}
          aria-valuemax={400}
          aria-valuenow={settings.sidebarWidth}
          aria-label={t("a11y.resizeSidebar")}
          className={cn(
            "mail-resize-handle mail-wide-only w-2 -mx-1 cursor-col-resize",
            settings.isResizing && "is-resizing",
          )}
          onPointerDown={settings.handleResizeMouseDown}
          onKeyDown={(event) => {
            // The keyboard resizes too, so dragging is not the only way (WCAG 2.5.7).
            const step = event.shiftKey ? 40 : 16;
            if (event.key === "ArrowLeft") { event.preventDefault(); settings.setSidebarWidth(settings.sidebarWidth - step); }
            if (event.key === "ArrowRight") { event.preventDefault(); settings.setSidebarWidth(settings.sidebarWidth + step); }
            if (event.key === "Home") { event.preventDefault(); settings.setSidebarWidth(200); }
            if (event.key === "End") { event.preventDefault(); settings.setSidebarWidth(400); }
          }}
          onDoubleClick={() => {
            settings.setSidebarWidth(240);
          }}
        />
      )}

      <div className="flex min-w-0 flex-1 flex-col">
        <button
          type="button"
          className="mail-navigation-trigger min-h-11 items-center gap-2 p-3"
          style={{ paddingLeft: "calc(0.75rem + var(--mail-traffic-light-clearance, 0px))" }}
          aria-label={t("app.openMailboxFolders")}
          onClick={() => setDrawerOpen(true)}
        >
          <Menu size={18} /> {t("sidebar.folders")}
        </button>
        {authBanner}
        <OutgoingQueuePanel
          hiddenScheduledIds={pendingSendIds}
          refreshKey={outgoingRefresh}
          accountLabel={(accountId) => mail.accounts.find((account) => account.id === accountId)?.email}
        />
        <ScheduleHandoffPanel refreshKey={outgoingRefresh} />
        <BackfillProgressBanner belowMd={belowMd} />

        <div className="mail-workspace flex min-h-0 flex-1">
          {syntheticView === "calendar" ? null : (
            <section
              data-email-list-pane
              aria-label={t("a11y.emailList")}
              className={cn("mail-list-pane w-full flex-shrink-0", mail.selectedEmail || mail.emailLoading || mail.authRecoveryError ? "mail-list-pane--reading" : "mail-list-pane--listing")}
              style={{ width: `min(100%, var(--mail-email-list-width, ${settings.emailListWidth}px))` }}
            >
              <EmailList
                emails={syntheticView ? syntheticEmails : mail.emails}
                selectedEmailId={mail.selectedEmail?.email.id ?? null}
                onSelectEmail={handleSelectEmail}
                onToggleStar={handleToggleStar}
                loading={mail.loading}
                accountId={mail.selectedAccountId ?? undefined}
                folderId={mail.selectedFolderId ?? undefined}
                archiveFolderId={archiveFolder?.id}
                archiveFolders={archiveFolders}
                spamFolders={spamFolders}
                searchRequest={searchRequest}
                onEmailsRemoved={handleEmailsRemoved}
                onArchiveEmail={handleListArchive}
                onDeleteEmail={(email, restoreInList) => void handleDeleteEmail(email.id, email, restoreInList)}
                onDeleteEmails={(emails, restoreInList) => void handleListBatchDelete(emails, restoreInList)}
                onEmailsUpdated={handleEmailsUpdated}
                pinnedIds={pinnedIds}
                onLoadMore={mail.loadMoreEmails}
                hasMore={syntheticView ? false : mail.hasMore}
                onPin={handlePinEmail}
                onSnooze={handleOpenSnooze}
                onReply={handleReplyRow}
                onForward={handleForwardRow}
                smartCategory={syntheticView === "smart_inbox" ? smartCategory : null}
                onSmartCategoryChange={syntheticView === "smart_inbox" ? (cat) => void handleSmartCategoryChange(cat) : undefined}
                density={density}
                mailboxTitle={mailboxTitle}
                onCompose={openCompose}
                onSync={handleManualSync}
                composeDisabled={composeOpen}
                syncBusy={mail.loading || syncing}
                syncError={mail.error}
                onSyncErrorShownChange={setListErrorCardShown}
                enqueueRetry={enqueueRetry}
                mixedAccounts={syntheticView || mail.selection?.type === "aggregate" ? mail.accounts : undefined}
                isInboxView={
                  !syntheticView &&
                  (mail.selectedFolderType === "Inbox" ||
                    (mail.selection?.type === "aggregate" && mail.selection.folderType === "Inbox"))
                }
                onRefreshList={() => void mail.syncCurrentFolder()}
                onBatchSnooze={handleOpenBatchSnooze}
                toggleSelectRequest={toggleSelectRequest}
                onMoveEmailsWithUndo={moveEmailsWithUndo}
              />
            </section>
          )}

          {syntheticView === "calendar" ? null : (
            <div
              role="separator"
              tabIndex={0}
              aria-orientation="vertical"
              aria-valuemin={280}
              aria-valuemax={600}
              aria-valuenow={settings.emailListWidth}
              aria-label={t("a11y.resizeEmailList")}
              className={cn(
                "mail-resize-handle mail-wide-only w-2 -mx-1 cursor-col-resize",
                settings.isEmailListResizing && "is-resizing",
              )}
              onPointerDown={settings.handleEmailListResizeMouseDown}
              onKeyDown={(event) => {
                const step = event.shiftKey ? 40 : 16;
                if (event.key === "ArrowLeft") { event.preventDefault(); settings.setEmailListWidth(settings.emailListWidth - step); }
                if (event.key === "ArrowRight") { event.preventDefault(); settings.setEmailListWidth(settings.emailListWidth + step); }
                if (event.key === "Home") { event.preventDefault(); settings.setEmailListWidth(280); }
                if (event.key === "End") { event.preventDefault(); settings.setEmailListWidth(600); }
              }}
              onDoubleClick={() => {
                settings.setEmailListWidth(350);
              }}
            />
          )}

          <main id="main-content" tabIndex={-1} className={cn("mail-reader-pane min-w-0 flex-1", syntheticView === "calendar" || mail.selectedEmail || mail.emailLoading || mail.authRecoveryError ? "mail-reader-pane--reading" : "mail-reader-pane--idle")}>
            {syntheticView === "calendar" ? (
              <div className="flex w-full">
                <Suspense fallback={<MailPaneSkeleton label={t("calendar.title")} />}>
                  <CalendarGrid
                    accountId={mail.selectedAccountId ?? ""}
                    accounts={mail.accounts}
                    onSelectEvent={(event) => setSelectedEvent(event)}
                    onEditEvent={(event) => {
                      if (event.recurrence_rule || event.recurring_event_id) {
                        setRecurringPrompt({ event, mode: "edit" });
                        return;
                      }
                      setEditEvent(event);
                      setShowCreateEvent(true);
                    }}
                    requestRecurringScope={(event, mode) =>
                      new Promise((resolve) => setRecurringPrompt({ event, mode, resolve }))
                    }
                    onCreateEvent={(summary) => {
                      setEditEvent(null);
                      setInitialEventSummary(summary || "");
                      setShowCreateEvent(true);
                    }}
                    onReauthorize={() => setShowAddAccount(true)}
                  />
                </Suspense>
              </div>
            ) : (
              <EmailContent
                emailDetail={mail.selectedEmail}
                loading={mail.emailLoading}
                authRecoveryError={mail.authRecoveryError ? {
                  ...mail.authRecoveryError,
                  accountEmail: mail.accounts.find((account) => {
                    const failedEmail = mail.emails.find(
                      (email) => email.id === mail.authRecoveryError?.emailId,
                    );
                    return account.id === failedEmail?.account_id;
                  })?.email,
                } : null}
                onReconnectAccount={reconnectSelectedAccount}
                onArchive={(id) => {
                  const targetEmail = visibleEmails.find((e) => e.id === id) ?? mail.selectedEmail?.email;
                  if (!targetEmail) return;
                  const target = mail.folders.find(
                    (folder) => folder.folder_type === "Archive" && folder.account_id === targetEmail.account_id,
                  ) ?? archiveFolder;
                  if (target) archiveWithUndo(targetEmail, target);
                }}
                onReply={(id) => void handleReply(id)}
                onForward={(id) => void handleForward(id)}
                onDelete={handleDeleteEmail}
                onToggleStar={handleToggleStar}
                onBack={mail.clearSelectedEmail}
                onDraftReply={(id, draft) => void handleDraftReply(id, draft)}
                onPin={pinEmail}
                onSnooze={handleOpenSnooze}
                onReminder={(id) => void handleSetReminder(id)}
                onSendRequested={handleSendRequested}
                accountEmail={mail.accounts.find((account) => account.id === (mail.selectedEmail?.email.account_id ?? mail.selectedAccountId))?.email}
                onOpenAiSettings={() => openSettingsPanel("translation")}
                onComposeToRecipient={handleComposeToRecipient}
              />
            )}
          </main>
        </div>
      </div>
      </div>
      </div>


      {drawerOpen && <div className="mail-navigation-drawer"><MobileDrawer isOpen onClose={() => setDrawerOpen(false)}>{sidebarContent}</MobileDrawer></div>}

      <ComposeModal
        isOpen={composeOpen}
        onClose={closeCompose}
        accountId={composeAccountId || mail.selectedAccountId || ""}
        accountEmail={mail.accounts.find((a) => a.id === (composeAccountId || mail.selectedAccountId))?.email}
        accounts={mail.accounts}
        sourceAccountId={composeAccountId || mail.selectedEmail?.email.account_id}
        replyTo={composeReplyTo}
        forwardFrom={composeForward}
        forwardEmailUid={composeForwardUid}
        forwardFolderId={composeForwardFolderId}
        initialBody={composeDraftBody}
        initialBodyHtml={composeDraftBodyHtml}
        initialBodyIsComplete={composeBodyIsComplete}
        initialRestored={composeRestored}
        initialAttachments={composeAttachments}
        initialTo={composeInitialTo}
        initialDraftId={composeInitialDraftId ?? undefined}
        initialSubject={composeInitialSubject}
        initialCc={composeInitialCc}
        initialBcc={composeInitialBcc}
        initialReadReceipt={composeReadReceipt}
        initialPgpEncrypt={composeSecurity.pgpEncrypt}
        initialSmimeSign={composeSecurity.smimeSign}
        initialSmimeEncrypt={composeSecurity.smimeEncrypt}
        initialInReplyTo={composeInReplyTo}
        initialReferences={composeReferences}
        onSendRequested={handleSendRequested}
        fullscreen={belowMd}
      />
      {showAddAccount && (
        <Suspense fallback={null}>
          <AddAccountModal
            isOpen={showAddAccount}
            onClose={() => setShowAddAccount(false)}
            onAccountAdded={mail.loadAccounts}
            fullscreen={belowMd}
          />
        </Suspense>
      )}
      {showCheatsheet && (
        <Suspense fallback={null}>
          <ShortcutCheatsheet isOpen={showCheatsheet} onClose={() => setShowCheatsheet(false)} entries={cheatsheetEntries} />
        </Suspense>
      )}
      <CommandPalette open={showCommandPalette} onClose={() => setShowCommandPalette(false)} commands={paletteCommands} />
      <SnoozePicker
        isOpen={showSnoozePicker}
        onClose={() => { setShowSnoozePicker(false); setSnoozeTargetIds([]); }}
        onSnooze={(until) => void handleSnooze(until)}
      />
      {pendingSends.map((item, index) => (
        <UndoSendToast
          key={item.id}
          offsetIndex={index}
          delaySeconds={settings.undoSendDelay}
          onUndo={() => void handleUndoSend(item.id)}
          onComplete={() => void handleUndoSendComplete(item.id)}
        />
      ))}
      <ScheduledSendPrompt refreshKey={outgoingRefresh} />
      <Suspense fallback={null}>
        <OnboardingTour />
      </Suspense>
      {showCreateEvent && (
        <Suspense fallback={null}>
          <CreateEventDialog
            isOpen={showCreateEvent}
            onClose={() => {
              setShowCreateEvent(false);
              setEditEvent(null);
              setInitialEventSummary("");
            }}
            // The unified all-accounts view has no selected account; fall back like
            // useCalendarClient does so creates never send an empty account_id.
            accountId={
              editEvent?.account_id ||
              mail.selectedAccountId ||
              mail.accounts.find((a) => a.auth_type === "oauth2_gmail" || a.provider === "gmail")?.id ||
              ""
            }
            editEvent={editEvent}
            initialSummary={initialEventSummary}
            onEventSaved={() => {
              void handleSelectSynthetic("calendar");
            }}
          />
        </Suspense>
      )}
      {selectedEvent && (
        <Suspense fallback={null}>
          <CalendarEventDetail
            event={selectedEvent}
            accountEmail={mail.accounts.find((a) => a.id === mail.selectedAccountId)?.email ?? ""}
            onClose={() => setSelectedEvent(null)}
            onRsvp={async (eventId, status) => {
              try {
                const updated = await api.updateRsvp(eventId, status);
                setSelectedEvent(updated);
                void handleSelectSynthetic("calendar");
              } catch (err) {
                if (isMailRsvpReplyQueued(err)) {
                  // Saved; the reply to the organizer goes out with a later sync.
                  setSelectedEvent((current) => (current?.id === eventId ? { ...current, rsvp_status: status } : current));
                  void handleSelectSynthetic("calendar");
                  toast("info", t("calendar.rsvpToast.queuedTitle"), t("calendar.rsvpToast.queuedDescription", { summary: selectedEvent?.summary ?? "" }));
                  return;
                }
                toast("error", errorToastMessage(err, t("app.failedToRsvp")));
              }
            }}
            onDelete={async (eventId) => {
              const event = selectedEvent;
              if (event && (event.recurrence_rule || event.recurring_event_id)) {
                setRecurringPrompt({ event, mode: "delete" });
                return;
              }
              try {
                await api.deleteCalendarEvent(eventId);
                setSelectedEvent(null);
                void handleSelectSynthetic("calendar");
              } catch (err) {
                toast("error", errorToastMessage(err, t("app.failedToDeleteEvent")));
              }
            }}
            onEdit={(event) => {
              if (event.recurrence_rule || event.recurring_event_id) {
                setRecurringPrompt({ event, mode: "edit" });
                return;
              }
              setEditEvent(event);
              setShowCreateEvent(true);
            }}
          />
        </Suspense>
      )}

      {recurringPrompt && (
        <Suspense fallback={null}>
          <RecurringScopeDialog
            open={true}
            mode={recurringPrompt.mode}
            onCancel={() => {
              recurringPrompt.resolve?.(null);
              setRecurringPrompt(null);
            }}
            onSelect={async (scope) => {
              const { event, mode, resolve } = recurringPrompt;
              setRecurringPrompt(null);
              if (resolve) {
                resolve(scope);
                return;
              }
              if (mode === "delete") {
                try {
                  await api.deleteCalendarEvent(event.id, scope);
                  setSelectedEvent(null);
                  void handleSelectSynthetic("calendar");
                } catch (err) {
                  toast("error", errorToastMessage(err, t("app.failedToDeleteEvent")));
                }
              } else {
                setEditEvent({ ...event, _edit_scope: scope } as CalendarEvent & { _edit_scope?: "single" | "all" });
                setShowCreateEvent(true);
              }
            }}
          />
        </Suspense>
      )}
    </div>
  );
}




interface AppProps {
  readonly renderMailClient?: (props: {
    readonly accounts: readonly MailAccount[];
    readonly settings: UseSettingsReturn;
    readonly density: Density;
  }) => React.ReactNode;
}

/** The setup screen's account removal, asked with the mail confirm dialog rather than the browser's. */
function OnboardingContentWithConfirm(props: React.ComponentProps<typeof MailOnboardingContent>) {
  const confirm = useConfirm();
  const { t } = useTranslation();
  const confirmDeleteAccount = useCallback(
    (account: MailAccount) => confirm({
      title: t("account.removeConfirmTitle", { email: account.email }),
      message: t("account.removeConfirmBody"),
      confirmLabel: t("account.removeConfirmAction"),
      danger: true,
    }),
    [confirm, t],
  );
  return <MailOnboardingContent {...props} confirmDeleteAccount={confirmDeleteAccount} />;
}

export function App({renderMailClient}: AppProps = {}) {
  const [accounts, setAccounts] = useState<readonly MailAccount[]>([]);
  const [lifecycle, setLifecycle] =
    useState<MailLifecycleSnapshot>({state: 'starting', generation: 0n});
  const lifecycleRef = useRef(lifecycle);
  const refreshSequenceRef = useRef(0);
  const [accountLoadError, setAccountLoadError] = useState(false);
  const [showOnboardingCommandPalette, setShowOnboardingCommandPalette] =
    useState(false);
  const settings = useSettings();
  const { t } = useTranslation();
  useSignInFailure();
  useMailSyncSession();

  const refreshAccounts = useCallback(async () => {
    const expectedGeneration = lifecycleRef.current.generation;
    const refreshSequence = ++refreshSequenceRef.current;
    const result = await handler.listAccounts();
    const currentLifecycle = lifecycleRef.current;
    if (
      refreshSequence !== refreshSequenceRef.current ||
      currentLifecycle.generation !== expectedGeneration ||
      lifecycleClearsSensitiveState(currentLifecycle.state)
    ) {
      return;
    }
    if (!result.ok) {
      setAccountLoadError(true);
      return;
    }
    const parsed = parseMailAccounts(result.resultJson);
    if (!parsed) {
      setAccountLoadError(true);
      return;
    }
    setAccountLoadError(false);
    setAccounts(parsed);
  }, []);

  useEffect(() => {
    void refreshAccounts();
  }, [refreshAccounts]);

  useEffect(() => {
    const listenerId = callbackRouter.onLifecycleChanged.addListener(
      (state: string, nextGeneration: bigint) => {
        const next = acceptMailLifecycle(
          lifecycleRef.current,
          state,
          nextGeneration,
        );
        if (!next) return;
        lifecycleRef.current = next;
        setLifecycle(next);
        if (lifecycleClearsSensitiveState(next.state)) {
          ++refreshSequenceRef.current;
          setAccounts([]);
          setAccountLoadError(false);
        }
        if (next.state === 'ready') {
          void refreshAccounts();
        }
      },
    );
    return () => callbackRouter.removeListener(listenerId);
  }, [refreshAccounts]);

  // Same chord and pane scope as the mail client's palette: Mod+K stays the app's palette.
  const onboardingRef = useRef<HTMLDivElement>(null);
  const onboardingPaneVisible = useMailPaneVisible();
  useHotkeys([
    { key: 'k', mod: true, shift: true, handler: () => setShowOnboardingCommandPalette(true) },
  ], { scopeRef: onboardingRef, enabled: onboardingPaneVisible });

  const api_onboarding: MailOnboardingApi = useMemo(() => ({
    listAccounts: () => handler.listAccounts(),
    addAccount: (requestJson) => handler.addAccount(requestJson),
    testConnection: (paramsJson) => handler.testConnection(paramsJson),
    discoverMailSettings: (email) => handler.discoverMailSettings(email),
    probeServerCertificate: (paramsJson) => handler.probeServerCertificate(paramsJson),
    deleteAccount: (accountId) => handler.deleteAccount(accountId),
    beginOAuth: async (provider) => {
      const result = await handler.beginOAuth(provider, '');
      const localized = localizedOAuthError(result.error?.code);
      return localized ? {...result, errorJson: localized} : result;
    },
    subscribeAccountsChanged: (cb: () => void) => {
      const listenerId = callbackRouter.onAccountsChanged.addListener(cb);
      return () => {
        callbackRouter.removeListener(listenerId);
      };
    },
    cancelOAuth: async (state: string) => {
      const res = await handler.cancelOAuth(state);
      return res.accepted;
    },
    onComplete: () => {
      handler.closeOnboarding();
    }
  }), []);

  const onboardingStrings = useCallback<MailOnboardingStringLookup>((key, fallback, values) => {
    const translated = t(key, {...values, defaultValue: fallback});
    return typeof translated === 'string'
      ? translated
      : formatMailOnboardingString(fallback, values);
  }, [t]);

  const onboardingCommands = useMemo<PaletteCommand[]>(() => [
    {
      id: 'retry-mail-startup',
      label: t('app.commands.retryStartup'),
      category: 'mail',
      keywords: ['helper', 'reload'],
      handler: () => {
        const next = {...lifecycleRef.current, state: 'starting' as const};
        lifecycleRef.current = next;
        setLifecycle(next);
        void refreshAccounts();
      },
    },
    {
      id: 'open-mail-settings',
      label: t('app.commands.openMailSettings'),
      category: 'settings',
      keywords: ['features', 'accounts'],
      handler: () => {
        window.dispatchEvent(new CustomEvent("ferryx:mail-open-settings", { detail: { pane: "mail-accounts" } }));
      },
    },
  ], [refreshAccounts, t]);

  if (lifecycle.state === 'disabled') {
    return (
      <main className="flex h-full items-center justify-center overflow-y-auto bg-background p-8">
        <section className="max-w-md space-y-4 text-center" role="status">
          <h1 className="text-2xl font-semibold">{t("app.mailDisabledTitle")}</h1>
          <p className="text-muted-foreground">
            {t("app.mailDisabledMessage")}
          </p>
          <button
            className="text-primary underline"
            onClick={() => window.dispatchEvent(new CustomEvent("ferryx:mail-open-settings", { detail: { pane: "mail-accounts" } }))}
          >
            {t("app.openFeaturesSettings")}
          </button>
        </section>
      </main>
    );
  }

  if (lifecycle.state === 'failed' || lifecycle.state === 'stopped') {
    return (
      <main className="flex h-full items-center justify-center overflow-y-auto bg-background p-8">
        <section className="max-w-md space-y-4 text-center" role="alert">
          <h1 className="text-2xl font-semibold">{t("app.mailStartFailedTitle")}</h1>
          <p className="text-muted-foreground">
            {t("app.mailStartFailedMessage")}
          </p>
          <button
            className="rounded-md bg-primary px-4 py-2 text-primary-foreground pointer-coarse:min-h-11"
            onClick={() => {
              const next = {...lifecycleRef.current, state: 'starting' as const};
              lifecycleRef.current = next;
              setLifecycle(next);
              void refreshAccounts();
            }}
          >
            {t("common.retry")}
          </button>
        </section>
      </main>
    );
  }

  if (accounts.length > 0) {
    if (renderMailClient) {
      return renderMailClient({accounts, settings, density: settings.density});
    }
    return <MailClientShell settings={settings} density={settings.density} />;
  }

  return (
    <div ref={onboardingRef} className="flex h-full w-full flex-col items-center overflow-y-auto bg-background">
      <div className="flex w-full max-w-2xl flex-col gap-6 px-8 py-10">
        <MailOnboardingSidebar accounts={accounts} t={onboardingStrings} />
        {accountLoadError && (
          <div className="rounded-md border border-destructive/30 bg-destructive/10 p-3 text-sm text-destructive" role="alert">
            <p>{t("app.setupLoadFailed")}</p>
            <button
              className="mt-2 rounded-md bg-primary px-3 py-1.5 text-primary-foreground pointer-coarse:min-h-11"
              onClick={() => void refreshAccounts()}
            >
              {t("app.retrySetup")}
            </button>
          </div>
        )}
        <ConfirmProvider>
        <OnboardingContentWithConfirm
          api={api_onboarding}
          accounts={accounts}
          onAccountsChange={setAccounts}
          config={MAIL_APP_ONBOARDING_CONFIG}
          t={onboardingStrings}
        />
        </ConfirmProvider>
        <button
          className="inline-flex min-h-11 items-center self-center rounded-md px-3 text-sm text-muted-foreground underline hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          onClick={() => handler.closeOnboarding()}
        >
          {t("app.skipSetup")}
        </button>
        <CommandPalette
          open={showOnboardingCommandPalette}
          onClose={() => setShowOnboardingCommandPalette(false)}
          commands={onboardingCommands}
        />
      </div>
    </div>
  );
}

function RootView() {
  if (isPopout()) {
    const type = getPopoutType();
    if (type === "reader") {
      const emailId = getPopoutEmailId();
      if (emailId) {
        return (
          <Suspense fallback={<MailPaneSkeleton label="Mail" />}>
            <ReaderWindow emailId={emailId} />
          </Suspense>
        );
      }
    }
    if (type === "compose") {
      return (
        <Suspense fallback={<MailPaneSkeleton label="Compose" />}>
          <ComposeWindow />
        </Suspense>
      );
    }
  }
  return <App />;
}

/** The whole mail client, as one pane's content. */
export function MailRoot() {
  // Each mail pane has its own toaster, so its toasts never show in the app's toaster or another pane.
  const toasterId = `ferryx-mail-${useId()}`;
  return (
    <MailToasterIdContext.Provider value={toasterId}>
      <TooltipProvider delayDuration={200}>
        <ConfirmProvider>
          <ErrorBoundary>
            <RootView />
          </ErrorBoundary>
        </ConfirmProvider>
        <Toaster richColors />
      </TooltipProvider>
    </MailToasterIdContext.Provider>
  );
}
