import { useEffect, useState } from "react";

import { Button } from "../../ui/button";
import { ErrorNote } from "../../ui/ErrorNote";
import { Switch } from "../../ui/switch";
import { MicroButton } from "../primitives";
import { errorDetail, plainError, type PlainError } from "../../../lib/userFacingError";
import {
  extractVaultError,
  getVaultMcpRegistrations,
  installDetectedVaultMcpRegistrations,
  setVaultMcpRegistration,
  VAULT_MCP_AGENTS,
  type VaultMcpAgent,
  type VaultMcpRegistration,
} from "../../../lib/vault";
import { tr } from "../../../mail/app/i18n/language";

/** Explicit user-controlled MCP registration: nothing is written to agent configs until requested. */
export function VaultMcpSection() {
  const [registrations, setRegistrations] = useState<VaultMcpRegistration[]>([]);
  const [pending, setPending] = useState<string | null>(null);
  const [installingDetected, setInstallingDetected] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<PlainError | string | null>(null);
  const [loaded, setLoaded] = useState(false);

  const load = () => {
    setError(null);
    setLoaded(false);
    void getVaultMcpRegistrations().then(
      (next) => {
        setRegistrations(next);
        setLoaded(true);
      },
      (failure: unknown) =>
        setError(mcpError(failure, tr("Couldn't load agent registrations.", "에이전트 등록 상태를 불러오지 못했습니다."))),
    );
  };

  useEffect(() => {
    let cancelled = false;
    void getVaultMcpRegistrations().then(
      (next) => {
        if (cancelled) return;
        setRegistrations(next);
        setLoaded(true);
      },
      (failure: unknown) => {
        if (!cancelled) {
          setError(mcpError(failure, tr("Couldn't load agent registrations.", "에이전트 등록 상태를 불러오지 못했습니다.")));
        }
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  const toggle = (agent: string, enabled: boolean) => {
    setPending(agent);
    setError(null);
    setNotice(null);
    void setVaultMcpRegistration(agent as VaultMcpAgent, enabled)
      .then(async (next) => {
        setRegistrations((prev) => {
          const rest = prev.filter((item) => item.agent !== next.agent);
          return [...rest, next].sort((a, b) => a.agent.localeCompare(b.agent));
        });
        // The answer does not say whether an older Ferryx's entry is still there; the list does.
        const listed = await getVaultMcpRegistrations();
        setRegistrations(listed);
        const left = enabled ? null : listed.find((item) => item.agent === agent)?.legacyConfigPath;
        if (left) {
          setError(
            tr(
              `Couldn't remove the old entry from ${left}. Check that the file can be written.`,
              `${left}에서 이전 항목을 제거하지 못했습니다. 파일에 쓸 수 있는지 확인하세요.`,
            ),
          );
        }
      })
      .catch((failure: unknown) =>
        setError(
          mcpError(
            failure,
            tr("Couldn't update that agent's vault access.", "에이전트의 보관함 접근 설정을 변경하지 못했습니다."),
          ),
        ),
      )
      .finally(() => setPending(null));
  };

  const installDetected = () => {
    setInstallingDetected(true);
    setError(null);
    setNotice(null);
    void installDetectedVaultMcpRegistrations()
      .then((result) => {
        setRegistrations(result.registrations);
        setLoaded(true);
        if (result.installed.length > 0) {
          setNotice(`Installed ferryx-vault for: ${result.installed.join(", ")}.`);
        } else if (result.alreadyEnabled.length > 0) {
          setNotice("All detected agents already have ferryx-vault registered.");
        } else if (result.failed.length === 0) {
          setNotice("No supported agent installations were detected on this computer.");
        }
        if (result.failed.length > 0) {
          const agents = result.failed.map((entry) => entry.agent).join(", ");
          setError({
            text: tr(
              `Couldn't register ferryx-vault for: ${agents}.`,
              `다음 에이전트에 ferryx-vault를 등록하지 못했습니다: ${agents}.`,
            ),
            detail: result.failed.map((entry) => `${entry.agent}: ${entry.code}: ${entry.error}`).join("\n"),
          });
        }
      })
      .catch((failure: unknown) =>
        setError(
          mcpError(
            failure,
            tr("Couldn't install vault access for detected agents.", "감지된 에이전트에 보관함 접근을 설치하지 못했습니다."),
          ),
        ),
      )
      .finally(() => setInstallingDetected(false));
  };

  return (
    <div data-testid="vault-mcp-section" className="space-y-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="min-w-0 flex-1 text-[13px] text-muted-foreground">
          Ferryx never modifies external agent configs automatically. Install for all detected agents in one click, or toggle each agent below.
        </p>
        <Button
          type="button"
          variant="secondary"
          size="sm"
          className="h-7 shrink-0 text-[13px]"
          data-testid="vault-mcp-install-detected"
          disabled={installingDetected || pending !== null}
          onClick={installDetected}
        >
          {installingDetected ? "Installing…" : "Install for detected agents"}
        </Button>
      </div>
      {notice ? (
        <p role="status" data-testid="vault-mcp-notice" className="text-[13px] text-muted-foreground">
          {notice}
        </p>
      ) : null}
      {!loaded ? (
        <div data-testid="vault-mcp-unloaded" className="text-[13px]">
          {error ? (
            <>
              <ErrorNote error={error} className="text-[13px]" />
              <MicroButton
                type="button"
                variant="outline"
                onClick={load}
                data-testid="vault-mcp-retry"
                className="mt-1"
              >
                Try again
              </MicroButton>
            </>
          ) : (
            <p className="py-3 text-center text-muted-foreground">Reading agent registrations...</p>
          )}
        </div>
      ) : registrations.length === 0 ? (
        <p data-testid="vault-mcp-empty" className="py-3 text-center text-[13px] text-muted-foreground">
          No agent registration reported.
        </p>
      ) : (
        registrations.map((registration) => {
          const supported = registration.supported && VAULT_MCP_AGENTS.includes(registration.agent as VaultMcpAgent);
          return (
            <div key={registration.agent} data-testid="vault-mcp-row" className="flex items-center gap-2 py-1.5 text-[13px]">
              <div className="min-w-0 flex-1">
                <div className="font-medium">{registration.agent}</div>
                <div className="text-muted-foreground">
                  {supported
                    ? registration.enabled
                      ? "Registered and allowed to reach the vault"
                      : "Not installed; turn on to register ferryx-vault"
                    : "This agent has no MCP support"}
                </div>
                {registration.legacyConfigPath ? (
                  <div className="break-words text-muted-foreground">
                    An older Ferryx left an entry in {registration.legacyConfigPath}
                  </div>
                ) : null}
              </div>
              {registration.legacyConfigPath ? (
                <MicroButton
                  type="button"
                  variant="outline"
                  disabled={pending !== null || installingDetected}
                  onClick={() => toggle(registration.agent, false)}
                  aria-label={`Remove the old ${registration.agent} entry`}
                >
                  Remove
                </MicroButton>
              ) : null}
              {supported ? (
                <Switch
                  checked={registration.enabled}
                  disabled={pending === registration.agent || installingDetected}
                  onCheckedChange={(checked) => toggle(registration.agent, checked)}
                  aria-label={`Allow ${registration.agent} to reach the vault`}
                  data-testid={`vault-mcp-switch-${registration.agent}`}
                />
              ) : null}
            </div>
          );
        })
      )}
      {loaded && error ? <ErrorNote error={error} className="text-[13px]" /> : null}
    </div>
  );
}

function mcpError(failure: unknown, lead: string): PlainError {
  switch (extractVaultError(failure).code) {
    case "CONFIG_UNPARSABLE":
      return {
        text: tr(
          "Couldn't read that agent's configuration file. Check that it's valid JSON and try again.",
          "에이전트 설정 파일을 읽지 못했습니다. 올바른 JSON 형식인지 확인하고 다시 시도하세요.",
        ),
        detail: errorDetail(failure),
      };
    case "METHOD_NOT_AVAILABLE":
    case "DAEMON_UPGRADE_REQUIRED":
      return {
        text: tr(
          "This version of Ferryx doesn't support agent registration yet. Update Ferryx and try again.",
          "현재 Ferryx 버전에서는 에이전트 등록을 지원하지 않습니다. Ferryx를 업데이트한 뒤 다시 시도하세요.",
        ),
        detail: errorDetail(failure),
      };
    case "BROKER_UNAVAILABLE":
      return {
        text: tr("The vault service is not available right now.", "지금은 보관함 서비스를 사용할 수 없습니다."),
        detail: errorDetail(failure),
      };
    case "VAULT_UNAVAILABLE":
      return {
        text: tr("The vault needs the desktop app.", "보관함을 사용하려면 데스크톱 앱이 필요합니다."),
        detail: errorDetail(failure),
      };
    default:
      return plainError(failure, lead);
  }
}
