/** One input a page on another machine receives; field names are the command's wire params. */
export type RemoteInput =
  | { command: "insertText"; text: string }
  | { command: "keypress"; key: string; repeat: number }
  | { command: "scroll"; u: number; v: number; deltaX: number; deltaY: number };

/** The host accepts 20 commands a second; this leaves room for navigation. */
const MIN_INTERVAL_MS = 60;

function merge(last: RemoteInput, next: RemoteInput): RemoteInput | null {
  if (last.command === "insertText" && next.command === "insertText") return { ...last, text: last.text + next.text };
  if (last.command === "keypress" && next.command === "keypress" && last.key === next.key) {
    return { ...last, repeat: last.repeat + next.repeat };
  }
  if (last.command === "scroll" && next.command === "scroll") {
    return { ...next, deltaX: last.deltaX + next.deltaX, deltaY: last.deltaY + next.deltaY };
  }
  return null;
}

type QueueEntry =
  | { input: RemoteInput }
  | { task: () => Promise<unknown>; resolve: () => void; reject: (error: unknown) => void };

export interface RemoteInputQueue {
  push: (input: RemoteInput) => void;
  /** Runs `task` after everything queued before it and before anything queued later. */
  run: (task: () => Promise<unknown>) => Promise<void>;
}

/**
 * Sends inputs in order, one at a time. What arrives while one is in flight merges with the
 * neighbour of its kind, so a slow link gets fewer, larger inputs instead of a growing backlog.
 */
export function createRemoteInputQueue(
  send: (input: RemoteInput) => Promise<unknown>,
  onError: (error: unknown) => void,
): RemoteInputQueue {
  let pending: QueueEntry[] = [];
  let running = false;
  const drain = async () => {
    running = true;
    let current: QueueEntry | undefined;
    try {
      for (current = pending.shift(); current; current = pending.shift()) {
        const sent = "task" in current ? current.task().then(current.resolve) : send(current.input);
        await Promise.all([sent, new Promise((resolve) => setTimeout(resolve, MIN_INTERVAL_MS))]);
      }
    } catch (error) {
      // Typing on after a lost character or a failed click would land in the wrong place.
      const dropped = pending;
      pending = [];
      if (current && "task" in current) current.reject(error);
      else onError(error);
      for (const entry of dropped) if ("task" in entry) entry.reject(error);
    } finally {
      running = false;
    }
  };
  const enqueue = (entry: QueueEntry) => {
    pending.push(entry);
    if (!running) void drain();
  };
  return {
    push: (input) => {
      const last = pending[pending.length - 1];
      const merged = last && "input" in last ? merge(last.input, input) : null;
      if (merged) pending[pending.length - 1] = { input: merged };
      else enqueue({ input });
    },
    run: (task) => new Promise((resolve, reject) => enqueue({ task, resolve, reject })),
  };
}
