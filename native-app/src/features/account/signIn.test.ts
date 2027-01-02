import type { PendingSignIn } from "../../../modules/ferryx-migration";
import { ConnectionError } from "../../connection/faults";
import { fakeApp, manualClock, settle } from "../../connection/testing/fakes";
import { strings } from "../../strings";
import { refused } from "../testing/phone";
import type { LoginAnswer } from "./service";
import { createSignIn, LINK_LIFE_MS, POLL_MS } from "./signIn";

const say = strings.account.signIn.errors;

/** `kept` is what the store of the phone holds; the next setup with it is the next start of the app. */
function setup(kept: { link: PendingSignIn | null } = { link: null }, startsAt = 0) {
  const clock = manualClock();
  clock.advance(startsAt);
  const app = fakeApp();
  const requestLogin = jest.fn(async (_origin: string, _email: string) => "handle-1");
  const pollLogin = jest.fn(async (_origin: string, _handle: string): Promise<LoginAnswer> => ({ status: "pending" }));
  const signedIn = jest.fn(async () => undefined);
  const signIn = createSignIn({ service: { requestLogin, pollLogin }, clock, app: app.port, origin: () => "https://relay.test", links: { read: () => kept.link, keep: (link) => void (kept.link = link) }, signedIn });
  const pass = async (ms: number) => {
    clock.advance(ms);
    await settle();
  };
  return { signIn, app, requestLogin, pollLogin, signedIn, pass, kept, clock, now: () => clock.now() };
}

describe("an app that ended while the person was in the mail", () => {
  const sent = async () => {
    const before = setup();
    await before.signIn.send("me@example.com");
    before.signIn.dispose();
    expect(before.kept.link).toEqual({ origin: "https://relay.test", handle: "handle-1", email: "me@example.com", sentAt: before.now() });
    return before;
  };

  test("asks about the same link at the next start and signs in", async () => {
    const before = await sent();
    const t = setup(before.kept, 60_000);
    expect(t.signIn.state()).toMatchObject({ step: "waiting", email: "me@example.com", sentAt: before.now() });
    t.pollLogin.mockResolvedValue({ status: "approved", token: "account-1", accountId: "me", email: null });
    t.signIn.resume();
    await settle();
    expect(t.pollLogin.mock.calls).toEqual([["https://relay.test", "handle-1"]]);
    expect(t.signedIn).toHaveBeenCalledWith({ origin: "https://relay.test", token: "account-1", accountId: "me", email: "me@example.com" });
    expect(t.requestLogin).not.toHaveBeenCalled();
  });

  test("starts anew when the link ran out meanwhile", async () => {
    const t = setup((await sent()).kept, LINK_LIFE_MS);
    expect(t.signIn.state().step).toBe("email");
    // It is made while a screen is drawn: nothing is stored before `resume`.
    expect(t.kept.link).not.toBeNull();
    t.signIn.resume();
    expect(t.kept.link).toBeNull();
    await t.pass(POLL_MS);
    expect(t.pollLogin).not.toHaveBeenCalled();
  });
});

test.each<[string, (t: ReturnType<typeof setup>) => unknown]>([
  ["another address", (t) => t.signIn.cancel()],
  ["the end of its time", async (t) => (await t.pass(LINK_LIFE_MS - POLL_MS), t.pass(POLL_MS))],
  ["a refusal", (t) => (t.pollLogin.mockRejectedValue(refused("LOGIN_CODE_USED", 401)), t.pass(POLL_MS))],
  ["a new request", (t) => (t.requestLogin.mockReturnValue(new Promise(() => {})), void t.signIn.send("me@example.com"))],
])("%s deletes the kept link", async (_end, happen) => {
  const t = setup();
  await t.signIn.send("me@example.com");
  expect(t.kept.link).not.toBeNull();
  await happen(t);
  expect(t.kept.link).toBeNull();
});

test("a confirmed link signs in by itself, once", async () => {
  const t = setup();
  expect(await t.signIn.send(" me@example.com ")).toBe(true);
  expect(t.requestLogin).toHaveBeenCalledWith("https://relay.test", "me@example.com");
  await t.pass(POLL_MS);
  expect(t.signedIn).not.toHaveBeenCalled();
  t.pollLogin.mockResolvedValue({ status: "approved", token: "account-1", accountId: "me", email: null });
  await t.pass(POLL_MS);
  await t.pass(60_000);
  expect(t.signedIn.mock.calls).toEqual([[{ origin: "https://relay.test", token: "account-1", accountId: "me", email: "me@example.com" }]]);
  expect(t.pollLogin).toHaveBeenCalledTimes(2);
  expect(t.signIn.state().step).toBe("email");
});

test("coming back from the browser asks at once", async () => {
  const t = setup();
  await t.signIn.send("me@example.com");
  t.app.show(false);
  await settle();
  expect(t.pollLogin).not.toHaveBeenCalled();
  t.app.show(true);
  await settle();
  expect(t.pollLogin).toHaveBeenCalledTimes(1);
});

test("one question at a time, however long the service takes", async () => {
  const t = setup();
  t.pollLogin.mockReturnValue(new Promise(() => {}));
  await t.signIn.send("me@example.com");
  await t.pass(5 * POLL_MS);
  expect(t.pollLogin).toHaveBeenCalledTimes(1);
});

