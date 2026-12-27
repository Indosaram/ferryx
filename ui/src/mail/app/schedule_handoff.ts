// Handing a phone's scheduled mail to one of the user's computers. The phone's own store records
// who may send; the computer is reached over its paired mail transport. Local sending comes back
// only after the computer acknowledged that it cancelled, see
// crates/ferryx-mail/src/ffi/schedule_handoff.rs.

import { createContext, useContext, useEffect, useState } from "react";
import type { MailTransport } from "../shellTransport";
import { announceScheduleChanged } from "./scheduled_confirm";
import type { AccountSummary, ComposeEmailRequest, SendLaterChange, SendLaterItem } from "./types";

export const SCHEDULE_HANDOFF_CAPABILITY = "mailScheduleHandoffV1";
const REFUSED = "SCHEDULE_HANDOFF_REFUSED";

/** A paired computer that advertises the capability. */
export interface ScheduleComputer {
  readonly key: string;
  readonly label: string;
  readonly transport: MailTransport;
}

export const ScheduleComputerContext = createContext<ScheduleComputer | null>(null);
export const useScheduleComputer = (): ScheduleComputer | null => useContext(ScheduleComputerContext);

export type HandoffStateName = "not_found" | "pending" | "sending" | "sent" | "cancelled" | "failed" | "uncertain";

export interface HandoffState {
  readonly state: HandoffStateName;
  readonly scheduled_at: string | null;
  readonly error: string | null;
}

interface HandoffRequest extends Omit<ComposeEmailRequest, "account_id"> {
  readonly schedule_id: string;
  readonly account_email: string;
  readonly scheduled_at: string;
}

/** `checking`: who owns the schedule is not known yet. `released`: it is this phone's again. */
export type HandoffOutcome =
  | { readonly kind: "owned"; readonly state: HandoffStateName }
  | { readonly kind: "checking" | "released" | "dropped" }
  | { readonly kind: "refused"; readonly reason: string };

export async function callMailOn<T>(transport: MailTransport, method: string, args: readonly unknown[]): Promise<T> {
  const answer = await transport.call(method, args);
  if (!answer.ok) throw new Error(answer.resultJson || answer.error?.message || method);
  return JSON.parse(answer.resultJson) as T;
}

const settle = (local: MailTransport, id: string, handoffId: string, state: string, scheduledAt = "") =>
  callMailOn<SendLaterChange>(local, "SettleScheduleHandoff", [id, handoffId, state, scheduledAt]);

const begin = (local: MailTransport, computer: ScheduleComputer, id: string, resume: string) =>
  callMailOn<HandoffRequest>(local, "BeginScheduleHandoff", [id, computer.key, computer.label, resume]);

/** Records the computer's answer. `cancelled` means it certainly did not and will not send. */
async function apply(local: MailTransport, id: string, handoffId: string, answer: HandoffState): Promise<HandoffOutcome> {
  if (answer.state === "not_found") return { kind: "checking" };
  const released = answer.state === "cancelled";
  await settle(local, id, handoffId, released ? "released" : answer.state, answer.scheduled_at ?? "");
  // Only these change what the lists and notices show.
  if (released || answer.state === "sent") announceScheduleChanged();
  return released ? { kind: "released" } : { kind: "owned", state: answer.state };
}

async function transfer(local: MailTransport, computer: ScheduleComputer, id: string, request: HandoffRequest): Promise<HandoffOutcome> {
  const handoffId = request.schedule_id;
  try {
    const answer = await callMailOn<HandoffState>(computer.transport, "AcceptScheduleHandoff", [JSON.stringify(request)]);
    return await apply(local, id, handoffId, answer);
  } catch (error) {
    const reason = error instanceof Error ? error.message : String(error);
    try {
      if (reason.includes(REFUSED)) {
        // The computer will not take it: only its acknowledged cancel frees the phone's copy.
        const answer = await callMailOn<HandoffState>(computer.transport, "CancelScheduleHandoff", [handoffId]);
        const outcome = await apply(local, id, handoffId, answer);
        return outcome.kind === "released" ? { kind: "refused", reason } : outcome;
      }
      // The request or its answer was lost.
      const answer = await callMailOn<HandoffState>(computer.transport, "QueryScheduleHandoff", [handoffId]);
      return await apply(local, id, handoffId, answer);
    } catch (lost) {
      console.warn("[mail] handoff is not confirmed yet", lost);
      return { kind: "checking" };
    }
  }
}

/** Blocks local sending, withdraws the due notification, then transfers. */
export async function handOffSchedule(local: MailTransport, computer: ScheduleComputer, id: string): Promise<HandoffOutcome> {
  const request = await begin(local, computer, id, "");
  announceScheduleChanged();
  return transfer(local, computer, id, request);
}

