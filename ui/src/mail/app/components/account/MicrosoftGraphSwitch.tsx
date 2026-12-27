import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import * as api from "../../api";
import { listen } from "../../events";
import { MailCallError } from "../../mail_errors";
import type { MicrosoftAccess } from "../../types";
import { getErrorMessage } from "../../lib/utils";
import { localizedOAuthError } from "../../utils/oauthErrors";
import { Button } from "../ui/Button";

type Phase = "offer" | "waiting" | "done";

/**
 * Offers to move a Microsoft 365 account to Graph when its organization has turned off IMAP
 * or SMTP sign-in. Renders nothing for any other account, and changes nothing until accepted.
 */
export function MicrosoftGraphSwitch({ accountId }: { accountId: string }) {
  const { t } = useTranslation();
  const [access, setAccess] = useState<MicrosoftAccess | null>(null);
  const [phase, setPhase] = useState<Phase>("offer");
  const [error, setError] = useState<string | null>(null);
  // The desktop sign-in returns before the browser does; its failure arrives as an event,
  // which may be delivered before or after the state it names.
  const [signInState, setSignInState] = useState<string | null>(null);
  const [failedStates, setFailedStates] = useState<readonly string[]>([]);

  useEffect(() => {
    let cancelled = false;
    api.probeMicrosoftAccess(accountId).then(
      (answer) => {
        if (!cancelled) setAccess(answer);
      },
      (failure) => console.warn("Microsoft 365 access check failed", failure),
    );
    return () => {
      cancelled = true;
    };
  }, [accountId]);

  useEffect(() => {
    if (phase !== "waiting") return;
    let cancelled = false;
    const stops: (() => void)[] = [];
    const keep = (stop: () => void) => {
      if (cancelled) stop();
      else stops.push(stop);
    };
    void listen<{ account_id: string }>("auth-refresh-succeeded", (event) => {
      if (!cancelled && event.payload.account_id === accountId) setPhase("done");
    }).then(keep);
    void listen<{ state: string }>("auth-sign-in-failed", (event) => {
      if (!cancelled) setFailedStates((states) => [...states, event.payload.state]);
    }).then(keep);
    return () => {
      cancelled = true;
      stops.forEach((stop) => stop());
    };
  }, [phase, accountId]);

  useEffect(() => {
    if (phase !== "waiting" || signInState === null || !failedStates.includes(signInState)) return;
    setError(t("onboarding.oauthFailed"));
    setSignInState(null);
    setPhase("offer");
  }, [phase, signInState, failedStates, t]);

  if (!access?.switch_offered) return null;

  async function handleAccept() {
    setError(null);
    setSignInState(null);
    setPhase("waiting");
    try {
      setSignInState(await api.startOAuth2("outlook_graph", accountId));
    } catch (failure) {
      const localized = failure instanceof MailCallError ? localizedOAuthError(failure.code) : null;
      setError(localized ?? getErrorMessage(failure, t("onboarding.oauthFailed")));
      setPhase("offer");
    }
  }

  return (
    <section aria-label={t("graphSwitch.title")} className="mb-4 space-y-2 rounded-lg border border-border bg-card p-3 text-sm">
      {phase === "done" ? (
        <p role="status">{t("graphSwitch.done")}</p>
      ) : (
        <>
          <h3 className="font-semibold">{t("graphSwitch.title")}</h3>
          <p>{t(access.imap === "disabled" ? "graphSwitch.imapDisabled" : "graphSwitch.smtpDisabled")}</p>
          <p className="text-muted-foreground">{t("graphSwitch.consent")}</p>
          <p className="text-muted-foreground">{t("graphSwitch.adminApproval")}</p>
          {error && (
            <p role="alert" className="text-destructive">{error}</p>
          )}
          {phase === "waiting" && <p role="status">{t("graphSwitch.waiting")}</p>}
          <Button variant="primary" onClick={() => void handleAccept()} loading={phase === "waiting"} disabled={phase === "waiting"}>
            {t("graphSwitch.accept")}
          </Button>
        </>
      )}
    </section>
  );
}
