// Lane 11 (plan goat-supervisor-lease-chat-ui rev 4) implements this body and
// usePhoneChatTransport.ts: route to the holder over `fetchFor` (following 409
// SUPERVISOR_STANDBY), else the first reachable standby for queued turns, its outbox and memory;
// the passive `Running on <holder>` / `<holder> unreachable · N queued on <standby>` pill; the
// read-only harness sheet; folded children and memory in a MobileSheet; open `threadId` when set.
// The props are frozen by task 1; PhoneSupervisorHome and WidePanel render it.
import type { SupervisorFrameBus } from "../home/machineSupervisorSources";
import type { SupervisorMachineView } from "../home/phoneHomeModel";
import type { SupervisorFetch } from "../remoteSupervisor";

/** What the phone needs to reach supervisor chat on the account's machines. */
export type PhoneChatInputs = {
  readonly machines: readonly SupervisorMachineView[];
  /** The machine holding the supervisor lease, live or last seen; null before any names one. */
  readonly holderMachineId: string | null;
  readonly fetchFor: (machineId: string) => SupervisorFetch | null;
  readonly bus: Pick<SupervisorFrameBus, "subscribe">;
};

export type PhoneChatPanelProps = {
  readonly chat: PhoneChatInputs;
  /** A chat deep link's thread: opened when set. */
  readonly threadId?: string | null;
  readonly variant: "phone" | "wide";
};

export function PhoneChatPanel(_props: PhoneChatPanelProps) {
  return null;
}
