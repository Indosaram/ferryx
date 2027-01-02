// The mail of this phone and of its computers, for the mail screens (plan todos 22 to 25 and 32).
//
//   const { value, error, reading, loadMore } = useMessages({ kind: "unified", folderType: "Inbox" });
//   const store = useMailStore();
//   await store.change({ ids: [id], gone: true }, () => store.source.call("MoveEmail", id, archive.id));
export { MailError, mailError, needsReset, needsSignIn } from "./errors";
export type { MailEvent } from "./events";
export type { Mailbox, MessageList, MessagePage } from "./mailbox";
export { MailStoreProvider, type Read, useAccounts, useFolders, useMailHealth, useMailStore, useMessage, useMessages, useThread, useUnread } from "./MailProvider";
export type { MailCommands, MailMethods } from "./methods";
export type { Resource, Snapshot } from "./resource";
export type { MailSource, MailStatus } from "./source";
export type { MailHealth, MailNotice, MailStore, MessageChange } from "./store";
export type * as Wire from "./wire";
