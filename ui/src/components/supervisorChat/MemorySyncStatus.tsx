// How the memory of this machine's agent harnesses syncs in the supervisor's group: what stops it,
// and each memory identity with what needs the owner's eye. Opens by itself when something does.
import { cn } from "../../lib/cn";
import type { MemorySync, MemorySyncHarness, MemorySyncIdentity } from "../../lib/supervisorChatTypes";
import { SupervisorReconnecting } from "../supervisorPanel/SupervisorReconnecting";
import { MEMORY_SYNC_COPY as COPY } from "../supervisorPanel/copy";

type IdentityLine = { readonly key: string; readonly name: string; readonly notes: readonly string[]; readonly settled: boolean };

/** The stable code an error starts with. */
const codeOf = (error: string) => error.split(":", 1)[0];

/** The names of the memory adapters the hub syncs, by the ids it stores their notes under. */
const ADAPTER_NAMES = new Map([
  ["claude_code", "Claude Code"],
  ["codex", "Codex"],
  ["opencode", "OpenCode"],
  ["cursor", "Cursor"],
]);

const labelOf = (harness: string) => ADAPTER_NAMES.get(harness) ?? harness;

/** Why a harness does not sync. */
function harnessProblem({ harness: id, error }: MemorySyncHarness): string | null {
  if (!error) return null;
  const harness = labelOf(id);
  const code = codeOf(error);
  if (code.endsWith("_TOO_OLD")) return COPY.harnessTooOld(harness);
  if (code === "NOT_INSTALLED") return COPY.harnessMissing(harness);
  if (code === "NO_MEMORY") return COPY.harnessWithoutMemory(harness);
  if (code === "UNSUPPORTED_PATH") return COPY.harnessElsewhere(harness);
  if (code === "IDENTITIES_EMPTY") return COPY.harnessNoIdentities(harness);
  return COPY.harnessFailed(harness);
}

/** Whether what stops `harness` is no fault: it cannot sync, or is simply not used here while no peer
 * has memory for it. mhc comes with Ferryx, so without it something is broken. */
function isAbsent({ harness, error }: MemorySyncHarness, agentMemory: readonly MemorySyncIdentity[]): boolean {
  const code = codeOf(error ?? "");
  if (code === "UNSUPPORTED") return true;
  return harness !== "mhc" && (code === "NOT_INSTALLED" || code === "NO_MEMORY") && !agentMemory.some((identity) => identity.harness === harness);
}

/** What does not sync and needs nobody's attention. */
function absencesOf({ status, agentMemory = [] }: MemorySync): string[] {
  const absent = status.harnesses.filter((harness) => isAbsent(harness, agentMemory));
  const isUnsupported = ({ error }: MemorySyncHarness) => codeOf(error ?? "") === "UNSUPPORTED";
  const unsupported = absent.filter(isUnsupported).map(({ harness }) => labelOf(harness));
  return [
    ...absent.filter((harness) => !isUnsupported(harness)).map(harnessProblem).filter((problem) => problem !== null),
    ...(unsupported.length > 0 ? [COPY.harnessesUnsupported(unsupported.join(", "))] : []),
  ];
}

const isAway = (error: string | undefined) => codeOf(error ?? "") === "CHECKOUT_AWAY";

function identityProblem(error: string): string {
  const code = codeOf(error);
  if (isAway(error)) return COPY.checkoutAway;
  if (code === "UNSUPPORTED_PATH") return COPY.unknownFolder;
  if (code === "INDEX_OVER_CAP") return COPY.indexOverCap;
  if (code === "OTHER_CHECKOUT") return COPY.otherCheckout;
  if (code === "DELETIONS_STAY") return COPY.deletionsStay;
  return COPY.unreadable;
}

function problemsOf({ status, agentMemory = [] }: MemorySync): string[] {
  const known = new Set(status.harnesses.map(({ harness }) => harness));
  const unsupported = new Set(agentMemory.map(({ harness }) => harness).filter((harness) => !known.has(harness)));
  return [
    ...(status.storeError ? [COPY.storeError] : []),
    ...status.harnesses
      .filter((harness) => !isAbsent(harness, agentMemory))
      .map(harnessProblem)
      .filter((problem) => problem !== null),
    ...[...unsupported].map((harness) => COPY.harnessUnsupported(labelOf(harness))),
    ...status.holderUnsupported.map((harness) => COPY.holderUnsupported(labelOf(harness))),
  ];
}

