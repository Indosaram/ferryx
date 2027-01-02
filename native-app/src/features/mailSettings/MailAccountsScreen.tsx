import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AppState, type AppStateStatus, StyleSheet, Text, TextInput, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Icon } from "../../ui/Icon";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup, SwitchRow } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Status } from "../../ui/Status";
import { Touch } from "../../ui/Touch";
import {
  type AccountDisplayState,
  DEFAULT_MAIL_SETTINGS_THEME,
  type IncomingProtocol,
  type MailAccount,
  type MailAccountsScreenProps,
  type MailEncryption,
  type OAuthProvider,
} from "./types";

type AccountsView = "list" | "picker" | "oauth" | "imap" | "exchange";

type ModelState =
  | { readonly status: "loading" }
  | { readonly status: "ready" }
  | { readonly status: "empty" }
  | { readonly status: "unavailable"; readonly message: string }
  | { readonly status: "error"; readonly message: string };

type FeedbackState =
  | { readonly kind: "error"; readonly message: string }
  | { readonly kind: "success"; readonly message: string }
  | null;

const EMPTY_DISPLAY: AccountDisplayState = {
  colors: {},
  aliases: {},
  aiExcluded: [],
  order: [],
};

const POP3_ENCRYPTIONS: readonly MailEncryption[] = ["Tls", "StartTls"];
const IMAP_SMTP_ENCRYPTIONS: readonly MailEncryption[] = ["Tls", "StartTls", "None"];

function parsePort(raw: string): number | null {
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const num = Number(trimmed);
  if (!Number.isInteger(num) || num < 1 || num > 65535) return null;
  return num;
}

function guessSmtpHost(incomingHost: string): string {
  return incomingHost.replace(/^(imap|pop|pop3)\./, "smtp.");
}

function parseHttpsUrl(raw: string): string | null {
  try {
    const parsed = new URL(raw);
    return parsed.protocol === "https:" ? parsed.toString() : null;
  } catch {
    return null;
  }
}

interface ParsedAccountsResult {
  readonly accounts: readonly MailAccount[];
  readonly skippedCount: number;
  readonly fatal: boolean;
}

/**
 * Defect #11 fix: tolerant per-item parsing instead of all-or-nothing rejection.
 * CHECK: Contract says `parseMailAccounts` fails the whole list if any item is malformed,
 * while Defect #11 instructs skipping bad records. Confirm whether skipped records should
 * also show a non-blocking warning banner.
 */
function parseMailAccountsTolerant(resultJson: string | undefined): ParsedAccountsResult {
  if (!resultJson) return { accounts: [], skippedCount: 0, fatal: true };
  try {
    const raw: unknown = JSON.parse(resultJson);
    if (!Array.isArray(raw)) return { accounts: [], skippedCount: 0, fatal: true };
    const accounts: MailAccount[] = [];
    let skippedCount = 0;
    for (const item of raw) {
      if (typeof item !== "object" || item === null) {
        skippedCount += 1;
        continue;
      }
      const record = item as Record<string, unknown>;
      if (typeof record.id !== "string" || typeof record.email !== "string") {
        skippedCount += 1;
        continue;
      }
      accounts.push({
        id: record.id,
        email: record.email,
        displayName: typeof record.display_name === "string" ? record.display_name : "",
        provider: typeof record.provider === "string" ? record.provider : "",
        status: typeof record.status === "string" ? record.status : "",
      });
    }
    return { accounts, skippedCount, fatal: false };
  } catch {
    return { accounts: [], skippedCount: 0, fatal: true };
  }
}

function parseOAuthStartResponse(
  resultJson: string | undefined,
): { readonly state: string | null; readonly authUrl: string | null } | null {
  if (!resultJson) return null;
  try {
    const raw: unknown = JSON.parse(resultJson);
    if (typeof raw !== "object" || raw === null) return null;
    const record = raw as Record<string, unknown>;
    const state = typeof record.state === "string" && record.state.trim().length > 0 ? record.state : null;
    const rawUrl = typeof record.auth_url === "string" && record.auth_url.trim().length > 0 ? record.auth_url : null;
    if (rawUrl === null) {
      return state !== null ? { state, authUrl: null } : null;
    }
    const safeUrl = parseHttpsUrl(rawUrl);
    if (!safeUrl) return null;
    return { state, authUrl: safeUrl };
  } catch {
    return null;
  }
}

function formatErrorMessage(base: string, detail: string | null): string {
  return detail ? `${base} (${detail})` : base;
}

/**
 * Mail Accounts settings screen.
 * CHECK: Default mail app section (`<DefaultMailApp />`) is intentionally omitted on native
 * mobile per contract ("hidden on phone/web").
 */
