import { readFileSync } from "node:fs";
import { join } from "node:path";

import { fakeNetwork, manualClock, settle } from "../../../connection/testing/fakes";
import { MailError } from "./errors";
import { createMailStore, type MailNotice } from "./store";
import { account, fakeMailSource, folder, message } from "./testing";
import type { EmailSummary } from "./wire";

const INBOXES = { kind: "unified", folderType: "Inbox" } as const;
const ids = (messages: readonly EmailSummary[] | undefined) => messages?.map(({ id }) => id);

/** Two accounts with one inbox each, served page by page. */
function setUp(mail: Record<string, EmailSummary[]> = { "a-inbox": [message(3), message(1)], "b-inbox": [message(2, { account_id: "b", folder_id: "b-inbox" })] }) {
  const engine = fakeMailSource({
    ListAccounts: () => [account("a"), account("b")],
    ListFolders: (id) => [folder(`${id}-inbox`, id, "Inbox", 2), folder(`${id}-archive`, id, "Archive")],
    ListEmails: (_, folderId, limit, offset) => (mail[folderId] ?? []).slice(offset, offset + limit),
  });
  const clock = manualClock();
  const network = fakeNetwork();
  const store = createMailStore(engine.source, { clock, network: network.port });
  const notices: MailNotice[] = [];
  store.onNotice((notice) => notices.push(notice));
  return { engine, clock, network, store, notices, mail };
}

/** Looks at a resource, as a mounted screen does. */
async function watch<T extends { subscribe(listener: () => void): () => void }>(resource: T): Promise<T> {
  resource.subscribe(() => {});
  await settle();
  return resource;
}

test("every method the screens can call exists in the engine", () => {
  const engine = readFileSync(join(__dirname, "../../../../../crates/ferryx-mail/src/dispatch.rs"), "utf8");
  const methods = readFileSync(join(__dirname, "methods.ts"), "utf8");
  const names = [...methods.matchAll(/^ {2}([A-Z]\w+): (?:Method|Command)</gm)].map((match) => match[1]);
  expect(names.length).toBeGreaterThan(150);
  expect(names.filter((name) => !engine.includes(`"${name}"`))).toEqual([]);
});

test("all inboxes are one list, newest first, and one failing account does not hide the other", async () => {
  const { store, engine, notices } = setUp();
  const list = await watch(store.messages(INBOXES));
  expect(ids(list.get().value?.messages)).toEqual(["m3", "m2", "m1"]);
  expect(store.messages({ folderType: "Inbox", kind: "unified" })).toBe(list);

  engine.answers.ListEmails = (accountId) => {
    if (accountId === "b") throw new MailError("MAIL_FAILED", "no");
    return [message(3)];
  };
  await list.refresh();
  expect(ids(list.get().value?.messages)).toEqual(["m3"]);
  expect(notices).toMatchObject([{ kind: "accountFailed", error: { code: "MAIL_FAILED" } }]);

  engine.answers.ListEmails = () => {
    throw new MailError("MAIL_FAILED", "no");
  };
  await list.refresh();
  expect(list.get().error?.code).toBe("MAIL_FAILED");
  expect(ids(list.get().value?.messages)).toEqual(["m3"]);
});

test("pages follow each other without repeats, and a refresh keeps the length", async () => {
  const many = Array.from({ length: 120 }, (_, index) => message(200 - index));
  const { store, engine, mail } = setUp({ "a-inbox": many });
  const list = await watch(store.messages({ kind: "folder", accountId: "a", folderId: "a-inbox" }));
  expect(list.get().value).toMatchObject({ messages: { length: 50 }, hasMore: true });

  mail["a-inbox"] = [message(300), ...many];
  await list.loadMore();
  const shown = ids(list.get().value?.messages) ?? [];
  expect(shown).toHaveLength(99);
  expect(new Set(shown).size).toBe(99);

  await list.refresh();
  expect(ids(list.get().value?.messages)?.[0]).toBe("m300");
  expect(list.get().value?.messages).toHaveLength(100);
  await list.loadMore();
  expect(list.get().value).toMatchObject({ messages: { length: 121 }, hasMore: false });
  const before = engine.called("ListEmails").length;
  await list.loadMore();
  expect(engine.called("ListEmails")).toHaveLength(before);
});

test("an older answer never replaces a newer one", async () => {
  const { store, engine } = setUp();
  const list = await watch(store.messages({ kind: "folder", accountId: "a", folderId: "a-inbox" }));
  let finishOld: (messages: EmailSummary[]) => void = () => {};
  engine.answers.ListEmails = () => new Promise((resolve) => (finishOld = resolve));
  const old = list.refresh();
  await settle();
  engine.answers.ListEmails = () => [message(9)];
  await list.refresh();
  finishOld([message(1)]);
  await old;
  expect(ids(list.get().value?.messages)).toEqual(["m9"]);
});