function linesOf({ status, agentMemory = [] }: MemorySync): IdentityLine[] {
  const counted = new Map(agentMemory.map((identity) => [`${identity.harness}/${identity.identityKey}`, identity]));
  const reports = new Map(status.harnesses.map((harness) => [harness.harness, harness]));
  const named = [
    ...agentMemory.map(({ harness, identityKey }) => ({ harness, identityKey })),
    // One that never got as far as the store is known by its error only.
    ...status.harnesses.flatMap(({ harness, identityErrors, leftOut }) =>
      Object.keys({ ...identityErrors, ...leftOut })
        // One that is away and never synced is no loss: most are checkouts that are long gone.
        .filter((identityKey) => !counted.has(`${harness}/${identityKey}`) && !isAway(identityErrors[identityKey]))
        .map((identityKey) => ({ harness, identityKey })),
    ),
  ];
  return named.map(({ harness, identityKey }) => {
    const key = `${harness}/${identityKey}`;
    const counts: Partial<MemorySyncIdentity> = counted.get(key) ?? {};
    const report = reports.get(harness);
    const leftOut = report?.leftOut[identityKey];
    const error = report?.identityErrors[identityKey];
    // Nothing of the group waits for a project only this computer has.
    const quiet = error !== undefined && codeOf(error) === "UNSUPPORTED_PATH" && !counted.has(key);
    const problems = [
      // One problem a line.
      ...(error?.split("\n").map(identityProblem) ?? []),
      ...(counts.conflicts ? [COPY.conflicts(counts.conflicts)] : []),
      ...(counts.refused ? [COPY.refused(counts.refused)] : []),
      ...(counts.withheld ? [COPY.withheld(counts.withheld)] : []),
      ...(leftOut ? [COPY.leftOut(leftOut)] : []),
    ];
    // Rows of a project that has no memory here wait until it does.
    const elsewhere = report?.enabled && !report.identities.includes(identityKey);
    const waiting = isAway(error) ? COPY.waitingForCheckout : COPY.waiting;
    const pending = elsewhere ? waiting : COPY.pending;
    const notes = [...problems, ...(counts.pending ? [pending(counts.pending)] : [])];
    const unchecked = report && !report.enabled && !report.error;
    const resting = report?.enabled ? COPY.synced : unchecked ? COPY.checking : COPY.notSynced;
    return { key, name: `${identityKey} · ${labelOf(harness)}`, notes: notes.length > 0 ? notes : [resting], settled: quiet || problems.length === 0 };
  });
}

/** `computer` names the machine the status is about; absent for this one. */
export function MemorySyncStatus({ sync, mobile, computer }: { readonly sync: MemorySync; readonly mobile: boolean; readonly computer?: string }) {
  const named = (text: string) => (computer ? text.replace(/[Tt]his computer/g, (match) => (match.startsWith("T") ? computer.charAt(0).toUpperCase() + computer.slice(1) : computer)) : text);
  const problems = problemsOf(sync).map(named);
  const absences = absencesOf(sync).map(named);
  const lines = linesOf(sync).map((line) => ({ ...line, notes: line.notes.map(named) }));
  const reconnecting = sync.status.holderOffline || Boolean(sync.status.holderOutdated);
  if (!reconnecting && problems.length === 0 && absences.length === 0 && lines.length === 0) return null;
  const attention = problems.length > 0 || lines.some((line) => !line.settled);
  return (
    <details
      key={attention ? "attention" : "settled"}
      open={attention}
      data-testid="memory-sync"
      className={cn("shrink-0 rounded-lg border border-chat-border bg-chat-surface-raised px-2.5 py-1.5", mobile ? "text-sm" : "text-xs")}
    >
      <summary className={cn("cursor-pointer text-chat-foreground-secondary", mobile && "flex min-h-11 items-center")}>{COPY.title}</summary>
      {reconnecting ? <SupervisorReconnecting className="pt-1" /> : null}
      {problems.map((problem) => (
        <p key={problem} data-testid="memory-sync-problem" className="pt-1 text-chat-foreground">
          {problem}
        </p>
      ))}
      {absences.map((absence) => (
        <p key={absence} data-testid="memory-sync-absence" className="pt-1 text-chat-foreground-tertiary">
          {absence}
        </p>
      ))}
      {lines.length > 0 ? (
        <ul className="flex max-h-32 flex-col gap-1 overflow-y-auto pt-1">
          {lines.map(({ key, name, notes }) => (
            <li key={key} data-testid="memory-sync-identity" data-identity={key} className="flex flex-wrap justify-between gap-x-3">
              <span className="min-w-0 truncate text-chat-foreground">{name}</span>
              <span className="text-chat-foreground-tertiary">{notes.join(" · ")}</span>
            </li>
          ))}
        </ul>
      ) : null}
    </details>
  );
}
