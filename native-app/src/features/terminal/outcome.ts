import { strings } from "../../strings";
import type { Outcome } from "./session";

const MAX_HOLDER = 80;
/** Spaces, control and joining characters alone draw nothing. */
const INVISIBLE = /^[\s\p{Cf}\p{Cc}\p{Mn}\p{Me}]*$/u;

/** The name of the device that holds a terminal, which that device chose itself, made safe to show. */
export function holderName(detail: string | null): string {
  const name = (detail ?? "")
    .replace(/[\u0000-\u001f\u007f-\u009f\u061c\u200b\u200c\u200e\u200f\u202a-\u202e\u2060-\u206f\ufeff]/g, " ")
    .replace(/\s+/g, " ")
    .trim();
  if (INVISIBLE.test(name)) return strings.terminal.ended.anotherDevice;
  let shown = "";
  for (const character of name) {
    if (shown.length + character.length > MAX_HOLDER) break;
    shown += character;
  }
  // A cut may leave half of an emoji that several characters make up.
  return shown.replace(/[\u200d\ufe0e\ufe0f]+$/, "").trim();
}

export type OutcomeText = { readonly title: string; readonly message?: string; readonly canRetry: boolean; readonly canTakeOver: boolean };

export function describeOutcome(outcome: Outcome): OutcomeText {
  const say = strings.terminal.ended;
  if (outcome.kind === "exited") return { title: outcome.code === null ? say.exited : say.exitedWith(outcome.code), canRetry: false, canTakeOver: false };
  const { reason, holder, canTakeOver } = outcome;
  if (reason === "CONTROL_CONFLICT") return { title: say.inUse, message: `${say.heldBy(holderName(holder))} ${canTakeOver ? say.takeOverHint : say.closeHint}`, canRetry: true, canTakeOver };
  return { title: say.blocked, message: say.reasons[reason] ?? say.unknownReason, canRetry: reason !== "SESSION_EXPIRED", canTakeOver: false };
}
