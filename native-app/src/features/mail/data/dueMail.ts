// Scheduled mail a phone asks about before it sends it: nothing guarantees that the app runs at the
// due time, so the system shows a notice then and the person sends the mail from the prompt.
import type { Clock } from "../../../connection/types";
import { mailError } from "./errors";
import type { PhoneMail } from "./phone";
import type { SendLaterItem } from "./wire";

export type DueMailTexts = { title: string; noSubject: string; outboxTitle: string; outboxBody: string };
/** `allowed` is false while the phone does not let Ferryx show notices. */
export type DueMailNow = { waiting: readonly SendLaterItem[]; due: readonly SendLaterItem[]; allowed: boolean };

export interface DueMail {
  get(): DueMailNow;
  subscribe(listener: () => void): () => void;
  /** A scheduled mail was added, moved or removed. Resolves when the system notices follow. */
  refresh(): Promise<void>;
  dispose(): void;
}

/** The longest wait a timer can hold. */
const LONGEST_MS = 2_147_483_647;

export function createDueMail(phone: PhoneMail, clock: Clock, texts: DueMailTexts): DueMail {
  const listeners = new Set<() => void>();
  let now: DueMailNow = { waiting: [], due: [], allowed: true };
  let cancel: () => void = () => {};
  let running: Promise<void> = Promise.resolve();
  let disposed = false;

  function show(waiting: readonly SendLaterItem[], allowed: boolean) {
    const at = (item: SendLaterItem) => new Date(item.scheduled_at).getTime();
    now = { waiting, allowed, due: waiting.filter((item) => at(item) <= clock.now()) };
    for (const listener of [...listeners]) listener();
    cancel();
    const next = Math.min(...waiting.map(at).filter((time) => time > clock.now()));
    if (Number.isFinite(next)) cancel = clock.after(Math.min(next - clock.now(), LONGEST_MS), () => show(now.waiting, now.allowed));
  }

  async function read(): Promise<void> {
    if (!(await phone.status()).configured) {
      // The last account is gone, and its scheduled mail with it.
      if (disposed || now.waiting.length === 0) return;
      show([], now.allowed);
      await phone.showDueNotices([]);
      return;
    }
    const rows = await phone.call("ListScheduledSends", "");
    if (disposed) return;
    const waiting = rows.filter((row) => row.mode === "confirm" && row.status === "pending");
    show(waiting, now.allowed);
    const allowed = await phone.showDueNotices(waiting.map((row) => ({ id: row.id, dueAt: new Date(row.scheduled_at), title: texts.title, body: row.subject || texts.noSubject })));
    if (!disposed && allowed !== now.allowed) show(now.waiting, allowed);
  }

  // One after the other, so an older list never replaces newer notices.
  const refresh = () => (running = running.then(read).catch((error: unknown) => console.warn("[mail] scheduled notices were not updated", mailError(error).code)));

  const stop = phone.subscribe((event) => {
    if (event.kind === "accountsChanged" || event.kind === "scheduler" || event.kind === "lifecycle") void refresh();
  });
  phone.setOutboxText(texts.outboxTitle, texts.outboxBody).catch((error: unknown) => console.warn("[mail] the text for unsent mail was not set", mailError(error).code));
  void refresh();

  return {
    get: () => now,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    refresh,
    dispose() {
      disposed = true;
      cancel();
      stop();
      listeners.clear();
    },
  };
}
