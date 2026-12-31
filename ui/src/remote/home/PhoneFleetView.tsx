// The phone's fleet destination: every paired machine's placement reading over the same paired
// E2E resource route the desktop uses, plus fleet-wide account switches with a partial-failure
// banner. A host that cannot answer is unknown, never idle.
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { AlertCircle, RefreshCw } from "lucide-react";

import {
  PLACEMENT_REJECT_LABEL,
  SSH_RESOURCE_SAMPLE_INTERVAL_MS,
  fetchPairedResources,
  formatScore,
  placementMetrics,
  type MemoryPressureLevel,
  type PairedInvoke,
  type PairedResourceResult,
} from "../../lib/systemResources";
import {
  PROVIDER_LABEL,
  useFleetAccountToggles,
  type AgentAccountProfile,
  type HostAccountToggle,
} from "../../lib/agentAccounts";
import type { HostEndpoint } from "../../state/remoteHostStore";
import { cn } from "../../lib/cn";
import { userFacingError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { Switch } from "../../components/ui/switch";
import { HOME_HEADER_ICON, PhoneHomeHeader } from "./PhoneHomeHeader";

export type PhoneFleetHost = Pick<HostEndpoint, "hostId" | "generation" | "name" | "displayName">;

type HostState = "reading" | "online" | "stale" | "offline" | "update-required" | "repair-required";

const STATE_LABEL: Record<HostState, string> = {
  reading: "Reading",
  online: "Online",
  stale: "Stale",
  offline: "Offline",
  "update-required": "Update needed",
  "repair-required": "Re-pair needed",
};

const STATE_TONE: Record<HostState, string> = {
  reading: "bg-status-idle-container text-status-idle-on",
  online: "bg-status-success-container text-status-success-on",
  stale: "bg-status-idle-container text-status-idle-on",
  offline: "bg-status-idle-container text-status-idle-on",
  "update-required": "bg-status-warning-container text-status-warning-on",
  "repair-required": "bg-status-warning-container text-status-warning-on",
};

const PRESSURE_TONE: Record<MemoryPressureLevel | "Unavailable", string> = {
  Nominal: "bg-status-success-container text-status-success-on",
  Warning: "bg-status-warning-container text-status-warning-on",
  Critical: "bg-chat-danger/10 text-chat-danger",
  Unavailable: "bg-status-idle-container text-status-idle-on",
};

function Pill({ className, children, testId }: { className: string; children: ReactNode; testId?: string }) {
  return (
    <span data-testid={testId} className={cn("inline-flex shrink-0 items-center rounded-full px-2 py-0.5 text-xs font-medium", className)}>
      {children}
    </span>
  );
}

function fleetFailureCopy(code: string): string {
  if (code === "INVALID_ACCOUNT_ID") {
    return tr("That account ID isn't valid.", "계정 ID가 올바르지 않습니다.");
  }
  return userFacingError({ code });
}

function hostTitle(host: PhoneFleetHost): string {
  return host.displayName?.trim() || host.name;
}

export function PhoneFleetView({
  hosts,
  call,
  now = Date.now,
  workingAgents,
  diskFreeMinGb,
  accounts,
  toggleAccountOnHost,
}: {
  readonly hosts: readonly PhoneFleetHost[];
  /** The paired E2E transport; defaults to the desktop IPC route. */
  readonly call?: PairedInvoke;
  /** Clock for the stale-sample state; injected by tests. */
  readonly now?: () => number;
  /** Working agents per host id; a host without an entry counts its sessions. */
  readonly workingAgents?: Readonly<Record<string, number>>;
  readonly diskFreeMinGb?: number;
  readonly accounts?: readonly AgentAccountProfile[];
  readonly toggleAccountOnHost?: HostAccountToggle;
}) {
  const [results, setResults] = useState<Readonly<Record<string, PairedResourceResult>>>({});
  const fleet = useFleetAccountToggles(toggleAccountOnHost);
  const alive = useRef(true);
  const hostsRef = useRef(hosts);
  hostsRef.current = hosts;
  const callRef = useRef(call);
  callRef.current = call;
  const hostKey = hosts.map((host) => `${host.hostId}\u0000${host.generation ?? ""}`).join("\n");

  const sampleAll = useCallback(() => {
    for (const host of hostsRef.current) {
      void fetchPairedResources(host, callRef.current).then((result) => {
        if (alive.current) setResults((prev) => ({ ...prev, [host.hostId]: result }));
      });
    }
  }, []);

  useEffect(() => {
    alive.current = true;
    setResults({});
    sampleAll();
    const timer = window.setInterval(sampleAll, SSH_RESOURCE_SAMPLE_INTERVAL_MS);
    return () => {
      alive.current = false;
      window.clearInterval(timer);
    };
  }, [hostKey, sampleAll]);

  const nowMs = now();
  const fleetAccounts = toggleAccountOnHost && accounts && accounts.length > 0 ? accounts : null;
  const titleOf = (hostId: string) => {
    const host = hosts.find((entry) => entry.hostId === hostId);
    return host ? hostTitle(host) : hostId;
  };

  return (
    <div data-testid="phone-fleet-view" className="flex min-h-0 flex-1 flex-col bg-chat-screen">
      <PhoneHomeHeader
        title="Fleet"
        trailing={
          <button
            type="button"
            aria-label="Refresh fleet"
            onClick={sampleAll}
            className={HOME_HEADER_ICON}
          >
            <RefreshCw aria-hidden="true" className="size-[19px]" />
          </button>
        }
      />
      <div className="min-h-0 flex-1 space-y-3 overflow-y-auto px-4 pb-6">
        {fleet.summary ? (
          <div role="alert" data-testid="fleet-toggle-summary" className="rounded-lg bg-status-warning-container px-3 py-2.5 text-sm text-status-warning-on">
            <div className="flex items-start gap-2">
              <AlertCircle aria-hidden="true" className="mt-0.5 size-4 shrink-0" />
              <div className="min-w-0 flex-1 space-y-1">
                <p className="font-medium">
                  {fleet.summary.enabled
                    ? tr(
                        `${fleet.summary.accountId} could not be enabled on ${fleet.summary.failed.length} ${fleet.summary.failed.length === 1 ? "host" : "hosts"}; only those were reverted.`,
                        `${fleet.summary.failed.length}대 컴퓨터에서 ${fleet.summary.accountId} 계정을 켜지 못했습니다. 해당 컴퓨터만 원래대로 되돌렸습니다.`,
                      )
                    : tr(
                        `${fleet.summary.accountId} could not be disabled on ${fleet.summary.failed.length} ${fleet.summary.failed.length === 1 ? "host" : "hosts"}; only those were reverted.`,
                        `${fleet.summary.failed.length}대 컴퓨터에서 ${fleet.summary.accountId} 계정을 끄지 못했습니다. 해당 컴퓨터만 원래대로 되돌렸습니다.`,
                      )}
                </p>
                <ul className="space-y-0.5">
                  {fleet.summary.failed.map((failure) => (
                    <li key={failure.hostId} data-testid="fleet-toggle-failure" data-host-id={failure.hostId} data-code={failure.code}>
                      {titleOf(failure.hostId)}: {fleetFailureCopy(failure.code)}
                    </li>
                  ))}
                </ul>
              </div>
              <button
                type="button"
                onClick={fleet.dismissSummary}
                className="min-h-11 shrink-0 rounded-md px-2 text-xs font-medium focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                Dismiss
              </button>
            </div>
          </div>
        ) : null}

        {fleetAccounts ? (
          <section aria-label="Fleet accounts" className="rounded-xl border border-chat-border bg-chat-surface-raised px-3 py-2.5">
            <h2 className="text-sm font-semibold text-chat-foreground">Accounts on every machine</h2>
            <ul className="mt-2 space-y-2">
              {fleetAccounts.map((profile) => (
                <li key={profile.id} className="flex flex-wrap items-center gap-2 text-sm text-chat-foreground">
                  <span className="min-w-0 flex-1 truncate">
                    {profile.label} <span className="text-chat-foreground-secondary">{PROVIDER_LABEL[profile.provider]}</span>
                  </span>
                  {([true, false] as const).map((enabled) => (
                    <button
                      key={String(enabled)}
                      type="button"
                      onClick={() => void fleet.toggle(hosts.map((host) => host.hostId), profile, enabled)}
                      className="min-h-11 rounded-md border border-chat-border px-2.5 text-xs font-medium text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      {enabled ? "Enable" : "Disable"} {profile.label} on all
                    </button>
                  ))}
                </li>
              ))}
            </ul>
          </section>
        ) : null}

        {hosts.length === 0 ? (
          <p className="py-8 text-center text-sm text-chat-foreground-secondary">No paired machines yet.</p>
        ) : null}

        {hosts.map((host) => {
          const title = hostTitle(host);
          const result = results[host.hostId];
          const snapshot = result?.status === "sampled" ? result.snapshot : null;
          const placement = snapshot
            ? placementMetrics(snapshot, {
                nowMs,
                working: workingAgents?.[host.hostId] ?? snapshot.sessions.length,
                diskFreeMinGb,
              })
            : null;
          const state: HostState = !result
            ? "reading"
            : result.status === "unreachable"
              ? "offline"
              : result.status === "update-required"
                ? "update-required"
                : result.status === "repair-required"
                  ? "repair-required"
                  : placement?.stale
                    ? "stale"
                    : "online";
          return (
            <section
              key={host.hostId}
              aria-label={title}
              data-testid="phone-fleet-host"
              data-host-state={state}
              className="rounded-xl border border-chat-border bg-chat-surface-raised px-3 py-3"
            >
              <div className="flex items-center gap-2">
                <h2 className="min-w-0 flex-1 truncate text-base font-semibold text-chat-foreground">{title}</h2>
                <Pill className={STATE_TONE[state]} testId="phone-fleet-state">{STATE_LABEL[state]}</Pill>
              </div>
              {placement ? (
                <div className="mt-2 flex flex-wrap items-center gap-1.5 text-sm text-chat-foreground">
                  <Pill className={PRESSURE_TONE[placement.memoryPressure]} testId="memory-pressure">
                    Memory {placement.memoryPressure}
                  </Pill>
                  <Pill className="bg-chat-screen text-chat-foreground" testId="open-seats">
                    {placement.openSeats} open {placement.openSeats === 1 ? "seat" : "seats"}
                  </Pill>
                  <Pill className="bg-chat-screen text-chat-foreground" testId="placement-score">
                    Score {formatScore(placement.score)}
                  </Pill>
                  {placement.heavyWindow ? (
                    <Pill className="bg-status-working-container text-status-working-on" testId="heavy-window">
                      Heavy window
                    </Pill>
                  ) : null}
                  {placement.reject && placement.reject !== "STALE_SAMPLE" ? (
                    <Pill className="bg-status-warning-container text-status-warning-on" testId="placement-reject">
                      {PLACEMENT_REJECT_LABEL[placement.reject]}
                    </Pill>
                  ) : null}
                </div>
              ) : (
                <p className="mt-1.5 text-sm text-chat-foreground-secondary">
                  {state === "reading"
                    ? "Reading…"
                    : state === "update-required"
                      ? `Update Ferryx on ${title} to see its resources.`
                      : state === "repair-required"
                        ? `${title} was added with a method Ferryx no longer supports. Add it again with your Ferryx account.`
                        : `Couldn't reach ${title}; its resources are unknown.`}
                </p>
              )}
              {fleetAccounts ? (
                <ul className="mt-2.5 space-y-1.5 border-t border-chat-border pt-2.5">
                  {fleetAccounts.map((profile) => (
                    <li key={profile.id} className="flex items-center justify-between gap-2 text-sm text-chat-foreground">
                      <span className="min-w-0 truncate">{profile.label}</span>
                      <Switch
                        aria-label={`${profile.label} on ${title}`}
                        checked={fleet.enabledOn(host.hostId, profile)}
                        disabled={fleet.isPending(host.hostId, profile.id)}
                        onCheckedChange={(checked) => void fleet.toggle([host.hostId], profile, checked)}
                      />
                    </li>
                  ))}
                </ul>
              ) : null}
            </section>
          );
        })}
      </div>
    </div>
  );
}
