import { manualClock, settle } from "../../../connection/testing/fakes";
import { createDueMail } from "./dueMail";
import { MailError } from "./errors";
import { cancelHandoff, copyHandoffToDraft, handOffSchedule, handoffAccounts, refreshHandoff, rescheduleHandoff } from "./handoff";
import { createLocalMail } from "./localMail";
import { createMailRequests, type MailRequest, parseMailLink } from "./requests";
import { parseBehavior } from "./behavior";
import { account, fakeMailSource, fakePhoneMail } from "./testing";
import type { HandoffRequest, SendLaterItem } from "./wire";

const nobody = { get: () => null, subscribe: () => () => {} };

test("looking for mail on a phone without any asks the engine for nothing that makes a store", async () => {
  const fake = fakePhoneMail({}, { status: { configured: false, opened: false } });
  const local = createLocalMail(fake.phone, nobody);
  expect(local.get().state).toBe("checking");
  await settle();
  expect(local.get()).toEqual({ state: "none", unread: 0 });
  expect(fake.calls).toEqual([]);
});

test("the unread count follows the engine, and the account reaches it once mail is there and when it changes", async () => {
  const fake = fakePhoneMail({ ListAccounts: () => [account("a")], GetUnreadSummary: () => ({ total_unread: 4, by_account: [] }) });
  let session: { origin: string; token: string } | null = { origin: "https://relay", token: "t1" };
  let changed!: () => void;
  const local = createLocalMail(fake.phone, { get: () => session, subscribe: (listener) => ((changed = listener), () => {}) });
  await settle();
  expect(local.get()).toEqual({ state: "ready", unread: 4 });
  fake.answers.GetUnreadSummary = () => ({ total_unread: 1, by_account: [] });
  await fake.send({ kind: "unreadChanged", totalUnread: 1 });
  expect(local.get().unread).toBe(1);
  session = null;
  changed();
  await settle();
  expect(fake.called("MailSyncConfigure")).toEqual([["https://relay", "t1"], ["", ""]]);
});

test("a store whose key is gone asks for a reset; any other failure keeps mail reachable", async () => {
  let failure = new MailError("MAIL_STORE_LOCKED", "locked");
  const fake = fakePhoneMail({ ListAccounts: () => Promise.reject(failure) });
  const local = createLocalMail(fake.phone, nobody);
  await settle();
  expect(local.get().state).toBe("ready");
  failure = new MailError("MAIL_STORE_KEY", "gone", { needsReset: true });
  await local.refresh();
  expect([local.get().state, fake.done.resets]).toEqual(["reset", 0]);
  await local.reset();
  expect([local.get().state, fake.done.resets]).toEqual(["none", 1]);
});

test.each<[string, MailRequest | null]>([
  ["/?panel=mail", { kind: "open" }],
  ["https://app/?panel=mail&scheduled=row-1", { kind: "scheduled", id: "row-1" }],
  ["/?panel=mail&scheduled=../x", null],
  ["/?panel=mail&accountId=a&emailId=m%201", { kind: "message", accountId: "a", emailId: "m 1" }],
  ["/?panel=mail&accountId=a&emailId=AAMk==", { kind: "message", accountId: "a", emailId: "AAMk==" }],
  ["/?panel=chat", null],
  ["ferryx://pair", null],
])("%s asks for %j", (link, request) => expect(parseMailLink(link)).toEqual(request));

test("requests wait for a readable account and a screen, and each is shown once", async () => {
  const fake = fakePhoneMail();
  const requests = createMailRequests(fake.phone);
  const shared = { mailto: "mailto:a@example.com", files: [], refused: [] };
  expect([requests.addLink("/?panel=mail&scheduled=s1"), requests.addLink("/other")]).toEqual([true, false]);
  fake.share(shared);
  const seen: MailRequest[] = [];
  requests.handle((request) => seen.push(request));
  await settle();
  expect(seen).toEqual([]);
  requests.setReady(true);
  await settle();
  expect(seen).toEqual([{ kind: "scheduled", id: "s1" }, { kind: "compose", inbound: shared }]);
  requests.setReady(true);
  await settle();
  expect(seen).toHaveLength(2);
});

