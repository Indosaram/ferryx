import { strings } from "../strings";
import type { Approval, NamedItem, Purpose } from "./wire";

const say = strings.vault;

/** Who asks, in words. The computer's own name for it is an id, which the card shows apart. */
export function requesterOf(principal: string, machines: Readonly<Record<string, string>>): string {
  const [, machineId, claimed = principal] = /^machine:([^/]+)\/(.*)$/.exec(principal) ?? [];
  const name = claimed.startsWith("ferryx-supervisor:") ? say.supervisor : claimed.startsWith("ferryx:") ? say.agent : claimed;
  const machine = machineId && Object.hasOwn(machines, machineId) ? machines[machineId] : undefined;
  return machineId ? say.onMachine(name, machine ?? say.pairedMachine) : name;
}

export function titleOf({ kind }: Approval, items: readonly NamedItem[], requester: string): string {
  switch (kind.kind) {
    case "register_agent":
      return say.asks.register(requester, kind.name);
    case "need":
      return say.asks.need(requester, kind.title);
    case "list_items":
      return say.asks.list(requester);
    case "lease":
      return say.asks.lease(requester, items.find(({ id }) => id === kind.itemId)?.title ?? kind.itemId);
  }
}

export function purposeText({ kind }: Approval): string {
  switch (kind.kind) {
    case "register_agent":
      return say.purpose.register;
    case "need":
      return say.purpose.need;
    case "list_items":
      return say.purpose.list;
    case "lease":
      return leaseText(kind.purpose);
  }
}

function leaseText(purpose: Purpose): string {
  switch (purpose.kind) {
    case "exec":
      return say.purpose.exec;
    case "http":
      return say.purpose.http(purpose.headerName);
    case "browser_fill":
      return say.purpose.fill(purpose.origin);
    case "ssh_askpass":
      return say.purpose.ssh(purpose.host);
  }
}

/** One sentence for what went wrong; `fallback` says what could not be done. */
export function vaultError(error: unknown, fallback: string): string {
  const { code } = (error ?? {}) as { code?: string };
  const known: Readonly<Record<string, string>> = say.errors;
  return (code && Object.hasOwn(known, code) && known[code]) || fallback;
}
