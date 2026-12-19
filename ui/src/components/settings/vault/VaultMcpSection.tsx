import { useEffect, useState } from "react";

import { Switch } from "../../ui/switch";
import { AlertText, MicroButton } from "../primitives";
import {
  extractVaultError,
  getVaultMcpRegistrations,
  setVaultMcpRegistration,
  VAULT_MCP_AGENTS,
  type VaultMcpAgent,
  type VaultMcpRegistration,
} from "../../../lib/vault";

/** The owner's override over automatic MCP registration: registered by default, and an agent turned off stays off. */
export function VaultMcpSection() {
  const [registrations, setRegistrations] = useState<VaultMcpRegistration[]>([]);
  const [pending, setPending] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);

  const load = () => {
    setError(null);
    setLoaded(false);
    void getVaultMcpRegistrations().then(
      (next) => {
        setRegistrations(next);
        setLoaded(true);
      },
      (failure: unknown) => setError(describe(failure)),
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
        if (!cancelled) setError(describe(failure));
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  const toggle = (agent: string, enabled: boolean) => {
    setPending(agent);
    setError(null);
    void setVaultMcpRegistration(agent as VaultMcpAgent, enabled)
      .then((next) =>
        setRegistrations((prev) => {
          const rest = prev.filter((item) => item.agent !== next.agent);
          return [...rest, next].sort((a, b) => a.agent.localeCompare(b.agent));
        }),
      )
      .catch((failure: unknown) => setError(describe(failure)))
      .finally(() => setPending(null));
  };

  return (
    <div data-testid="vault-mcp-section" className="space-y-2">
      <p className="text-[11.5px] text-muted-foreground">
        Agents are registered automatically once the vault is ready. Turning one off keeps it off.
      </p>
      {!loaded ? (
        <div data-testid="vault-mcp-unloaded" className="text-[11.5px]">
          {error ? (
            <>
              <AlertText className="break-words">{error}</AlertText>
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
        <p data-testid="vault-mcp-empty" className="py-3 text-center text-[11.5px] text-muted-foreground">
          No agent registration reported.
        </p>
      ) : (
        registrations.map((registration) => {
          const supported = registration.supported && VAULT_MCP_AGENTS.includes(registration.agent as VaultMcpAgent);
          return (
            <div key={registration.agent} data-testid="vault-mcp-row" className="flex items-center gap-2 py-1.5 text-[11.5px]">
              <div className="min-w-0 flex-1">
                <div className="font-medium">{registration.agent}</div>
                <div className="text-muted-foreground">
                  {supported
                    ? registration.enabled
                      ? "Registered and allowed to reach the vault"
                      : "Turned off; stays off until you turn it back on"
                    : "This agent has no MCP support"}
                </div>
              </div>
              {supported ? (
                <Switch
                  checked={registration.enabled}
                  disabled={pending === registration.agent}
                  onCheckedChange={(checked) => toggle(registration.agent, checked)}
                  aria-label={`Allow ${registration.agent} to reach the vault`}
                  data-testid={`vault-mcp-switch-${registration.agent}`}
                />
              ) : null}
            </div>
          );
        })
      )}
      {loaded && error ? (
        <AlertText>
          {error}
        </AlertText>
      ) : null}
    </div>
  );
}

function describe(failure: unknown): string {
  const { code, message } = extractVaultError(failure);
  return message === code ? code : `${code}: ${message}`;
}
