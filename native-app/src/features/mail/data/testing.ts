// A mail source for tests: each method answers from a table, and the test sends the events.
import { settle } from "../../../connection/testing/fakes";
import type { MailEvent } from "./events";
import type { MailCommands, MailMethods } from "./methods";
import { type MailSource, type MailStatus, typedCalls } from "./source";
import type { AccountSummary, EmailSummary, Folder, FolderType } from "./wire";

type Answers = {
  [Name in keyof MailMethods]?: (...args: MailMethods[Name]["args"]) => MailMethods[Name]["result"] | Promise<MailMethods[Name]["result"]>;
} & { [Name in keyof MailCommands]?: (body: MailCommands[Name]["body"]) => MailCommands[Name]["result"] | Promise<MailCommands[Name]["result"]> };

export function fakeMailSource(answers: Answers = {}, { kind = "phone", status = { configured: true, opened: true } }: { kind?: MailSource["kind"]; status?: MailStatus } = {}) {
  const calls: { method: string; args: readonly unknown[] }[] = [];
  const handed: unknown[][] = [];
  const listeners = new Set<(event: MailEvent) => void>();
  const parse = (arg: unknown) => (typeof arg === "string" && /^[[{]/.test(arg) ? (JSON.parse(arg) as unknown) : arg);
  const source: MailSource = {
    id: kind === "phone" ? "phone" : "computer-1",
    kind,
    ...typedCalls(async (name, sent) => {
      const method = name === "CallBackend" ? String(sent[0]) : name;
      const args = (name === "CallBackend" ? sent.slice(1) : sent).map(parse);
      calls.push({ method, args });
      const answer = answers[method as keyof Answers] as ((...given: unknown[]) => unknown) | undefined;
      return answer?.(...args) ?? DEFAULTS[method] ?? null;
    }),
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    status: async () => status,
    async handOff(...call) {
      handed.push(call);
      return true;
    },
    readAttachment: async () => new Uint8Array([1, 2, 3]),
  };
  return {
    source,
    answers,
    calls,
    handed,
    called: (method: keyof MailMethods | keyof MailCommands) => calls.filter((call) => call.method === method).map((call) => call.args),
    /** Sends one event and lets everything it started finish. */
    async send(event: MailEvent) {
      for (const listener of [...listeners]) listener(event);
      await settle();
    },
  };
}

const DEFAULTS: Record<string, unknown> = {
  ListAccounts: [],
  ListFolders: [],
  ListEmails: [],
  ListThread: [],
  FilterMutedMessageIds: [],
  GetPendingMutationCount: 0,
  GetUnreadSummary: { total_unread: 0, by_account: [] },
};

export const account = (id: string, more: Partial<AccountSummary> = {}): AccountSummary => ({ id, email: `${id}@example.com`, display_name: id, ...more });

export const folder = (id: string, accountId: string, type: FolderType = "Inbox", unread = 0): Folder => ({
  id,
  account_id: accountId,
  name: type,
  path: type.toUpperCase(),
  folder_type: type,
  unread_count: unread,
  total_count: 10,
});

/** Higher numbers are newer. */
export const message = (number: number, more: Partial<EmailSummary> = {}): EmailSummary => ({
  id: `m${number}`,
  account_id: "a",
  folder_id: "a-inbox",
  uid: number,
  message_id: `<m${number}@example.com>`,
  subject: `Subject ${number}`,
  from_address: "sender@example.com",
  from_name: "Sender",
  date: new Date(Date.UTC(2027, 0, 1) + number * 60_000).toISOString(),
  snippet: "",
  is_read: false,
  is_starred: false,
  is_draft: false,
  has_attachments: false,
  ...more,
});