export function MailAccountsScreen({
  isOffline,
  actions,
  helpers,
  components,
  theme = DEFAULT_MAIL_SETTINGS_THEME,
}: MailAccountsScreenProps) {
  const { t } = helpers;
  const { fontScale } = useWindowDimensions();
  const isLargeText = fontScale >= theme.largeTextScale;
  const trust = helpers.useMailServerTrust();

  const [modelState, setModelState] = useState<ModelState>({ status: "loading" });
  const [accounts, setAccounts] = useState<readonly MailAccount[]>([]);
  const [display, setDisplay] = useState<AccountDisplayState>(EMPTY_DISPLAY);
  const [feedback, setFeedback] = useState<FeedbackState>(null);
  const [view, setView] = useState<AccountsView>("list");
  const [oauthProvider, setOauthProvider] = useState<OAuthProvider>("gmail");
  const [busy, setBusy] = useState(false);
  const [busyRowIds, setBusyRowIds] = useState<Readonly<Record<string, boolean>>>({});
  const [editingAccountId, setEditingAccountId] = useState<string | null>(null);

  // IMAP / POP3 form state
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [protocol, setProtocol] = useState<IncomingProtocol>("imap");
  const [deleteAfterDownload, setDeleteAfterDownload] = useState(false);
  const [imapHost, setImapHost] = useState("");
  const [imapPort, setImapPort] = useState("993");
  const [imapEncryption, setImapEncryption] = useState<MailEncryption>("Tls");
  const [smtpHost, setSmtpHost] = useState("");
  const [smtpPort, setSmtpPort] = useState("587");
  const [smtpEncryption, setSmtpEncryption] = useState<MailEncryption>("StartTls");
  const [showAdvanced, setShowAdvanced] = useState(false);

  const mountedRef = useRef(true);
  const hasLoadedRef = useRef(false);
  const loadRequestIdRef = useRef(0);
  const oauthAttemptRef = useRef(0);
  const activeOAuthStateRef = useRef<string | null>(null);
  const viewRef = useRef<AccountsView>(view);
  viewRef.current = view;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      const pendingState = activeOAuthStateRef.current;
      activeOAuthStateRef.current = null;
      if (pendingState) {
        void actions.mailOAuthCancel(pendingState).catch(() => {
          // Swallow unmount cancellation errors (Defect #3).
        });
      }
    };
  }, [actions]);

  const setRowBusy = useCallback((accountId: string, next: boolean) => {
    setBusyRowIds(prev => {
      if (next) return { ...prev, [accountId]: true };
      const { [accountId]: _removed, ...rest } = prev;
      return rest;
    });
  }, []);

  const loadAccounts = useCallback(async () => {
    const requestId = ++loadRequestIdRef.current;
    if (!hasLoadedRef.current) {
      setModelState({ status: "loading" });
    }

    try {
      const [accountsResult, displayResult] = await Promise.all([
        actions.mailListAccounts(),
        actions.loadAccountDisplay().catch(() => null),
      ]);

      if (!mountedRef.current || requestId !== loadRequestIdRef.current) return;

      if (displayResult !== null) {
        setDisplay(displayResult);
      } else {
        // CHECK: Contract notes hardcoded Korean fallback for display load errors;
        // using translation key here instead of hardcoded locale strings.
        setFeedback({ kind: "error", message: t("mailSettings.accounts.displayLoadFailed") });
      }

      if (!accountsResult.ok) {
        const classified = helpers.classifyFailure(
          accountsResult.error,
          t("mailSettings.accounts.loadFailed"),
          t("mailSettings.common.serviceUnavailable"),
        );
        if (hasLoadedRef.current) {
          // Defect #12 fix: do not enter error state while keeping stale rows visible.
          setFeedback({ kind: "error", message: classified.message });
        } else {
          setAccounts([]);
          setModelState({ status: classified.status, message: classified.message });
        }
        return;
      }

      const parsed = parseMailAccountsTolerant(accountsResult.resultJson);
      if (parsed.fatal) {
        const message = t("mailSettings.accounts.invalidData");
        if (hasLoadedRef.current) {
          setFeedback({ kind: "error", message });
        } else {
          setAccounts([]);
          setModelState({ status: "error", message });
        }
        return;
      }

      hasLoadedRef.current = true;
      setAccounts(parsed.accounts);
      setModelState(parsed.accounts.length === 0 ? { status: "empty" } : { status: "ready" });

      // Defect #2 fix: correlate OAuth completion by active state rather than preOAuthIds diff.
      const pendingState = activeOAuthStateRef.current;
      if (viewRef.current === "oauth" && pendingState && actions.mailOAuthStatus) {
        try {
          const oauthStatus = await actions.mailOAuthStatus(pendingState);
          if (!mountedRef.current || requestId !== loadRequestIdRef.current) return;
          if (oauthStatus.completed) {
            activeOAuthStateRef.current = null;
            setFeedback({ kind: "success", message: t("mailSettings.accounts.connected") });
            setView("list");
          }
        } catch {
          // Keep waiting screen open if status probe fails transiently.
        }
      }
    } catch {
      if (!mountedRef.current || requestId !== loadRequestIdRef.current) return;
      const message = t("mailSettings.accounts.loadFailed");
      if (hasLoadedRef.current) {
        setFeedback({ kind: "error", message });
      } else {
        setAccounts([]);
        setModelState({ status: "error", message });
      }
    }
  }, [actions, helpers, t]);

  useEffect(() => {
    void loadAccounts();
  }, [loadAccounts]);

  useEffect(() => {
    return actions.subscribeAccountsChanged(() => {
      void loadAccounts();
    });
  }, [actions, loadAccounts]);

  // Defect #6 fix: single AppState foreground listener (replaces duplicate visibilitychange + focus).
  useEffect(() => {
    const sub = AppState.addEventListener("change", (nextState: AppStateStatus) => {
      if (nextState === "active") {
        void loadAccounts();
      }
    });
    return () => {
      sub.remove();
    };
  }, [loadAccounts]);

  const orderedAccounts = useMemo(() => {
    const byId = new Map<string, MailAccount>();
    for (const acc of accounts) byId.set(acc.id, acc);
    const orderedIds = helpers.orderAccounts(
      accounts.map(a => a.id),
      display,
    );
    const result: MailAccount[] = [];
    for (const id of orderedIds) {
      const found = byId.get(id);
      if (found) result.push(found);
    }
    return result;
  }, [accounts, display, helpers]);

  /** Defect #13 fix: reset ALL IMAP/POP3 form fields including email and imapHost. */
  const resetImapForm = useCallback(() => {
    setEmail("");
    setPassword("");
    setProtocol("imap");
    setDeleteAfterDownload(false);
    setImapHost("");
    setImapPort("993");
    setImapEncryption("Tls");
    setSmtpHost("");
    setSmtpPort("587");
    setSmtpEncryption("StartTls");
    setShowAdvanced(false);
    trust.reset();
  }, [trust]);

  const cancelActiveOAuth = useCallback(async () => {
    const pendingState = activeOAuthStateRef.current;
    activeOAuthStateRef.current = null;
    if (!pendingState) return;
    try {
      await actions.mailOAuthCancel(pendingState);
    } catch {
      // Defect #3 fix: never trap user in OAuth screen if cancel fails.
    }
  }, [actions]);

  const startOAuth = useCallback(
    async (provider: OAuthProvider) => {
      if (busy || isOffline) return;
      const attempt = ++oauthAttemptRef.current;
      setBusy(true);
      setFeedback(null);
      setOauthProvider(provider);

      try {
        const res = await actions.mailBeginOAuth(provider);
        if (!mountedRef.current || attempt !== oauthAttemptRef.current) {
          const parsedStale = res.ok ? parseOAuthStartResponse(res.resultJson) : null;
          if (parsedStale?.state) {
            void actions.mailOAuthCancel(parsedStale.state).catch(() => {});
          }
          return;
        }

        if (!res.ok) {
          const base =
            helpers.localizedOAuthError(res.error?.code) ?? t("mailSettings.accounts.oauthUnavailable");
          setFeedback({ kind: "error", message: formatErrorMessage(base, helpers.errorDetail(res.error)) });
          return;
        }

        const parsed = parseOAuthStartResponse(res.resultJson);
        if (!parsed) {
          setFeedback({ kind: "error", message: t("mailSettings.accounts.invalidAuthLink") });
          return;
        }

        activeOAuthStateRef.current = parsed.state;
        setView("oauth");

        if (parsed.authUrl) {
          await actions.openAuthUrl(parsed.authUrl);
        }
      } catch {
        if (!mountedRef.current) return;
        setFeedback({ kind: "error", message: t("mailSettings.accounts.oauthUnavailable") });
      } finally {
        if (mountedRef.current) setBusy(false);
      }
    },
    [actions, busy, helpers, isOffline, t],
  );

  const reopenOAuth = useCallback(async () => {
    // Defect #4 fix: set busy BEFORE awaiting cancel.
    if (busy || isOffline) return;
    setBusy(true);
    await cancelActiveOAuth();
    if (!mountedRef.current) return;
    setBusy(false);
    await startOAuth(oauthProvider);
  }, [busy, cancelActiveOAuth, isOffline, oauthProvider, startOAuth]);

  const cancelOAuth = useCallback(async () => {
    ++oauthAttemptRef.current;
    await cancelActiveOAuth();
    if (!mountedRef.current) return;
    setView("list");
  }, [cancelActiveOAuth]);

  const changeProtocol = useCallback(
    (next: IncomingProtocol) => {
      trust.reset();
      setProtocol(next);
      setImapHost("");
      setImapPort(next === "pop3" ? "995" : "993");
      setImapEncryption("Tls");
    },
    [trust],
  );

  const connectImap = useCallback(async () => {
    if (busy || trust.blocked || isOffline) return;
    const username = email.trim();
    const host = imapHost.trim();
    if (!username || !password || !host) {
      setFeedback({ kind: "error", message: t("mailSettings.accounts.imapRequired") });
      return;
    }

    const imapPortNumber = parsePort(imapPort);
    const smtpPortNumber = parsePort(smtpPort);
    if (imapPortNumber === null || smtpPortNumber === null) {
      setShowAdvanced(true);
      setFeedback({ kind: "error", message: t("account.portRange") });
      return;
    }

    setBusy(true);
    setFeedback(null);

    const incoming = {
      ...(protocol === "pop3"
        ? { protocol, pop3_delete_after_download: deleteAfterDownload }
        : {}),
      imap_host: host,
      imap_port: imapPortNumber,
      imap_encryption: imapEncryption,
      username,
      auth_type: "password" as const,
      password,
      tls_pin_sha256: trust.pin,
    };

    try {
      const probe = await actions.mailTestConnection(JSON.stringify(incoming));
      if (!mountedRef.current) return;
      if (!probe.ok) {
        if (trust.noteFailure(`${probe.error?.code ?? ""} ${probe.resultJson ?? ""}`)) {
          return;
        }
        const key = helpers.mailSettingsFailureKey(
          probe.error,
          "mailSettings.accounts.imapConnectFailed",
        );
        setFeedback({
          kind: "error",
          message: formatErrorMessage(t(key), helpers.errorDetail(probe.error)),
        });
        return;
      }

      const outgoingHost = smtpHost.trim() || guessSmtpHost(host);
      const addPayload = {
        ...incoming,
        email: username,
        display_name: username,
        smtp_host: outgoingHost,
        smtp_port: smtpPortNumber,
        smtp_encryption: smtpEncryption,
      };

      const added = await actions.mailAddAccount(JSON.stringify(addPayload));
      if (!mountedRef.current) return;
      if (!added.ok) {
        if (trust.noteFailure(added.error?.code ?? "")) {
          return;
        }
        const key = helpers.mailSettingsFailureKey(added.error, "mailSettings.accounts.addFailed");
        setFeedback({
          kind: "error",
          message: formatErrorMessage(t(key), helpers.errorDetail(added.error)),
        });
        return;
      }

      resetImapForm();
      setFeedback({ kind: "success", message: t("mailSettings.accounts.connected") });
      setView("list");
      await loadAccounts();
    } catch {
      if (!mountedRef.current) return;
      setFeedback({ kind: "error", message: t("mailSettings.accounts.connectOrAddFailed") });
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  }, [
    actions,
    busy,
    deleteAfterDownload,
    email,
    helpers,
    imapEncryption,
    imapHost,
    imapPort,
    isOffline,
    loadAccounts,
    password,
    protocol,
    resetImapForm,
    smtpEncryption,
    smtpHost,
    smtpPort,
    t,
    trust,
  ]);

  const probeCertificate = useCallback(
    async (requestJson: string): Promise<unknown> => {
      const res = await actions.mailProbeServerCertificate(requestJson);
      if (!res.ok) throw new Error(res.resultJson ?? "Certificate probe failed");
      return JSON.parse(res.resultJson ?? "{}") as unknown;
    },
    [actions],
  );

  const handleSelectColor = useCallback(
    async (accountId: string, color: string) => {
      if (busyRowIds[accountId]) return;
      setRowBusy(accountId, true);
      try {
        await actions.setAccountColor(accountId, color);
        if (!mountedRef.current) return;
        setDisplay(prev => ({ ...prev, colors: { ...prev.colors, [accountId]: color } }));
      } catch {
        if (!mountedRef.current) return;
        setFeedback({ kind: "error", message: t("mailSettings.accounts.displaySaveFailed") });
      } finally {
        if (mountedRef.current) setRowBusy(accountId, false);
      }
    },
    [actions, busyRowIds, setRowBusy, t],
  );

  const handleCommitAlias = useCallback(
    async (accountId: string, nextValue: string) => {
      const currentAlias = display.aliases[accountId] ?? "";
      if (nextValue.trim() === currentAlias) return;
      if (busyRowIds[accountId]) return;
      setRowBusy(accountId, true);
      try {
        await actions.setAccountAlias(accountId, nextValue);
        if (!mountedRef.current) return;
        setDisplay(prev => ({
          ...prev,
          aliases: { ...prev.aliases, [accountId]: nextValue.trim() },
        }));
      } catch {
        if (!mountedRef.current) return;
        setFeedback({ kind: "error", message: t("mailSettings.accounts.displaySaveFailed") });
      } finally {
        if (mountedRef.current) setRowBusy(accountId, false);
      }
    },
    [actions, busyRowIds, display.aliases, setRowBusy, t],
  );

  const handleToggleAiAccess = useCallback(
    async (accountId: string, enabled: boolean) => {
      if (busyRowIds[accountId]) return;
      setRowBusy(accountId, true);
      try {
        await actions.setAccountAiAccess(accountId, enabled);
        if (!mountedRef.current) return;
        setDisplay(prev => {
          const nextExcluded = enabled
            ? prev.aiExcluded.filter(id => id !== accountId)
            : [...prev.aiExcluded.filter(id => id !== accountId), accountId];
          return { ...prev, aiExcluded: nextExcluded };
        });
      } catch {
        if (!mountedRef.current) return;
        setFeedback({ kind: "error", message: t("mailSettings.accounts.displaySaveFailed") });
      } finally {
        if (mountedRef.current) setRowBusy(accountId, false);
      }
    },
    [actions, busyRowIds, setRowBusy, t],
  );

  const handleMoveAccount = useCallback(
    async (index: number, delta: -1 | 1) => {
      const target = index + delta;
      if (target < 0 || target >= orderedAccounts.length || busy) return;
      const ids = orderedAccounts.map(a => a.id);
      const current = ids[index];
      const swapWith = ids[target];
      if (!current || !swapWith) return;
      ids[index] = swapWith;
      ids[target] = current;

      setBusy(true);
      try {
        await actions.setAccountOrder(ids);
        if (!mountedRef.current) return;
        setDisplay(prev => ({ ...prev, order: ids }));
      } catch {
        if (!mountedRef.current) return;
        setFeedback({ kind: "error", message: t("mailSettings.accounts.displaySaveFailed") });
      } finally {
        if (mountedRef.current) setBusy(false);
      }
    },
    [actions, busy, orderedAccounts, t],
  );

  const handleReconnect = useCallback(
    async (account: MailAccount) => {
      if (busyRowIds[account.id] || isOffline) return;
      setRowBusy(account.id, true);
      setFeedback(null);
      try {
        const res = await actions.mailReconnectAccount(account.id);
        if (!mountedRef.current) return;
        if (!res.ok) {
          const key = helpers.mailSettingsFailureKey(
            res.error,
            "mailSettings.accounts.reconnectFailed",
          );
          setFeedback({ kind: "error", message: t(key) });
          return;
        }
        setFeedback({
          kind: "success",
          message: t("mailSettings.accounts.reconnecting", { email: account.email }),
        });
        await loadAccounts();
      } catch {
        if (!mountedRef.current) return;
        setFeedback({ kind: "error", message: t("mailSettings.accounts.reconnectFailed") });
      } finally {
        if (mountedRef.current) setRowBusy(account.id, false);
      }
    },
    [actions, busyRowIds, helpers, isOffline, loadAccounts, setRowBusy, t],
  );

  const handleRemove = useCallback(
    async (account: MailAccount) => {
      // Defect #4 fix: lock BEFORE awaiting confirm dialog to prevent double-tap duplicate dialogs.
      if (busy || busyRowIds[account.id] || isOffline) return;
      setBusy(true);
      try {
        const confirmed = await actions.confirm({
          title: t("mailSettings.accounts.removeConfirmTitle"),
          message: t("mailSettings.accounts.removeConfirmMessage", { email: account.email }),
          confirmLabel: t("mailSettings.accounts.remove"),
          cancelLabel: t("common.cancel"),
          destructive: true,
        });
        if (!mountedRef.current || !confirmed) return;

        const res = await actions.mailDeleteAccount(account.id);
        if (!mountedRef.current) return;
        if (!res.ok) {
          const key = helpers.mailSettingsFailureKey(
            res.error,
            "mailSettings.accounts.removeFailed",
          );
          setFeedback({ kind: "error", message: t(key) });
          return;
        }
        await loadAccounts();
      } catch {
        if (!mountedRef.current) return;
        setFeedback({ kind: "error", message: t("mailSettings.accounts.removeFailed") });
      } finally {
        if (mountedRef.current) setBusy(false);
      }
    },
    [actions, busy, busyRowIds, helpers, isOffline, loadAccounts, t],
  );

  const openPicker = useCallback(() => {
    setFeedback(null);
    setView("picker");
  }, []);

  const { ExchangeSetup, EditAccountModal, IncomingProtocolFields, MailServerTrustPanel } =
    components;

  if (modelState.status === "loading") {
    return (
      <Screen testID="mail-accounts-screen">
        <Loading label={t("mailSettings.accounts.loading")} />
      </Screen>
    );
  }

  if (modelState.status === "unavailable" || modelState.status === "error") {
    return (
      <Screen testID="mail-accounts-screen">
        {isOffline ? (
          <View style={[styles.sectionPad, { marginBottom: theme.space.m }]}>
            <Status kind="offline" label={t("mailSettings.common.offline")} />
          </View>
        ) : null}
        <ErrorNote
          message={modelState.message}
          action={{ label: t("mailSettings.common.retry"), onPress: () => void loadAccounts() }}
        />
      </Screen>
    );
  }

  if (editingAccountId !== null) {
    return (
      <EditAccountModal
        accountId={editingAccountId}
        onClose={() => setEditingAccountId(null)}
        onSaved={() => {
          setEditingAccountId(null);
          void loadAccounts();
        }}
      />
    );
  }

  return (
    <Screen testID="mail-accounts-screen">
      <View style={{ gap: theme.space.l }}>
        {isOffline ? (
          <View
            testID="mail-accounts-offline-banner"
            accessibilityLiveRegion="polite"
            style={[
              styles.banner,
              {
                backgroundColor: theme.colors.surface,
                borderColor: theme.colors.border,
                borderRadius: theme.radius.control,
              },
            ]}
          >
            <Status kind="offline" label={t("mailSettings.common.offline")} />
            <Text style={{ color: theme.colors.textSecondary }}>
              {t("mailSettings.common.offlineMessage")}
            </Text>
          </View>
        ) : null}

        {feedback?.kind === "error" ? <ErrorNote message={feedback.message} /> : null}
        {feedback?.kind === "success" ? (
          <View
            testID="mail-accounts-success-banner"
            accessibilityLiveRegion="polite"
            accessibilityRole="alert"
            style={[
              styles.banner,
              {
                backgroundColor: theme.colors.surface,
                borderColor: theme.colors.success,
                borderRadius: theme.radius.control,
              },
            ]}
          >
            <Icon name="check" color="success" />
            <Text style={{ color: theme.colors.text, flex: 1 }}>{feedback.message}</Text>
          </View>
        ) : null}

        {view === "list" ? (
          <>
            {modelState.status === "empty" || orderedAccounts.length === 0 ? (
              <EmptyState
                title={t("mailSettings.accounts.empty")}
                action={{
                  label: t("mailSettings.accounts.addAccount"),
                  onPress: openPicker,
                }}
              />
            ) : (
              <>
                <View style={styles.sectionPad}>
                  <Button
                    testID="add-account-button"
                    kind="primary"
                    wide={isLargeText}
                    label={t("mailSettings.accounts.addAccount")}
                    disabled={isOffline}
                    onPress={openPicker}
                  />
                </View>

                {orderedAccounts.map((account, index) => (
                  <AccountCard
                    key={account.id}
                    account={account}
                    index={index}
                    total={orderedAccounts.length}
                    color={display.colors[account.id]}
                    alias={display.aliases[account.id] ?? ""}
                    aiEnabled={!display.aiExcluded.includes(account.id)}
                    palette={helpers.accountPalette}
                    inkOn={helpers.inkOn}
                    t={t}
                    theme={theme}
                    isLargeText={isLargeText}
                    isOffline={isOffline}
                    disabled={busy || Boolean(busyRowIds[account.id])}
                    onSelectColor={c => void handleSelectColor(account.id, c)}
                    onCommitAlias={val => void handleCommitAlias(account.id, val)}
                    onToggleAi={checked => void handleToggleAiAccess(account.id, checked)}
                    onMoveUp={() => void handleMoveAccount(index, -1)}
                    onMoveDown={() => void handleMoveAccount(index, 1)}
                    onEdit={() => setEditingAccountId(account.id)}
                    onReconnect={() => void handleReconnect(account)}
                    onRemove={() => void handleRemove(account)}
                  />
                ))}
              </>
            )}
          </>
        ) : null}

        {view === "picker" ? (
          <View testID="mail-accounts-picker" style={{ gap: theme.space.m }}>
            <RowGroup title={t("mailSettings.accounts.addAccount")}>
              <Row
                testID="provider-gmail"
                title="Gmail"
                opens
                disabled={busy || isOffline}
                onPress={() => void startOAuth("gmail")}
              />
              <Row
                testID="provider-outlook"
                title="Outlook"
                opens
                disabled={busy || isOffline}
                onPress={() => void startOAuth("outlook")}
              />
              <Row
                testID="provider-imap"
                title="IMAP / other"
                opens
                disabled={busy || isOffline}
                onPress={() => {
                  setFeedback(null);
                  setView("imap");
                }}
              />
              <Row
                testID="provider-exchange"
                title="Exchange"
                opens
                disabled={busy || isOffline}
                onPress={() => {
                  setFeedback(null);
                  setView("exchange");
                }}
              />
            </RowGroup>
            <View style={styles.sectionPad}>
              <Button
                testID="picker-cancel"
                kind="secondary"
                wide={isLargeText}
                label={t("common.cancel")}
                onPress={() => {
                  ++oauthAttemptRef.current;
                  setView("list");
                }}
              />
            </View>
          </View>
        ) : null}

        {view === "oauth" ? (
          <View testID="mail-accounts-oauth" style={[styles.sectionPad, { gap: theme.space.m }]}>
            <Loading label={t("mailSettings.accounts.waitingAuth")} />
            <Text style={[styles.centeredText, { color: theme.colors.text }]}>
              {t("mailSettings.accounts.finishSignIn", {
                provider: oauthProvider === "gmail" ? "Google" : "Microsoft",
              })}
            </Text>
            <View style={isLargeText ? styles.stackedButtons : styles.inlineButtons}>
              <Button
                testID="oauth-reopen"
                kind="primary"
                wide={isLargeText}
                label={t("mailSettings.accounts.reopenAuth")}
                busy={busy}
                disabled={busy || isOffline}
                onPress={() => void reopenOAuth()}
              />
              <Button
                testID="oauth-cancel"
                kind="secondary"
                wide={isLargeText}
                label={t("common.cancel")}
                onPress={() => void cancelOAuth()}
              />
            </View>
          </View>
        ) : null}

        {view === "exchange" ? (
          <ExchangeSetup
            onBack={() => setView("picker")}
            onSuccess={() => {
              setFeedback({ kind: "success", message: t("mailSettings.accounts.connected") });
              setView("list");
              void loadAccounts();
            }}
          />
        ) : null}

        {view === "imap" ? (
          <View testID="mail-accounts-imap" style={[styles.sectionPad, { gap: theme.space.m }]}>
            <View style={styles.fieldGroup}>
              <Text style={{ color: theme.colors.text }}>{t("mailSettings.accounts.email")}</Text>
              <TextInput
                testID="imap-email-input"
                accessibilityLabel={t("mailSettings.accounts.email")}
                placeholder="you@example.com"
                placeholderTextColor={theme.colors.textSecondary}
                value={email}
                onChangeText={setEmail}
                keyboardType="email-address"
                autoCapitalize="none"
                autoCorrect={false}
                editable={!busy}
                style={[
                  styles.input,
                  {
                    color: theme.colors.text,
                    borderColor: theme.colors.inputBorder,
                    backgroundColor: theme.colors.surface,
                    borderRadius: theme.radius.control,
                  },
                ]}
              />
            </View>

            <View style={styles.fieldGroup}>
              <Text style={{ color: theme.colors.text }}>{t("mailSettings.accounts.appPassword")}</Text>
              <TextInput
                testID="imap-password-input"
                accessibilityLabel={t("mailSettings.accounts.appPassword")}
                value={password}
                onChangeText={setPassword}
                secureTextEntry
                autoCapitalize="none"
                autoCorrect={false}
                editable={!busy}
                style={[
                  styles.input,
                  {
                    color: theme.colors.text,
                    borderColor: theme.colors.inputBorder,
                    backgroundColor: theme.colors.surface,
                    borderRadius: theme.radius.control,
                  },
                ]}
              />
            </View>

            <IncomingProtocolFields
              protocol={protocol}
              deleteAfterDownload={deleteAfterDownload}
              disabled={busy}
              onChangeProtocol={changeProtocol}
              onChangeDeleteAfterDownload={setDeleteAfterDownload}
            />

            <View style={styles.fieldGroup}>
              <Text style={{ color: theme.colors.text }}>{t("mailSettings.accounts.incomingHost")}</Text>
              <TextInput
                testID="imap-host-input"
                accessibilityLabel={t("mailSettings.accounts.incomingHost")}
                placeholder={protocol === "pop3" ? "pop.example.com" : "imap.example.com"}
                placeholderTextColor={theme.colors.textSecondary}
                value={imapHost}
                onChangeText={setImapHost}
                autoCapitalize="none"
                autoCorrect={false}
                editable={!busy}
                style={[
                  styles.input,
                  {
                    color: theme.colors.text,
                    borderColor: theme.colors.inputBorder,
                    backgroundColor: theme.colors.surface,
                    borderRadius: theme.radius.control,
                  },
                ]}
              />
            </View>

            <Touch
              testID="imap-advanced-toggle"
              accessibilityRole="button"
              accessibilityLabel={t("mailSettings.accounts.advancedSettings")}
              accessibilityState={{ expanded: showAdvanced }}
              onPress={() => setShowAdvanced(prev => !prev)}
              style={[
                styles.disclosure,
                { borderColor: theme.colors.border, borderRadius: theme.radius.control },
              ]}
            >
              <Text style={{ color: theme.colors.text, flex: 1 }}>
                {t("mailSettings.accounts.advancedSettings")}
              </Text>
              <Icon name="chevron" size={16} color="textSecondary" />
            </Touch>

            {showAdvanced ? (
              <View testID="imap-advanced-section" style={{ gap: theme.space.m }}>
                <View style={styles.fieldGroup}>
                  <Text style={{ color: theme.colors.text }}>{t("mailSettings.accounts.incomingPort")}</Text>
                  <TextInput
                    testID="imap-port-input"
                    accessibilityLabel={t("mailSettings.accounts.incomingPort")}
                    value={imapPort}
                    onChangeText={setImapPort}
                    keyboardType="number-pad"
                    editable={!busy}
                    style={[
                      styles.input,
                      {
                        color: theme.colors.text,
                        borderColor: theme.colors.inputBorder,
                        backgroundColor: theme.colors.surface,
                        borderRadius: theme.radius.control,
                      },
                    ]}
                  />
                </View>

                <EncryptionSelector
                  testIDPrefix="imap-encryption"
                  label={t("mailSettings.accounts.incomingEncryption")}
                  options={protocol === "pop3" ? POP3_ENCRYPTIONS : IMAP_SMTP_ENCRYPTIONS}
                  selected={imapEncryption}
                  disabled={busy}
                  onSelect={setImapEncryption}
                />

                <View style={styles.fieldGroup}>
                  <Text style={{ color: theme.colors.text }}>{t("mailSettings.accounts.smtpHost")}</Text>
                  <TextInput
                    testID="smtp-host-input"
                    accessibilityLabel={t("mailSettings.accounts.smtpHost")}
                    placeholder={imapHost.trim() ? guessSmtpHost(imapHost.trim()) : "smtp.example.com"}
                    placeholderTextColor={theme.colors.textSecondary}
                    value={smtpHost}
                    onChangeText={setSmtpHost}
                    autoCapitalize="none"
                    autoCorrect={false}
                    editable={!busy}
                    style={[
                      styles.input,
                      {
                        color: theme.colors.text,
                        borderColor: theme.colors.inputBorder,
                        backgroundColor: theme.colors.surface,
                        borderRadius: theme.radius.control,
                      },
                    ]}
                  />
                </View>

                <View style={styles.fieldGroup}>
                  <Text style={{ color: theme.colors.text }}>{t("mailSettings.accounts.smtpPort")}</Text>
                  <TextInput
                    testID="smtp-port-input"
                    accessibilityLabel={t("mailSettings.accounts.smtpPort")}
                    value={smtpPort}
                    onChangeText={setSmtpPort}
                    keyboardType="number-pad"
                    editable={!busy}
                    style={[
                      styles.input,
                      {
                        color: theme.colors.text,
                        borderColor: theme.colors.inputBorder,
                        backgroundColor: theme.colors.surface,
                        borderRadius: theme.radius.control,
                      },
                    ]}
                  />
                </View>

                <EncryptionSelector
                  testIDPrefix="smtp-encryption"
                  label={t("mailSettings.accounts.smtpEncryption")}
                  options={IMAP_SMTP_ENCRYPTIONS}
                  selected={smtpEncryption}
                  disabled={busy}
                  onSelect={setSmtpEncryption}
                />
              </View>
            ) : null}

            <MailServerTrustPanel trust={trust} probeCertificate={probeCertificate} />

            <View style={isLargeText ? styles.stackedButtons : styles.inlineButtons}>
              <Button
                testID="imap-connect-button"
                kind="primary"
                wide={isLargeText}
                label={t("mailSettings.accounts.connect")}
                busy={busy}
                disabled={busy || trust.blocked || isOffline}
                onPress={() => void connectImap()}
              />
              <Button
                testID="imap-back-button"
                kind="secondary"
                wide={isLargeText}
                label={t("common.back")}
                disabled={busy}
                onPress={() => {
                  resetImapForm();
                  setView("picker");
                }}
              />
            </View>
          </View>
        ) : null}
      </View>
    </Screen>
  );
}