test("a change shows at once, counts in the folder once, and stays when the engine took it", async () => {
  const { store, engine, mail } = setUp();
  const list = await watch(store.messages(INBOXES));
  const folders = await watch(store.folders("a"));
  const unread = () => folders.get().value?.[0]?.unread_count;
  const seen: (number | undefined)[] = [];
  folders.subscribe(() => seen.push(unread()));

  let finish: () => void = () => {};
  const done = store.change({ ids: ["m3"], read: true }, () => new Promise<void>((resolve) => (finish = resolve)));
  expect(list.get().value?.messages[0]).toMatchObject({ id: "m3", is_read: true });
  expect(unread()).toBe(1);

  mail["a-inbox"] = [message(3, { is_read: true }), message(1)];
  engine.answers.ListFolders = (id) => [folder(`${id}-inbox`, id, "Inbox", 1)];
  finish();
  await done;
  expect(unread()).toBe(1);
  expect(seen.every((count) => count === 1)).toBe(true);
  expect(list.get().value?.messages[0]).toMatchObject({ id: "m3", is_read: true });
});

test("a change that fails is taken back, in its old place", async () => {
  const { store } = setUp();
  const list = await watch(store.messages(INBOXES));
  let fail: (error: Error) => void = () => {};
  const done = store.change({ ids: ["m2"], gone: true }, () => new Promise((_, reject) => (fail = reject)));
  expect(ids(list.get().value?.messages)).toEqual(["m3", "m1"]);
  fail(new Error("no"));
  await expect(done).rejects.toThrow("no");
  expect(ids(list.get().value?.messages)).toEqual(["m3", "m2", "m1"]);
});

test("what waits for a sign-in runs again after it, the newest twenty", async () => {
  const { store, engine, notices } = setUp();
  await engine.send({ kind: "authRequired", accountId: "a", provider: "gmail", reason: "invalid_grant" });
  expect(store.health.get().signIn.get("a")).toEqual({ provider: "gmail", reason: "invalid_grant" });
  const ran: number[] = [];
  for (let n = 0; n < 22; n += 1) {
    store.retryAfterSignIn("a", `${n}`, async () => {
      ran.push(n);
      if (n === 21) throw new Error("still no");
    });
  }
  await engine.send({ kind: "authRefreshSucceeded", accountId: "a" });
  expect(ran).toEqual(Array.from({ length: 20 }, (_, index) => index + 2));
  expect(notices).toContainEqual({ kind: "retried", label: "2", ok: true });
  expect(notices).toContainEqual({ kind: "retried", label: "21", ok: false });
  expect(store.health.get().signIn.size).toBe(0);
});

test("the network is partial only when no account is connected, and its return sends the outbox", async () => {
  const { store, engine, network } = setUp();
  const now = () => store.health.get().network;
  await engine.send({ kind: "connection", accountId: "a", connected: false });
  expect(now()).toBe("partial");
  await engine.send({ kind: "connection", accountId: "b", connected: true });
  expect(now()).toBe("online");
  network.change(false);
  expect(now()).toBe("offline");
  expect(engine.called("FlushOutbox")).toHaveLength(0);
  engine.answers.GetPendingMutationCount = () => 3;
  network.change(true);
  await settle();
  expect(now()).toBe("online");
  expect(engine.called("FlushOutbox")).toHaveLength(1);
  expect(store.health.get().pendingChanges).toBe(3);
});

test("mail that is switched off leaves the screen, and an older engine cannot say otherwise", async () => {
  const { store, engine } = setUp();
  const list = await watch(store.messages(INBOXES));
  await engine.send({ kind: "lifecycle", state: "starting", generation: 2 });
  expect(list.get().value).not.toBeNull();
  await engine.send({ kind: "lifecycle", state: "failed", generation: 2 });
  expect(list.get().value).toBeNull();
  await engine.send({ kind: "lifecycle", state: "ready", generation: 1 });
  expect(store.health.get().lifecycle).toBe("failed");
  await engine.send({ kind: "lifecycle", state: "ready", generation: 3 });
  expect(ids(list.get().value?.messages)).toEqual(["m3", "m2", "m1"]);
});

test("a burst of mail is one reload and one sound, and a muted thread is silent", async () => {
  const { engine, store, clock } = setUp();
  await watch(store.messages(INBOXES));
  const sounds: number[] = [];
  store.onArrival(({ arrivals }) => sounds.push(arrivals.length));
  const arrive = (number: number, messageId = `<m${number}@example.com>`) =>
    engine.send({ kind: "newMail", accountId: "a", emailId: `m${number}`, messageId, sender: "", subject: "", cursor: number, epoch: 1 });
  const reads = () => engine.called("ListEmails").length;

  const before = reads();
  await arrive(10);
  clock.advance(399);
  await arrive(11);
  clock.advance(399);
  await settle();
  expect(reads()).toBe(before);
  clock.advance(1);
  await settle();
  expect(reads()).toBe(before + 2);
  expect(sounds).toEqual([2]);

  // Another message of the thread is the one that was muted.
  engine.answers.ListThread = () => [message(1), message(12)];
  engine.answers.FilterMutedMessageIds = (_, asked) => asked.filter((id) => id === "<m1@example.com>");
  await arrive(12);
  clock.advance(400);
  await settle();
  expect(sounds).toEqual([2]);

  engine.answers.FilterMutedMessageIds = () => {
    throw new MailError("MAIL_FAILED", "no");
  };
  await arrive(13);
  clock.advance(400);
  await settle();
  expect(sounds).toEqual([2, 1]);

  // A stream without a pause is shown every two seconds.
  for (let n = 0; n < 6; n += 1) {
    await arrive(20 + n);
    clock.advance(350);
    await settle();
  }
  expect(sounds).toEqual([2, 1, 6]);
});

