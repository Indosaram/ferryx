import { createContext, type ReactNode, useContext, useMemo, useSyncExternalStore } from "react";

import type { Snapshot } from "./resource";
import type { Mailbox, MessageList, MessagePage } from "./mailbox";
import type { MailHealth, MailStore } from "./store";
import type { AccountSummary, EmailDetail, EmailSummary, Folder } from "./wire";

const StoreContext = createContext<MailStore | null>(null);

/** Gives the screens below it the mail of one source. Another source needs another `key`, so that no screen mixes two. */
export function MailStoreProvider({ store, children }: { store: MailStore | null; children: ReactNode }) {
  return <StoreContext.Provider value={store}>{children}</StoreContext.Provider>;
}

/** Null while the chosen place has no connection. */
export const useMailStoreNow = (): MailStore | null => useContext(StoreContext);

export function useMailStore(): MailStore {
  const store = useMailStoreNow();
  if (!store) throw new Error("useMailStore needs a MailStoreProvider above it");
  return store;
}

/** `refresh` is for a pull or a retry; what the engine reports is read again by itself. */
export type Read<T> = Snapshot<T> & { refresh(): Promise<void> };

type Readable<T> = { get(): Snapshot<T>; subscribe(listener: () => void): () => void; refresh(): Promise<void> };

function useRead<T>(resource: Readable<T>): Read<T> {
  const snapshot = useSyncExternalStore(resource.subscribe, resource.get);
  return useMemo(() => ({ ...snapshot, refresh: resource.refresh }), [snapshot, resource]);
}

const NOTHING: Snapshot<never> = { value: null, error: null, reading: false };
const nothing: Readable<never> = { get: () => NOTHING, subscribe: () => () => {}, refresh: () => Promise.resolve() };

export const useAccounts = (): Read<readonly AccountSummary[]> => useRead(useMailStore().accounts);

export const useUnread = (): number => useRead(useMailStore().unread).value ?? 0;

export function useFolders(accountId: string | null): Read<readonly Folder[]> {
  const store = useMailStore();
  return useRead<readonly Folder[]>(accountId === null ? nothing : store.folders(accountId));
}

export function useMessages(mailbox: Mailbox): Read<MessagePage> & Pick<MessageList, "loadMore"> {
  const list = useMailStore().messages(mailbox);
  const read = useRead(list);
  return useMemo(() => ({ ...read, loadMore: list.loadMore }), [read, list]);
}

/** The conversation of a message, oldest first. */
export function useThread(message: Pick<EmailSummary, "account_id" | "message_id"> | null): Read<readonly EmailSummary[]> {
  const store = useMailStore();
  return useRead<readonly EmailSummary[]>(message === null ? nothing : store.thread(message.account_id, message.message_id));
}

/** One message with its body and attachments. */
export function useMessage(emailId: string | null): Read<EmailDetail> {
  const store = useMailStore();
  return useRead<EmailDetail>(emailId === null ? nothing : store.message(emailId));
}

export function useMailHealth(): MailHealth {
  const { health } = useMailStore();
  return useSyncExternalStore(health.subscribe, health.get);
}
