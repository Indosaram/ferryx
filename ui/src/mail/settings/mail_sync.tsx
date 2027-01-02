// End-to-end encrypted sync of mail decisions between the owner's devices.

import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";

import { ErrorNote } from "../../components/ui/ErrorNote";
import { errorDetail, type PlainError } from "../../lib/userFacingError";
import { useConfirm } from "../app/components/ui/ConfirmDialog";
import { Button } from "../common/ui/button";
import { Input } from "../common/ui/input";
import { mailSyncApi, MailSyncError, scanRecoveryCode, type MailSyncRecovery, type MailSyncStatus } from "../mailSync";
import { getMailTransport } from "../shellTransport";
import type { PaneDefinition } from "./models";
import { PaneShell, SectionCard } from "./shell";

export function MailSyncPane({ pane }: { readonly pane: PaneDefinition }) {
  const { t, i18n } = useTranslation();
  const confirm = useConfirm();
  const [transport] = useState(getMailTransport);
  const [api] = useState(() => mailSyncApi(transport));
  const [status, setStatus] = useState<MailSyncStatus | null>(null);
  const [recovery, setRecovery] = useState<MailSyncRecovery | null>(null);
  const [code, setCode] = useState("");
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<{ code: string; detail: string | null } | null>(null);

  const explain = (failureCode: string, detail: string | null): PlainError => {
    const key = `mailSettings.sync.errors.${failureCode}`;
    if (i18n.exists(key)) return { text: t(key), detail: null };
    return { text: t("mailSettings.sync.errors.other"), detail: detail ?? failureCode };
  };

  const run = useCallback(async (work: () => Promise<void>) => {
    setBusy(true);
    setProblem(null);
    try {
      await work();
    } catch (error) {
      console.warn("[mail] decision sync failed", error);
      setProblem({
        code: error instanceof MailSyncError ? error.code : "MAIL_FAILED",
        detail: errorDetail(error),
      });
    } finally {
      setBusy(false);
    }
  }, []);

  const load = useCallback(() => run(async () => setStatus(await api.status())), [api, run]);
  useEffect(() => {
    void load();
  }, [load]);

  const step = (work: () => Promise<MailSyncStatus>) =>
    void run(async () => {
      setRecovery(null);
      try {
        setStatus(await work());
      } catch (error) {
        // Another device may have created or replaced the key meanwhile.
        setStatus(await api.status());
        throw error;
      }
    });
  const join = (value: string) =>
    step(async () => {
      const next = await api.join(value);
      setCode("");
      return next;
    });
  const scan = () =>
    void run(async () => {
      const scanned = await scanRecoveryCode(t("common.cancel"));
      if (scanned === null) return;
      setStatus(await api.join(scanned));
    });
  const reset = async () => {
    const confirmed = await confirm({
      title: t("mailSettings.sync.resetTitle"),
      message: t("mailSettings.sync.resetMessage"),
      confirmLabel: t("mailSettings.sync.reset"),
      danger: true,
    });
    if (confirmed) step(api.reset);
  };

  const failure = problem ? explain(problem.code, problem.detail) : status?.error ? explain(status.error, null) : null;
  return (
    <PaneShell pane={pane}>
      <SectionCard title={t("mailSettings.sync.title")} description={t("mailSettings.sync.description")} padded>
        <div className="space-y-4" data-testid="mail-sync">
          <p className="text-sm font-medium">
            {status ? t(`mailSettings.sync.state.${status.state}`) : t("mailSettings.sync.loading")}
          </p>
          <ErrorNote error={failure} className="text-sm" />
          {!status && problem ? (
            <Button type="button" variant="outline" disabled={busy} onClick={() => void load()}>
              {t("mailSettings.common.retry")}
            </Button>
          ) : null}
          {status?.state === "notSetUp" ? (
            <Button type="button" disabled={busy} onClick={() => step(api.create)}>
              {t("mailSettings.sync.create")}
            </Button>
          ) : null}
          {status?.state === "needsKey" ? (
            <form
              className="space-y-2"
              onSubmit={(event) => {
                event.preventDefault();
                join(code.trim());
              }}
            >
              <label className="block text-sm text-muted-foreground" htmlFor="mail-sync-code">
                {t("mailSettings.sync.enterCode")}
              </label>
              <Input
                id="mail-sync-code"
                value={code}
                autoComplete="off"
                autoCapitalize="characters"
                spellCheck={false}
                onChange={(event) => setCode(event.target.value)}
              />
              <div className="flex flex-wrap gap-2">
                <Button type="submit" disabled={busy || !code.trim()}>
                  {t("mailSettings.sync.join")}
                </Button>
                {transport.kind === "mobile" ? (
                  <Button type="button" variant="outline" disabled={busy} onClick={scan}>
                    {t("mailSettings.sync.scan")}
                  </Button>
                ) : null}
              </div>
              <p className="text-xs text-muted-foreground">{t("mailSettings.sync.lostKey")}</p>
            </form>
          ) : null}
          {status?.state === "on" ? (
            <>
              <p className="text-sm text-muted-foreground">
                {status.lastSyncedAt > 0
                  ? t("mailSettings.sync.lastSynced", {
                      time: new Date(status.lastSyncedAt).toLocaleString(i18n.language),
                    })
                  : t("mailSettings.sync.neverSynced")}
              </p>
              <div className="flex flex-wrap gap-2">
                <Button type="button" disabled={busy} onClick={() => step(api.syncNow)}>
                  {t("mailSettings.sync.syncNow")}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  disabled={busy}
                  onClick={() => (recovery ? setRecovery(null) : void run(async () => setRecovery(await api.recovery())))}
                >
                  {t(recovery ? "mailSettings.sync.hideCode" : "mailSettings.sync.showCode")}
                </Button>
                <Button type="button" variant="outline" disabled={busy} onClick={() => step(api.disable)}>
                  {t("mailSettings.sync.turnOff")}
                </Button>
              </div>
              {recovery ? (
                <div className="space-y-2">
                  <p className="text-sm text-muted-foreground">{t("mailSettings.sync.codeHint")}</p>
                  <code className="block select-all break-all rounded-md bg-muted p-3 text-sm">{recovery.code}</code>
                  <img
                    className="size-56 rounded-md bg-white"
                    alt={t("mailSettings.sync.qrAlt")}
                    src={`data:image/svg+xml;utf8,${encodeURIComponent(recovery.qrSvg)}`}
                  />
                </div>
              ) : null}
            </>
          ) : null}
          {status?.state === "needsKey" || status?.state === "on" ? (
            <Button type="button" variant="ghost" className="text-destructive" disabled={busy} onClick={() => void reset()}>
              {t("mailSettings.sync.reset")}
            </Button>
          ) : null}
        </div>
      </SectionCard>
    </PaneShell>
  );
}
