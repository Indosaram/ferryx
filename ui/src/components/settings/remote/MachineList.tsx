import type { ReactNode } from "react";
import { useCallback, useEffect, useState } from "react";
import { AlertCircle, ChevronDown, ChevronRight, Plus, RefreshCw, Server } from "lucide-react";
import {
  CLOUD_HOST_LIST_COMMAND,
  listCloudMachines,
  type CloudMachineSummary,
} from "../../../lib/cloudHost";
import type { PlainError } from "../../../lib/userFacingError";
import { Button } from "../../ui/button";
import { ErrorNote } from "../../ui/ErrorNote";
import { Input } from "../../ui/input";
import { CloudMachineRow } from "./MachineRow";

export { CLOUD_HOST_LIST_COMMAND, type CloudMachineSummary };

export function useCloudMachines(refreshSignal = 0): CloudMachineSummary[] {
  const [machines, setMachines] = useState<CloudMachineSummary[]>([]);
  const load = useCallback(async () => {
    setMachines(await listCloudMachines());
  }, []);
  useEffect(() => {
    void load();
  }, [load, refreshSignal]);
  return machines;
}

export interface MachineListProps {
  total: number;
  shown: number;
  searchQuery: string;
  actionError: PlainError | string | null;
  signedIn: boolean;
  onSearchChange: (value: string) => void;
  onAddMachine: () => void;
  onRefresh: () => void;
  cloudMachines?: CloudMachineSummary[];
  cloudRefreshSignal?: number;
  onDeleteCloudMachine?: (name: string) => void | Promise<void>;
  deletingCloudName?: string | null;
  /** Collapsed group of long-offline machines, shown after the list. */
  staleMachines?: ReactNode;
  children: ReactNode;
}

export function MachineList({
  total,
  shown,
  searchQuery,
  actionError,
  signedIn,
  onSearchChange,
  onAddMachine,
  onRefresh,
  cloudMachines,
  cloudRefreshSignal = 0,
  onDeleteCloudMachine,
  deletingCloudName = null,
  staleMachines,
  children,
}: MachineListProps) {
  const read = useCloudMachines(cloudRefreshSignal);
  const rawClouds = cloudMachines ?? read;
  const query = searchQuery.trim().toLowerCase();
  const clouds = query
    ? rawClouds.filter(
        (m) =>
          m.name.toLowerCase().includes(query) ||
          m.provider.toLowerCase().includes(query) ||
          m.sandboxId.toLowerCase().includes(query),
      )
    : rawClouds;
  return (
    <section aria-labelledby="remote-my-machines" className="space-y-2.5">
      <header className="flex flex-wrap items-end justify-between gap-2 px-1">
        <div>
          <h2 id="remote-my-machines" className="text-[13px] font-semibold text-foreground">
            My machines
          </h2>
          <p className="mt-0.5 text-[12px] text-muted-foreground">Connect to another machine.</p>
        </div>
        <p className="text-[12px] tabular-nums text-muted-foreground">
          {total === 1 ? `${total} machine` : `${total} machines`}
        </p>
      </header>
      <div className="flex flex-wrap items-center gap-2">
        <Input
          aria-label="Search machines"
          placeholder="Search machines…"
          value={searchQuery}
          onChange={e => onSearchChange(e.target.value)}
          className="h-8 min-w-0 flex-1 text-[13px] sm:max-w-64"
        />
        <div className="ml-auto flex items-center gap-1.5">
          <Button type="button" variant="ghost" size="sm" aria-label="Refresh machines" onClick={onRefresh} className="gap-1.5 text-muted-foreground hover:text-foreground">
            <RefreshCw className="size-3.5" aria-hidden="true" />
            Refresh
          </Button>
          <Button type="button" size="sm" aria-label="Add Machine" onClick={onAddMachine}>
            <Plus className="mr-1 size-3.5" aria-hidden="true" />
            Add Machine
          </Button>
        </div>
      </div>
      {actionError ? (
        <div className="flex items-start gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-2.5 text-[13px] text-destructive">
          <AlertCircle className="mt-0.5 size-4 shrink-0" />
          <ErrorNote error={actionError} className="min-w-0 flex-1 text-[13px]" />
        </div>
      ) : null}
      {shown === 0 && clouds.length === 0 ? (
        <div className="flex flex-col items-center justify-center rounded-[10px] border border-dashed border-border bg-panel/40 p-8 text-center">
          <Server className="mb-2 size-7 text-muted-foreground/50" />
          <p className="text-[13px] font-medium text-foreground">
            {total === 0 ? "No remote machines configured" : "No matching machines found"}
          </p>
          <p className="mt-1 max-w-md text-[12px] text-muted-foreground">
            {total === 0
              ? signedIn
                ? "The other machine pairs itself as soon as it signs in to your account. You can also use Add Machine to connect one over SSH."
                : "Sign in under Account to pair the machines on your account automatically, or use Add Machine to connect one over SSH."
              : "Try clearing your search query to see all machines."}
          </p>
        </div>
      ) : (
        <>
          <div
            role="list"
            aria-label="Remote machines"
            className="divide-y divide-border/50 rounded-[10px] border border-border bg-panel"
          >
            {clouds.map(machine => (
              <CloudMachineRow
                key={`cloud:${machine.name}`}
                name={machine.name}
                provider={machine.provider}
                state={machine.state}
                sandboxId={machine.sandboxId}
                transport={machine.transport}
                onDelete={onDeleteCloudMachine ? () => void onDeleteCloudMachine(machine.name) : undefined}
                deleting={deletingCloudName === machine.name}
              />
            ))}
            {children}
          </div>
          {staleMachines}
        </>
      )}
    </section>
  );
}

/** Account machines offline for 14+ days, collapsed so they do not crowd the machines in use. */
export function StaleMachineGroup({ count, defaultOpen = false, children }: { count: number; defaultOpen?: boolean; children: ReactNode }) {
  const [open, setOpen] = useState(defaultOpen);
  useEffect(() => {
    if (defaultOpen) setOpen(true);
  }, [defaultOpen]);
  return (
    <section aria-label="Offline 14+ days" className="space-y-2 pt-1">
      <button
        type="button"
        aria-expanded={open}
        aria-controls="remote-stale-machines"
        className="flex items-center gap-1 px-1 text-[12px] font-medium text-muted-foreground hover:text-foreground"
        onClick={() => setOpen(value => !value)}
      >
        {open ? <ChevronDown className="size-3.5" aria-hidden="true" /> : <ChevronRight className="size-3.5" aria-hidden="true" />}
        {`Offline 14+ days (${count})`}
      </button>
      {open ? (
        <div
          id="remote-stale-machines"
          role="list"
          aria-label="Machines offline 14+ days"
          className="divide-y divide-border/50 rounded-[10px] border border-border bg-panel"
        >
          {children}
        </div>
      ) : null}
    </section>
  );
}
