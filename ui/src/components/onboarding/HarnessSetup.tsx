// The BYO harness part of the supervisor step: which agent CLI the supervisor runs turns with,
// whether its API key is set in this machine's shell, and which machine holds the lease. Keys
// never pass through here: discovery reports only the env var name and `configured`.
import { useCallback, useEffect, useRef, useState } from "react";
import { Loader2, TerminalSquare } from "lucide-react";

import type { ResolvedAgent } from "../../lib/agentsSettings";
import { isMonochromeAgentLogoByCommandName, resolveAgentLogoByCommandName } from "../../lib/agentIcon";
import { getHostPlatform } from "../../lib/platform";
import {
  type ChatError,
  type DiscoveredHarness,
  type HarnessDiscovery,
  type HarnessUpsert,
  type HarnessView,
  type SupervisorChatClient,
} from "../../lib/supervisorChat";
import { isStandbyRole, type SupervisorLeaseRole } from "../../lib/supervisorModel";
import { isSupervisorConnectionFailure, useReconnectRetry } from "../../lib/supervisorConnection";
import { SupervisorReconnecting } from "../supervisorPanel/SupervisorReconnecting";
import { Button } from "../ui/button";
import { getAgentInstallCommand } from "./agentInstallCommands";
import { WizardRow, WizardRowList, WizardStatus } from "./WizardPrimitives";

export const KEYS_STAY_LOCAL = "API keys stay on this machine and are never stored or synced";
export const LEASE_EXPLAINER = "The machine holding the lease runs your turns. Each machine needs its own CLI and key to take over.";

type Load<T> = { kind: "loading" } | { kind: "reconnecting" } | { kind: "ok"; value: T } | { kind: "unavailable"; code: string | null };

export type HarnessSetupState = {
  readonly discovery: Load<HarnessDiscovery>;
  /** Null until the registered harnesses are read, or when this daemon cannot list them. */
  readonly harnesses: readonly HarnessView[] | null;
  readonly registering: string | null;
  readonly error: ChatError | null;
  register(candidate: DiscoveredHarness): Promise<void>;
  registerCustom(name: string, command: string): Promise<void>;
};

function discoveryOf(value: unknown): HarnessDiscovery | null {
  const raw = value as Partial<HarnessDiscovery> | null;
  return raw && Array.isArray(raw.candidates) ? (raw as HarnessDiscovery) : null;
}

function harnessesOf(value: unknown): readonly HarnessView[] | null {
  const raw = value as { harnesses?: unknown } | null;
  return raw && Array.isArray(raw.harnesses) ? (raw.harnesses as HarnessView[]) : null;
}

/** Discovery (the holder's, on a standby: the daemon forwards it) and the registered harnesses. */
export function useHarnessSetup(chat: SupervisorChatClient): HarnessSetupState {
  const [discovery, setDiscovery] = useState<Load<HarnessDiscovery>>({ kind: "loading" });
  const [harnesses, setHarnesses] = useState<readonly HarnessView[] | null>(null);
  const [registering, setRegistering] = useState<string | null>(null);
  const [error, setError] = useState<ChatError | null>(null);

  const chatRef = useRef(chat);
  chatRef.current = chat;
  const read = useCallback(async () => {
    const current = () => chatRef.current === chat;
    await Promise.all([
      chat.discoverHarnesses().then((result) => {
        if (!current()) return;
        const value = result.ok ? discoveryOf(result.value) : null;
        if (value) setDiscovery({ kind: "ok", value });
        else if (!result.ok && isSupervisorConnectionFailure(result.error)) setDiscovery({ kind: "reconnecting" });
        else setDiscovery({ kind: "unavailable", code: result.ok ? null : result.error.code });
      }),
      chat.listHarnesses().then((result) => {
        if (current() && result.ok) setHarnesses(harnessesOf(result.value));
      }),
    ]);
  }, [chat]);
  useEffect(() => void read(), [read]);
  useReconnectRetry(discovery.kind === "reconnecting", read);

  const upsert = useCallback(
    async (key: string, input: HarnessUpsert) => {
      setRegistering(key);
      setError(null);
      const result = await chat.upsertHarness(input);
      setRegistering(null);
      if (!result.ok) {
        // Out of touch: the list is read again until it answers, and the harness can be picked again.
        if (isSupervisorConnectionFailure(result.error)) setDiscovery({ kind: "reconnecting" });
        else setError(result.error);
        return;
      }
      const harness = result.value.harness;
      setHarnesses((prev) => [...(prev ?? []).filter((h) => h.id !== harness.id), harness]);
    },
    [chat],
  );

  const register = useCallback(
    (candidate: DiscoveredHarness) =>
      upsert(candidate.suggestedId, {
        id: candidate.suggestedId,
        name: candidate.displayName,
        kind: candidate.kind,
        command: candidate.command,
        args: candidate.defaultArgs,
        ...(candidate.byok?.provider ? { byokProvider: candidate.byok.provider } : {}),
        ...(candidate.byok?.envVar ? { byokEnvVar: candidate.byok.envVar } : {}),
      }),
    [upsert],
  );

  const registerCustom = useCallback(
    (name: string, command: string) => upsert("custom", { name: name.trim() || command.trim(), kind: "custom", command: command.trim() }),
    [upsert],
  );

  return { discovery, harnesses, registering, error, register, registerCustom };
}

