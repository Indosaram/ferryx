// What asks for the mail of this phone from outside the mail screens: a tapped notice, a share, a
// mailto: link. Each request waits until an account can be shown and is taken once.
import type { Inbound, PhoneMail } from "./phone";
import { mailError } from "./errors";

export type MailRequest =
  | { kind: "open" }
  /** The prompt of a scheduled mail that is due. */
  | { kind: "scheduled"; id: string }
  | { kind: "message"; accountId: string; emailId: string }
  | { kind: "compose"; inbound: Inbound };

const ID = /^[A-Za-z0-9._-]+$/;

/** The request in a link such as `/?panel=mail&scheduled=<id>`, or null when it is not about mail. */
export function parseMailLink(link: string): MailRequest | null {
  const at = link.indexOf("?");
  if (at < 0) return null;
  const query = new Map<string, string>();
  for (const part of link.slice(at + 1).split("#")[0]!.split("&")) {
    // An ID may end in "=" itself.
    const [, name = "", value = ""] = /^([^=]*)=?(.*)$/.exec(part) ?? [];
    try {
      query.set(name, decodeURIComponent(value));
    } catch {
      return null;
    }
  }
  if (query.get("panel") !== "mail") return null;
  const scheduled = query.get("scheduled");
  if (scheduled !== undefined) return ID.test(scheduled) ? { kind: "scheduled", id: scheduled } : null;
  const [accountId, emailId] = [query.get("accountId"), query.get("emailId")];
  return accountId && emailId ? { kind: "message", accountId, emailId } : { kind: "open" };
}

export type MailRequests = {
  add(request: MailRequest): void;
  /** True when the link was about mail. */
  addLink(link: string): boolean;
  /** Each request goes to one handler, at once or as soon as there is one. */
  handle(handler: (request: MailRequest) => void): () => void;
  /** Without a readable account everything waits, and shared files stay where they are. */
  setReady(ready: boolean): void;
  dispose(): void;
};

export function createMailRequests(phone: Pick<PhoneMail, "takeInbound" | "onInbound">): MailRequests {
  let waiting: MailRequest[] = [];
  const handlers: ((request: MailRequest) => void)[] = [];
  let ready = false;
  let taking = false;
  let again = false;

  function deliver() {
    const handler = handlers.at(-1);
    if (!ready || !handler) return;
    for (const request of waiting.splice(0)) handler(request);
  }

  function add(request: MailRequest) {
    // A newer request for the same kind of thing is the one that is meant; a share is never dropped.
    if (request.kind !== "compose") waiting = waiting.filter((other) => other.kind === "compose");
    waiting.push(request);
    deliver();
  }

  /** The engine forgets what it gives out, so it is only asked while somebody can show it. */
  async function takeInbound(): Promise<void> {
    again = true;
    if (taking) return;
    taking = true;
    try {
      while (again && ready && handlers.length > 0) {
        again = false;
        const inbound = await phone.takeInbound();
        if (!inbound) continue;
        again = true;
        add({ kind: "compose", inbound });
      }
    } catch (error) {
      console.warn("[mail] what was shared could not be read", mailError(error).code);
    } finally {
      taking = false;
    }
  }

  const stop = phone.onInbound(() => void takeInbound());
  return {
    add,
    addLink(link) {
      const request = parseMailLink(link);
      if (request) add(request);
      return request !== null;
    },
    handle(handler) {
      handlers.push(handler);
      deliver();
      void takeInbound();
      return () => {
        const at = handlers.indexOf(handler);
        if (at >= 0) handlers.splice(at, 1);
      };
    },
    setReady(next) {
      ready = next;
      deliver();
      void takeInbound();
    },
    dispose: stop,
  };
}
