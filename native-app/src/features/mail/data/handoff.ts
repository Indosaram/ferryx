// Gives a scheduled mail of this phone to one of the person's computers, which then sends it. The
// phone's store records who may send: the phone sends again only after the computer said that it
// does not (crates/ferryx-mail/src/ffi/schedule_handoff.rs).
import { mailError } from "./errors";
import type { MailSource } from "./source";
import type { HandoffState, SendLaterItem } from "./wire";

export const SCHEDULE_HANDOFF_CAPABILITY = "mailScheduleHandoffV1";
const REFUSED = "SCHEDULE_HANDOFF_REFUSED";

export type HandoffComputer = { label: string; source: MailSource };

/** `checking`: who sends is not known yet, and this phone does not. `released`: this phone's again. */
export type HandoffOutcome =
  | { kind: "owned"; state: HandoffState["state"] }
  | { kind: "checking" | "released" | "dropped" }
  | { kind: "refused"; reason: string };

/** Records what the computer answered. Only `cancelled` means that it will not send. */
async function record(phone: MailSource, id: string, handoffId: string, answer: HandoffState): Promise<HandoffOutcome> {
  if (answer.state === "not_found") return { kind: "checking" };
  const released = answer.state === "cancelled";
  await phone.call("SettleScheduleHandoff", id, handoffId, released ? "released" : answer.state, answer.scheduled_at ?? "");
  return released ? { kind: "released" } : { kind: "owned", state: answer.state };
}

async function transfer(phone: MailSource, { label, source }: HandoffComputer, id: string, resume: string): Promise<HandoffOutcome> {
  // From here on this phone does not send it.
  const request = await phone.call("BeginScheduleHandoff", id, source.id, label, resume);
  const handoffId = request.schedule_id;
  try {
    return await record(phone, id, handoffId, await source.call("AcceptScheduleHandoff", request));
  } catch (error) {
    const { code, message } = mailError(error);
    const refused = code === REFUSED || message.includes(REFUSED);
    try {
      // A computer that will not take it has to say that it does not send it; an answer that was lost is asked for.
      const answer = await source.call(refused ? "CancelScheduleHandoff" : "QueryScheduleHandoff", handoffId);
      const outcome = await record(phone, id, handoffId, answer);
      return refused && outcome.kind === "released" ? { kind: "refused", reason: message } : outcome;
    } catch (lost) {
      console.warn("[mail] the handoff is not confirmed yet", mailError(lost).code);
      return { kind: "checking" };
    }
  }
}

export const handOffSchedule = (phone: MailSource, computer: HandoffComputer, id: string) => transfer(phone, computer, id, "");

/**
 * Only the computer that was given the schedule can say what became of it. Any other one would
 * answer that it does not know it, or even that it will not send it.
 */
const holds = ({ source }: HandoffComputer, row: SendLaterItem) => source.id === row.handoff_host;

/** Asks the computer what became of it; one that it never got is given again. */
export async function refreshHandoff(phone: MailSource, computer: HandoffComputer, row: SendLaterItem): Promise<HandoffOutcome> {
  if (!holds(computer, row)) return { kind: "checking" };
  const handoffId = row.handoff_id ?? "";
  const answer = await computer.source.call("QueryScheduleHandoff", handoffId);
  if (answer.state === "not_found" && row.status === "handing_off") return transfer(phone, computer, row.id, handoffId);
  return record(phone, row.id, handoffId, answer);
}

/** `released` gives the schedule back to this phone, `dropped` removes it. A send under way is reported instead. */
export async function cancelHandoff(phone: MailSource, computer: HandoffComputer, row: SendLaterItem, then: "released" | "dropped"): Promise<HandoffOutcome> {
  if (!holds(computer, row)) return { kind: "checking" };
  const handoffId = row.handoff_id ?? "";
  const answer = await computer.source.call("CancelScheduleHandoff", handoffId);
  if (answer.state !== "cancelled" || then === "released") return record(phone, row.id, handoffId, answer);
  await dropHandoff(phone, row);
  return { kind: "dropped" };
}

/** False when it was too late to move the time, or another computer has it. */
export async function rescheduleHandoff(phone: MailSource, computer: HandoffComputer, row: SendLaterItem, at: string): Promise<boolean> {
  if (!holds(computer, row)) return false;
  const handoffId = row.handoff_id ?? "";
  const { changed } = await computer.source.call("RescheduleScheduledSend", handoffId, at);
  if (changed) await phone.call("SettleScheduleHandoff", row.id, handoffId, "pending", at);
  else await refreshHandoff(phone, computer, row);
  return changed;
}

/** Forgets a send whose result nobody can tell. This phone never sends it. */
export async function dropHandoff(phone: MailSource, row: SendLaterItem): Promise<void> {
  await phone.call("SettleScheduleHandoff", row.id, row.handoff_id ?? "", "dropped", "");
}

/**
 * A new draft with the same content, for a computer that does not come back. When the computer
 * still answers that it sent or is sending it, nothing is copied.
 */
export async function copyHandoffToDraft(phone: MailSource, computer: HandoffComputer | null, row: SendLaterItem): Promise<"copied" | "sent" | "sending"> {
  const handoffId = row.handoff_id ?? "";
  if (computer && holds(computer, row)) {
    try {
      const answer = await computer.source.call("QueryScheduleHandoff", handoffId);
      if (answer.state === "sent" || answer.state === "sending") {
        await record(phone, row.id, handoffId, answer);
        return answer.state;
      }
    } catch (error) {
      console.warn("[mail] the computer did not answer before the copy", mailError(error).code);
    }
  }
  const request = await phone.call("BeginScheduleHandoff", row.id, row.handoff_host ?? "", row.handoff_label ?? "", handoffId);
  const { schedule_id: _id, account_email: _email, scheduled_at: _at, ...draft } = request;
  await phone.call("SaveDraft", { ...draft, account_id: row.account_id });
  return "copied";
}

/** Accounts of this phone that the computer has too, by address: only their mail can be handed over. */
export async function handoffAccounts(phone: MailSource, computer: MailSource): Promise<ReadonlySet<string>> {
  const [mine, theirs] = await Promise.all([phone.call("ListAccounts"), computer.call("ListAccounts")]);
  const there = new Set(theirs.map(({ email }) => email.toLowerCase()));
  return new Set(mine.filter(({ email }) => there.has(email.toLowerCase())).map(({ id }) => id));
}
