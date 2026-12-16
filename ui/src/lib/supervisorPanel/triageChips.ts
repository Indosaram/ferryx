import type { FleetSession } from "./contract";
import {
  deliveryPill,
  heldDraftOf,
  sessionDeliveryOf,
  type DeliveryPillView,
  type HeldDraftView,
} from "./model";
import { clockTime } from "./timeFormat";

export type SessionTriageChips = {
  /** "Snoozed until 14:05" while a session snooze is active. */
  readonly snoozedLabel: string | null;
  readonly delivery: DeliveryPillView | null;
  readonly heldDraft: HeldDraftView | null;
};

/**
 * What a session row shows beside its status: the session snooze, the canonical delivery
 * state of its last send, and a held draft (with whether only the owner can clear it).
 */
export function sessionTriageChips(session: FleetSession, nowMs: number): SessionTriageChips {
  const snoozed = session.snoozeUntilMs !== undefined && session.snoozeUntilMs > nowMs;
  const delivery = sessionDeliveryOf(session);
  return {
    snoozedLabel: snoozed ? `Snoozed until ${clockTime(session.snoozeUntilMs!)}` : null,
    delivery: delivery ? deliveryPill(delivery.state) : null,
    heldDraft: heldDraftOf(session, delivery),
  };
}
