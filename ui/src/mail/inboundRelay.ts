// The phone app takes what other apps hand to mail as soon as a local account exists, so it can
// open the mail view; the mail client then receives it from this queue instead of the backend.
import type { MobileMailTransport } from "./mobileMailTransport";
import type { InboundCompose } from "./shellTransport";

export interface RelayedMailTransport extends MobileMailTransport {
  /** Starts taking waiting payloads; `onArrived` runs for each one. Returns the stop function. */
  startInbound(onArrived: () => void): () => void;
}

export function createInboundRelay(base: MobileMailTransport): RelayedMailTransport {
  const queue: InboundCompose[] = [];
  const listeners = new Set<() => void>();
  let pulling = false;
  return {
    ...base,
    takeInbound: async () => queue.shift() ?? null,
    watchInbound(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    startInbound(onArrived) {
      let stopped = false;
      const pull = async () => {
        if (pulling) return;
        pulling = true;
        try {
          while (!stopped) {
            const inbound = await base.takeInbound!();
            if (!inbound) break;
            queue.push(inbound);
            onArrived();
            for (const listener of listeners) listener();
          }
        } catch (error) {
          console.warn("[mail] shared content could not be read", error);
        } finally {
          pulling = false;
        }
      };
      const unwatch = base.watchInbound!(() => void pull());
      void pull();
      return () => {
        stopped = true;
        unwatch();
      };
    },
  };
}
