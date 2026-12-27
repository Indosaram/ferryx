// The fast-alert offer shown right after a password account was added.

import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";

import { toIpcError } from "../../lib/tauri";
import type { AccountAlert, MailAlertsApi } from "../mailAlerts";
import { FastAlertsRow } from "./fast_alerts";

export function FastAlertsOffer({ api, accountId }: { readonly api: MailAlertsApi; readonly accountId: string }) {
  const { t } = useTranslation();
  const [account, setAccount] = useState<AccountAlert | null>(null);
  const [busy, setBusy] = useState(false);
  const [code, setCode] = useState<string | null>(null);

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
    setCode(null);
    try {
      setCode((await api.setFast(accountId, on, consentVersion)).problem);
    } catch (error) {
      setCode(toIpcError(error).code);
    }
    await load();
    setBusy(false);
  };

  return (
    <div className="mb-4 space-y-2 text-sm">
      <FastAlertsRow account={account} disabled={busy} onSwitch={(on, version) => void change(on, version)} />
      {code ? (
        <p role="alert" className="text-xs text-destructive">
          {t([`mailAlerts.problem.${code}`, "mailAlerts.problem.other"], { code })}
        </p>
      ) : null}
    </div>
  );
}
