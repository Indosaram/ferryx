/** Web Locks with waiting requests: the next request is granted when the holder's callback settles. */
export function createLockManager() {
  type Waiter = { id: number; granted: boolean; run(): void };
  const queues = new Map<string, Waiter[]>();
  let nextId = 0;
  const pump = (name: string) => {
    const head = queues.get(name)?.[0];
    if (head && !head.granted) {
      head.granted = true;
      head.run();
    }
  };
  const request = (name: string, options: LockOptions, callback: LockGrantedCallback<unknown>) =>
    new Promise((resolve, reject) => {
      const queue = queues.get(name) ?? [];
      queues.set(name, queue);
      const waiter: Waiter = {
        id: ++nextId,
        granted: false,
        run() {
          void Promise.resolve()
            .then(() => callback({ name, mode: "exclusive" } as Lock))
            .then(resolve, reject)
            .finally(() => {
              queue.splice(queue.indexOf(waiter), 1);
              pump(name);
            });
        },
      };
      options.signal?.addEventListener("abort", () => {
        if (waiter.granted) return;
        queue.splice(queue.indexOf(waiter), 1);
        reject(new DOMException("The lock request was aborted.", "AbortError"));
      }, { once: true });
      queue.push(waiter);
      pump(name);
    });
  return {
    manager: { request } as unknown as Pick<LockManager, "request">,
    heldBy(name: string): number | null {
      const head = queues.get(name)?.[0];
      return head?.granted ? head.id : null;
    },
  };
}
