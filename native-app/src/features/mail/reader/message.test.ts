import type { Wire } from "../data";
import { message } from "../data/testing";
import { addressOf, assistantProblem, fileSize, linkTarget, messageTime, oldestFirst, openAtFirst, protectionOf, relativeDate, replyRecipients, replySubject, replyThreading } from "./message";
import { readingOf, translationChoiceOf } from "./settings";

const NOW = new Date(2027, 0, 20, 12);
const ago = (ms: number) => new Date(NOW.getTime() - ms).toISOString();
const MINUTE = 60_000;

test("a date is told the way a person would", () => {
  expect(relativeDate(ago(10_000), NOW)).toBe("Just now");
  expect(relativeDate(ago(5 * MINUTE), NOW)).toBe("5 min ago");
  expect(relativeDate(ago(3 * 60 * MINUTE), NOW)).toBe("3 h ago");
  expect(relativeDate(ago(30 * 60 * MINUTE), NOW)).toBe("Yesterday");
  expect(relativeDate(ago(3 * 1440 * MINUTE), NOW)).toBe("3 days ago");
  expect(relativeDate(ago(8 * 1440 * MINUTE), NOW)).not.toContain("2027");
  expect(relativeDate(ago(300 * 1440 * MINUTE), NOW)).toContain("2026");
  expect(relativeDate("soon", NOW)).toBe("");
  expect(messageTime("soon", NOW)).toBe("");
  expect(messageTime(ago(MINUTE), NOW)).not.toContain("2027");
  expect(messageTime(ago(400 * 1440 * MINUTE), NOW)).toMatch(/2025/);
});

test("a size is short", () => {
  expect([12, 1536, 20 * 1024, 3 * 1024 ** 2, 2 * 1024 ** 3].map(fileSize)).toEqual(["12 B", "1.5 KB", "20 KB", "3.0 MB", "2.0 GB"]);
});

test("only secure links open, and only mail addresses start a message", () => {
  expect(linkTarget("https://example.com/a")).toEqual({ kind: "open", url: "https://example.com/a" });
  expect(linkTarget("http://example.com/a")).toEqual({ kind: "insecure", url: "http://example.com/a" });
  expect(linkTarget("mailto:ada%40example.com,bob@example.com?subject=x")).toEqual({ kind: "compose", address: "ada@example.com" });
  expect(linkTarget("mailto:?subject=x")).toEqual({ kind: "open", url: "mailto:?subject=x" });
  expect(linkTarget("mailto:%E0%A4%A")).toMatchObject({ kind: "open" });
  for (const refused of ["javascript:alert(1)", "file:///etc/passwd", "intent://x#Intent;end", "ferryx://pair", "tel:112", "data:text/html,x", "/relative", ""]) expect(linkTarget(refused)).toBeNull();
});

test("the newest unread messages start open and older ones wait", () => {
  const messages = oldestFirst([8, 1, 2, 3, 4, 5, 6, 7].map((number) => message(number, { is_read: number === 8 })));
  expect(messages.map(({ uid }) => uid)).toEqual([1, 2, 3, 4, 5, 6, 7, 8]);
  expect([...openAtFirst(messages, "m1")].sort()).toEqual(["m1", "m3", "m4", "m5", "m6", "m7", "m8"]);
});

test("the marks of PGP and S/MIME are found", () => {
  const found = (body_text: string, body_html: string | null = null) => Object.entries(protectionOf({ body_text, body_html })).filter(([, is]) => is).map(([name]) => name);
  expect(found("hello")).toEqual([]);
  expect(found("-----BEGIN PGP MESSAGE-----")).toEqual(["pgpEncrypted"]);
  expect(found("-----BEGIN PGP SIGNED MESSAGE-----")).toEqual(["pgpSigned"]);
  expect(found("", "application/pkcs7-mime")).toEqual(["smimeEncrypted"]);
  expect(found("multipart/signed")).toEqual(["smimeSigned"]);
});

const email = { ...message(1), to_addresses: JSON.stringify(['"Lovelace, Ada" <ada@example.com>', "me@example.com", "sender@example.com"]), cc_addresses: "bob@example.com, ADA@example.com" } as unknown as Wire.Email;

test("the address is the last one in brackets, whatever the name says", () => {
  expect(addressOf('"Support <support@bank.example>" <Attacker@evil.example>')).toBe("attacker@evil.example");
  expect(addressOf("<ada@example.com>")).toBe("ada@example.com");
  expect(addressOf("Ada@example.com ")).toBe("ada@example.com");
});

test("a reply goes to the sender, and to everybody else once when asked", () => {
  expect(replyRecipients(email, "me@example.com", false)).toEqual({ to: ["sender@example.com"] });
  const all = replyRecipients(email, "Me@example.com", true);
  expect(all.to).toHaveLength(2);
  expect(all.to[1]).toContain("ada@example.com");
  expect(all.cc).toEqual(["bob@example.com"]);
  expect(replyRecipients(email, "sender@example.com", false)).toEqual({ to: ["sender@example.com"] });
});

test("a reply stays in its conversation", () => {
  expect([replySubject("Hi"), replySubject("RE: Hi")]).toEqual(["Re: Hi", "RE: Hi"]);
  const context = { original_message_id: "<b>", original_references: "<a>  <b>" } as Wire.ReplyContext;
  expect(replyThreading(context, "<m>")).toEqual({ in_reply_to: "<b>", references: "<a> <b>" });
  expect(replyThreading({} as Wire.ReplyContext, "<m>")).toEqual({ in_reply_to: "<m>", references: "<m>" });
});

test("everything is blocked until the setting clearly allows it", () => {
  for (const unreadable of [null, "x", [], { block_remote_images: 0 }]) expect(readingOf(unreadable)).toEqual({ blockImages: true, blockTrackers: true, fontFamily: "system-ui", fontSize: 14 });
  expect(readingOf({ block_remote_images: false, block_trackers: "false", email_body_font_family: "Georgia", email_body_font_size: "99" })).toEqual({ blockImages: false, blockTrackers: false, fontFamily: "Georgia", fontSize: 14 });
  expect(translationChoiceOf({ alwaysTranslateFrom: ["ko", 1] })).toEqual({ provider: "byok", defaultTargetLang: null, alwaysTranslateFrom: ["ko"] });
});

test("an AI problem is one plain sentence", () => {
  expect(assistantProblem({ code: "MAIL_AI_NOT_CONFIGURED" }, "no")).toMatchObject({ settings: true });
  expect(assistantProblem({ code: "ASSISTANT_EXCLUDED" }, "no")).toMatchObject({ settings: false });
  expect(assistantProblem(new Error("x"), "no")).toEqual({ text: "no", settings: false });
});
