// Alerts of this phone's mail accounts: how each account's new mail reaches the phone and what
// the alert shows. Capability: only the phone's own transport offers `alerts`.

import { useCallback, useContext, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";

import { ErrorNote } from "../../components/ui/ErrorNote";
import { toIpcError } from "../../lib/tauri";
import { errorDetail, type PlainError } from "../../lib/userFacingError";
import { Button } from "../common/ui/button";
import { AlertComputerContext } from "../alertComputer";
import {
  type AccountAlert,
  type AlertDelivery,
  type AlertMode,
  type AlertOverview,
  type AlertPreview,
  type MailAlertsApi,
} from "../mailAlerts";
import { FastAlertsRow } from "./fast_alerts";
import type { PaneDefinition } from "./models";
import { PaneShell, SectionCard } from "./shell";

const MODES: readonly AlertMode[] = ["off", "all", "people"];
const PREVIEWS: readonly AlertPreview[] = ["sender_subject", "sender_only", "generic"];
const SELECT_CLASS = "min-h-11 min-w-0 rounded-md border border-border bg-background px-2 text-sm";
/** Codes with their own explanation; every other one is shown as it is. */
const PROBLEMS = new Set([
  "MAIL_WATCH_OTHER_DEVICE",
  "MAIL_WATCH_UNCONFIGURED",
  "MAIL_WATCH_LOGIN_REVOKED",
  "MAIL_WATCH_FORBIDDEN",
  "NOT_REGISTERED",
  "RELAY_UNREACHABLE",
  "SERVER_WATCH_ACTIVE",
  "WATCH_DELETION_PENDING",
  "MAIL_SEAL_KEY_MISSING",
  "MAIL_ACCOUNT_NOT_READY",
  "MAIL_WATCHER_UNSUPPORTED",
  "MAIL_WATCH_KEY_MISSING",
  "MAIL_WATCH_KEY_INVALID",
  "MAIL_WATCH_UNSUPPORTED",
  "MAIL_WATCH_CONSENT",
  "PROVIDER_UNCONFIRMED",
  "PROVIDER_REFUSED",
  "PORT_NOT_ALLOWED",
  "ADDRESS_NOT_ALLOWED",
  "MAIL_WATCH_DISABLED",
  "MAIL_WATCH_UNAVAILABLE",
  "MAIL_WATCH_FULL",
]);
/** The relay or Google still needs the phone to prove the Gmail address. */
const NEEDS_GOOGLE = new Set(["MAIL_WATCH_GOOGLE_SIGN_IN", "MISSING_GOOGLE_TOKEN"]);
const NEEDS_GRAPH = "MAIL_ALERTS_REAUTH_REQUIRED";

const nonce = () => crypto.randomUUID().replace(/-/g, "");

export function MailAlertsPane({ pane, api }: { readonly pane: PaneDefinition; readonly api: MailAlertsApi }) {
  const { t, i18n } = useTranslation();
  const computer = useContext(AlertComputerContext);
  const [overview, setOverview] = useState<AlertOverview | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const [delivery, setDelivery] = useState<AlertDelivery | null>(null);
  const [attention, setAttention] = useState<readonly string[]>([]);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<{ accountId: string; code: string; detail: string | null } | null>(null);
  const sequenceRef = useRef(0);
  // One automatic restore per account and computer while this pane is open.
  const restoredRef = useRef(new Set<string>());

  const load = useCallback(async () => {
    const sequence = ++sequenceRef.current;
    try {
      const next = await api.overview();
      if (sequence !== sequenceRef.current) return;
      setOverview(next);
      setLoadFailed(false);
      // After the overview, which first follows settings another device changed. Either of these
      // failing only leaves its own notice out.
      const unknown = (error: unknown) => {
        console.warn("[mail] alert delivery status failed", error);
        return null;
      };
      const [delivered, waiting] = await Promise.all([
        api.delivery().catch(unknown),
        api.attention().catch(unknown),
      ]);
      if (sequence !== sequenceRef.current) return;
      setDelivery(delivered);
      setAttention(waiting ?? []);
    } catch (error) {
      console.warn("[mail] alert status failed", error);
      if (sequence === sequenceRef.current) setLoadFailed(true);
    }
  }, [api]);

  useEffect(() => {
    void load();
    // Returning from the system settings or a sign-in page changes what is true.
    const onVisible = () => {
      if (document.visibilityState === "visible") void load();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      sequenceRef.current += 1;
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [load]);

  const run = async (accountId: string, work: () => Promise<string | null>) => {
    setBusy(true);
    setProblem(null);
    try {
      const code = await work();
      if (code) setProblem({ accountId, code, detail: PROBLEMS.has(code) ? null : code });
    } catch (error) {
      setProblem({ accountId, code: toIpcError(error).code, detail: errorDetail(error) });
    }
    await load();
    setBusy(false);
  };

  /** Runs on the computer in front of the user; returns the refusal code. */
  const watchFromComputer = async (account: AccountAlert, interactive = true): Promise<string | null> => {
    if (!computer) return null;
    restoredRef.current.add(`${account.accountId} ${computer.key}`);
    let request;
    try {
      request = await api.hostSelect(account.accountId);
    } catch (error) {
      if (!NEEDS_GOOGLE.has(toIpcError(error).code)) throw error;
      // No sign-in page opens by itself; the account stays pending and its button asks.
      if (!interactive) return null;
      request = await api.hostSelect(account.accountId, await api.googleIdToken(nonce()));
    }
    let refused: string | null;
    try {
      refused = await computer.watcher.watch(request);
    } catch (error) {
      await api.hostRemove(account.accountId);
      throw error;
    }
    if (refused) {
      await api.hostRemove(account.accountId);
      return refused;
    }
    await api.setComputer(account.accountId, { key: computer.key, label: computer.label });
    return null;
  };

  // The computer an account chose is connected again and does not watch it yet.
  useEffect(() => {
    if (busy || !computer) return;
    const waiting = overview?.accounts.find((account) =>
      account.mode !== "off" && account.computer?.key === computer.key && account.computer.handle === null &&
      !restoredRef.current.has(`${account.accountId} ${computer.key}`));
    if (waiting) void run(waiting.accountId, () => watchFromComputer(waiting, false));
  });

  const stopComputer = async (account: AccountAlert): Promise<string | null> => {
    const handle = account.computer?.handle;
    if (handle && computer && computer.key === account.computer?.key) await revokeOnComputer(handle);
    await api.hostRemove(account.accountId);
    await api.setComputer(account.accountId, null);
    return null;
  };

  // The relay forgets the capability either way, so an unreachable computer only logs.
  const revokeOnComputer = async (handle: string) => {
    try {
      await computer?.watcher.unwatch(handle);
    } catch (error) {
      console.warn("[mail] the computer was not told to stop watching", error);
    }
  };

  const save = (account: AccountAlert, mode: AlertMode, preview: AlertPreview) =>
    run(account.accountId, async () => {
      const set = (token?: string) => api.set(account.accountId, mode, preview, t("mailAlerts.newMail"), token);
      let change = await set();
      if (change.problem === NEEDS_GRAPH) {
        await api.graphConsent(account.accountId);
        change = await set();
      } else if (change.problem && NEEDS_GOOGLE.has(change.problem)) {
        change = await set(await api.googleIdToken(nonce()));
      }
      const chosen = account.computer;
      if (mode === "off") {
        if (change.revokedHandle && chosen && computer?.key === chosen.key) await revokeOnComputer(change.revokedHandle);
      } else if (account.mode === "off" && chosen && computer?.key === chosen.key) {
        return watchFromComputer(account);
      }
      return change.problem;
    });

  const switchFast = (account: AccountAlert, on: boolean, consentVersion?: number) =>
    run(account.accountId, async () => {
      const change = await api.setFast(account.accountId, on, consentVersion);
      // The relay already forgot the computer's capability; this stops it watching.
      if (change.revokedHandle && computer?.key === account.computer?.key) await revokeOnComputer(change.revokedHandle);
      return change.problem;
    });

  const systemAction = (work: () => Promise<void>) => run("", async () => {
    await work();
    return null;
  });

  if (!overview) {
    return (
      <PaneShell pane={pane}>
        {loadFailed ? (
          <div role="alert" className="flex flex-col items-start gap-2 text-sm">
            <p>{t("mailAlerts.loadFailed")}</p>
            <Button type="button" variant="outline" onClick={() => void load()}>{t("mailAlerts.retry")}</Button>
          </div>
        ) : (
          <p role="status" className="text-sm text-muted-foreground">{t("mailAlerts.loading")}</p>
        )}
      </PaneShell>
    );
  }

  const failureError = (item: { code: string; detail: string | null }): PlainError => ({
    text: PROBLEMS.has(item.code)
      ? t(`mailAlerts.problem.${item.code}`, { computer: computer?.label ?? "" })
      : t("mailAlerts.problem.other"),
    detail: item.detail,
  });

  const emailsOf = (ids: readonly string[]) =>
    overview.accounts.filter((account) => account.mode !== "off" && ids.includes(account.accountId))
      .map((account) => account.email).join(", ");
  const downgraded = delivery?.bestEffort ? emailsOf(delivery.accountIds) : "";
  const waitingForUser = emailsOf(attention);

  return (
    <PaneShell pane={pane}>
      <div className="space-y-6" data-mail-pane="alerts">
        {overview.permission === false ? (
          <div data-testid="mail-alerts-permission" className="space-y-2 rounded-xl border border-border/60 bg-card/60 p-4 text-sm">
            <p>{t(`mailAlerts.permission.${overview.platform === "ios" ? "ios" : "android"}`)}</p>
            <div className="flex flex-wrap gap-2">
              <Button type="button" disabled={busy} onClick={() => void systemAction(() => api.requestPermission())}>
                {t("mailAlerts.permission.allow")}
              </Button>
              <Button type="button" variant="outline" disabled={busy} onClick={() => void systemAction(() => api.openSettings("notifications"))}>
                {t("mailAlerts.permission.open")}
              </Button>
            </div>
          </div>
        ) : null}
        {downgraded ? (
          <p data-testid="mail-alerts-downgraded" className="rounded-xl border border-border/60 bg-card/60 p-4 text-sm">
            {t("mailAlerts.delivery.downgraded", { accounts: downgraded })}
          </p>
        ) : null}
        {waitingForUser ? (
          <p data-testid="mail-alerts-attention" role="status" className="rounded-xl border border-border/60 bg-card/60 p-4 text-sm">
            {t("mailAlerts.delivery.attention", { accounts: waitingForUser })}
          </p>
        ) : null}
        {overview.removedPending ? <p className="text-xs leading-5 text-muted-foreground">{t("mailAlerts.removalPending")}</p> : null}
        {problem && !problem.accountId ? <ErrorNote error={failureError(problem)} className="text-sm" /> : null}
        {overview.accounts.length === 0 ? <p className="text-sm text-muted-foreground">{t("mailAlerts.noAccounts")}</p> : null}
        {overview.accounts.map((account) => {
          const chosen = account.computer;
          const watching = chosen?.handle != null;
          const oauth = account.provider === "gmail" || account.provider === "outlook";
          const canSetUp = oauth && account.mode !== "off" && !watching &&
            (account.reason === "notSetUp" || account.reason === "needsSignIn" || account.reason === "notRegistered" || account.reason === "otherDevice");
          const checked = account.lastChecked === null
            ? t("mailAlerts.neverChecked")
            : t("mailAlerts.lastChecked", { time: new Date(account.lastChecked * 1000).toLocaleString(i18n.language) });
          return (
            <SectionCard key={account.accountId} title={account.email} padded>
              <div className="space-y-3 text-sm" data-testid={`mail-alerts-${account.accountId}`}>
                <div>
                  <p data-testid="mail-alerts-state" className="font-medium">
                    {t(`mailAlerts.state.${account.state}`, { computer: chosen?.label ?? "" })}
                  </p>
                  {account.reason ? (
                    <p data-testid="mail-alerts-reason" className="text-xs leading-5 text-muted-foreground">
                      {t(`mailAlerts.reason.${account.reason}`, { computer: chosen?.label ?? "" })}
                    </p>
                  ) : null}
                  <p className="text-xs leading-5 text-muted-foreground">{checked}</p>
                  {chosen && !watching && account.mode !== "off" && account.reason !== "computerPending" && computer?.key !== chosen.key ? (
                    <p data-testid="mail-alerts-pending" className="text-xs leading-5 text-muted-foreground">
                      {t("mailAlerts.reason.computerPending", { computer: chosen.label })}
                    </p>
                  ) : null}
                  {account.removalPending ? <p className="text-xs leading-5 text-muted-foreground">{t("mailAlerts.removalPending")}</p> : null}
                </div>
                <FastAlertsRow account={account} disabled={busy} onSwitch={(on, version) => void switchFast(account, on, version)} />
                <label className="flex flex-wrap items-center justify-between gap-2">
                  <span>{t("mailAlerts.mode.label")}</span>
                  <select
                    className={SELECT_CLASS}
                    aria-label={t("mailAlerts.mode.label")}
                    value={account.mode}
                    disabled={busy}
                    onChange={(event) => void save(account, event.target.value as AlertMode, account.preview)}
                  >
                    {MODES.map((mode) => <option key={mode} value={mode}>{t(`mailAlerts.mode.${mode}`)}</option>)}
                  </select>
                </label>
                <label className="flex flex-wrap items-center justify-between gap-2">
                  <span>{t("mailAlerts.preview.label")}</span>
                  <select
                    className={SELECT_CLASS}
                    aria-label={t("mailAlerts.preview.label")}
                    value={account.preview}
                    disabled={busy || account.mode === "off"}
                    onChange={(event) => void save(account, account.mode, event.target.value as AlertPreview)}
                  >
                    {PREVIEWS.map((preview) => <option key={preview} value={preview}>{t(`mailAlerts.preview.${preview}`)}</option>)}
                  </select>
                </label>
                {overview.platform === "ios" && account.mode === "people" && (oauth || watching) ? (
                  <p data-testid="mail-alerts-ios-people" className="text-xs leading-5 text-muted-foreground">
                    {t(overview.filtering ? "mailAlerts.iosPeople.filtered" : "mailAlerts.iosPeople.plain")}
                  </p>
                ) : null}
                {overview.platform === "ios" && account.mode === "people" && account.fast?.on ? (
                  <p data-testid="mail-alerts-ios-people-fast" className="text-xs leading-5 text-muted-foreground">
                    {t("mailAlerts.iosPeople.fast")}
                  </p>
                ) : null}
                <div className="flex flex-wrap gap-2">
                  {canSetUp ? (
                    <Button type="button" variant="outline" disabled={busy} onClick={() => void save(account, account.mode, account.preview)}>
                      {t("mailAlerts.setUp")}
                    </Button>
                  ) : null}
                  {computer && account.mode !== "off" && !watching && !account.fast?.on ? (
                    <Button type="button" variant="outline" disabled={busy} onClick={() => void run(account.accountId, () => watchFromComputer(account))}>
                      {t("mailAlerts.computer.use", { computer: computer.label })}
                    </Button>
                  ) : null}
                  {chosen && account.mode !== "off" ? (
                    <Button type="button" variant="ghost" disabled={busy} onClick={() => void run(account.accountId, () => stopComputer(account))}>
                      {t("mailAlerts.computer.stop", { computer: chosen.label })}
                    </Button>
                  ) : null}
                </div>
                {problem?.accountId === account.accountId ? (
                  <ErrorNote error={failureError(problem)} />
                ) : null}
              </div>
            </SectionCard>
          );
        })}
        {overview.platform !== "other" ? (
          <Button type="button" variant="link" disabled={busy} onClick={() => void systemAction(() => api.openSettings("battery"))}>
            {t(`mailAlerts.battery.${overview.platform}`)}
          </Button>
        ) : null}
      </div>
    </PaneShell>
  );
}
