// A message that a chat should open at, asked for before that chat is there.
const waiting = new Map<string, string>();
const keyOf = (machine: string, sessionId: string) => `${machine}/${sessionId}`;

export const jumpTo = (machine: string, sessionId: string, message: string): void => void waiting.set(keyOf(machine, sessionId), message);

export function takeJump(machine: string, sessionId: string): string | null {
  const key = keyOf(machine, sessionId);
  const message = waiting.get(key) ?? null;
  waiting.delete(key);
  return message;
}