test("what is shared while the last look ends is found, and nothing is taken once no screen shows it", async () => {
  const answers: ((inbound: unknown) => void)[] = [];
  let tell!: () => void;
  const take = jest.fn(() => new Promise<never>((resolve) => answers.push(resolve as never)));
  const requests = createMailRequests({ takeInbound: take, onInbound: (listener) => ((tell = listener), () => {}) });
  const seen: MailRequest[] = [];
  const stop = requests.handle((request) => seen.push(request));
  requests.setReady(true);
  tell();
  answers[0]!(null);
  await settle();
  expect(take).toHaveBeenCalledTimes(2);
  stop();
  answers[1]!({ mailto: null, files: [], refused: [] });
  await settle();
  expect(take).toHaveBeenCalledTimes(2);
});

const row = (id: string, at: number, more: Partial<SendLaterItem> = {}): SendLaterItem => ({
  id, account_id: "a", to_addresses: "[]", cc_addresses: null, bcc_addresses: null, subject: id, body_html: null, body_text: null,
  scheduled_at: new Date(at).toISOString(), status: "pending", created_at: "", mode: "confirm", ...more,
});

test("scheduled mail that needs a person has a system notice, and is due at its time", async () => {
  const clock = manualClock();
  const at = clock.now() + 60_000;
  const fake = fakePhoneMail({ ListScheduledSends: () => [row("one", at), row("auto", at, { mode: "auto" }), row("sent", at, { status: "sent" }), row("", at + 1)] });
  const due = createDueMail(fake.phone, clock, { title: "Time", noSubject: "(none)", outboxTitle: "", outboxBody: "" });
  await settle();
  expect(fake.notices).toEqual([[{ id: "one", dueAt: new Date(at), title: "Time", body: "one" }, { id: "", dueAt: new Date(at + 1), title: "Time", body: "(none)" }]]);
  expect(due.get().due).toEqual([]);
  clock.advance(60_000);
  expect(due.get().due.map(({ id }) => id)).toEqual(["one"]);
  fake.answers.ListScheduledSends = () => [];
  fake.done.noticesAllowed = false;
  await due.refresh();
  expect(due.get()).toEqual({ waiting: [], due: [], allowed: false });
  expect(fake.notices.at(-1)).toEqual([]);

  // Without the last account there is nothing to ask for, and no notice may come.
  fake.answers.ListScheduledSends = () => [row("one", clock.now())];
  await due.refresh();
  expect(due.get().due).toHaveLength(1);
  fake.status.configured = false;
  await due.refresh();
  expect([due.get().waiting, fake.notices.at(-1)]).toEqual([[], []]);
  due.dispose();
});