test("trouble is said after three failures in a row, and the phone goes on asking", async () => {
  const t = setup();
  await t.signIn.send("me@example.com");
  t.pollLogin.mockRejectedValue(new TypeError("Network request failed"));
  await t.pass(POLL_MS);
  await t.pass(POLL_MS);
  expect(t.signIn.state().trouble).toBe(false);
  await t.pass(POLL_MS);
  expect(t.signIn.state()).toMatchObject({ trouble: true, error: null });
  t.pollLogin.mockResolvedValue({ status: "pending" });
  await t.pass(POLL_MS);
  expect(t.signIn.state().trouble).toBe(false);
});

test.each([
  ["LOGIN_CODE_EXPIRED", 401, say.expired],
  ["LOGIN_CODE_USED", 401, say.used],
  ["LOGIN_HANDLE_INVALID", 401, say.invalid],
  ["LOGIN_POLL_FAILED", 404, say.usedOrExpired],
])("%s ends the waiting and says why", async (code, status, error) => {
  const t = setup();
  await t.signIn.send("me@example.com");
  t.pollLogin.mockRejectedValue(refused(code, status));
  await t.pass(POLL_MS);
  await t.pass(10 * POLL_MS);
  expect(t.pollLogin).toHaveBeenCalledTimes(1);
  expect(t.signIn.state()).toMatchObject({ step: "waiting", sentAt: null, error });
});

test("a phone clock that is set back a little does not end a link", async () => {
  const t = setup(undefined, 60_000);
  await t.signIn.send("me@example.com");
  const before = t.now();
  const clock = jest.spyOn(t.clock, "now").mockReturnValue(before - 5_000);
  await t.pass(POLL_MS);
  expect(t.signIn.state()).toMatchObject({ error: null, sentAt: before });
  expect(t.pollLogin).toHaveBeenCalled();
  // By much is another matter: a link must not live on for days.
  clock.mockReturnValue(before - LINK_LIFE_MS);
  await t.pass(POLL_MS);
  expect(t.signIn.state().error).toBe(say.expired);
});

test("a link is over after ten minutes without an answer", async () => {
  const t = setup();
  await t.signIn.send("me@example.com");
  await t.pass(LINK_LIFE_MS - POLL_MS);
  expect(t.signIn.state().error).toBeNull();
  await t.pass(POLL_MS);
  expect(t.signIn.state()).toMatchObject({ sentAt: null, error: say.expired });
  const asked = t.pollLogin.mock.calls.length;
  await t.pass(60_000);
  expect(t.pollLogin).toHaveBeenCalledTimes(asked);
});

test.each([
  [refused("LOGIN_RATE_LIMITED", 429), say.tooMany],
  [refused("BAD_REQUEST", 400), say.badEmail],
  [refused("MAIL_FAILED", 503), say.mailFailed],
  [refused("LOGIN_REQUEST_FAILED", 500), say.sendFailed],
  [new ConnectionError("INVALID_RESPONSE", "login request: the answer is malformed"), say.sendFailed],
  [new TypeError("Network request failed"), say.unreachable],
])("a link that was not sent: %s", async (failure, error) => {
  const t = setup();
  t.requestLogin.mockRejectedValue(failure);
  expect(await t.signIn.send("me@example.com")).toBe(false);
  expect(t.signIn.state()).toMatchObject({ step: "email", sending: false, error });
});

test("another address makes the first link stale, even while it is on its way", async () => {
  const t = setup();
  let first!: (handle: string) => void;
  t.requestLogin.mockReturnValueOnce(new Promise((resolve) => void (first = resolve)));
  const sending = t.signIn.send("me@example.com");
  t.signIn.cancel();
  first("handle-1");
  expect(await sending).toBe(false);
  await t.pass(10 * POLL_MS);
  expect(t.pollLogin).not.toHaveBeenCalled();
});

test("a session that could not be stored does not end the link that was asked for meanwhile", async () => {
  const t = setup();
  let refuse!: (error: Error) => void;
  t.signedIn.mockReturnValueOnce(new Promise<undefined>((_resolve, reject) => void (refuse = reject)));
  t.pollLogin.mockResolvedValueOnce({ status: "approved", token: "account-1", accountId: "me", email: null });
  await t.signIn.send("me@example.com");
  await t.pass(POLL_MS);
  t.requestLogin.mockResolvedValueOnce("handle-2");
  await t.signIn.send("me@example.com");
  refuse(new Error("disk full"));
  await settle();
  expect(t.signIn.state()).toMatchObject({ step: "waiting", sentAt: t.now(), error: null });
  expect(t.kept.link).toMatchObject({ handle: "handle-2" });
});

test("a session that cannot be stored is not lost silently", async () => {
  const t = setup();
  t.signedIn.mockRejectedValue(new Error("disk full"));
  t.pollLogin.mockResolvedValue({ status: "approved", token: "account-1", accountId: "me", email: null });
  await t.signIn.send("me@example.com");
  await t.pass(POLL_MS);
  expect(t.signIn.state()).toMatchObject({ step: "waiting", sentAt: null, error: say.notSaved });
});
