// What the bar at the bottom says: one thing at a time, the newest one.
import type { Clock } from "../../connection/types";
import type { Notice } from "../../ui";

const SHOWN_MS = 5_000;
/** Long enough to read it and to decide. */
const WITH_ACTION_MS = 10_000;

export type Messages = ReturnType<typeof createMessages>;

export function createMessages(clock: Clock) {
  const listeners = new Set<() => void>();
  let current: Notice | null = null;
  let cancel = () => {};
  let count = 0;
  let over = false;

  function show(notice: Notice | null): void {
    cancel();
    current = notice;
    for (const listener of [...listeners]) listener();
  }

  return {
    current: () => current,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    say(message: string, action?: NonNullable<Notice["action"]>): void {
      if (over) return;
      count += 1;
      show({
        id: `message-${count}`,
        message,
        ...(action && { action: { label: action.label, onPress: () => {
          show(null);
          action.onPress();
        } } }),
      });
      cancel = clock.after(action ? WITH_ACTION_MS : SHOWN_MS, () => show(null));
    },
    dispose() {
      over = true;
      cancel();
    },
  };
}
