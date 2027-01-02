// A mail source for tests: each method answers from a table, and the test sends the events.
import { settle } from "../../../connection/testing/fakes";
import type { MailAlertsApi } from "../../../../../ui/src/mail/mailAlerts";
import type { MailEvent } from "./events";
import type { MailCommands, MailMethods } from "./methods";
import { MailError } from "./errors";
import type { Inbound, PhoneMail, SignInProvider } from "./phone";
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

const alertsOf = (given: Partial<MailAlertsApi> = {}): MailAlertsApi => ({
  overview: async () => ({ permission: true, platform: "android", filtering: false, accounts: [] }),
  delivery: async () => ({ bestEffort: false, accountIds: [], lateAccountIds: [] }),
  attention: async () => [],
  set: async () => ({ problem: null, revokedHandle: null }),
  requestPermission: async () => undefined,
  openSettings: async () => undefined,
  graphConsent: async () => undefined,
  googleIdToken: async () => "google-token",
  hostSelect: async (phoneAccountId) => ({ accountEmail: "a@example.com", phoneAccountId, mailboxHandle: "h1", relayUrl: "", capability: "" }),
  hostRemove: async () => undefined,
  setComputer: async () => undefined,
  setFast: async () => ({ problem: null, revokedHandle: null }),
  ...given,
});

/** This phone's mail for tests. `signIn` decides what the browser answers. */
export function fakePhoneMail(answers: Answers = {}, options: { alerts?: Partial<MailAlertsApi>; status?: MailStatus; signIn?: (provider: SignInProvider, accountId?: string) => Promise<void> } = {}) {
  const fake = fakeMailSource(answers, options);
  const status = { ...(options.status ?? { configured: true, opened: true }) };
  const inboundListeners = new Set<() => void>();
  const failureListeners = new Set<(code: string) => void>();
  const inbound: Inbound[] = [];
  const signIns: [SignInProvider, string | undefined][] = [];
  const notices: { id: string; dueAt: Date; title: string; body: string }[][] = [];
  const done = { resets: 0, cancels: 0, noticesAllowed: true, resetFails: null as MailError | null };
  let cancel: ((error: unknown) => void) | null = null;
  const phone: PhoneMail = {
    ...fake.source,
    kind: "phone",
    status: async () => ({ ...status }),
    signIn(provider, accountId) {
      signIns.push([provider, accountId]);
      return Promise.race([
        (options.signIn ?? (async () => undefined))(provider, accountId).then(async () => {
          status.configured = true;
          await fake.send({ kind: "accountsChanged", accountId: "" });
        }),
        new Promise<never>((_, reject) => void (cancel = reject)),
      ]);
    },
    async cancelSignIn() {
      done.cancels += 1;
      cancel?.(new MailError("OAUTH_CANCELLED", "cancelled"));
      return cancel !== null;
    },
    onSignInFailure(listener) {
      failureListeners.add(listener);
      return () => failureListeners.delete(listener);
    },
    async reset() {
      if (done.resetFails) throw done.resetFails;
      done.resets += 1;
      status.configured = false;
      await fake.send({ kind: "accountsChanged", accountId: "" });
    },
    takeInbound: async () => inbound.shift() ?? null,
    onInbound(listener) {
      inboundListeners.add(listener);
      return () => inboundListeners.delete(listener);
    },
    async showDueNotices(next) {
      notices.push([...next]);
      return done.noticesAllowed;
    },
    setOutboxText: async () => undefined,
    alerts: alertsOf(options.alerts),
    dispose() {},
  };
  return {
    ...fake, phone, status, done, signIns, notices,
    failSignIn: (code: string) => failureListeners.forEach((listener) => listener(code)),
    share(next: Inbound) {
      inbound.push(next);
      for (const listener of inboundListeners) listener();
    },
  };
}

const DEFAULTS: Record<string, unknown> = {
  ListAccounts: [],
  ListFolders: [],
  ListEmails: [],
  ListSavedSearches: [],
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