describe("a scheduled mail given to a computer", () => {
  const request: HandoffRequest = { schedule_id: "h1", account_email: "a@example.com", scheduled_at: "2027-01-02T10:00:00Z", to: ["b@example.com"], subject: "Hi" } as unknown as HandoffRequest;
  const state = (name: "not_found" | "pending" | "sent" | "sending" | "cancelled") => ({ state: name, scheduled_at: null, error: null });
  const handed = row("one", 0, { status: "handed_off", handoff_id: "h1", handoff_host: "computer-1", handoff_label: "Attic" });
  const both = (answers: Parameters<typeof fakeMailSource>[0]) => {
    const phone = fakeMailSource({ BeginScheduleHandoff: () => request, SettleScheduleHandoff: () => ({ changed: true }) });
    const computer = fakeMailSource(answers, { kind: "computer" });
    return { phone, computer, attic: { label: "Attic", source: computer.source }, settled: () => phone.called("SettleScheduleHandoff").map((args) => args[2]) };
  };

  test("is the computer's once it says so", async () => {
    const { phone, attic, settled } = both({ AcceptScheduleHandoff: () => state("pending") });
    expect(await handOffSchedule(phone.source, attic, "one")).toEqual({ kind: "owned", state: "pending" });
    expect(phone.called("BeginScheduleHandoff")).toEqual([["one", "computer-1", "Attic", ""]]);
    expect(settled()).toEqual(["pending"]);
  });

  test("comes back only after a computer that refused it has cancelled", async () => {
    const refuse = () => Promise.reject(new MailError("MAIL_FAILED", "SCHEDULE_HANDOFF_REFUSED: no such account"));
    const first = both({ AcceptScheduleHandoff: refuse, CancelScheduleHandoff: () => state("cancelled") });
    expect(await handOffSchedule(first.phone.source, first.attic, "one")).toMatchObject({ kind: "refused" });
    expect(first.settled()).toEqual(["released"]);
    const silent = both({ AcceptScheduleHandoff: refuse, CancelScheduleHandoff: () => Promise.reject(new MailError("MAIL_UNREACHABLE", "")) });
    expect(await handOffSchedule(silent.phone.source, silent.attic, "one")).toEqual({ kind: "checking" });
    expect(silent.settled()).toEqual([]);
  });

  test("whose answer was lost is asked about, never sent by both", async () => {
    const lost = both({ AcceptScheduleHandoff: () => Promise.reject(new MailError("MAIL_UNREACHABLE", "")), QueryScheduleHandoff: () => state("sent") });
    expect(await handOffSchedule(lost.phone.source, lost.attic, "one")).toEqual({ kind: "owned", state: "sent" });
    const never = both({ QueryScheduleHandoff: () => state("not_found"), AcceptScheduleHandoff: () => state("pending") });
    expect(await refreshHandoff(never.phone.source, never.attic, { ...handed, status: "handing_off" })).toEqual({ kind: "owned", state: "pending" });
    expect(never.phone.called("BeginScheduleHandoff")).toEqual([["one", "computer-1", "Attic", "h1"]]);
  });

  test("is cancelled, moved or copied only as far as the computer still allows", async () => {
    const open = both({ CancelScheduleHandoff: () => state("cancelled"), RescheduleScheduledSend: () => ({ changed: true }), QueryScheduleHandoff: () => state("pending") });
    expect(await cancelHandoff(open.phone.source, open.attic, handed, "dropped")).toEqual({ kind: "dropped" });
    expect(await cancelHandoff(open.phone.source, open.attic, handed, "released")).toEqual({ kind: "released" });
    expect(await rescheduleHandoff(open.phone.source, open.attic, handed, "later")).toBe(true);
    expect(open.settled()).toEqual(["dropped", "released", "pending"]);
    expect(await copyHandoffToDraft(open.phone.source, open.attic, handed)).toBe("copied");
    expect(open.phone.called("SaveDraft")).toEqual([[{ to: ["b@example.com"], subject: "Hi", account_id: "a" }]]);
    const sent = both({ QueryScheduleHandoff: () => state("sent") });
    expect(await copyHandoffToDraft(sent.phone.source, sent.attic, handed)).toBe("sent");
    expect(sent.phone.called("SaveDraft")).toEqual([]);
  });

  test("is only asked of the computer that has it: another one would say that it does not send it", async () => {
    const { phone, computer, attic } = both({ CancelScheduleHandoff: () => state("cancelled"), QueryScheduleHandoff: () => state("not_found"), AcceptScheduleHandoff: () => state("pending"), RescheduleScheduledSend: () => ({ changed: true }) });
    const elsewhere = { ...handed, handoff_host: "computer-9" };
    expect([
      await refreshHandoff(phone.source, attic, { ...elsewhere, status: "handing_off" }),
      await cancelHandoff(phone.source, attic, elsewhere, "released"),
      await rescheduleHandoff(phone.source, attic, elsewhere, "later"),
    ]).toEqual([{ kind: "checking" }, { kind: "checking" }, false]);
    expect([phone.calls, computer.calls]).toEqual([[], []]);
  });

  test("is offered for accounts that both have", async () => {
    const mine = fakeMailSource({ ListAccounts: () => [account("a", { email: "Me@example.com" }), account("b")] });
    const theirs = fakeMailSource({ ListAccounts: () => [account("z", { email: "me@example.com" })] });
    expect([...(await handoffAccounts(mine.source, theirs.source))]).toEqual(["a"]);
  });
});

test("the settings decide about the sound, and broken settings are the default", () => {
  expect([parseBehavior('{"sound_enabled":false}').sound, parseBehavior({ sound_enabled: false }).sound, parseBehavior("{").sound, parseBehavior(null).sound]).toEqual([false, false, true, true]);
});
