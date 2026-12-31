import { useCallback, useEffect, useState } from "react";

import {
  describeGrantTarget,
  describeScopes,
  getBrowserAgentOverview,
  grantRisk,
  onBrowserAgentApprovals,
  revokeBrowserAgent,
  setBrowserAgentSettings,
  type BrowserAgentOverview,
} from "../../lib/browserAgent";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { ErrorNote } from "../ui/ErrorNote";
import { Switch } from "../ui/switch";
import { MicroButton, SettingRow, SettingsGroup } from "./primitives";
import { BrowserMcpRegistrationSection } from "./BrowserMcpRegistrationSection";

/** Settings > Browser > Agent access: paired controllers, their site grants, and revocation. */
export function BrowserAgentAccessGroup() {
  const [overview, setOverview] = useState<BrowserAgentOverview | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  const refresh = useCallback(
    () =>
      getBrowserAgentOverview().then(setOverview, (failure: unknown) =>
        setError(plainError(failure, tr("Couldn't load agent access settings.", "에이전트 접근 설정을 불러오지 못했습니다."))),
      ),
    [],
  );

  useEffect(() => {
    const unlisten = onBrowserAgentApprovals(() => void refresh());
    void refresh();
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, [refresh]);

  const run = (action: () => Promise<unknown>, lead: string) => {
    setBusy(true);
    setError(null);
    void action()
      .then(refresh, (failure: unknown) => setError(plainError(failure, lead)))
      .finally(() => setBusy(false));
  };

  const controllers = overview?.controllers.filter((controller) => !controller.revoked) ?? [];
  return (
    <SettingsGroup title="Agent access">
      <SettingRow
        label="Require paired agents"
        description="Browser commands from agents and scripts must come from a controller you allowed. Pair one with `ferryx browser controllers pair --name <label>` and approve the card that appears."
      >
        <Switch
          aria-label="Require paired agents"
          checked={overview?.settings.requirePairing ?? true}
          disabled={busy || overview === null}
          onCheckedChange={(checked) =>
            run(
              () => setBrowserAgentSettings({ requirePairing: checked }),
              tr("Couldn't update agent pairing setting.", "에이전트 페어링 설정을 변경하지 못했습니다."),
            )
          }
        />
      </SettingRow>
      {controllers.length === 0 ? (
        <p className="px-3 py-2 text-[13px] text-muted-foreground" data-testid="browser-agent-none">
          No agents are paired.
        </p>
      ) : (
        controllers.map((controller) => (
          <div key={controller.id} className="border-t border-border px-3 py-2" data-testid="browser-agent-controller">
            <div className="flex items-center justify-between gap-2">
              <span className="truncate text-[14px] font-medium">{controller.label}</span>
              <MicroButton
                type="button"
                variant="outline"
                disabled={busy}
                onClick={() =>
                  run(
                    () => revokeBrowserAgent(controller.id),
                    tr("Couldn't remove that agent.", "해당 에이전트를 제거하지 못했습니다."),
                  )
                }
                aria-label={`Remove ${controller.label}`}
              >
                Remove
              </MicroButton>
            </div>
            {controller.grants.length === 0 ? (
              <p className="mt-1 text-[13px] text-muted-foreground">No sites allowed.</p>
            ) : (
              <ul className="mt-1 space-y-1">
                {controller.grants.map((grant) => {
                  const risk = grantRisk(grant.breadth, grant.scopes);
                  const target = describeGrantTarget(grant.origin, grant.breadth);
                  return (
                    <li
                      key={grant.origin}
                      data-testid="browser-agent-grant"
                      data-risk={risk}
                      className={`flex items-center justify-between gap-2 text-[13px] ${
                        risk === "evalAll" ? "rounded border border-destructive bg-destructive/10 px-1.5 py-1" : ""
                      }`}
                    >
                      <span className="min-w-0 break-words" title={grant.origin}>
                        {grant.breadth === "allSites" ? (
                          <span className="mr-1 rounded bg-status-warning-container px-1 text-[12px] font-semibold text-status-warning-on">All sites</span>
                        ) : grant.breadth === "domain" ? (
                          <span className="mr-1 rounded bg-status-warning-container px-1 text-[12px] font-semibold text-status-warning-on">Domain</span>
                        ) : null}
                        {target}
                        <span className="text-muted-foreground">
                          {" "}
                          ({describeScopes(grant.scopes)}
                          {grant.persistent ? ", kept" : ", this session"})
                        </span>
                        {risk === "evalAll" ? (
                          <span role="note" className="block text-[13px] font-medium text-destructive">
                            Can run scripts on every website you open. Saved passwords are blocked everywhere while this
                            stays.
                          </span>
                        ) : null}
                      </span>
                      <MicroButton
                        type="button"
                        variant="ghost"
                        disabled={busy}
                        onClick={() =>
                          run(
                            () => revokeBrowserAgent(controller.id, grant.origin),
                            tr("Couldn't revoke site access.", "사이트 접근 권한을 취소하지 못했습니다."),
                          )
                        }
                        aria-label={`Revoke ${target} for ${controller.label}`}
                      >
                        Revoke access
                      </MicroButton>
                    </li>
                  );
                })}
              </ul>
            )}
          </div>
        ))
      )}
      {error ? (
        <ErrorNote error={error} className="px-3 pb-2 text-[13px]" />
      ) : null}
      <BrowserMcpRegistrationSection />
    </SettingsGroup>
  );
}
