// The fast-alert offer shown right after a password account was added.

import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";

import { ErrorNote } from "../../components/ui/ErrorNote";
import { toIpcError } from "../../lib/tauri";
import { errorDetail, type PlainError } from "../../lib/userFacingError";
import type { AccountAlert, MailAlertsApi } from "../mailAlerts";
import { FastAlertsRow } from "./fast_alerts";

export function FastAlertsOffer({ api, accountId }: { readonly api: MailAlertsApi; readonly accountId: string }) {
  const { t, i18n } = useTranslation();
  const [account, setAccount] = useState<AccountAlert | null>(null);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<{ code: string; detail: string | null } | null>(null);

  const load = useCallback(async () => {
    try {
      const overview = await api.overview();
      setAccount(overview.accounts.find((found) => found.accountId === accountId) ?? null);
    } catch (error) {
      console.warn("[mail] alert status failed", error);
    }
  }, [api, accountId]);

  useEffect(() => void load(), [load]);

  if (!account?.fast) return null;

  const change = async (on: boolean, consentVersion?: number) => {
    setBusy(true);
    setProblem(null);
    try {
      const refused = (await api.setFast(accountId, on, consentVersion)).problem;
      if (refused) setProblem({ code: refused, detail: i18n.exists(`mailAlerts.problem.${refused}`) ? null : refused });
    } catch (error) {
      setProblem({ code: toIpcError(error).code, detail: errorDetail(error) });
    }
    await load();
    setBusy(false);
  };

  const problemError: PlainError | null = problem
    ? {
        text: t([`mailAlerts.problem.${problem.code}`, "mailAlerts.problem.other"]),
        detail: problem.detail,
      }
    : null;

  return (
    <div className="mb-4 space-y-2 text-sm">
      <FastAlertsRow account={account} disabled={busy} onSwitch={(on, version) => void change(on, version)} />
      <ErrorNote error={problemError} />
    </div>
  );
}
