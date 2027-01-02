import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";

import { getDefaultMailStatus, makeDefaultMail, type DefaultBrowserStatus } from "../../lib/browserTauri";
import { ErrorNote } from "../../components/ui/ErrorNote";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../app/i18n/language";
import { Button } from "../common/ui/button";
import { SectionCard } from "./shell";

/** Desktop only: whether Ferryx opens `mailto:` links, and the action to make it do so. */
export function DefaultMailApp() {
  const { t } = useTranslation();
  const [status, setStatus] = useState<DefaultBrowserStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const [openedSettings, setOpenedSettings] = useState(false);

  const refresh = useCallback(
    () => getDefaultMailStatus().then(setStatus, (failure: unknown) =>
      setError(plainError(failure, tr("Couldn't check the default mail app.", "기본 메일 앱을 확인하지 못했습니다.")))),
    [],
  );

  // The user may change the default in the OS settings and come back.
  useEffect(() => {
    void refresh();
    const onFocus = () => void refresh();
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [refresh]);

  if (status?.state === "unsupported") return null;

  const makeDefault = () => {
    setBusy(true);
    setError(null);
    setOpenedSettings(false);
    void makeDefaultMail()
      .then(
        (outcome) => {
          setOpenedSettings(outcome.outcome === "openedSystemSettings");
          return refresh();
        },
        (failure: unknown) =>
          setError(plainError(failure, tr("Couldn't make Ferryx the default mail app.", "Ferryx를 기본 메일 앱으로 설정하지 못했습니다."))),
      )
      .finally(() => setBusy(false));
  };

  const isDefault = status?.state === "default";
  const state = !status
    ? t("mailSettings.defaultApp.checking")
    : isDefault
      ? t("mailSettings.defaultApp.isDefault")
      : t("mailSettings.defaultApp.notDefault");

  return (
    <SectionCard
      className="mt-6"
      title={t("mailSettings.defaultApp.title")}
      description={t("mailSettings.defaultApp.description")}
      padded
      action={
        status && !isDefault ? (
          <Button type="button" size="sm" variant="outline" disabled={busy} onClick={makeDefault} data-testid="default-mail-action">
            {t("mailSettings.defaultApp.makeDefault")}
          </Button>
        ) : null
      }
    >
      <p className="text-sm text-foreground" data-testid="default-mail-status">{state}</p>
      {openedSettings && !isDefault ? (
        <p className="mt-1 text-sm text-muted-foreground">{t("mailSettings.defaultApp.chooseInSettings")}</p>
      ) : null}
      <ErrorNote error={error} className="mt-3" />
    </SectionCard>
  );
}
