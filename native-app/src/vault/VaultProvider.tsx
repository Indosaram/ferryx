import { NavigationContainerRefContext } from "@react-navigation/native";
import Constants from "expo-constants";
import { createContext, type ReactNode, useCallback, useContext, useEffect, useMemo, useState, useSyncExternalStore } from "react";

import * as phoneSecure from "../../modules/ferryx-secure";
import { useConnection, useEngine, useLinkState } from "../connection/ConnectionProvider";
import type { Target } from "../connection/types";
import { useAccount, usePhoneData } from "../features/account/AccountProvider";
import type { Machine } from "../features/machines/machine";
import { useRosterState } from "../features/machines/MachinesProvider";
import { type Approvals, type ApproverKey, createApprovals, createApproverKey, IDLE_POLL_MS, POLL_MS, type Secure } from "./approvals";
import { ApprovalCard } from "./ApprovalCard";
import type { Listing } from "./wire";

/** The vault of one connected computer. */
export type Vault = { machine: string; name: string; approvals: Approvals; listing: Listing | null; connected: boolean };

const NO_ROUTES: readonly { name: string; params?: object }[] = [];
const VaultContext = createContext<readonly Vault[]>([]);

/** The vault of a computer, or null while it is not connected. */
export const useVault = (machine: string): Vault | null => useContext(VaultContext).find((vault) => vault.machine === machine) ?? null;

/**
 * Shows the vault requests of every connected computer over whatever is on screen. Sits inside the
 * NavigationContainer, around the navigator.
 */
export function VaultProvider({ children, secure = phoneSecure }: { children: ReactNode; /** Only tests give one. */ secure?: Secure }) {
  const { data } = useAccount();
  const { machines } = useRosterState();
  const key = useMemo(() => createApproverKey(data, secure), [data, secure]);
  const { open, answering } = useFront();
  const [vaults, setVaults] = useState<readonly Vault[]>([]);
  const [pinned, setPinned] = useState<{ machine: string; id: string } | null>(null);
  const own = usePhoneData((stored) => stored.preference("vaultApprover")?.id ?? null);

  const report = useCallback((machine: string, vault: Vault | null) => {
    setVaults((before) => [...before.filter((known) => known.machine !== machine), ...(vault ? [vault] : [])]);
  }, []);

  const waiting = vaults
    .filter(({ connected }) => connected)
    // What belongs to the computer on screen comes first.
    .sort((a, b) => Number(b.machine === open) - Number(a.machine === open) || a.name.localeCompare(b.name))
    .flatMap((vault) => (vault.listing?.approvals ?? []).map((approval) => ({ vault, approval })));
  const first = (pinned ? waiting.find(({ vault, approval }) => vault.machine === pinned.machine && approval.id === pinned.id) : undefined) ?? waiting[0];
  const firstMachine = first?.vault.machine ?? null;
  const firstId = first?.approval.id ?? null;
  useEffect(() => {
    if (!firstMachine || !firstId) {
      if (pinned !== null) setPinned(null);
      return;
    }
    if (pinned?.machine !== firstMachine || pinned.id !== firstId) setPinned({ machine: firstMachine, id: firstId });
  }, [firstMachine, firstId, pinned]);
  return (
    <VaultContext.Provider value={vaults}>
      {children}
      {machines.map((machine) => (machine.target && machine.phase ? <Watch key={machine.key} machine={machine} target={machine.target} approverKey={key} open={machine.key === open} report={report} /> : null))}
      {first && !answering ? (
        // Another request starts from the safe answers, never from those of the one before.
        <ApprovalCard key={`${first.vault.machine} ${first.approval.id}`} {...first} more={waiting.length - 1} accepted={own !== null && first.vault.listing!.approvers.includes(own)} />
      ) : null}
    </VaultContext.Provider>
  );
}

type WatchProps = { machine: Machine; target: Target; approverKey: ApproverKey; open: boolean; report: (machine: string, vault: Vault | null) => void };

/** Asks one computer for its requests while it is connected. */
function Watch({ machine: { key: machine, name }, target, approverKey, open, report }: WatchProps) {
  const { app } = useEngine();
  const { clock } = useAccount();
  const link = useConnection(target);
  useLinkState(link);
  const connection = link?.connection() ?? null;
  const approvals = useMemo(
    () => createApprovals({ connection: () => link?.connection() ?? null, key: approverKey, hostLabel: () => name, phoneLabel: Constants.deviceName ?? "Phone", clock, app }),
    [link, approverKey, name, clock, app],
  );
  const listing = useSyncExternalStore(approvals.subscribe, approvals.listing);
  const often = open || (listing?.approvals.length ?? 0) > 0;
  useEffect(() => (connection ? approvals.watch(often ? POLL_MS : IDLE_POLL_MS) : undefined), [connection, approvals, often]);
  const connected = connection !== null;
  useEffect(() => report(machine, { machine, name, approvals, listing, connected }), [report, machine, name, approvals, listing, connected]);
  useEffect(() => () => report(machine, null), [report, machine]);
  return null;
}

/** The computer whose screen, or a screen opened from it, is in front, and whether the form for a needed secret is. */
function useFront(): { open: string | null; answering: boolean } {
  const navigation = useContext(NavigationContainerRefContext);
  const subscribe = useCallback((listener: () => void) => navigation?.addListener("state", listener) ?? (() => {}), [navigation]);
  const routes = useSyncExternalStore(subscribe, () => (navigation?.isReady() && navigation.getRootState()?.routes) || NO_ROUTES);
  return useMemo(() => {
    const named = routes.map(({ params }) => (params as { machine?: unknown } | undefined)?.machine).filter((machine) => typeof machine === "string");
    return { open: named.at(-1) ?? null, answering: routes.at(-1)?.name === "VaultNeed" };
  }, [routes]);
}
