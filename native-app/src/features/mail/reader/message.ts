// What the screen reads out of a message. No state and no engine here.
import { isPotentialIdnHomograph } from "../../../../../packages/mail-html/src/languageDetect";
import { parseAddressList } from "../../../../../ui/src/mail/app/utils/addresses";
import { mailError, type Wire } from "../data";
import { readerWords as say } from "./words";

export { isPotentialIdnHomograph, parseAddressList };

export const senderName = (message: Pick<Wire.Email, "from_name" | "from_address">): string => message.from_name || message.from_address;

/** The bare address of `Ada <ada@example.com>`, in small letters. The last one counts: a name can look like an address too. */
export const addressOf = (recipient: string): string => (/<([^<>]+)>\s*$/.exec(recipient)?.[1] ?? recipient).trim().toLowerCase();

const DAY = 86_400_000;

/** "5 min ago" within a week, then the date. Empty when the date cannot be read. */
export function relativeDate(date: string, now = new Date()): string {
  const then = new Date(date);
  const passed = now.getTime() - then.getTime();
  if (Number.isNaN(passed)) return "";
  if (passed < 0 || passed >= 7 * DAY) {
    return then.toLocaleDateString(undefined, { month: "short", day: "numeric", ...(then.getFullYear() === now.getFullYear() ? {} : { year: "numeric" }) });
  }
  const minutes = Math.floor(passed / 60_000);
  if (minutes < 1) return say.time.now;
  if (minutes < 60) return say.time.minutes(minutes);
  const hours = Math.floor(minutes / 60);
  return hours < 24 ? say.time.hours(hours) : say.time.days(Math.floor(hours / 24));
}

/** The day and time of one message in a conversation; the year only when it is another one. */
export function messageTime(date: string, now = new Date()): string {
  const then = new Date(date);
  if (Number.isNaN(then.getTime())) return "";
  const year = then.getFullYear() === now.getFullYear() ? {} : ({ year: "numeric" } as const);
  return then.toLocaleString(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit", ...year });
}

export function fileSize(bytes: number): string {
  const { bytes: one, kilo, mega, giga } = say.size;
  if (bytes < 1024) return `${bytes} ${one}`;
  const [size, unit] = bytes < 1024 ** 2 ? [bytes / 1024, kilo] : bytes < 1024 ** 3 ? [bytes / 1024 ** 2, mega] : [bytes / 1024 ** 3, giga];
  return `${size < 10 ? size.toFixed(1) : Math.round(size)} ${unit}`;
}

export type LinkTarget = { kind: "compose"; address: string } | { kind: "open"; url: string } | { kind: "insecure"; url: string };

/** What a tapped link of a message may do; null for everything that is not for the web or for mail. */
export function linkTarget(href: string): LinkTarget | null {
  let url: URL;
  try {
    url = new URL(href);
  } catch {
    return null;
  }
  const { protocol, pathname } = url;
  if (protocol === "https:") return { kind: "open", url: href };
  if (protocol === "http:") return { kind: "insecure", url: href };
  if (protocol !== "mailto:") return null;
  const address = firstRecipient(pathname);
  return address ? { kind: "compose", address } : { kind: "open", url: href };
}

function firstRecipient(path: string): string | null {
  try {
    const first = decodeURIComponent(path).split(",")[0]?.trim() ?? "";
    return first.includes("@") ? first : null;
  } catch {
    return null;
  }
}

/** How a message is protected, by the marks of PGP and S/MIME in its text. */
export function protectionOf({ body_text, body_html }: Pick<Wire.Email, "body_text" | "body_html">) {
  const text = body_text ?? "";
  const either = (mark: string) => text.includes(mark) || (body_html ?? "").includes(mark);
  return {
    pgpEncrypted: text.includes("-----BEGIN PGP MESSAGE-----"),
    pgpSigned: text.includes("-----BEGIN PGP SIGNED MESSAGE-----"),
    smimeEncrypted: either("application/pkcs7-mime") || either("application/x-pkcs7-mime") || text.includes("enveloped-data"),
    smimeSigned: either("application/pkcs7-signature") || either("application/x-pkcs7-signature") || text.includes("signed-data") || text.includes("multipart/signed"),
  };
}

const NEWEST_UNREAD_OPEN = 5;

export const oldestFirst = (messages: readonly Wire.EmailSummary[]): Wire.EmailSummary[] =>
  [...messages].sort((one, other) => (new Date(one.date).getTime() || 0) - (new Date(other.date).getTime() || 0));

/** The messages of a conversation that start open: the chosen one, the newest one and the newest unread ones. */
export function openAtFirst(messages: readonly Wire.EmailSummary[], chosen: string): ReadonlySet<string> {
  const open = new Set([chosen]);
  const newest = messages.at(-1);
  if (newest) open.add(newest.id);
  for (const { id } of messages.filter((message) => !message.is_read && !open.has(message.id)).slice(-NEWEST_UNREAD_OPEN)) open.add(id);
  return open;
}

/** Recipients of a reply; your own address only when nobody else is left. */
export function replyRecipients(email: Wire.Email, own: string | undefined, all: boolean): { to: string[]; cc?: string[] } {
  const isOwn = (recipient: string) => addressOf(recipient) === own?.toLowerCase();
  const to = [email.from_address];
  const cc: string[] = [];
  if (all) {
    const known = new Set(to.map(addressOf));
    const add = (list: string[], recipients: string[]) => {
      for (const recipient of recipients) {
        if (known.has(addressOf(recipient))) continue;
        known.add(addressOf(recipient));
        list.push(recipient);
      }
    };
    add(to, parseAddressList(email.to_addresses));
    add(cc, parseAddressList(email.cc_addresses));
  }
  const others = to.filter((recipient) => !isOwn(recipient));
  const copies = cc.filter((recipient) => !isOwn(recipient));
  return { to: others.length > 0 ? others : to, ...(copies.length > 0 ? { cc: copies } : {}) };
}

export const replySubject = (subject: string): string => (/^re:/i.test(subject) ? subject : `Re: ${subject}`);

/** In-Reply-To and References, which keep a reply in its conversation. */
export function replyThreading(context: Wire.ReplyContext, messageId: string): Pick<Wire.ComposeEmailRequest, "in_reply_to" | "references"> {
  const answered = context.original_message_id ?? messageId;
  const references = [...new Set([...(context.original_references?.split(/\s+/).filter(Boolean) ?? []), ...(answered ? [answered] : [])])].join(" ");
  return { in_reply_to: answered || undefined, references: references || undefined };
}

/** One plain sentence for a failed AI action, and whether the AI settings can help. */
export function assistantProblem(error: unknown, otherwise: string): { text: string; settings: boolean } {
  switch (mailError(error).code) {
    case "MAIL_AI_NOT_CONFIGURED":
      return { text: say.assistant.notConfigured, settings: true };
    case "ASSISTANT_EXCLUDED":
      return { text: say.assistant.excluded, settings: false };
    default:
      return { text: otherwise, settings: false };
  }
}
