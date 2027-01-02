// The lists of mail in the app: a fake engine answers, the rest is real.
import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert, type AlertButton } from "react-native";

import { holdRow, layOut, openPhone, openRow } from "../../testing/phone";
import { MailError, type Wire } from "../data";
import { account, fakePhoneMail, folder, message } from "../data/testing";
import { UNDO_MS } from "../reader/Notices";
import { sectionOf } from "./Messages";
import { buildSearchSuggestions, parseRecent, queryOf, remember, written } from "./search";
import { listDate, quickTime, typedTime } from "./times";
import { listWords as say } from "./words";

// Shows the text of a message where its page would be.
jest.mock("../../../../modules/ferryx-mail-webview", () => ({ canTranslate: () => false, askOffline: () => new Promise(() => undefined), MessageView: () => null }));

beforeEach(() => void jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate", "queueMicrotask"] }));
afterEach(() => void jest.useRealTimers());

type Answers = NonNullable<Parameters<typeof fakePhoneMail>[0]>;
const press = (testID: string) => fireEvent.press(screen.getByTestId(testID));
const label = (text: string) => screen.getByLabelText(text);

async function open(mails: Wire.EmailSummary[], answers: Answers = {}) {
  const mail = fakePhoneMail({
    ListAccounts: () => [account("a")],
    ListFolders: () => [folder("in", "a", "Inbox", 2), folder("box", "a", "Archive"), { ...folder("own", "a", "Custom"), name: "Receipts" }],
    ListEmails: (_account, _folder, _limit, offset) => (offset === 0 ? mails : []),
    ...answers,
  });
  const phone = await openPhone({ mail: mail.phone, stored: { "ferryx.mail.onboardingCompleted": "true" } });
  await press("phone-mail");
  await phone.settled();
  await layOut("mailbox");
  return { mail, phone };
}

const inbox = (number: number, more: Partial<Wire.EmailSummary> = {}) => message(number, { account_id: "a", folder_id: "in", is_read: false, ...more });

test("mail opens with the inbox, and a message opens from it and is read", async () => {
  const { mail, phone } = await open([inbox(1, { subject: "Lunch" }), inbox(2)], {
    GetEmail: () => ({ email: { ...inbox(1), in_reply_to: null, to_addresses: "a@example.com", cc_addresses: null, bcc_addresses: null, body_text: "Noon?", body_html: null, raw_size: 1, created_at: "", mdn_requested: null }, attachments: [] }),
  });
  expect(screen.getByText("Lunch")).toBeTruthy();
  await openRow("mail-row-m1");
  await phone.settled();
  expect(mail.called("MarkRead")).toEqual([["m1"]]);
});

test("mail that is opened again still has its buttons", async () => {
  const { phone } = await open([inbox(1)]);
  await act(async () => phone.back());
  await phone.settled();
  await press("phone-mail");
  await phone.settled();
  await phone.header(say.search);
  await phone.settled();
  expect(phone.current()?.name).toBe("MailSearch");
});

test("archived mail leaves at once, comes back with undo, and moves only after the time to undo", async () => {
  const { mail, phone } = await open([inbox(1, { subject: "Lunch" }), inbox(2, { subject: "Dinner" })]);
  const select = async () => {
    await holdRow("mail-row-m1");
    await fireEvent.press(label(say.actions.archive));
    await phone.settled();
  };
  await select();
  expect(screen.queryByText("Lunch")).toBeNull();
  await fireEvent.press(screen.getByText("Undo"));
  await phone.settled();
  expect(screen.getByText("Lunch")).toBeTruthy();
  expect(mail.called("MoveEmail")).toEqual([]);
  await select();
  await act(async () => jest.advanceTimersByTime(UNDO_MS));
  await phone.settled();
  expect(mail.called("MoveEmail")).toEqual([["m1", "box"]]);
});

test("without a trash folder nothing is deleted before the person agrees", async () => {
  const ask = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  const { mail, phone } = await open([inbox(1), inbox(2)], {
    BatchDelete: () => {
      throw new MailError("MAIL_NO_TRASH", "");
    },
  });
  await holdRow("mail-row-m1");
  await openRow("mail-row-m2");
  await fireEvent.press(label(say.actions.delete));
  await act(async () => jest.advanceTimersByTime(UNDO_MS));
  await phone.settled();
  expect(mail.called("BatchPermanentDelete")).toEqual([]);
  const buttons = ask.mock.calls[0]?.[2] as AlertButton[];
  await act(async () => buttons[1]?.onPress?.());
  expect(mail.called("BatchPermanentDelete")).toEqual([[{ email_ids: ["m2", "m1"] }]]);
  ask.mockRestore();
});

test("a folder opens from the mailboxes", async () => {
  const { mail, phone } = await open([inbox(1)]);
  await phone.header(say.folders);
  await phone.settled();
  await press("folder-own");
  await phone.settled();
  expect(mail.called("ListEmails").at(-1)?.slice(0, 2)).toEqual(["a", "own"]);
});

test("snoozed mail leaves the list and carries the chosen time", async () => {
  const { mail, phone } = await open([inbox(1, { subject: "Lunch" })]);
  await holdRow("mail-row-m1");
  await fireEvent.press(label(say.actions.snooze));
  await phone.settled();
  await press("time-nextWeek");
  await phone.settled();
  const [sent] = mail.called("SnoozeEmail")[0] as [Wire.SnoozeRequest];
  expect(sent.email_id).toBe("m1");
  expect(new Date(sent.snooze_until).getHours()).toBe(9);
});

test("a search waits for the typing to pause and is remembered once it found something", async () => {
  const { mail, phone } = await open([], { SearchEmails: ({ query }) => ({ emails: [inbox(7, { subject: "Invoice" })], total_count: 1, query }) });
  await phone.header(say.search);
  await phone.settled();
  await fireEvent.changeText(screen.getByTestId("mail-search-text"), "invo");
  expect(mail.called("SearchEmails")).toEqual([]);
  await act(async () => jest.advanceTimersByTime(300));
  await phone.settled();
  await layOut("mail-results");
  expect(screen.getByText("Invoice")).toBeTruthy();
  expect(parseRecent(phone.data.preference("mailSearches"))).toEqual([{ query: "invo", filters: {} }]);
});

describe("rules", () => {
  it("sorts mail into the section of its category, pinned mail first", () => {
    expect([{ is_pinned: true, smart_category: "promotion" }, { smart_category: "Newsletter" }, { smart_category: "other" }, {}].map(sectionOf)).toEqual(["pinned", "newsletter", "personal", "personal"]);
  });
  it("counts from now to the quick times", () => {
    const saturday = new Date(2027, 0, 2, 14, 30);
    const days = (option: Parameters<typeof quickTime>[0]) => [quickTime(option, saturday).getDate(), quickTime(option, saturday).getHours()];
    expect([days("laterToday"), days("tomorrowEvening"), days("thisWeekend"), days("nextWeek")]).toEqual([[2, 17], [3, 18], [9, 9], [9, 9]]);
  });
  it("refuses days and times that do not exist", () => {
    expect([typedTime("2027-02-30", "09:00"), typedTime("2027-02-03", "24:00"), typedTime("", "")]).toEqual([null, null, null]);
    expect(typedTime("2027-02-03", "9:05")).toEqual(new Date(2027, 1, 3, 9, 5));
  });
  it("names the day of older mail and nothing for a broken date", () => {
    expect(listDate("nonsense", new Date())).toBe("");
    expect(listDate("2025-03-04T12:00:00Z", new Date(2027, 0, 2))).toContain("2025");
  });
  it("searches from two letters on, or with a filter alone", () => {
    expect(queryOf("a", {}, {})).toBeNull();
    expect(queryOf("? bills of May", {}, {})).toBeNull();
    expect(queryOf("", { isUnread: true, from: " " }, { account_id: "a" })).toMatchObject({ query: "", account_id: "a", is_unread: true, from: undefined });
  });
  it("writes filters as operators for a saved search", () => {
    expect(written({ query: "plan", filters: { from: "Ann Lee", hasAttachment: true, dateTo: "2027-01-01" } })).toBe('plan from:"Ann Lee" has:attachment before:2027-01-01');
  });
  it("keeps the last eight searches once each, and nothing unreadable", () => {
    const eight = Array.from({ length: 8 }, (_, at) => ({ query: String(at), filters: {} }));
    expect(remember(eight, { query: "3", filters: {} }).map(({ query }) => query)).toEqual(["3", "0", "1", "2", "4", "5", "6", "7"]);
    expect([parseRecent("{"), parseRecent('[{"query":1}]'), parseRecent(null)]).toEqual([[], [], []]);
  });
  it("completes folder names with spaces", () => {
    expect(buildSearchSuggestions("in:Sent M", 9, [], [], ["Sent Mail"]).map(({ insertText }) => insertText)).toEqual(['in:"Sent Mail"']);
  });
});
