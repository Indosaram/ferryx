// Everything the mail screens show of one source: read once, kept while the app runs, and read again
// when the engine reports a change. Mail content is never written anywhere but the engine's own store.
import type { Clock, NetworkPort } from "../../../connection/types";
import { type ArrivalBatch, createArrivals } from "./arrivals";
import { type MailError, mailError, needsSignIn } from "./errors";
import type { Lifecycle, MailEvent } from "./events";
import { createPager, type Mailbox, type MessageList, type MessagePage } from "./mailbox";
import { createResource, moment, type OwnedResource, type Resource } from "./resource";
import type { MailSource } from "./source";
import type { AccountSummary, EmailDetail, EmailSummary, Folder, FolderType } from "./wire";

/** Bodies nobody looks at are let go beyond this many. */
const KEPT_BODIES = 40;
const KEPT_LISTS = 20;
const MAX_RETRIES = 20;

/** What is true of the source as a whole. */
export type MailHealth = {
  /** `partial`: the phone is online, but no account that reported its state is connected. */
  network: "online" | "partial" | "offline";
  lifecycle: Lifecycle;
  syncing: boolean;
  /** Changes made offline that wait for their server. */
  pendingChanges: number;
  /** Accounts that must sign in again, with the newest reason. */
  signIn: ReadonlyMap<string, { provider: string; reason: string }>;
  /** Bodies being indexed for the search. */
  indexing: { completed: number; total: number } | null;
};

/** Something to tell the person once. */
export type MailNotice =
  | { kind: "syncFailed"; accountId: string }
  | { kind: "accountFailed"; error: MailError }
  | { kind: "snoozeReturned"; emailId: string }
  | { kind: "reminder"; emailId: string }
  | { kind: "changeRefused"; accountId: string; count: number; op: string }
  | { kind: "outbox"; state: "queued" | "flushed" | "failed"; count: number }
  | { kind: "scheduled"; state: "sent" | "failed" | "uncertain"; itemId: string; error: string | null }
  | { kind: "agentSend"; state: "queued" | "sent" | "cancelled" | "failed"; itemId: string; error: string | null }
  | { kind: "retried"; label: string; ok: boolean };

/** A change the screens show before the engine confirmed it. */
export type MessageChange = {
  ids: readonly string[];
  /** Leaves every list: archived, deleted, moved or snoozed. */
  gone?: boolean;
  read?: boolean;
  starred?: boolean;
};

export type MailStore = {
  readonly source: MailSource;
  readonly accounts: Resource<readonly AccountSummary[]>;
  /** Unread mail in the inboxes. */
  readonly unread: Resource<number>;
  folders(accountId: string): Resource<readonly Folder[]>;
  messages(mailbox: Mailbox): MessageList;
  /** Oldest first, the messages that belong to the one with `messageId`. */
  thread(accountId: string, messageId: string): Resource<readonly EmailSummary[]>;
  /** The whole message with its body and attachments. */
  message(emailId: string): Resource<EmailDetail>;
  /**
   * Shows `change` at once and takes it back if `work` fails. To offer an undo, let `work` wait for
   * it and reject. Rejects with the error of `work`.
   */
  change(change: MessageChange, work: () => Promise<unknown>): Promise<void>;
  /** Asks the servers for new mail, in every account or one. */
  sync(accountId?: string): Promise<void>;
  /** Runs `work` again once the account is signed in. Lost when the app ends. */
  retryAfterSignIn(accountId: string, label: string, work: () => Promise<unknown>): void;
  readonly health: { get(): MailHealth; subscribe(listener: () => void): () => void };
  onNotice(listener: (notice: MailNotice) => void): () => void;
  /** New mail that deserves a sound: at most one call for mail that arrives together. */
  onArrival(listener: (batch: ArrivalBatch) => void): () => void;
  onEvent(listener: (event: MailEvent) => void): () => void;
  dispose(): void;
};

type PendingChange = MessageChange & {
  /** How it moves the unread counts of the folders. */
  unread: ReadonlyMap<string, number>;
  /** When the engine had it. */
  confirmed: number | null;
};

