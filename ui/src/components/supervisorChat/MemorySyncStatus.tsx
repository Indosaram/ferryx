// How the memory of this machine's agent harnesses syncs in the supervisor's group: what stops it,
// and each memory identity with what needs the owner's eye. Opens by itself when something does.
import { cn } from "../../lib/cn";
import type { MemorySync, MemorySyncHarness, MemorySyncIdentity } from "../../lib/supervisorChatTypes";
import { MEMORY_SYNC_COPY as COPY } from "../supervisorPanel/copy";

type IdentityLine = { readonly key: string; readonly name: string; readonly notes: readonly string[]; readonly settled: boolean };

/** Why a harness does not sync, from the stable code its error starts with. */
function harnessProblem({ harness, error }: MemorySyncHarness): string | null {
  if (!error) return null;
  const code = error.split(":", 1)[0];
  if (code.endsWith("_TOO_OLD")) return COPY.harnessTooOld(harness);
  if (code === "NOT_INSTALLED") return COPY.harnessMissing(harness);
  if (code === "IDENTITIES_EMPTY") return COPY.harnessNoIdentities(harness);
  return COPY.harnessFailed(harness);
}

function problemsOf({ status, agentMemory = [] }: MemorySync): string[] {
  const known = new Set(status.harnesses.map(({ harness }) => harness));
  const unsupported = new Set(agentMemory.map(({ harness }) => harness).filter((harness) => !known.has(harness)));
  return [
    ...(status.storeError ? [COPY.storeError] : []),
    ...(status.holderOffline ? [COPY.holderOffline] : []),
    ...(status.holderOutdated ? [COPY.holderOutdated] : []),
    ...status.harnesses.map(harnessProblem).filter((problem) => problem !== null),
    ...[...unsupported].map(COPY.harnessUnsupported),
    ...status.holderUnsupported.map(COPY.holderUnsupported),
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
        .filter((identityKey) => !counted.has(`${harness}/${identityKey}`))
        .map((identityKey) => ({ harness, identityKey })),
    ),
  ];
  return named.map(({ harness, identityKey }) => {
    const key = `${harness}/${identityKey}`;
    const counts: Partial<MemorySyncIdentity> = counted.get(key) ?? {};
    const report = reports.get(harness);
    const leftOut = report?.leftOut[identityKey];
    const problems = [
      ...(report?.identityErrors[identityKey] ? [COPY.unreadable] : []),
      ...(counts.conflicts ? [COPY.conflicts(counts.conflicts)] : []),
      ...(counts.refused ? [COPY.refused(counts.refused)] : []),
      ...(counts.withheld ? [COPY.withheld(counts.withheld)] : []),
      ...(leftOut ? [COPY.leftOut(leftOut)] : []),
    ];
    // Rows of a project that has no memory here wait until it does.
    const elsewhere = report?.enabled && !report.identities.includes(identityKey);
    const pending = elsewhere ? COPY.waiting : COPY.pending;
    const notes = [...problems, ...(counts.pending ? [pending(counts.pending)] : [])];
    const unchecked = report && !report.enabled && !report.error;
    const resting = report?.enabled ? COPY.synced : unchecked ? COPY.checking : COPY.notSynced;
    return { key, name: `${identityKey} · ${harness}`, notes: notes.length > 0 ? notes : [resting], settled: problems.length === 0 };
  });
}

export function MemorySyncStatus({ sync, mobile }: { readonly sync: MemorySync; readonly mobile: boolean }) {
  const problems = problemsOf(sync);
  const lines = linesOf(sync);
  if (problems.length === 0 && lines.length === 0) return null;
  const attention = problems.length > 0 || lines.some((line) => !line.settled);
  return (
    <details
      key={attention ? "attention" : "settled"}
      open={attention}
      data-testid="memory-sync"
      className={cn("shrink-0 rounded-lg border border-chat-border bg-chat-surface-raised px-2.5 py-1.5", mobile ? "text-sm" : "text-xs")}
    >
      <summary className={cn("cursor-pointer text-chat-foreground-secondary", mobile && "flex min-h-11 items-center")}>{COPY.title}</summary>
      {problems.map((problem) => (
        <p key={problem} data-testid="memory-sync-problem" className="pt-1 text-chat-foreground">
          {problem}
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
