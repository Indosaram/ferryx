import { afterAll } from "vitest";

/**
 * Cancels the timers a test file leaves behind, as closing a window does. jsdom's environment runs
 * timers on Node's clock, so one outlives its window: sonner keeps no handle of the timer that
 * removes a toast, and its callback then reaches React without a `window`. Every check of the file
 * has run by then.
 */
export function cancelTimersWithWindow(): void {
  const cancel = globalThis.clearTimeout;
  const started: ReturnType<typeof setTimeout>[] = [];
  globalThis.setTimeout = new Proxy(globalThis.setTimeout, {
    apply(target, self, args) {
      const timer = Reflect.apply(target, self, args);
      started.push(timer);
      return timer;
    },
  });
  afterAll(() => {
    for (const timer of started) cancel(timer);
  });
}
