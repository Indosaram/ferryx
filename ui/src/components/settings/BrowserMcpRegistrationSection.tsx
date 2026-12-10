import { useCallback, useEffect, useState } from "react";

import { extractBrowserErrorCode } from "../../lib/browserTauri";
import {
  getBrowserMcpRegistrations,
  setBrowserMcpRegistration,
  type BrowserMcpRegistration,
} from "../../lib/browserAgent";
import { Button } from "../ui/button";

/**
 * Settings > Browser > Agent access: adds `ferryx-cli browser mcp` to (or removes it from) each
 * coding agent's MCP config. Registering grants nothing: the agent still needs a paired
 * controller and site grants, approved on the card.
 */
export function BrowserMcpRegistrationSection() {
  const [rows, setRows] = useState<BrowserMcpRegistration[] | null>(null);
  const [pending, setPending] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(
    () => getBrowserMcpRegistrations().then(setRows, (failure: unknown) => setError(extractBrowserErrorCode(failure))),
    [],
  );

  useEffect(() => {
    void load();
  }, [load]);

  const toggle = (agent: string, enabled: boolean) => {
    setPending(agent);
    setError(null);
    void setBrowserMcpRegistration(agent, enabled)
      .then(load, (failure: unknown) => setError(extractBrowserErrorCode(failure)))
      .finally(() => setPending(null));
  };

  const supported = rows?.filter((row) => row.supported) ?? [];
  return (
    <div className="border-t border-border px-3 py-2" data-testid="browser-mcp-registration">
      <p className="text-[13px] font-medium">Browser tools for coding agents</p>
      <p className="mt-0.5 text-[11px] text-muted-foreground">
        Adds the Ferryx browser MCP server to an agent's config. The agent still has to pair (`ferryx browser controllers
        pair --name &lt;label&gt;`) and you approve every site it asks for.
      </p>
      {rows === null && !error ? (
        <p className="mt-1 text-[11px] text-muted-foreground">Reading agent configs...</p>
      ) : null}
      <ul className="mt-1 space-y-1">
        {supported.map((row) => {
          const registered = row.state === "enabled";
          const userModified = row.state === "user-modified";
          return (
            <li key={row.agent} data-testid="browser-mcp-row" className="flex items-center justify-between gap-2 text-[12px]">
              <span className="min-w-0 truncate" title={row.configPath}>
                <span className="font-medium">{row.agent}</span>
                <span className="text-muted-foreground">
                  {" "}
                  {row.errorCode
                    ? `(config unreadable: ${row.errorCode})`
                    : userModified
                      ? "(has its own ferryx-browser entry, left alone)"
                      : registered
                        ? "(registered)"
                        : "(not registered)"}
                </span>
              </span>
              {userModified || row.errorCode ? null : (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={pending !== null}
                  onClick={() => toggle(row.agent, !registered)}
                  className="h-6 px-2 text-[11px]"
                  aria-label={`${registered ? "Unregister" : "Register"} browser MCP for ${row.agent}`}
                >
                  {registered ? "Unregister" : "Register"}
                </Button>
              )}
            </li>
          );
        })}
      </ul>
      {error ? (
        <p role="alert" className="mt-1 text-[11px] text-destructive">
          {error}
        </p>
      ) : null}
    </div>
  );
}
