import { createLink } from "../../../connection/link";
import { deferred, fakeAccess, fakeApp, fakeConnection, fakeNetwork, manualClock, settle } from "../../../connection/testing/fakes";
import type { RequestOptions, ResponseLike } from "../../../connection/types";
import { createComputerMail } from "./computer";
import { MailError } from "./errors";
import type { MailEvent } from "./events";
import { attachmentName, createPhoneMail, type MailEngine, type PhoneMailNative } from "./phone";
import { reconnectAccount } from "./reconnect";

// --- This phone ---------------------------------------------------------------------------------

function phone(engine: Partial<Record<keyof MailEngine, unknown>> = {}) {
  const app = fakeApp();
  let hear!: (json: string) => void;
  let shell!: Parameters<PhoneMailNative["launch"]>[0];
  let openLink!: (link: string) => void;
  const launch = jest.fn(async (given: typeof shell) => {
    shell = given;
    return {
      subscribe: async ({ onEvent }: { onEvent(json: string): void }) => ((hear = onEvent), 1n),
      unsubscribe: async () => undefined,
      takeSignInFailure: async () => undefined,
      enteredForeground: async () => undefined,
      enteredBackground: async () => undefined,
      ...engine,
    } as unknown as MailEngine;
  });
  const native = {
    launch,
    refusal: (error: unknown) => ((error as { tag?: string }).tag === "Refused" ? new MailError("OAUTH_DENIED", "no") : null),
    handOff: { of: (action: string) => `handoff:${action}`, run: async () => true },
    enablePush: async () => ({ granted: true, tokenStored: true }),
    notice: (notice: unknown) => notice,
    alerts: () => ({}),
    links: (listener: (link: string) => void) => ((openLink = listener), () => {}),
  } as unknown as PhoneMailNative;
  const mail = createPhoneMail(native, app.port);
  const events: MailEvent[] = [];
  mail.subscribe((event) => events.push(event));
  return { mail, app, events, launch, hear: (event: object) => hear(JSON.stringify(event)), finished: () => shell.signInFinished(), openLink: (link: string) => openLink(link) };
}

test("one engine serves every call and tells every listener", async () => {
  const call = jest.fn(async () => '[{"id":"a"}]');
  const { mail, events, launch, hear } = phone({ call });
  await settle();
  expect(await mail.call("ListAccounts")).toEqual([{ id: "a" }]);
  await mail.call("DiscoverExchange", { email: "me@example.com", username: "me", password: "x" });
  expect(call.mock.calls).toEqual([["ListAccounts", "[]"], ["DiscoverExchange", '["{\\"email\\":\\"me@example.com\\",\\"username\\":\\"me\\",\\"password\\":\\"x\\"}"]']]);
  hear({ kind: "unreadChanged", totalUnread: 2 });
  expect(events).toEqual([{ kind: "unreadChanged", totalUnread: 2 }]);
  expect(launch).toHaveBeenCalledTimes(1);
});

test("an engine that did not start is started again by the next call", async () => {
  const { mail, launch } = phone({ status: async () => ({ configured: true, opened: false }) });
  await settle();
  expect(launch).toHaveBeenCalledTimes(1);
  const broken = phone();
  await settle();
  broken.mail.dispose();
  const later = jest.fn().mockRejectedValueOnce(new Error("locked")).mockRejectedValueOnce(new Error("locked"));
  const second = createPhoneMail({ launch: later, refusal: () => null, handOff: {}, alerts: () => ({}), links: () => () => {} } as unknown as PhoneMailNative, fakeApp().port);
  await settle();
  await expect(second.status()).rejects.toThrow("locked");
  expect(later).toHaveBeenCalledTimes(2);
  expect(await mail.status()).toEqual({ configured: true, opened: false });
});

test("a refused sign-in has the engine's code, and a finished one is announced after its answer", async () => {
  const signIn = jest.fn().mockRejectedValueOnce({ tag: "Refused" }).mockResolvedValueOnce({ state: "s" });
  const { mail, events } = phone({ signIn });
  await settle();
  await expect(mail.signIn("gmail")).rejects.toMatchObject({ code: "OAUTH_DENIED" });
  expect(events).toEqual([]);
  await mail.signIn("outlook", "a");
  expect(signIn.mock.calls).toEqual([["gmail", undefined], ["outlook", "a"]]);
  expect(events).toEqual([{ kind: "accountsChanged", accountId: "" }]);
});

