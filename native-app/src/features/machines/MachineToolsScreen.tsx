import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { useConnection, useLinkState } from "../../connection/ConnectionProvider";
import { ConnectionStrip } from "../../connection/ConnectionStrip";
import type { Target } from "../../connection/types";
import { strings } from "../../strings";
import { EmptyState, ErrorNote, haptic, Loading, Row, RowGroup, Screen, SwitchRow } from "../../ui";
import { useMachine } from "./MachinesProvider";
import type { MachineParams } from "./screens";
import { type AgentAccount, createMachineTools, type Resources } from "./tools";

type Part<T> = { value: T } | { error: string };
type Read = { resources: Part<Resources>; accounts: Part<AgentAccount[]> };

const UNITS = ["B", "KB", "MB", "GB", "TB"] as const;

export function sizeOf(bytes: number): string {
  const unit = Math.min(Math.floor(Math.log2(Math.max(bytes, 1)) / 10), UNITS.length - 1);
  const size = bytes / 1024 ** unit;
  return `${size >= 10 || unit === 0 ? Math.round(size) : size.toFixed(1)} ${UNITS[unit]}`;
}

export function durationOf(seconds: number): string {
  const minutes = Math.floor(seconds / 60);
  const [days, hours] = [Math.floor(minutes / 1_440), Math.floor((minutes % 1_440) / 60)];
  return days > 0 ? `${days} d ${hours} h` : hours > 0 ? `${hours} h ${minutes % 60} min` : `${minutes} min`;
}

function resourceError(error: unknown): string {
  const say = strings.machines.resources;
  const { code, status } = (error ?? {}) as { code?: string; status?: number };
  if (code === "UNSUPPORTED" || status === 404) return say.unsupported;
  return status === 401 || status === 403 ? say.refused : say.failed;
}

/** The resources of one computer, and the agent accounts it uses. */
export function MachineToolsScreen({ navigation, route }: NativeStackScreenProps<MachineParams, "MachineTools">) {
  const machine = useMachine(route.params.machine);
  if (!machine?.target) return <EmptyState title={strings.machines.gone} />;
  return <Tools target={machine.target} leave={navigation.goBack} />;
}

function Tools({ target, leave }: { target: Target; leave: () => void }) {
  const link = useConnection(target);
  useLinkState(link);
  const connection = link?.connection() ?? null;
  const tools = useMemo(() => createMachineTools(() => link?.connection() ?? null), [link]);
  const [read, setRead] = useState<Read | null>(null);
  const [attempt, setAttempt] = useState(0);
  const say = strings.machines.resources;

  useEffect(() => {
    if (!connection) return;
    let wanted = true;
    const part = <T,>(asked: Promise<T>, say: (error: unknown) => string): Promise<Part<T>> => asked.then((value) => ({ value }), (error: unknown) => ({ error: say(error) }));
    void Promise.all([part(tools.resources(), resourceError), part(tools.accounts(), () => say.accountsFailed)]).then(([resources, accounts]) => {
      if (wanted) setRead({ resources, accounts });
    });
    return () => void (wanted = false);
  }, [connection, tools, attempt, say]);
  const again = () => setAttempt((count) => count + 1);

  return (
    <Screen testID="machine-tools">
      {/* Its own screen says how to sign in again. */}
      <ConnectionStrip link={link} target={target} onSignIn={leave} />
      {!read ? (
        connection ? <Loading label={say.loading} /> : null
      ) : (
        <>
          {"error" in read.resources ? <ErrorNote message={read.resources.error} action={{ label: strings.machines.retry, onPress: again }} /> : <ResourceRows {...read.resources.value} />}
          {"error" in read.accounts ? (
            <ErrorNote message={read.accounts.error} action={{ label: strings.machines.retry, onPress: again }} />
          ) : (
            <Accounts accounts={read.accounts.value} toggle={tools.setAccount} />
          )}
        </>
      )}
    </Screen>
  );
}

function ResourceRows({ processor, cores, memoryUsed, memoryTotal, diskFree, diskTotal, uptimeSeconds }: Resources) {
  const say = strings.machines.resources;
  const part = (some: number | null, all: number | null) => (some !== null && all !== null ? say.of(sizeOf(some), sizeOf(all)) : strings.machines.connection.unknown);
  return (
    <RowGroup title={say.title}>
      <Row
        testID="processor"
        title={say.processor}
        detail={cores ? say.cores(cores) : undefined}
        value={processor === null ? strings.machines.connection.unknown : `${Math.round(processor * 100)}%`}
      />
      <Row testID="memory" title={say.memory} value={part(memoryUsed, memoryTotal)} />
      <Row testID="disk" title={say.disk} value={part(diskFree, diskTotal)} />
      <Row testID="uptime" title={say.uptime} value={uptimeSeconds === null ? strings.machines.connection.unknown : durationOf(uptimeSeconds)} />
    </RowGroup>
  );
}

function Accounts({ accounts: given, toggle }: { accounts: AgentAccount[]; toggle: (id: string, enabled: boolean) => Promise<void> }) {
  const [accounts, setAccounts] = useState(given);
  const [changing, setChanging] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const busy = useRef(false);
  const say = strings.machines.resources;
  useEffect(() => setAccounts(given), [given]);
  const change = useCallback(
    async ({ id, label }: AgentAccount, enabled: boolean) => {
      if (busy.current) return;
      busy.current = true;
      const show = (on: boolean) => setAccounts((rows) => rows.map((row) => (row.id === id ? { ...row, enabled: on } : row)));
      haptic("select");
      setChanging(id);
      setError(null);
      show(enabled);
      try {
        await toggle(id, enabled);
      } catch {
        haptic("error");
        show(!enabled);
        setError(say.toggleFailed(label));
      } finally {
        busy.current = false;
        setChanging(null);
      }
    },
    [toggle, say],
  );
  return (
    <>
      <RowGroup title={say.accounts} footer={accounts.length > 0 ? say.accountsFooter : undefined}>
        {accounts.length === 0 ? (
          <Row title={say.noAccounts} />
        ) : (
          accounts.map((account) => (
            <SwitchRow
              key={account.id}
              testID={`account-${account.id}`}
              title={account.label}
              detail={account.provider || undefined}
              on={account.enabled}
              disabled={changing !== null}
              onChange={(on) => void change(account, on)}
            />
          ))
        )}
      </RowGroup>
      {error ? <ErrorNote message={error} /> : null}
    </>
  );
}