export type StorePorts = { clock: Clock; network: NetworkPort };

const keyOf = (mailbox: Mailbox) => JSON.stringify(mailbox, mailboxKeys(mailbox));
/** One order of the fields, so that equal mailboxes share one list. */
const mailboxKeys = (mailbox: Mailbox) => [...new Set([...Object.keys(mailbox), ...("query" in mailbox ? Object.keys(mailbox.query) : [])])].sort();

export function createMailStore(source: MailSource, { clock, network }: StorePorts): MailStore {
  const lists = new Map<string, { resource: OwnedResource<MessagePage>; list: MessageList; readonly watched: boolean }>();
  const folders = new Map<string, OwnedResource<readonly Folder[]>>();
  const threads = new Map<string, OwnedResource<readonly EmailSummary[]>>();
  const bodies = new Map<string, OwnedResource<EmailDetail>>();
  const changes = new Set<PendingChange>();
  const retries = new Map<string, { label: string; work: () => Promise<unknown> }[]>();
  const connected = new Map<string, boolean>();
  const syncing = new Set<string>();
  const healthListeners = new Set<() => void>();
  const noticeListeners = new Set<(notice: MailNotice) => void>();
  const eventListeners = new Set<(event: MailEvent) => void>();
  let generation = 0;
  let disposed = false;

  // --- What the engine has not confirmed yet ----------------------------------------------------

  /** The changes that a value whose read began then cannot contain. */
  const newerThan = (began: number) => [...changes].filter(({ confirmed }) => confirmed === null || confirmed > began);
  const changed = <T extends Pick<EmailSummary, "id" | "is_read" | "is_starred">>(message: T, by: readonly PendingChange[]): T => {
    let next = message;
    for (const { ids, read, starred } of by) {
      if (!ids.includes(message.id)) continue;
      if (read !== undefined && next.is_read !== read) next = { ...next, is_read: read };
      if (starred !== undefined && next.is_starred !== starred) next = { ...next, is_starred: starred };
    }
    return next;
  };
  const viewMessages = (messages: readonly EmailSummary[], began: number) => {
    const by = newerThan(began);
    if (by.length === 0) return messages;
    return messages.filter(({ id }) => !by.some(({ ids, gone }) => gone && ids.includes(id))).map((message) => changed(message, by));
  };
  const viewFolders = (all: readonly Folder[], began: number) =>
    all.map((folder) => {
      const by = newerThan(began).reduce((sum, { unread: delta }) => sum + (delta.get(folder.id) ?? 0), 0);
      return by === 0 ? folder : { ...folder, unread_count: Math.max(0, folder.unread_count + by) };
    });

  const resources = (): OwnedResource<never>[] =>
    [accounts, unread, ...folders.values(), ...[...lists.values()].map(({ resource }) => resource), ...threads.values(), ...bodies.values()] as unknown as OwnedResource<never>[];
  const showChanges = () => {
    for (const resource of [...folders.values(), ...[...lists.values()].map((entry) => entry.resource), ...threads.values(), ...bodies.values()]) resource.changed();
  };

  // --- What is read -----------------------------------------------------------------------------

  const accounts = createResource<readonly AccountSummary[]>(() => source.call("ListAccounts"));
  const unread = createResource(async () => Math.max(0, (await source.call("GetUnreadSummary")).total_unread));

  function foldersOf(accountId: string) {
    return kept(folders, accountId, Number.POSITIVE_INFINITY, () => createResource<readonly Folder[]>(() => source.call("ListFolders", accountId), viewFolders));
  }

  /** The folder of this type in every account that has one. */
  async function foldersOfType(type: FolderType) {
    const all = await Promise.all(
      (await valueOf(accounts)).map(async ({ id }) => {
        try {
          return (await valueOf(foldersOf(id))).filter((folder) => folder.folder_type === type).slice(0, 1).map((folder) => ({ accountId: id, folderId: folder.id }));
        } catch (error) {
          notify({ kind: "accountFailed", error: mailError(error) });
          return [];
        }
      }),
    );
    return all.flat();
  }

  function messages(mailbox: Mailbox): MessageList {
    return kept(lists, keyOf(mailbox), KEPT_LISTS, () => {
      const pager = createPager(source, mailbox, foldersOfType, (error) => notify({ kind: "accountFailed", error: mailError(error) }));
      const resource = createResource(pager.first, (page: MessagePage, began) => ({ ...page, messages: viewMessages(page.messages, began) }));
      const list: MessageList = {
        get: resource.get,
        subscribe: resource.subscribe,
        refresh: resource.refresh,
        loadMore: async () => {
          if (resource.get().value?.hasMore) await resource.extend(pager.next);
        },
      };
      return {
        resource,
        list,
        get watched() {
          return resource.watched;
        },
      };
    }).list;
  }

  // --- Changes ----------------------------------------------------------------------------------

  /** How the unread counts of the folders move when these messages are read, or leave. */
  function unreadBy({ ids, gone, read }: MessageChange): ReadonlyMap<string, number> {
    const by = new Map<string, number>();
    const seen = new Set<string>();
    for (const { resource } of lists.values()) {
      for (const { id, folder_id: folder, is_read: wasRead } of resource.get().value?.messages ?? []) {
        if (seen.has(id) || !ids.includes(id)) continue;
        seen.add(id);
        const step = gone ? (wasRead ? 0 : -1) : read === undefined || read === wasRead ? 0 : read ? -1 : 1;
        if (step !== 0) by.set(folder, (by.get(folder) ?? 0) + step);
      }
    }
    return by;
  }

  async function change(wanted: MessageChange, work: () => Promise<unknown>): Promise<void> {
    const mine: PendingChange = { ...wanted, unread: unreadBy(wanted), confirmed: null };
    changes.add(mine);
    showChanges();
    try {
      await work();
      // The engine has it now. Each value keeps the change until it was read again, so nothing flickers.
      mine.confirmed = moment();
      await reread();
    } finally {
      changes.delete(mine);
      showChanges();
    }
  }

  async function reread(): Promise<void> {
    const waits: Promise<void>[] = [];
    for (const resource of [unread, ...folders.values(), ...[...lists.values()].map((entry) => entry.resource), ...threads.values(), ...bodies.values()] as OwnedResource<unknown>[]) {
      if (resource.watched) waits.push(resource.refresh());
      else resource.stale();
    }
    await Promise.all(waits);
  }

  // --- Events -----------------------------------------------------------------------------------

  let health: MailHealth = { network: network.online() ? "online" : "offline", lifecycle: "ready", syncing: false, pendingChanges: 0, signIn: new Map(), indexing: null };
  const setHealth = (next: Partial<MailHealth>) => {
    health = { ...health, ...next };
    for (const listener of [...healthListeners]) listener();
  };
  const networkNow = (): MailHealth["network"] => {
    if (!network.online()) return "offline";
    return connected.size > 0 && ![...connected.values()].includes(true) ? "partial" : "online";
  };
  const notify = (notice: MailNotice) => {
    for (const listener of [...noticeListeners]) listener(notice);
  };
  const warn = (what: string) => (error: unknown) => console.warn(`[mail] ${what}`, mailError(error).code);

  const countPending = () =>
    source.call("GetPendingMutationCount").then((count) => {
      if (!disposed) setHealth({ pendingChanges: count });
    }, warn("the changes made offline were not counted"));

  const arrivals = createArrivals({
    clock,
    muted: (accountId, ids) => source.call("FilterMutedMessageIds", accountId, ids),
    thread: async (accountId, messageId) => (await source.call("ListThread", accountId, messageId)).map((message) => message.message_id),
    flush: () => reread(),
  });

  async function retry(accountId: string): Promise<void> {
    const waiting = retries.get(accountId) ?? [];
    retries.delete(accountId);
    await Promise.all(
      waiting.map(async ({ label, work }) => {
        try {
          await work();
          notify({ kind: "retried", label, ok: true });
        } catch {
          notify({ kind: "retried", label, ok: false });
        }
      }),
    );
  }

  function forgetAccounts(known: ReadonlySet<string>) {
    for (const id of connected.keys()) if (!known.has(id)) connected.delete(id);
    for (const id of retries.keys()) if (!known.has(id)) retries.delete(id);
    for (const id of syncing) if (!known.has(id)) syncing.delete(id);
    for (const [id, resource] of folders) {
      if (known.has(id)) continue;
      folders.delete(id);
      resource.clear();
    }
    const signIn = new Map([...health.signIn].filter(([id]) => known.has(id)));
    setHealth({ signIn, syncing: syncing.size > 0, network: networkNow() });
  }

  async function accountsChanged() {
    await accounts.refresh();
    const { value, error } = accounts.get();
    if (disposed || error || !value) return;
    forgetAccounts(new Set(value.map(({ id }) => id)));
    await reread();
  }

  function onEvent(event: MailEvent) {
    switch (event.kind) {
      case "accountsChanged":
        void accountsChanged();
        break;
      case "authRequired":
        setHealth({ signIn: new Map(health.signIn).set(event.accountId, { provider: event.provider, reason: event.reason }) });
        break;
      case "authRefreshSucceeded": {
        const signIn = new Map(health.signIn);
        signIn.delete(event.accountId);
        setHealth({ signIn });
        void retry(event.accountId);
        break;
      }
      case "newMail":
        arrivals.add(event);
        break;
      case "sync":
        if (event.state === "started") syncing.add(event.accountId);
        else if (event.accountId) syncing.delete(event.accountId);
        else syncing.clear();
        setHealth({ syncing: syncing.size > 0 });
        if (event.state === "finished") void reread();
        // An account that must sign in again says so by itself.
        if (event.state === "error" && !health.signIn.has(event.accountId)) notify({ kind: "syncFailed", accountId: event.accountId });
        break;
      case "connection":
        connected.set(event.accountId, event.connected);
        setHealth({ network: networkNow() });
        break;
      case "unreadChanged":
        unread.stale();
        break;
      case "mutationFailed":
        notify({ kind: "changeRefused", accountId: event.accountId, count: event.emailIds.length, op: event.op });
        void countPending();
        void reread();
        break;
      case "pendingMutations":
        void countPending();
        if (event.state === "flushed") void reread();
        break;
      case "outbox":
        notify({ kind: "outbox", state: event.state, count: event.count });
        void reread();
        break;
      case "scheduler":
        schedulerNotice(event);
        void reread();
        break;
      case "backfill":
        setHealth({ indexing: event.state === "started" || event.state === "progress" ? (event.total > 0 ? { completed: event.completed, total: event.total } : health.indexing) : null });
        break;
      case "lifecycle":
        // An older engine may still report after a newer one started.
        if (event.generation < generation) break;
        // An engine that ended does not report the end of what it was doing.
        if ((generation > 0 && event.generation > generation) || (event.state !== "ready" && event.state !== "starting")) {
          syncing.clear();
          connected.clear();
          setHealth({ syncing: false, indexing: null, network: networkNow() });
        }
        generation = event.generation;
        setHealth({ lifecycle: event.state });
        // Mail that is switched off or failed leaves the screen.
        if (event.state !== "ready" && event.state !== "starting") for (const resource of resources()) resource.clear();
        if (event.state === "ready") void accountsChanged();
        break;
    }
    for (const listener of [...eventListeners]) listener(event);
  }

  function schedulerNotice({ event, itemId, emailId, error }: Extract<MailEvent, { kind: "scheduler" }>) {
    const of = emailId ?? itemId;
    const why = error ?? null;
    switch (event) {
      case "snoozeTriggered":
        return notify({ kind: "snoozeReturned", emailId: of });
      case "reminderTriggered":
        return notify({ kind: "reminder", emailId: of });
      case "sendLaterSent":
        return notify({ kind: "scheduled", state: "sent", itemId, error: why });
      case "sendLaterFailed":
        return notify({ kind: "scheduled", state: "failed", itemId, error: why });
      case "sendLaterUncertain":
        return notify({ kind: "scheduled", state: "uncertain", itemId, error: why });
      case "agentSendQueued":
        return notify({ kind: "agentSend", state: "queued", itemId, error: why });
      case "agentSendSent":
        return notify({ kind: "agentSend", state: "sent", itemId, error: why });
      case "agentSendCancelled":
        return notify({ kind: "agentSend", state: "cancelled", itemId, error: why });
      case "agentSendFailed":
        return notify({ kind: "agentSend", state: "failed", itemId, error: why });
    }
  }

  /** A store that does not exist yet must not come to be by a question. */
  function whenConfigured(work: () => void) {
    source.status().then(({ configured }) => {
      if (configured && !disposed) work();
    }, warn("the mail status is not known"));
  }

  const stopEvents = source.subscribe(onEvent);
  const stopNetwork = network.subscribe(({ online }) => {
    const before = health.network;
    setHealth({ network: networkNow() });
    if (!online || before !== "offline") return;
    whenConfigured(() => void source.call("FlushOutbox").then(countPending, warn("the outbox was not sent")));
  });
  whenConfigured(() => {
    void countPending();
    source.call("StartScheduler").catch(warn("the send scheduler did not start"));
  });

  return {
    source,
    accounts,
    unread,
    folders: foldersOf,
    messages,
    thread: (accountId, messageId) =>
      kept(threads, `${accountId} ${messageId}`, KEPT_LISTS, () => createResource<readonly EmailSummary[]>(() => source.call("ListThread", accountId, messageId), viewMessages)),
    message: (emailId) => kept(bodies, emailId, KEPT_BODIES, () => createResource<EmailDetail>(() => source.call("GetEmail", emailId), (detail, began) => ({ ...detail, email: changed(detail.email, newerThan(began)) }))),
    change,
    async sync(accountId) {
      const ids = accountId ? [accountId] : (await valueOf(accounts)).map(({ id }) => id);
      const answers = await Promise.allSettled(ids.map((id) => source.call("SyncFolders", id)));
      for (const answer of answers) {
        if (answer.status === "rejected" && !needsSignIn(answer.reason)) notify({ kind: "accountFailed", error: mailError(answer.reason) });
      }
      await reread();
    },
    retryAfterSignIn(accountId, label, work) {
      const waiting = retries.get(accountId) ?? [];
      retries.set(accountId, [...waiting, { label, work }].slice(-MAX_RETRIES));
    },
    health: {
      get: () => health,
      subscribe(listener) {
        healthListeners.add(listener);
        return () => healthListeners.delete(listener);
      },
    },
    onNotice(listener) {
      noticeListeners.add(listener);
      return () => noticeListeners.delete(listener);
    },
    onArrival: arrivals.subscribe,
    onEvent(listener) {
      eventListeners.add(listener);
      return () => eventListeners.delete(listener);
    },
    dispose() {
      disposed = true;
      stopEvents();
      stopNetwork();
      arrivals.dispose();
      for (const resource of resources()) resource.clear();
    },
  };
}

/** The value of a resource, read if it is not there. */
async function valueOf<T>(resource: OwnedResource<T>): Promise<T> {
  const now = resource.get();
  if (now.value === null || now.error || resource.outdated) await resource.refresh();
  const { value, error } = resource.get();
  if (value === null) throw error ?? new Error("The mail source went away");
  return value;
}

/** The entry of `key`, made on first use. The oldest entries nobody looks at are let go beyond `most`. */
function kept<T extends { readonly watched: boolean }>(entries: Map<string, T>, key: string, most: number, make: () => T): T {
  const entry = entries.get(key) ?? make();
  entries.delete(key);
  entries.set(key, entry);
  for (const [old, one] of entries) {
    if (entries.size <= most) break;
    if (old !== key && !one.watched) entries.delete(old);
  }
  return entry;
}
