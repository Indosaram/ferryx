// The messages of one list, page by page.
import type { Resource } from "./resource";
import type { MailSource } from "./source";
import type { EmailSummary, FolderType, SearchQuery, SmartCategory } from "./wire";

/** Names one list of one source. Without `accountId` it is every account. */
export type Mailbox =
  | { kind: "folder"; accountId: string; folderId: string }
  /** The same folder of every account, such as all inboxes. */
  | { kind: "unified"; folderType: FolderType }
  | { kind: "snoozed" | "pinned" | "reminders"; accountId?: string }
  | { kind: "category"; category: SmartCategory; accountId?: string }
  /** `server` also asks the mail servers, which takes longer and finds mail that is not on the phone. */
  | { kind: "search"; query: Omit<SearchQuery, "limit" | "offset">; server?: boolean };

export type MessagePage = { messages: readonly EmailSummary[]; hasMore: boolean };

export interface MessageList extends Resource<MessagePage> {
  /** Nothing happens while a page is on its way, and after the last one. */
  loadMore(): Promise<void>;
}

export const PAGE = 50;

/** Reads `limit` messages from `offset` on. */
type Shelf = (limit: number, offset: number) => Promise<readonly EmailSummary[]>;

export type Pager = {
  first(): Promise<MessagePage>;
  next(page: MessagePage): Promise<MessagePage>;
};

/** The lists that make up `mailbox`. `folders` answers with the folders of each account. */
async function shelvesOf(source: MailSource, mailbox: Mailbox, folders: (type: FolderType) => Promise<{ accountId: string; folderId: string }[]>): Promise<Map<string, Shelf>> {
  const one = (shelf: Shelf) => new Map([["", shelf]]);
  /** The engine answers these lists whole. */
  const whole = (read: () => Promise<readonly EmailSummary[]>) => one(async (_, offset) => (offset === 0 ? read() : []));
  switch (mailbox.kind) {
    case "folder":
      return one((limit, offset) => source.call("ListEmails", mailbox.accountId, mailbox.folderId, limit, offset));
    case "unified":
      return new Map(
        (await folders(mailbox.folderType)).map(({ accountId, folderId }) => [
          folderId,
          (limit: number, offset: number) => source.call("ListEmails", accountId, folderId, limit, offset),
        ]),
      );
    case "snoozed":
      return whole(() => source.call("ListSnoozedEmails", mailbox.accountId ?? ""));
    case "pinned":
      return whole(() => source.call("ListPinnedEmails", mailbox.accountId ?? ""));
    case "reminders":
      return whole(() => source.call("ListReminders", mailbox.accountId ?? ""));
    case "category":
      return one((limit, offset) => source.backend("ListBySmartCategory", { category: mailbox.category, account_id: mailbox.accountId, limit, offset }));
    case "search": {
      const method = mailbox.server ? "SearchEmailsRemote" : "SearchEmails";
      return one(async (limit, offset) => (await source.call(method, { ...mailbox.query, limit, offset })).emails);
    }
  }
}

const newestFirst = (messages: readonly EmailSummary[]): EmailSummary[] =>
  messages
    .map((message) => ({ message, at: Date.parse(message.date) || 0 }))
    .sort((a, b) => b.at - a.at)
    .map(({ message }) => message);

/**
 * Pages over every shelf of a mailbox with an offset of its own for each. An account that fails
 * does not hide the others: `failed` hears it, and only when none answers does the read fail.
 */
export function createPager(source: MailSource, mailbox: Mailbox, folders: Parameters<typeof shelvesOf>[2], failed: (error: unknown) => void): Pager {
  let loaded = new Map<string, number>();
  let more = new Set<string>();
  /** A page that was asked for before the last `first` no longer fits. */
  let round = 0;

  async function readShelves(shelves: Map<string, Shelf>, range: (key: string) => { limit: number; offset: number }) {
    const keys = [...shelves.keys()];
    const answers = await Promise.allSettled(
      [...shelves].map(async ([key, shelf]) => {
        const { limit, offset } = range(key);
        const messages = await shelf(limit, offset);
        return { key, messages, offset, full: messages.length >= limit };
      }),
    );
    const read = answers.flatMap((answer) => (answer.status === "fulfilled" ? [answer.value] : []));
    const errors = answers.flatMap((answer) => (answer.status === "rejected" ? [answer.reason as unknown] : []));
    if (errors.length > 0 && read.length === 0) throw errors[0];
    for (const error of errors) failed(error);
    return { read, unread: keys.filter((key) => !read.some((one) => one.key === key)) };
  }

  const page = (messages: readonly EmailSummary[]): MessagePage => ({
    messages: mailbox.kind === "unified" ? newestFirst(messages) : messages,
    hasMore: more.size > 0,
  });

  return {
    /** Reads as much as was loaded before, so a refresh never shortens the list. */
    async first() {
      const mine = ++round;
      const shelves = await shelvesOf(source, mailbox, folders);
      const { read } = await readShelves(shelves, (key) => ({ limit: Math.max(PAGE, loaded.get(key) ?? 0), offset: 0 }));
      if (mine === round) {
        loaded = new Map(read.map(({ key, messages }) => [key, messages.length]));
        more = new Set(read.filter(({ full }) => full).map(({ key }) => key));
      }
      return page(read.flatMap(({ messages }) => messages));
    },
    async next(current) {
      const mine = round;
      const shelves = await shelvesOf(source, mailbox, folders);
      const waiting = new Map([...shelves].filter(([key]) => more.has(key)));
      if (waiting.size === 0) return { ...current, hasMore: false };
      const { read, unread } = await readShelves(waiting, (key) => ({ limit: PAGE, offset: loaded.get(key) ?? 0 }));
      if (mine !== round) return current;
      for (const { key, messages, offset } of read) loaded.set(key, offset + messages.length);
      // Mail that arrived since has moved the rest down, so a page can begin with messages of the last.
      const known = new Set(current.messages.map(({ id }) => id));
      const fresh = read.flatMap(({ messages }) => messages).filter(({ id }) => !known.has(id));
      more = new Set([...unread, ...read.filter(({ full }) => full).map(({ key }) => key)]);
      return page([...current.messages, ...fresh]);
    },
  };
}