/** Asks the owner what became of a handed-off row; an unreceived one is sent again. */
export async function refreshHandoff(local: MailTransport, computer: ScheduleComputer, row: SendLaterItem): Promise<HandoffOutcome> {
  const handoffId = row.handoff_id ?? "";
  const answer = await callMailOn<HandoffState>(computer.transport, "QueryScheduleHandoff", [handoffId]);
  if (answer.state === "not_found" && row.status === "handing_off") {
    return transfer(local, computer, row.id, await begin(local, computer, row.id, handoffId));
  }
  return apply(local, row.id, handoffId, answer);
}

/**
 * Cancels on the owner. `released` hands the schedule back to this phone; `dropped` removes it.
 * A send that is under way or may have happened is reported instead.
 */
export async function cancelOnComputer(
  local: MailTransport,
  computer: ScheduleComputer,
  row: SendLaterItem,
  then: "released" | "dropped",
): Promise<HandoffOutcome> {
  const handoffId = row.handoff_id ?? "";
  const answer = await callMailOn<HandoffState>(computer.transport, "CancelScheduleHandoff", [handoffId]);
  if (answer.state !== "cancelled" || then === "released") return apply(local, row.id, handoffId, answer);
  await settle(local, row.id, handoffId, "dropped");
  announceScheduleChanged();
  return { kind: "dropped" };
}

/** Moves the time on the owner; false when it was too late. */
export async function rescheduleOnComputer(
  local: MailTransport,
  computer: ScheduleComputer,
  row: SendLaterItem,
  scheduledAt: string,
): Promise<boolean> {
  const handoffId = row.handoff_id ?? "";
  const answer = await callMailOn<SendLaterChange>(computer.transport, "RescheduleScheduledSend", [handoffId, scheduledAt]);
  if (answer.changed) await settle(local, row.id, handoffId, "pending", scheduledAt);
  else await refreshHandoff(local, computer, row);
  return answer.changed;
}

/** Removes the reference to a send whose result nobody can tell. It never becomes sendable. */
export async function dropHandoff(local: MailTransport, row: SendLaterItem): Promise<void> {
  await settle(local, row.id, row.handoff_id ?? "", "dropped");
  announceScheduleChanged();
}

/**
 * A new draft with the content of a handed-off row, for a computer that does not come back. When
 * the computer answers that it sent or is sending, that is reported and nothing is copied.
 */
export async function copyHandoffToDraft(
  local: MailTransport,
  computer: ScheduleComputer | null,
  row: SendLaterItem,
): Promise<"copied" | "sent" | "sending"> {
  const handoffId = row.handoff_id ?? "";
  if (computer && computer.key === row.handoff_host) {
    try {
      const answer = await callMailOn<HandoffState>(computer.transport, "QueryScheduleHandoff", [handoffId]);
      if (answer.state === "sent" || answer.state === "sending") {
        await apply(local, row.id, handoffId, answer);
        return answer.state;
      }
    } catch (error) {
      console.warn("[mail] the computer did not answer before the copy", error);
    }
  }
  const { schedule_id: _id, account_email: _email, scheduled_at: _at, ...draft } = await callMailOn<HandoffRequest>(
    local,
    "BeginScheduleHandoff",
    [row.id, row.handoff_host ?? "", row.handoff_label ?? "", handoffId],
  );
  await callMailOn<string>(local, "SaveDraft", [JSON.stringify({ ...draft, account_id: row.account_id })]);
  return "copied";
}

/** Ids of this phone's accounts that the computer also has, matched by address. */
export function useHandoffAccounts(local: MailTransport | null, computer: ScheduleComputer | null): ReadonlySet<string> {
  const [ids, setIds] = useState<ReadonlySet<string>>(() => new Set());
  useEffect(() => {
    if (!local || !computer) {
      setIds(new Set());
      return;
    }
    let disposed = false;
    void Promise.all([
      callMailOn<AccountSummary[]>(local, "ListAccounts", []),
      callMailOn<AccountSummary[]>(computer.transport, "ListAccounts", []),
    ]).then(
      ([mine, theirs]) => {
        const there = new Set(theirs.map((account) => account.email.toLowerCase()));
        if (!disposed) setIds(new Set(mine.filter((account) => there.has(account.email.toLowerCase())).map((account) => account.id)));
      },
      (error: unknown) => console.warn("[mail] accounts of the computer are unknown", error),
    );
    return () => {
      disposed = true;
    };
  }, [local, computer?.key, computer?.transport]);
  return ids;
}
