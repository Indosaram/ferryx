import { fakeNetwork, manualClock, settle } from "../../../connection/testing/fakes";
import type { Wire } from "../data";
import { MailError } from "../data/errors";
import { createMailStore } from "../data/store";
import { account, fakeMailSource, message } from "../data/testing";
import { openComposition, type Opening } from "./composition";
import type { EditorContent } from "./protocol";
import { composeWords as say } from "./words";

type Answers = NonNullable<Parameters<typeof fakeMailSource>[0]>;
const SAVE_MS = 1_500;
const text = (own: string): EditorContent => ({ html: `<p>${own}</p>`, text: own, own });
const email: Wire.Email = { ...message(1, { is_draft: true, subject: "Plan" }), to_addresses: "lee@example.com", cc_addresses: "Park <park@example.com>", bcc_addresses: null, body_text: "Hi", body_html: "<p>Hi</p>", in_reply_to: "<x@example.com>", email_references: "<w@example.com> <x@example.com>", read_receipt: true, raw_size: 1, created_at: "", mdn_requested: null };
const file: Wire.ComposeAttachment = { filename: "a.txt", mime_type: "text/plain", data: "AAAA" };

async function open(opening: Opening = { kind: "new", accountId: "a", to: "lee@example.com" }, answers: Answers = {}, kind: "phone" | "computer" = "phone") {
  let id = 0;
  const engine = fakeMailSource({ ListAccounts: () => [account("a"), account("b")], ListSignatures: () => [], SaveDraft: () => "d1", CancelScheduleHandoff: () => ({ state: "cancelled" }) as never, GetEmail: () => ({ email, attachments: [] }), ...answers }, { kind });
  const clock = manualClock();
  const store = createMailStore(engine.source, { clock, network: fakeNetwork().port });
  const composition = await openComposition(store, opening, { clock, newId: () => `s${++id}` });
  const write = (own: string) => composition.setBody(text(own), false);
  const wait = async (ms: number) => {
    await clock.advance(ms);
    await settle();
  };
  return { engine, clock, composition, write, wait };
}
const sent = (engine: { called(method: "ScheduleSend"): (readonly unknown[])[] }) => engine.called("ScheduleSend").map(([request]) => request as Wire.ScheduleSendRequest);

test("what is written is a draft after a pause, and the same draft after the next", async () => {
  const { engine, composition, write, wait } = await open();
  write("one");
  composition.edit({ files: [file] });
  await wait(SAVE_MS);
  expect(engine.called("SaveDraft")).toEqual([[expect.objectContaining({ to: ["lee@example.com"], body_html: "<p>one</p>", attachments: [file] })]]);
  write("two");
  await wait(SAVE_MS);
  // The files did not change, and are not sent again.
  expect(engine.called("UpdateDraft")).toEqual([["d1", expect.objectContaining({ body_html: "<p>two</p>", preserve_attachments: true })]]);
  expect(engine.called("SaveDraft")).toHaveLength(1);
});

test("a message that is only looked at makes no draft", async () => {
  const { engine, composition, wait } = await open(
    { kind: "reply", email, all: false },
    { GetReplyContext: () => ({ original_subject: "Plan", original_from: "lee@example.com", original_date: "2027-01-02T00:00:00Z", original_body_text: "Hi", original_body_html: null }) },
  );
  composition.setBody(text(""), true);
  await wait(SAVE_MS);
  expect(engine.called("SaveDraft")).toEqual([]);
  expect(composition.touched()).toBe(false);
});

test("a draft opens with all it had, and is saved with all of it", async () => {
  const { engine, composition, write, wait } = await open({ kind: "draft", emailId: "m1" });
  expect(composition.get()).toMatchObject({ to: ["lee@example.com"], cc: ["Park <park@example.com>"], subject: "Plan", receipt: true, start: { html: "<p>Hi</p>" } });
  write("Hi all");
  await wait(SAVE_MS);
  expect(engine.called("UpdateDraft")).toEqual([["m1", expect.objectContaining({ in_reply_to: "<x@example.com>", references: "<w@example.com> <x@example.com>", read_receipt: true, preserve_attachments: true })]]);
});

test("another account takes the draft along", async () => {
  let drafts = 0;
  const { engine, composition, write, wait } = await open(undefined, { SaveDraft: () => `d${++drafts}` });
  write("one");
  await wait(SAVE_MS);
  composition.edit({ accountId: "b" });
  await wait(SAVE_MS);
  expect(engine.called("SaveDraft").map(([request]) => (request as Wire.ComposeEmailRequest).account_id)).toEqual(["a", "b"]);
  expect(engine.called("DeleteEmail")).toEqual([["d1"]]);
});

