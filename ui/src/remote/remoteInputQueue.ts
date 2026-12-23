/** One input a page on another machine receives; field names are the command's wire params. */
export type RemoteInput =
  | { command: "insertText"; text: string }
  | { command: "keypress"; key: string; repeat: number }
  | { command: "scroll"; u: number; v: number; deltaX: number; deltaY: number };

/** The host accepts 20 commands a second; this leaves room for clicks and navigation. */
const MIN_INTERVAL_MS = 60;

function merge(last: RemoteInput | undefined, next: RemoteInput): RemoteInput | null {
  if (last?.command === "insertText" && next.command === "insertText") return { ...last, text: last.text + next.text };
  if (last?.command === "keypress" && next.command === "keypress" && last.key === next.key) {
    return { ...last, repeat: last.repeat + next.repeat };
  }
  if (last?.command === "scroll" && next.command === "scroll") {
    return { ...next, deltaX: last.deltaX + next.deltaX, deltaY: last.deltaY + next.deltaY };
  }
  return null;
}

/**
 * Sends inputs in order, one at a time. What arrives while one is in flight merges with the
 * neighbour of its kind, so a slow link gets fewer, larger inputs instead of a growing backlog.
 */
export function createRemoteInputQueue(
  send: (input: RemoteInput) => Promise<unknown>,
  onError: (error: unknown) => void,
): (input: RemoteInput) => void {
  let pending: RemoteInput[] = [];
  let running = false;
  const drain = async () => {
    running = true;
    try {
      for (let next = pending.shift(); next; next = pending.shift()) {
        await Promise.all([send(next), new Promise((resolve) => setTimeout(resolve, MIN_INTERVAL_MS))]);
      }
    } catch (error) {
      // Typing on after a lost character would land in the wrong place.
      pending = [];
      onError(error);
    } finally {
      running = false;
    }
  };
  return (input) => {
    const merged = merge(pending[pending.length - 1], input);
    if (merged) pending[pending.length - 1] = merged;
    else pending.push(input);
    if (!running) void drain();
  };
}