test("an account that must sign in again is not also reported as a failed sync", async () => {
  const { engine, notices } = setUp();
  await engine.send({ kind: "sync", accountId: "b", state: "error", error: "x" });
  await engine.send({ kind: "authRequired", accountId: "a", provider: "gmail", reason: "" });
  await engine.send({ kind: "sync", accountId: "a", state: "error", error: "x" });
  expect(notices).toEqual([{ kind: "syncFailed", accountId: "b" }]);
});

test("an engine that starts again leaves no spinner, index bar or lost connection of the last one", async () => {
  const { store, engine } = setUp();
  await engine.send({ kind: "lifecycle", state: "ready", generation: 1 });
  await engine.send({ kind: "sync", state: "started", accountId: "a" });
  await engine.send({ kind: "backfill", state: "progress", accountId: "a", completed: 1, total: 4 });
  await engine.send({ kind: "connection", accountId: "a", connected: false });
  expect(store.health.get()).toMatchObject({ syncing: true, indexing: { total: 4 }, network: "partial" });
  await engine.send({ kind: "lifecycle", state: "ready", generation: 2 });
  expect(store.health.get()).toMatchObject({ syncing: false, indexing: null, network: "online" });
});

test("a page that a refresh overtook does not move the next one", async () => {
  const many = Array.from({ length: 180 }, (_, index) => message(200 - index));
  const { store, engine } = setUp({ "a-inbox": many });
  const list = await watch(store.messages({ kind: "folder", accountId: "a", folderId: "a-inbox" }));
  const answer = engine.answers.ListEmails!;
  let finishPage!: (messages: EmailSummary[]) => void;
  engine.answers.ListEmails = () => new Promise((resolve) => (finishPage = resolve));
  const page = list.loadMore();
  await settle();
  engine.answers.ListEmails = answer;
  await list.refresh();
  finishPage(many.slice(50, 100));
  await page;
  await list.loadMore();
  expect(ids(list.get().value?.messages)).toEqual(ids(many.slice(0, 100)));
});

test("folders that changed while nobody looked are read again before a list of all accounts uses them", async () => {
  const { store, engine, mail } = setUp();
  await watch(store.messages(INBOXES));
  mail["a-new"] = [message(7, { folder_id: "a-new" })];
  engine.answers.ListFolders = (id) => [folder(id === "a" ? "a-new" : "b-inbox", id, "Inbox")];
  await engine.send({ kind: "sync", state: "finished", accountId: "a" });
  await settle();
  expect(ids(store.messages(INBOXES).get().value?.messages)).toEqual(["m7", "m2"]);
});

test("removing an account forgets what was known of it", async () => {
  const { store, engine } = setUp();
  await watch(store.accounts);
  const theirs = await watch(store.folders("b"));
  await engine.send({ kind: "authRequired", accountId: "b", provider: "outlook", reason: "" });
  await engine.send({ kind: "connection", accountId: "b", connected: false });
  engine.answers.ListAccounts = () => [account("a")];
  await engine.send({ kind: "accountsChanged", accountId: "b" });
  expect(store.health.get()).toMatchObject({ network: "online", signIn: new Map() });
  expect([theirs.get().value, store.folders("b") === theirs]).toEqual([null, false]);
});

test("a phone without mail is asked nothing that would make a store", async () => {
  const engine = fakeMailSource({}, { status: { configured: false, opened: false } });
  const network = fakeNetwork();
  createMailStore(engine.source, { clock: manualClock(), network: network.port });
  await settle();
  network.change(false);
  network.change(true);
  await settle();
  expect(engine.calls).toEqual([]);
});

test("an unclear answer to sending is an error, never a sent message", async () => {
  const { source, answers } = fakeMailSource();
  const mail = { account_id: "a", to: ["x@example.com"], subject: "s" };
  answers.SendEmail = () => ({ status: "uncertain" });
  await expect(source.call("SendEmail", mail)).resolves.toEqual({ status: "uncertain" });
  answers.SendEmail = () => ({}) as never;
  await expect(source.call("SendEmail", mail)).rejects.toMatchObject({ code: "MAIL_DELIVERY_UNKNOWN" });
});
