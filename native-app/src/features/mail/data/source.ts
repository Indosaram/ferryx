// One place mail comes from: this phone's own engine, or the engine of a computer. Screens get a
// source and do not ask which it is, except for what only the phone can do.
import type { MailEvent } from "./events";
import { MailError } from "./errors";
import type { MailCommands, MailMethods } from "./methods";

export type MailStatus = {
  /** A mail store exists. Asking never makes one. */
  configured: boolean;
  opened: boolean;
};

export interface MailSource {
  /** "phone", or the key of the computer in the roster. */
  readonly id: string;
  readonly kind: "phone" | "computer";
  /** Fails with a `MailError`. */
  call<Name extends keyof MailMethods>(method: Name, ...args: MailMethods[Name]["args"]): Promise<MailMethods[Name]["result"]>;
  backend<Name extends keyof MailCommands>(command: Name, body: MailCommands[Name]["body"]): Promise<MailCommands[Name]["result"]>;
  /** Hears events in order. It neither makes a store nor opens one. */
  subscribe(listener: (event: MailEvent) => void): () => void;
  status(): Promise<MailStatus>;
  /**
   * What `DownloadAttachment` answered, handed to the person: `open` in another app, `save` where
   * they choose, `share`. False when they dismissed the sheet. MAIL_ATTACHMENT_BLOCKED with
   * `details.saveInstead` refuses to open a dangerous type.
   */
  handOff(token: string, action: "open" | "save" | "share", filename?: string): Promise<boolean>;
  readAttachment(token: string): Promise<Uint8Array>;
}

/** Sends one call and answers with its parsed result. */
export type MailCaller = (method: string, args: readonly unknown[]) => Promise<unknown>;

/** The typed calls over one way to send them. */
export function typedCalls(send: MailCaller): Pick<MailSource, "call" | "backend"> {
  return {
    // The engine reads a request as JSON text.
    call: (async (method: string, ...args: unknown[]) => {
      const answer = await send(method, args.map((arg) => (typeof arg === "object" && arg !== null ? JSON.stringify(arg) : arg)));
      if (method === "SendEmail") assertSent(answer);
      return answer ?? null;
    }) as MailSource["call"],
    backend: (async (command: string, body: unknown) => (await send("CallBackend", [command, JSON.stringify(body)])) ?? null) as MailSource["backend"],
  };
}

/** An answer without a known state is not a delivery, and sending again could send twice. */
function assertSent(answer: unknown): void {
  const status = typeof answer === "object" && answer !== null && "status" in answer ? answer.status : null;
  if (status !== "sent" && status !== "queued" && status !== "uncertain") {
    throw new MailError("MAIL_DELIVERY_UNKNOWN", "The mail engine did not say whether the message was sent");
  }
}
