import { canonicalAttachKey } from "../../../../packages/remote-core/src/directRoute";

import { ConnectionError } from "../faults";
import type { MachinePin } from "../types";

/** A computer that was enrolled again has a later epoch, and only then may it have another key. */
function isNewerEpoch(next: string, pinned: string): boolean {
  const decimal = /^(0|[1-9][0-9]*)$/;
  return decimal.test(next) && decimal.test(pinned) ? BigInt(next) > BigInt(pinned) : next !== pinned;
}

/** Refuses a key other than the pinned one before anything is sent to the computer. */
export function checkPin(pinned: MachinePin | null, next: MachinePin): void {
  if (!pinned || canonicalAttachKey(pinned.attachPublicKey) === canonicalAttachKey(next.attachPublicKey)) return;
  if (!isNewerEpoch(next.enrollmentEpoch, pinned.enrollmentEpoch)) {
    throw new ConnectionError("MACHINE_KEY_CHANGED", "the computer's key changed without a new enrollment");
  }
}