test("a sign-in that outlived the app tells its failure once, also to somebody who comes later", async () => {
  const takeSignInFailure = jest.fn().mockResolvedValueOnce("OAUTH_EXPIRED").mockResolvedValueOnce("OAUTH_DENIED").mockResolvedValue(undefined);
  const { mail, finished } = phone({ takeSignInFailure });
  await settle();
  const told: string[] = [];
  const stop = mail.onSignInFailure((code) => told.push(code));
  expect(told).toEqual(["OAUTH_EXPIRED"]);
  finished();
  await settle();
  finished();
  await settle();
  stop();
  mail.onSignInFailure((code) => told.push(code));
  expect(told).toEqual(["OAUTH_EXPIRED", "OAUTH_DENIED"]);
});

test("coming back to the app and a mailto: link look for something shared", async () => {
  const [enteredForeground, enteredBackground] = [jest.fn(async () => undefined), jest.fn(async () => undefined)];
  const { mail, app, openLink } = phone({ enteredForeground, enteredBackground, linksOpened: async ([link]: string[]) => link!.startsWith("mailto:") });
  await settle();
  const look = jest.fn();
  mail.onInbound(look);
  app.show(false);
  await settle();
  expect([enteredBackground.mock.calls.length, look.mock.calls.length]).toEqual([1, 0]);
  app.show(true);
  await settle();
  expect([enteredForeground.mock.calls.length, look.mock.calls.length]).toEqual([1, 1]);
  openLink("ferryx://pair");
  await settle();
  expect(look).toHaveBeenCalledTimes(1);
  openLink("mailto:a@example.com");
  await settle();
  expect(look).toHaveBeenCalledTimes(2);
});

test("an attachment is named without the hash it is kept under", () => {
  const hash = "a".repeat(64);
  expect([attachmentName(`/cache/${hash}_plan.pdf`), attachmentName("/cache/"), attachmentName("x", " given.txt ")]).toEqual(["plan.pdf", "attachment", "given.txt"]);
});

// --- A computer ---------------------------------------------------------------------------------

type Answer = (path: string, options?: RequestOptions) => ResponseLike | Promise<ResponseLike>;
const json = (body: unknown, status = 200): ResponseLike => ({ status, headers: {}, body: new TextEncoder().encode(JSON.stringify(body)) });

async function computer(answer: Answer, connect = true) {
  const [clock, network, app, fake] = [manualClock(), fakeNetwork(), fakeApp(), fakeConnection()];
  const asked: { path: string; options?: RequestOptions }[] = [];
  const connection = Object.assign(fake.connection, {
    async fetch(path: string, options?: RequestOptions) {
      asked.push({ path, options });
      return answer(path, options);
    },
  });
  const opened = deferred<typeof connection>();
  const link = createLink(() => opened.promise, false, { clock, network: network.port, app: app.port, access: fakeAccess().port, random: () => 0, warn: () => {} });
  const handOffBytes = jest.fn(async () => true);
  const mail = createComputerMail("account:attic", link, { clock, network: network.port, app: app.port, random: () => 0, handOffBytes });
  link.want();
  if (connect) opened.resolve(connection);
  await settle();
  return { mail, clock, asked, sockets: fake.sockets, handOffBytes, open: () => opened.resolve(connection) };
}

test("a computer is asked over its connection, and its refusals keep their code", async () => {
  const { mail, asked } = await computer((path, options) => {
    if (path === "/api/v1/mail/status") return json({ configured: true });
    const { method } = JSON.parse(String(options?.body)) as { method: string };
    if (method === "ListAccounts") return json({ ok: true, value: [{ id: "a" }] });
    return method === "GetAccount" ? json({ code: "MAIL_AUTH_REQUIRED", message: "sign in", details: { kind: "auth" } }, 502) : json({}, method === "SyncFolders" ? 403 : 404);
  });
  expect(await mail.call("ListAccounts")).toEqual([{ id: "a" }]);
  expect(asked[0]).toMatchObject({ path: "/api/v1/mail/call", options: { method: "POST", body: '{"method":"ListAccounts","args":[]}' } });
  await expect(mail.call("GetAccount", "a")).rejects.toMatchObject({ code: "MAIL_AUTH_REQUIRED", details: { kind: "auth", status: 502 } });
  await expect(mail.call("SyncFolders", "a")).rejects.toMatchObject({ code: "MAIL_OWNER_ONLY" });
  await expect(mail.call("ListFolders", "a")).rejects.toMatchObject({ code: "MAIL_UNSUPPORTED" });
  expect(await mail.status()).toEqual({ configured: true, opened: false });
});