interface EncryptionSelectorProps {
  readonly testIDPrefix: string;
  readonly label: string;
  readonly options: readonly MailEncryption[];
  readonly selected: MailEncryption;
  readonly disabled: boolean;
  readonly onSelect: (next: MailEncryption) => void;
}

function EncryptionSelector({
  testIDPrefix,
  label,
  options,
  selected,
  disabled,
  onSelect,
}: EncryptionSelectorProps) {
  return (
    <RowGroup title={label}>
      {options.map(option => (
        <Row
          key={option}
          testID={`${testIDPrefix}-${option}`}
          title={option}
          selected={selected === option}
          disabled={disabled}
          onPress={() => onSelect(option)}
        />
      ))}
    </RowGroup>
  );
}

interface AccountCardProps {
  readonly account: MailAccount;
  readonly index: number;
  readonly total: number;
  readonly color: string | undefined;
  readonly alias: string;
  readonly aiEnabled: boolean;
  readonly palette: readonly string[];
  readonly inkOn: (hexColor: string) => string;
  readonly t: MailAccountsScreenProps["helpers"]["t"];
  readonly theme: typeof DEFAULT_MAIL_SETTINGS_THEME;
  readonly isLargeText: boolean;
  readonly isOffline: boolean;
  readonly disabled: boolean;
  readonly onSelectColor: (color: string) => void;
  readonly onCommitAlias: (value: string) => void;
  readonly onToggleAi: (enabled: boolean) => void;
  readonly onMoveUp: () => void;
  readonly onMoveDown: () => void;
  readonly onEdit: () => void;
  readonly onReconnect: () => void;
  readonly onRemove: () => void;
}