function isRegistered(candidate: DiscoveredHarness, harnesses: readonly HarnessView[] | null): boolean {
  return (harnesses ?? []).some((h) => h.id === candidate.suggestedId || (h.kind === candidate.kind && h.command === candidate.command));
}

function basename(command: string): string {
  const last = command.split(/[\\/]/).pop() ?? command;
  return last.replace(/\.(exe|cmd|bat)$/i, "").toLowerCase();
}

/**
 * Whether this machine could run the registered harnesses if it took the lease: every one's CLI
 * is installed here. Null when nothing is registered yet or this machine's agents are unknown.
 */
export function canTakeOver(harnesses: readonly HarnessView[] | null, localAgents: readonly ResolvedAgent[] | undefined): boolean | null {
  const enabled = (harnesses ?? []).filter((h) => h.enabled);
  if (!localAgents || enabled.length === 0) return null;
  const installed = new Set(localAgents.filter((agent) => agent.available).map((agent) => basename(agent.command)));
  return enabled.every((h) => installed.has(basename(h.command)));
}

function errorText(error: ChatError): string {
  return `${error.code}: ${error.message}`;
}

function HarnessLogo({ command }: { command: string }) {
  const logo = resolveAgentLogoByCommandName(basename(command));
  if (!logo) return <TerminalSquare aria-hidden="true" className="size-4 shrink-0 text-muted-foreground" />;
  return (
    <img
      src={logo}
      alt=""
      aria-hidden="true"
      data-testid="onboarding-harness-logo"
      className={`size-4 shrink-0 ${isMonochromeAgentLogoByCommandName(basename(command)) ? "agent-tab-logo--monochrome" : ""}`.trim()}
    />
  );
}

function CustomCommand({ busy, onRegister }: { busy: boolean; onRegister: (name: string, command: string) => void }) {
  const [name, setName] = useState("");
  const [command, setCommand] = useState("");
  return (
    <form
      data-testid="onboarding-harness-custom"
      className="flex flex-wrap items-end gap-2"
      onSubmit={(event) => {
        event.preventDefault();
        if (command.trim()) onRegister(name, command);
      }}
    >
      <label className="flex min-w-0 flex-1 flex-col gap-1 text-[11px] text-muted-foreground">
        Name
        <input
          type="text"
          value={name}
          onChange={(event) => setName(event.target.value)}
          placeholder="My agent"
          className="h-7 rounded-md border border-border bg-background px-2 text-[12px] text-foreground"
        />
      </label>
      <label className="flex min-w-0 flex-[2] flex-col gap-1 text-[11px] text-muted-foreground">
        Command
        <input
          type="text"
          value={command}
          onChange={(event) => setCommand(event.target.value)}
          placeholder="my-agent"
          spellCheck={false}
          className="h-7 rounded-md border border-border bg-background px-2 font-mono text-[12px] text-foreground"
        />
      </label>
      <Button type="submit" size="sm" variant="outline" disabled={busy || !command.trim()} className="h-7">
        Register command
      </Button>
    </form>
  );
}

export type HarnessSetupProps = {
  readonly setup: HarnessSetupState;
  readonly role: SupervisorLeaseRole | null | undefined;
  readonly holderLabel: string | null | undefined;
  /** This machine's agent CLIs, to say whether it could take over the lease. */
  readonly localAgents?: readonly ResolvedAgent[];
};

