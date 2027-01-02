// The mail of this phone and of its computers, for the mail screens (plan todos 22 to 25 and 32).
//
//   const { value, error, reading, loadMore } = useMessages({ kind: "unified", folderType: "Inbox" });
//   const store = useMailStore();
//   await store.change({ ids: [id], gone: true }, () => store.source.call("MoveEmail", id, archive.id));
export { type ComputerMail, type WatchRequest } from "./computer";
export type { DueMail, DueMailNow } from "./dueMail";
export { MailError, mailError, needsReset, needsSignIn } from "./errors";
export type { MailEvent } from "./events";
export * from "./handoff";
export type { LocalMail, LocalMailState } from "./localMail";
export type { Mailbox, MessageList, MessagePage } from "./mailbox";
export { MailStoreProvider, type Read, useAccounts, useFolders, useMailHealth, useMailStore, useMailStoreNow, useMessage, useMessages, useThread, useUnread } from "./MailProvider";
export type { MailCommands, MailMethods } from "./methods";
export type { Inbound, PhoneMail, SignInProvider } from "./phone";
export { type MailPlace, PhoneMailProvider, type PhoneMailProviderProps, useDueMail, useHandoffComputers, useLocalMail, useMailRequests, usePhoneMail, usePhoneMailNow } from "./PhoneMailProvider";
export { reconnectAccount } from "./reconnect";
export type { MailRequest } from "./requests";
export type { Resource, Snapshot } from "./resource";
export type { MailSource, MailStatus } from "./source";
export type { MailHealth, MailNotice, MailStore, MessageChange } from "./store";
export type * as Wire from "./wire";