test("a call waits for the connection, but not for ever", async () => {
  const { mail, clock, open } = await computer(() => json({ ok: true, value: 3 }), false);
  const late = expect(mail.call("GetPendingMutationCount")).rejects.toMatchObject({ code: "MAIL_UNREACHABLE" });
  clock.advance(15_000);
  await late;
  const next = mail.call("GetPendingMutationCount");
  open();
  expect(await next).toBe(3);
});

test("closing a computer's mail ends the calls that wait for its connection", async () => {
  const { mail, asked, open } = await computer(() => json({ ok: true, value: 3 }), false);
  const waiting = expect(mail.call("GetPendingMutationCount")).rejects.toMatchObject({ code: "MAIL_UNREACHABLE" });
  mail.dispose();
  await waiting;
  open();
  await settle();
  await expect(mail.call("GetPendingMutationCount")).rejects.toMatchObject({ code: "MAIL_UNREACHABLE" });
  expect(asked).toEqual([]);
});

test("a socket that comes back has the accounts read again, because events were missed", async () => {
  const { mail, clock, sockets } = await computer(() => json({}));
  const events: MailEvent[] = [];
  mail.subscribe((event) => events.push(event));
  expect(sockets.map(({ path }) => path)).toEqual(["/api/v1/mail/events?passive=true"]);
  sockets[0]!.say({ kind: "unreadChanged", totalUnread: 1 });
  sockets[0]!.say("no json");
  sockets[0]!.end();
  clock.advance(1_000);
  await settle();
  expect(sockets).toHaveLength(2);
  expect(events).toEqual([{ kind: "unreadChanged", totalUnread: 1 }, { kind: "accountsChanged", accountId: "" }]);
  mail.dispose();
  clock.advance(60_000);
  await settle();
  expect(sockets).toHaveLength(2);
});

test("an attachment of a computer is downloaded and handed over under its name", async () => {
  const { mail, asked, handOffBytes } = await computer(() => ({ status: 200, headers: {}, body: new Uint8Array([1, 2]) }));
  const token = `/cache/${"b".repeat(64)}_a b.pdf`;
  expect(await mail.handOff(token, "save")).toBe(true);
  expect(asked[0]!.path).toBe(`/api/v1/mail/attachments/download?token=${encodeURIComponent(token)}&filename=a%20b.pdf`);
  expect(handOffBytes).toHaveBeenCalledWith(new Uint8Array([1, 2]), "a b.pdf", "save");
});

test("a computer says whether it watches a mailbox", async () => {
  const answers = [json({}), json({}, 404), json({ code: "MAIL_ACCOUNT_UNKNOWN", message: "no" }, 409)];
  const { mail } = await computer(() => answers.shift()!);
  const request = { accountEmail: "a@example.com", phoneAccountId: "a", mailboxHandle: "h", relayUrl: "https://relay", capability: "c" };
  expect([await mail.watch(request), await mail.watch(request), await mail.watch(request)]).toEqual([null, "MAIL_WATCHER_UNSUPPORTED", "MAIL_ACCOUNT_UNKNOWN"]);
});

test.each([
  ["oauth2_gmail", "imap", ["gmail", "a"]],
  ["oauth2_outlook", "imap", ["outlook", "a"]],
  ["oauth2_outlook", "graph", ["outlook_graph", "a"]],
  ["password", "imap", null],
])("an expired %s account over %s is repaired in its own way", async (auth_type, protocol, signedIn) => {
  const signIn = jest.fn(async () => ({ state: "s" }));
  const call = jest.fn(async (method: string) => (method === "GetAccount" ? JSON.stringify({ auth_type, protocol }) : "null"));
  const { mail } = phone({ signIn, call });
  await reconnectAccount(mail, "a");
  expect(signIn.mock.calls).toEqual(signedIn ? [signedIn] : []);
  expect(call.mock.calls.some(([method]) => method === "ReconnectAccount")).toBe(signedIn === null);
});
