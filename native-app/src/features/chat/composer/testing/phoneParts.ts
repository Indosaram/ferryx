// The module of the message box in tests: what the pickers give, and keys of a real keyboard.
import type { KeyPress, Picked, PickSource } from "../../../../../modules/ferryx-composer";

const listeners = new Set<(press: KeyPress) => void>();
let picks: Partial<Record<PickSource, Picked[] | Error>> = {};

export const onKey = (listener: (press: KeyPress) => void) => {
  listeners.add(listener);
  return () => void listeners.delete(listener);
};
export async function pick(source: PickSource): Promise<Picked[]> {
  const found = picks[source] ?? [];
  if (found instanceof Error) throw found;
  return found;
}

export const willPick = (next: typeof picks) => {
  picks = next;
};
export const press = (key: string, more: Partial<Omit<KeyPress, "key">> = {}) => {
  for (const listener of [...listeners]) listener({ key, command: false, shift: false, alt: false, ...more });
};
