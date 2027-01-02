// Whether this phone has mail of its own, for the screens around the mailbox. Looking never makes a
// store, so a phone without mail gets no key.
import { mailError, needsReset } from "./errors";
import type { PhoneMail } from "./phone";
import type { DecisionSync } from "./wire";

/** `reset`: a store exists whose key is gone, so nothing in it can be read. */
export type LocalMailState = "checking" | "none" | "ready" | "reset";
export type LocalMailNow = { state: LocalMailState; unread: number };

/** The Ferryx account, whose encrypted sync carries mail decisions between devices. */
export type SessionPort = {
  get(): { origin: string; token: string } | null;
  subscribe(listener: () => void): () => void;
};

export interface LocalMail {
  get(): LocalMailNow;
  subscribe(listener: () => void): () => void;
  refresh(): Promise<void>;
  /** Gives the engine the account as it is now, and answers how the encrypted sync stands. */
  sync(): Promise<DecisionSync>;
  /** Deletes the store that cannot be read. Only after the person confirmed it. */
  reset(): Promise<void>;
  dispose(): void;
}

export function createLocalMail(phone: PhoneMail, session: SessionPort): LocalMail {
  const listeners = new Set<() => void>();
  let now: LocalMailNow = { state: "checking", unread: 0 };
  let newest = 0;

  function show(next: LocalMailNow) {
    if (next.state === now.state && next.unread === now.unread) return;
    const opened = next.state === "ready" && now.state !== "ready";
    now = next;
    for (const listener of [...listeners]) listener();
    if (opened) handOver();
  }

  async function look(): Promise<LocalMailNow> {
    if (!(await phone.status()).configured) return { state: "none", unread: 0 };
    let count: number;
    try {
      count = (await phone.call("ListAccounts")).length;
    } catch (error) {
      // A store that is locked or fails still holds accounts: mail stays reachable and says why.
      return { state: needsReset(error) ? "reset" : "ready", unread: now.unread };
    }
    if (count === 0) return { state: "none", unread: 0 };
    const unread = await phone.call("GetUnreadSummary").then(({ total_unread }) => Math.max(0, total_unread), () => now.unread);
    return { state: "ready", unread };
  }

  async function refresh(): Promise<void> {
    const mine = ++newest;
    const next = await look().catch((error: unknown): LocalMailNow => {
      console.warn("[mail] this phone's mail did not answer", mailError(error).code);
      return now.state === "checking" ? { state: "none", unread: 0 } : now;
    });
    if (mine === newest) show(next);
  }

  // Sync runs with mail closed, so a sign-out or another account has to reach the engine from here.
  // One after the other: an older session must not arrive last.
  let handedOver: Promise<unknown> = Promise.resolve();
  function sync(): Promise<DecisionSync> {
    const mine = handedOver.then(() => {
      const { origin, token } = session.get() ?? { origin: "", token: "" };
      return phone.call("MailSyncConfigure", origin, token);
    });
    handedOver = mine.catch(() => undefined);
    return mine;
  }
  function handOver() {
    if (now.state !== "ready") return;
    // The sync settings hand it over again and show what fails.
    sync().catch((error: unknown) => console.warn("[mail] the account was not handed over", mailError(error).code));
  }

  const stopSession = session.subscribe(handOver);
  const stopEvents = phone.subscribe((event) => {
    if (event.kind === "accountsChanged" || event.kind === "unreadChanged" || event.kind === "newMail") void refresh();
  });
  void refresh();

  return {
    get: () => now,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    refresh,
    sync,
    async reset() {
      await phone.reset();
      await refresh();
    },
    dispose() {
      newest = Infinity;
      stopSession();
      stopEvents();
      listeners.clear();
    },
  };
}
