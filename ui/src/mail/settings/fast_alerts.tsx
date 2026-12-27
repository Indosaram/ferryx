// The fast-alert switch of one password IMAP or POP3 account and its consent screen, shown in the
// alert settings and offered after an account is added.

import { useState } from "react";
import { useTranslation } from "react-i18next";

import { Button } from "../common/ui/button";
import { PROVIDER_SETUP_GUIDES, type ProviderId } from "../common/mail/mail_onboarding_config";
import type { AccountAlert } from "../mailAlerts";

const GUIDE_DOMAINS: readonly (readonly [string, ProviderId])[] = [
  ["naver.com", "naver"],
  ["daum.net", "daum"],
  ["kakao.com", "kakao"],
  ["yahoo.com", "yahoo"],
  ["me.com", "icloud"],
];

export function guideOfServer(server: string) {
  const host = server.toLowerCase();
  const match = GUIDE_DOMAINS.find(([domain]) => host === domain || host.endsWith(`.${domain}`));
  return match ? PROVIDER_SETUP_GUIDES[match[1]] : undefined;
}

export function FastAlertsRow({ account, disabled, onSwitch }: {
  readonly account: AccountAlert;
  readonly disabled: boolean;
  /** `consentVersion` is present when the user agreed on the consent screen. */
  readonly onSwitch: (on: boolean, consentVersion?: number) => void;
}) {
  const { t } = useTranslation();
  const [asking, setAsking] = useState(false);
  const fast = account.fast;
  if (!fast) return null;
  const guide = guideOfServer(fast.server);
  const pace = t(fast.slow ? "mailAlerts.fast.slow" : "mailAlerts.fast.quick");
  const blocked = !fast.on && (fast.unavailable !== null || account.mode === "off");
  return (
    <div className="space-y-2" data-testid={`mail-alerts-fast-${account.accountId}`}>
      <label className="flex flex-wrap items-center justify-between gap-2">
        <span>{t("mailAlerts.fast.label")}</span>
        <input
          type="checkbox"
          role="switch"
          className="h-6 w-6"
          aria-label={t("mailAlerts.fast.label")}
          checked={fast.on}
          disabled={disabled || blocked}
          onChange={() => (fast.on ? onSwitch(false) : setAsking(true))}
        />
      </label>
      {fast.unavailable ? (
        <p data-testid="mail-alerts-fast-unavailable" className="text-xs leading-5 text-muted-foreground">
          {t(`mailAlerts.problem.${fast.unavailable}`)}
        </p>
      ) : (
        <p className="text-xs leading-5 text-muted-foreground">{pace}</p>
      )}
      {asking && !fast.on ? (
        <section
          data-testid="mail-alerts-fast-consent"
          aria-label={t("mailAlerts.fast.consent.title")}
          className="space-y-2 rounded-xl border border-border/60 bg-card/60 p-4"
        >
          <p className="font-medium">{t("mailAlerts.fast.consent.title")}</p>
          <ul className="list-disc space-y-1 pl-5 text-xs leading-5">
            <li>{t("mailAlerts.fast.consent.stored")}</li>
            <li>{t("mailAlerts.fast.consent.notRead")}</li>
            <li>{t("mailAlerts.fast.consent.breach")}</li>
            <li>{t("mailAlerts.fast.consent.off")}</li>
            <li>{pace}</li>
          </ul>
          <p className="text-xs leading-5">{t("mailAlerts.fast.consent.appPassword")}</p>
          {guide ? (
            <div className="text-xs leading-5 text-muted-foreground">
              <p>{t(guide.titleKey, guide.titleFallback)}</p>
              <ol className="list-decimal pl-5">
                {guide.steps.map(([key, fallback]) => <li key={key}>{t(key, fallback)}</li>)}
              </ol>
            </div>
          ) : null}
          <div className="flex flex-wrap gap-2">
            <Button
              type="button"
              disabled={disabled}
              onClick={() => {
                setAsking(false);
                onSwitch(true, fast.consentVersion);
              }}
            >
              {t("mailAlerts.fast.consent.agree")}
            </Button>
            <Button type="button" variant="ghost" onClick={() => setAsking(false)}>
              {t("mailAlerts.fast.consent.cancel")}
            </Button>
          </div>
        </section>
      ) : null}
    </div>
  );
}