test("a message goes out after the time to undo, and its draft goes", async () => {
  const { engine, clock, composition, write, wait } = await open();
  write("one");
  await wait(SAVE_MS);
  write("two");
  const queued = await composition.send();
  await settle();
  expect(queued).toMatchObject({ later: false, asks: false, undoMs: 5_000 });
  expect(sent(engine)).toEqual([expect.objectContaining({ schedule_id: "s1", body_text: "two", scheduled_at: new Date(clock.now() + 5_000).toISOString() })]);
  expect(engine.called("DeleteEmail")).toEqual([["d1"]]);
});

test("undo keeps the message, as a draft again", async () => {
  const { engine, composition, write, wait } = await open();
  write("one");
  const queued = await composition.send();
  expect(await composition.undo(queued!)).toBe(true);
  expect(composition.get()).toMatchObject({ to: ["lee@example.com"], body: { own: "one" }, busy: null });
  await wait(SAVE_MS);
  expect(engine.called("SaveDraft")).toHaveLength(1);
});

test("a try without an answer is stopped for certain before the next one", async () => {
  let tries = 0;
  const { engine, composition, write } = await open(undefined, {
    ScheduleSend: () => {
      if (++tries === 1) throw new MailError("TIMEOUT", "no answer");
      return undefined as never;
    },
  });
  write("one");
  expect(await composition.send()).toBeNull();
  expect(composition.get().problem).toBe(say.errors.sendUnknown);
  expect(await composition.send()).toMatchObject({ id: "s2" });
  expect(engine.called("CancelScheduleHandoff")).toEqual([["s1"]]);
  expect(sent(engine).map(({ schedule_id }) => schedule_id)).toEqual(["s1", "s2"]);
});

test("a try without an answer that did go out is not sent again", async () => {
  const { engine, composition, write } = await open(undefined, {
    ScheduleSend: () => {
      throw new MailError("TIMEOUT", "no answer");
    },
    CancelScheduleHandoff: () => ({ state: "sent" }) as never,
  });
  write("one");
  await composition.send();
  expect(await composition.send()).toMatchObject({ id: "s1" });
  expect(sent(engine)).toHaveLength(1);
});

test("for later, this phone asks and a computer sends", async () => {
  const phone = await open();
  const at = () => new Date(phone.clock.now() + 3_600_000);
  await phone.composition.send(at());
  expect(sent(phone.engine)[0]).toMatchObject({ mode: "confirm" });
  const computer = await open(undefined, {}, "computer");
  await computer.composition.send(at());
  expect(sent(computer.engine)[0]).not.toHaveProperty("mode");
});

test("an encrypted message leaves no readable draft, and its text goes nowhere", async () => {
  const { engine, composition, write, wait } = await open(undefined, { EncryptEmailPgp: () => ({ armored: "ARMORED" }) as never, EncryptAttachmentPgp: () => ({ encrypted_data: "LOCKED" }) as never });
  write("secret");
  await wait(SAVE_MS);
  composition.edit({ files: [file], security: { pgp: true, smimeSign: false, smimeEncrypt: false } });
  write("more secret");
  await wait(SAVE_MS);
  expect(engine.called("DeleteEmail")).toEqual([["d1"]]);
  expect(engine.called("SaveDraft")).toHaveLength(1);
  await composition.send();
  const [request] = sent(engine);
  expect(JSON.stringify(request)).not.toContain("secret");
  expect(request).toMatchObject({ body_text: "ARMORED", attachments: [{ filename: "a.txt.pgp", data: "LOCKED" }] });
});

test("without a key for everyone nothing is sent", async () => {
  const { engine, composition, write } = await open(undefined, {
    EncryptEmailPgp: () => {
      throw new MailError("MAIL_FAILED", "no key");
    },
  });
  write("secret");
  composition.edit({ security: { pgp: true, smimeSign: false, smimeEncrypt: false } });
  expect(await composition.send()).toBeNull();
  expect(composition.get().problem).toBe(say.errors.pgp);
  expect(sent(engine)).toEqual([]);
});

test("a forwarded message waits for its files", async () => {
  const forwarded = { ...email, has_attachments: true };
  const { engine, composition, write } = await open({ kind: "forward", email: forwarded }, {
    GetForwardedAttachments: () => {
      throw new MailError("OFFLINE", "");
    },
  });
  await settle();
  composition.edit({ to: ["lee@example.com"] });
  write("See below");
  expect(await composition.send()).toBeNull();
  expect(composition.get().problem).toBe(say.errors.forwarded);
  engine.answers.GetForwardedAttachments = () => [file];
  await composition.loadForwarded();
  await composition.send();
  expect(sent(engine)[0]).toMatchObject({ subject: "Fwd: Plan", attachments: [file] });
});

test.each([
  [[], say.errors.noRecipient],
  [["lee@example.com", "lee"], say.errors.badRecipient("lee")],
])("to %j is refused", async (to, problem) => {
  const { engine, composition } = await open();
  composition.edit({ to });
  expect(await composition.send()).toBeNull();
  expect(composition.get().problem).toBe(problem);
  expect(sent(engine)).toEqual([]);
});
