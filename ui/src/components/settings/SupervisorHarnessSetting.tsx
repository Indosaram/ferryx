// Settings > Agents > Supervisor: which harness (Claude Code, Codex, ...) new supervisor threads
// run on. The list is the supervisor hub's own harness list, the same one the chat reads; the choice
// is stored on this computer and read by the chat when it starts a thread.
import { useEffect, useMemo, useState } from "react";

import { createSupervisorChatClient, desktopChatTransport, type SupervisorChatClient } from "../../lib/supervisorChat";
import type { HarnessView } from "../../lib/supervisorChatTypes";
import { readSupervisorHarnessId, resolveSupervisorHarness, writeSupervisorHarnessId } from "../../lib/supervisorHarnessSetting";
import { Select, SelectContent, SelectItem, SelectValue } from "../ui/select";
import { FieldSelectTrigger, SettingRow } from "./primitives";

const FIRST_AVAILABLE = "__first_available__";

export function SupervisorHarnessSetting({ client }: { readonly client?: SupervisorChatClient }) {
  const chat = useMemo(() => client ?? createSupervisorChatClient(desktopChatTransport()), [client]);
  const [harnesses, setHarnesses] = useState<readonly HarnessView[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [configuredId, setConfiguredId] = useState<string | null>(readSupervisorHarnessId);

  useEffect(() => {
    let active = true;
    void chat.listHarnesses().then((result) => {
      if (!active) return;
      if (result.ok) {
        setHarnesses(result.value.harnesses);
        setError(null);
      } else {
        setError(result.error.message);
      }
    });
    return () => {
      active = false;
    };
  }, [chat]);

  const choose = (value: string) => {
    const next = value === FIRST_AVAILABLE ? null : value;
    writeSupervisorHarnessId(next);
    setConfiguredId(next);
  };

  const effective = harnesses ? resolveSupervisorHarness(harnesses, configuredId) : null;
  const configuredMissing = configuredId !== null && harnesses !== null && effective?.id !== configuredId;

  return (
    <SettingRow
      label="Supervisor"
      description={
        <>
          The harness the supervisor runs on. New chats use it; the chat's model picker only changes the model of the next reply.
          {configuredMissing ? (
            <span data-testid="supervisor-harness-fallback" className="mt-1 block text-foreground">
              {effective ? `The chosen harness is unavailable, so new chats use ${effective.name}.` : "The chosen harness is unavailable."}
            </span>
          ) : null}
          {error ? (
            // A status, not an alert: the hub may simply be parked when Settings opens.
            <span role="status" data-testid="supervisor-harness-error" className="mt-1 block text-destructive">
              {error}
            </span>
          ) : null}
        </>
      }
    >
      <Select value={configuredId ?? FIRST_AVAILABLE} onValueChange={choose} disabled={harnesses === null}>
        <FieldSelectTrigger id="settings-supervisor-harness" aria-label="Supervisor harness" className="no-drag">
          <SelectValue placeholder={harnesses === null && !error ? "Loading…" : "Supervisor harness"} />
        </FieldSelectTrigger>
        <SelectContent>
          <SelectItem value={FIRST_AVAILABLE}>First available</SelectItem>
          {(harnesses ?? []).map((harness) => (
            <SelectItem key={harness.id} value={harness.id} disabled={!harness.enabled || !harness.available}>
              {harness.name}
              {!harness.enabled || !harness.available ? " (unavailable)" : ""}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
    </SettingRow>
  );
}