function AccountCard({
  account,
  index,
  total,
  color,
  alias,
  aiEnabled,
  palette,
  inkOn,
  t,
  theme,
  isLargeText,
  isOffline,
  disabled,
  onSelectColor,
  onCommitAlias,
  onToggleAi,
  onMoveUp,
  onMoveDown,
  onEdit,
  onReconnect,
  onRemove,
}: AccountCardProps) {
  const [aliasDraft, setAliasDraft] = useState(alias);
  useEffect(() => {
    setAliasDraft(alias);
  }, [alias]);

  const needsAttention =
    account.status !== "" && account.status !== "connected" && account.status !== "ok";
  const secondary = [account.displayName, account.provider].filter(Boolean).join(" · ");
  const aliasPlaceholder = account.email.split("@")[0] ?? "";

  return (
    <View
      testID={`account-row-${account.id}`}
      style={[
        styles.accountCard,
        {
          backgroundColor: theme.colors.surface,
          borderColor: theme.colors.border,
          borderRadius: theme.radius.card,
          gap: theme.space.m,
        },
      ]}
    >
      {/* CHECK: Web uses red RefreshCw icon when needsAttention; shared Status uses "failed" (error) / "done" (check). */}
      <Row
        title={account.email}
        detail={secondary || undefined}
        status={{
          kind: needsAttention ? "failed" : "done",
          label: needsAttention
            ? t("mailSettings.accounts.needsAttention")
            : t("mailSettings.accounts.connectedStatus"),
        }}
      />

      <View
        accessibilityRole="radiogroup"
        accessibilityLabel={t("mailSettings.accounts.colorGroup", { email: account.email })}
        style={styles.paletteRow}
      >
        {palette.map(swatch => {
          const checked = color === swatch;
          const ink = inkOn(swatch);
          return (
            <Touch
              key={swatch}
              testID={`account-color-${account.id}-${swatch}`}
              accessibilityRole="radio"
              accessibilityLabel={t("mailSettings.accounts.colorOption", { color: swatch })}
              accessibilityState={{ checked, disabled }}
              disabled={disabled}
              onPress={() => onSelectColor(swatch)}
              style={[styles.swatch, { backgroundColor: swatch, borderColor: theme.colors.border }]}
            >
              {checked ? <Text style={{ color: ink, fontWeight: "700" }}>✓</Text> : null}
            </Touch>
          );
        })}
      </View>

      {/* Defect #1 & remount fix: controlled input with onSubmitEditing (IME-safe on native) and no alias key. */}
      <View style={styles.fieldGroup}>
        <Text style={{ color: theme.colors.textSecondary }}>
          {t("mailSettings.accounts.shortName")}
        </Text>
        <TextInput
          testID={`account-alias-${account.id}`}
          accessibilityLabel={t("mailSettings.accounts.shortNameFor", { email: account.email })}
          placeholder={aliasPlaceholder}
          placeholderTextColor={theme.colors.textSecondary}
          value={aliasDraft}
          onChangeText={setAliasDraft}
          maxLength={24}
          editable={!disabled}
          returnKeyType="done"
          onBlur={() => onCommitAlias(aliasDraft)}
          onSubmitEditing={() => onCommitAlias(aliasDraft)}
          style={[
            styles.input,
            {
              color: theme.colors.text,
              borderColor: theme.colors.inputBorder,
              backgroundColor: theme.colors.raised,
              borderRadius: theme.radius.control,
            },
          ]}
        />
      </View>

      <SwitchRow
        testID={`account-ai-${account.id}`}
        title={t("mailSettings.accounts.assistantCanRead")}
        on={aiEnabled}
        disabled={disabled}
        onChange={onToggleAi}
      />

      <View
        testID={`account-actions-${account.id}`}
        style={isLargeText ? styles.stackedButtons : styles.wrapButtons}
      >
        <Button
          testID={`account-up-${account.id}`}
          kind="secondary"
          wide={isLargeText}
          label={t("mailSettings.common.moveUp")}
          disabled={index === 0 || disabled}
          onPress={onMoveUp}
        />
        <Button
          testID={`account-down-${account.id}`}
          kind="secondary"
          wide={isLargeText}
          label={t("mailSettings.common.moveDown")}
          disabled={index === total - 1 || disabled}
          onPress={onMoveDown}
        />
        <Button
          testID={`account-edit-${account.id}`}
          kind="secondary"
          wide={isLargeText}
          label={t("mailSettings.common.edit")}
          disabled={disabled}
          onPress={onEdit}
        />
        {needsAttention ? (
          <Button
            testID={`account-reconnect-${account.id}`}
            kind="primary"
            wide={isLargeText}
            label={t("mailSettings.accounts.reconnect")}
            disabled={disabled || isOffline}
            onPress={onReconnect}
          />
        ) : null}
        <Button
          testID={`account-remove-${account.id}`}
          kind="destructive"
          wide={isLargeText}
          label={t("mailSettings.accounts.remove")}
          disabled={disabled || isOffline}
          onPress={onRemove}
        />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  sectionPad: { paddingHorizontal: 16 },
  banner: {
    marginHorizontal: 16,
    padding: 12,
    borderWidth: StyleSheet.hairlineWidth,
    flexDirection: "row",
    alignItems: "center",
    gap: 10,
  },
  centeredText: { textAlign: "center" },
  fieldGroup: { gap: 6 },
  input: {
    minHeight: 48,
    paddingHorizontal: 12,
    paddingVertical: 10,
    borderWidth: StyleSheet.hairlineWidth,
  },
  disclosure: {
    minHeight: 48,
    paddingHorizontal: 12,
    flexDirection: "row",
    alignItems: "center",
    borderWidth: StyleSheet.hairlineWidth,
  },
  accountCard: {
    marginHorizontal: 16,
    padding: 14,
    borderWidth: StyleSheet.hairlineWidth,
  },
  paletteRow: {
    flexDirection: "row",
    flexWrap: "wrap",
    gap: 10,
  },
  swatch: {
    minWidth: 44,
    minHeight: 44,
    borderRadius: 22,
    borderWidth: StyleSheet.hairlineWidth,
    alignItems: "center",
    justifyContent: "center",
  },
  inlineButtons: { flexDirection: "row", gap: 10 },
  wrapButtons: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  stackedButtons: { flexDirection: "column", gap: 8 },
});
