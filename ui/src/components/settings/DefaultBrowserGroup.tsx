import { useCallback, useEffect, useState } from "react";

import {
  getDefaultBrowserStatus,
  makeDefaultBrowser,
  type DefaultBrowserStatus,
} from "../../lib/browserTauri";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { ErrorNote } from "../ui/ErrorNote";
import { MicroButton, SettingRow, SettingsGroup } from "./primitives";

function describe(status: DefaultBrowserStatus | null, note: string | null): string {
  if (note) return note;
  if (!status) return "Checking...";
  if (status.state === "default") return "Ferryx is your default browser. Links from other apps open in a Ferryx tab.";
  if (status.state === "notDefault") {
    // The host names only browsers it recognizes; anything else is "another app", never a raw id.
    const current = status.current?.trim() || "another app";
    return `Links from other apps open in ${current}. Make Ferryx the default to open them in a Ferryx tab.`;
  }
  return "Make Ferryx the default browser so links from other apps open in a Ferryx tab.";
}

/** "Default browser" row: whether Ferryx handles http(s) links, and the button that asks the OS. */
export function DefaultBrowserGroup() {
  const [status, setStatus] = useState<DefaultBrowserStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const [note, setNote] = useState<string | null>(null);

  const refresh = useCallback(() => {
    return getDefaultBrowserStatus().then(setStatus, (failure: unknown) =>
      setError(plainError(failure, tr("Couldn't check the default browser.", "기본 브라우저 상태를 확인하지 못했습니다."))),
    );
  }, []);

  useEffect(() => {
    let cancelled = false;
    void getDefaultBrowserStatus().then(
      (next) => {
        if (!cancelled) setStatus(next);
      },
      (failure: unknown) => {
        if (!cancelled) {
          setError(plainError(failure, tr("Couldn't check the default browser.", "기본 브라우저 상태를 확인하지 못했습니다.")));
        }
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  if (status?.state === "unsupported") return null;

  const makeDefault = () => {
    setBusy(true);
    setError(null);
    setNote(null);
    void makeDefaultBrowser()
      .then((outcome) => {
        if (outcome.outcome === "openedSystemSettings") {
          setNote("Choose Ferryx as the web browser in the system settings that just opened.");
        }
        return refresh();
      }, (failure: unknown) =>
        setError(plainError(failure, tr("Couldn't make Ferryx the default browser.", "Ferryx를 기본 브라우저로 설정하지 못했습니다."))),
      )
      .finally(() => setBusy(false));
  };

  const isDefault = status?.state === "default";
  return (
    <SettingsGroup title="Default Browser">
      <SettingRow label="Default browser" description={describe(status, note)}>
        <div className="flex flex-col items-end gap-1">
          <span className="text-[13px] text-muted-foreground" data-testid="default-browser-status">
            {!status ? "..." : isDefault ? "Default" : "Not default"}
          </span>
          {isDefault ? null : (
            <MicroButton
              type="button"
              variant="outline"
              disabled={busy || !status}
              onClick={makeDefault}
              data-testid="default-browser-action"
            >
              {busy ? "Asking..." : "Make Ferryx the default browser"}
            </MicroButton>
          )}
          {error ? (
            <ErrorNote error={error} className="text-[13px]" />
          ) : null}
        </div>
      </SettingRow>
    </SettingsGroup>
  );
}
