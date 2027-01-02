// Mail for checking the reader on a real phone: every hostile message that the unit tests know, and a
// long conversation. Nothing of it comes from an account, and nothing is sent.
import { hostileMail } from "../../../../../../packages/mail-html/test/hostile";
import { type MailSource, typedCalls } from "../../data/source";
import type { Wire } from "../../data";

const ACCOUNT: Wire.AccountSummary = { id: "check", email: "me@example.com", display_name: "Check" };
export const LONG = "long-50";
const LONG_COUNT = 100;
const START = Date.UTC(2027, 0, 1);

function email(id: string, number: number, more: Partial<Wire.Email>): Wire.Email {
  return {
    id, account_id: ACCOUNT.id, folder_id: "inbox", uid: number, message_id: `<${id}@example.com>`, in_reply_to: null, subject: id,
    from_address: "sender@example.com", from_name: `Sender ${number % 5}`, to_addresses: ACCOUNT.email, cc_addresses: null, bcc_addresses: null,
    date: new Date(START + number * 3_600_000).toISOString(), snippet: `Snippet of message ${number}`, is_read: number % 9 !== 0, is_starred: number % 20 === 0,
    is_draft: false, has_attachments: false, body_text: `Plain text of message ${number}`, body_html: null, raw_size: 1, created_at: "", mdn_requested: null, ...more,
  };
}

export type CheckMail = { source: MailSource; hostile: readonly Wire.Email[] };

/** `canary` is a server that should hear nothing until the pictures are allowed. */
export function checkMail(canary: string): CheckMail {
  const hostile = hostileMail(canary).map(({ name, html }, number) => email(`hostile-${number}`, number, { subject: name, body_html: html }));
  const long = Array.from({ length: LONG_COUNT }, (_, number) =>
    email(`long-${number}`, number, { subject: "A long conversation", body_html: `<h2>Message ${number}</h2>${"<p>The quick brown fox jumps over the lazy dog, again and again.</p>".repeat(3 + (number % 12))}` }),
  );
  const all = new Map([...hostile, ...long].map((message) => [message.id, message]));
  const settings = new Map<string, string>();
  const source: MailSource = {
    id: "check",
    kind: "phone",
    ...typedCalls(async (method, [first, second]) => {
      switch (method) {
        case "ListAccounts":
          return [ACCOUNT];
        case "GetEmail": {
          const found = all.get(String(first));
          return found ? { email: found, attachments: [] } : null;
        }
        case "ListThread":
          return String(second).startsWith("<long-") ? long : [];
        case "GetUnreadSummary":
          return { total_unread: 0, by_account: [] };
        case "GetAppSetting":
          return settings.get(String(first)) ?? null;
        case "SetAppSetting":
          settings.set(String(first), String(second));
          return null;
        case "ToggleStar": {
          const starred = all.get(String(first));
          if (starred) starred.is_starred = !starred.is_starred;
          return null;
        }
        case "ListFolders":
        case "ListLabels":
        case "ListEmailLabels":
        case "SearchContacts":
        case "FilterMutedMessageIds":
          return [];
        case "GetPendingMutationCount":
          return 0;
        case "IsThreadMuted":
          return false;
        case "GetEmailNote":
          return null;
        default:
          throw new Error(`${method} is not part of the check`);
      }
    }),
    subscribe: () => () => undefined,
    status: async () => ({ configured: true, opened: true }),
    handOff: async () => false,
    readAttachment: async () => new Uint8Array(),
  };
  return { source, hostile };
}
