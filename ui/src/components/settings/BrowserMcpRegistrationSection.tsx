import { useCallback, useEffect, useState } from "react";

import {
  getBrowserMcpRegistrations,
  setBrowserMcpRegistration,
  type BrowserMcpRegistration,
} from "../../lib/browserAgent";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { ErrorNote } from "../ui/ErrorNote";
import { MicroButton } from "./primitives";

/**
 * Settings > Browser > Agent access: adds `ferryx-cli browser mcp` to (or removes it from) each
 * coding agent's MCP config. Registering grants nothing: the agent still needs a paired
 * controller and site grants, approved on the card.
 */
export function BrowserMcpRegistrationSection() {
  const [rows, setRows] = useState<BrowserMcpRegistration[] | null>(null);
  const [pending, setPending] = useState<string | null>(null);
  const [error, setError] = useState<PlainError | string | null>(null);

  const load = useCallback(
    () =>
      getBrowserMcpRegistrations().then(setRows, (failure: unknown) =>
        setError(plainError(failure, tr("Couldn't read agent configs.", "에이전트 설정을 읽지 못했습니다."))),
      ),
    [],
  );

  useEffect(() => {
    void load();
  }, [load]);

  const toggle = (agent: string, enabled: boolean) => {
    setPending(agent);
    setError(null);
    void setBrowserMcpRegistration(agent, enabled)
      .then(getBrowserMcpRegistrations)
      .then((next) => {
        setRows(next);
        const left = enabled ? null : next.find((row) => row.agent === agent)?.legacyConfigPath;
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
          plainError(
            failure,
            enabled
              ? tr("Couldn't register browser tools for that agent.", "해당 에이전트에 브라우저 도구를 등록하지 못했습니다.")
              : tr("Couldn't remove browser tools from that agent.", "해당 에이전트에서 브라우저 도구를 제거하지 못했습니다."),
          ),
        ),
      )
      .finally(() => setPending(null));
  };

  const supported = rows?.filter((row) => row.supported) ?? [];
  return (
    <div className="border-t border-border px-3 py-2" data-testid="browser-mcp-registration">
      <p className="text-[14px] font-medium">Browser tools for coding agents</p>
      <p className="mt-0.5 text-[13px] text-muted-foreground">
        Adds the Ferryx browser MCP server to an agent's config. The agent still has to pair (`ferryx browser controllers
        pair --name &lt;label&gt;`) and you approve every site it asks for.
      </p>
      {rows === null && !error ? (
        <p className="mt-1 text-[13px] text-muted-foreground">Reading agent configs...</p>
      ) : null}
      <ul className="mt-1 space-y-1">
        {supported.map((row) => {
          const registered = row.state === "enabled";
          const userModified = row.state === "user-modified";
          return (
            <li key={row.agent} data-testid="browser-mcp-row" className="flex items-center justify-between gap-2 text-[13px]">
              <span className="min-w-0 truncate" title={row.configPath}>
                <span className="font-medium">{row.agent}</span>
                <span className="text-muted-foreground">
                  {" "}
                  {row.errorCode
                    ? tr("(config unreadable)", "(설정을 읽을 수 없음)")
                    : userModified
                      ? "(has its own ferryx-browser entry, left alone)"
                      : registered
                        ? "(registered)"
                        : "(not registered)"}
                </span>
              </span>
              {row.legacyConfigPath ? (
                <MicroButton
                  type="button"
                  variant="outline"
                  className="ml-auto"
                  title={row.legacyConfigPath}
                  disabled={pending !== null}
                  onClick={() => toggle(row.agent, false)}
                  aria-label={`Remove the old browser MCP entry for ${row.agent}`}
                >
                  Remove old entry
                </MicroButton>
              ) : null}
              {userModified || row.errorCode ? null : (
                <MicroButton
                  type="button"
                  variant="outline"
                  disabled={pending !== null}
                  onClick={() => toggle(row.agent, !registered)}
                  aria-label={`${registered ? "Unregister" : "Register"} browser MCP for ${row.agent}`}
                >
                  {registered ? "Unregister" : "Register"}
                </MicroButton>
              )}
            </li>
          );
        })}
      </ul>
      {error ? (
        <ErrorNote error={error} className="mt-1 text-[13px]" />
      ) : null}
    </div>
  );
}