export function HarnessSetup({ setup, role, holderLabel, localAgents }: HarnessSetupProps): JSX.Element {
  const { discovery, harnesses, registering, error } = setup;
  const standby = isStandbyRole(role);
  const candidates = discovery.kind === "ok" ? discovery.value.candidates : [];
  const found = candidates.filter((candidate) => candidate.available);
  const withKeys = candidates.filter((candidate) => candidate.byok?.envVar);
  const takeOver = standby ? canTakeOver(harnesses, localAgents) : null;
  const platform = getHostPlatform();
  const hints = candidates
    .map((candidate) => ({ candidate, install: getAgentInstallCommand(basename(candidate.command), platform) }))
    .filter((hint) => hint.install);

  return (
    <div data-testid="onboarding-harness" data-discovery={discovery.kind} className="space-y-4">
      <section aria-labelledby="onboarding-harness-title">
        <div id="onboarding-harness-title" className="mb-1 text-[11px] font-medium text-muted-foreground">
          Agent CLI the supervisor runs{standby ? ` (found on ${holderLabel ?? "the machine holding the lease"})` : ""}
        </div>
        {discovery.kind === "loading" ? (
          <p className="flex items-center gap-2 text-[12px] text-muted-foreground">
            <Loader2 aria-hidden="true" className="size-3.5 animate-spin motion-reduce:animate-none" />
            Looking for agent CLIs...
          </p>
        ) : discovery.kind === "reconnecting" ? (
          <SupervisorReconnecting />
        ) : discovery.kind === "unavailable" ? (
          <p data-testid="onboarding-harness-unavailable" className="text-[12px] text-muted-foreground">
            {`This version of the background service can't list agent CLIs yet${discovery.code ? ` (${discovery.code})` : ""}.`}
          </p>
        ) : (
          <WizardRowList>
            {candidates.map((candidate) => {
              const registered = isRegistered(candidate, harnesses);
              return (
                <WizardRow
                  key={candidate.suggestedId}
                  testId={`onboarding-harness-${candidate.suggestedId}`}
                  title={
                    <span className="flex min-w-0 items-center gap-2">
                      <HarnessLogo command={candidate.command} />
                      <span className="truncate">{candidate.displayName}</span>
                    </span>
                  }
                  description={<span className="font-mono text-[11px]">{candidate.resolvedPath ?? candidate.command}</span>}
                  status={
                    registered ? (
                      <WizardStatus tone="success" label="Registered" />
                    ) : candidate.available ? (
                      <WizardStatus tone="success" label="Installed" />
                    ) : (
                      <WizardStatus tone="neutral" label="Not found" />
                    )
                  }
                  action={
                    candidate.available && !registered ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        data-testid={`onboarding-harness-register-${candidate.suggestedId}`}
                        disabled={registering !== null}
                        onClick={() => void setup.register(candidate)}
                        className="h-7"
                      >
                        {registering === candidate.suggestedId ? <Loader2 aria-hidden="true" className="animate-spin" /> : null}
                        Use {candidate.displayName}
                      </Button>
                    ) : null
                  }
                />
              );
            })}
          </WizardRowList>
        )}
        {discovery.kind === "ok" && found.length === 0 ? (
          <div data-testid="onboarding-harness-none" className="mt-2 space-y-2">
            <p className="text-[12px] text-muted-foreground">
              No agent CLI was found{standby ? " on the machine holding the lease" : ""}. Install one and come back, or register your own command.
            </p>
            {hints.length > 0 ? (
              <ul className="space-y-1">
                {hints.map(({ candidate, install }) => (
                  <li key={candidate.suggestedId} className="min-w-0 text-[11px]">
                    <span className="text-muted-foreground">{candidate.displayName}: </span>
                    <code className="break-all font-mono text-foreground">{install}</code>
                  </li>
                ))}
              </ul>
            ) : null}
            <CustomCommand busy={registering !== null} onRegister={(name, command) => void setup.registerCustom(name, command)} />
          </div>
        ) : null}
        {error ? (
          <p data-testid="onboarding-harness-error" role="alert" className="mt-2 break-words text-[12px] text-destructive">
            {errorText(error)}
          </p>
        ) : null}
      </section>

      <section aria-labelledby="onboarding-keys-title" data-testid="onboarding-harness-keys">
        <div id="onboarding-keys-title" className="mb-1 text-[11px] font-medium text-muted-foreground">
          API keys
        </div>
        <p className="text-[12px] text-muted-foreground">{KEYS_STAY_LOCAL}.</p>
        {withKeys.length > 0 ? (
          <ul className="mt-1 space-y-1">
            {withKeys.map((candidate) => (
              <li
                key={candidate.suggestedId}
                data-testid={`onboarding-harness-key-${candidate.suggestedId}`}
                className="flex min-w-0 flex-wrap items-center gap-x-2 text-[12px]"
              >
                <span className="text-foreground">{candidate.displayName}</span>
                <code className="font-mono text-[11px] text-muted-foreground">{candidate.byok?.envVar}</code>
                {candidate.byok?.configured ? (
                  <WizardStatus tone="success" label="Configured" />
                ) : (
                  <WizardStatus tone="warning" label="Set it in your shell" />
                )}
              </li>
            ))}
          </ul>
        ) : null}
      </section>

      <section aria-labelledby="onboarding-lease-title" data-testid="onboarding-harness-lease" data-role={role ?? "unknown"}>
        <div id="onboarding-lease-title" className="mb-1 text-[11px] font-medium text-muted-foreground">
          Lease
        </div>
        <p className="text-[12px] text-foreground">
          {standby
            ? `${holderLabel ?? "Another machine"} holds the lease.`
            : role === "holder" || role === "provisional"
              ? "This machine holds the lease."
              : "This machine runs the supervisor."}
        </p>
        <p className="mt-0.5 text-[12px] text-muted-foreground">{LEASE_EXPLAINER}</p>
        {standby ? (
          <p data-testid="onboarding-harness-takeover" data-can-take-over={takeOver === null ? "unknown" : String(takeOver)} className="mt-1 text-[12px]">
            <span className="text-foreground">This machine can take over: </span>
            {takeOver === null ? (
              <span className="text-muted-foreground">register a CLI first</span>
            ) : takeOver ? (
              <WizardStatus tone="success" label="Yes" />
            ) : (
              <WizardStatus tone="warning" label="No, install the same CLI here" />
            )}
          </p>
        ) : null}
      </section>
    </div>
  );
}
