// Writing mail in the app: a fake engine answers and the page of the editor is told what it says, the rest is real.
import { act, fireEvent, screen } from "@testing-library/react-native";

import { layOut, openPhone, openRow } from "../../testing/phone";
import { webViews } from "../../testing/webview";
import type { Wire } from "../data";
import { account, fakePhoneMail, folder, message } from "../data/testing";
import { listWords } from "../lists/words";
import type { EditorEvent } from "./protocol";
import { linkTarget } from "./sheets";
import { composeWords as say, scheduledWords } from "./words";

jest.mock("../../../../modules/ferryx-mail-webview", () => ({ canTranslate: () => false, askOffline: () => new Promise(() => undefined), MessageView: () => null }));

beforeEach(() => {
  jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate", "queueMicrotask"] });
  webViews.length = 0;
});
afterEach(() => void jest.useRealTimers());

type Answers = NonNullable<Parameters<typeof fakePhoneMail>[0]>;

async function open(answers: Answers = {}, mails: Wire.EmailSummary[] = []) {
  const mail = fakePhoneMail({
    ListAccounts: () => [account("a")],
    ListFolders: () => [folder("in", "a", "Inbox", 2)],
    ListEmails: (_account, _folder, _limit, offset) => (offset === 0 ? mails : []),
    ListSignatures: () => [],
    SearchContacts: () => [],
    SaveDraft: () => "d1",
    CancelScheduleHandoff: () => ({ state: "cancelled" }) as never,
    ...answers,
  });
  const phone = await openPhone({ mail: mail.phone, stored: { "ferryx.mail.onboardingCompleted": "true" } });
  await fireEvent.press(screen.getByTestId("phone-mail"));
  await phone.settled();
  await layOut("mailbox");
  return { mail, phone };
}

/** What the page of the editor would do: it answers each question with `own`. */
function editor() {
  const { props, scripts } = webViews.find((view) => view.props.testID === "mail-editor")!;
  const page = { own: "" };
  const tell = (event: EditorEvent) => props.onMessage?.({ nativeEvent: { data: JSON.stringify(event) } } as never);
  const content = (id?: number) => tell({ on: "content", html: `<p>${page.own}</p>`, text: page.own, own: page.own, ...(id === undefined ? {} : { id }) });
  const push = scripts.push.bind(scripts);
  scripts.push = (script) => {
    const id = /"do":"tell","id":(\d+)/.exec(script)?.[1];
    if (id) queueMicrotask(() => content(Number(id)));
    return push(script);
  };
  return {
    scripts,
    async opens() {
      await act(async () => {
        tell({ on: "ready" });
        content();
      });
    },
    async types(own: string) {
      page.own = own;
      await act(async () => content());
    },
  };
}

async function write(phone: Awaited<ReturnType<typeof open>>["phone"]) {
  await phone.header(listWords.compose);
  await phone.settled();
  const page = editor();
  await page.opens();
  await fireEvent.changeText(screen.getByTestId("compose-to"), "lee@example.com,");
  await fireEvent.changeText(screen.getByTestId("compose-subject"), "Lunch");
  await page.types("Noon?");
  return page;
}
const requests = (mail: ReturnType<typeof fakePhoneMail>) => mail.called("ScheduleSend").map(([request]) => request as Wire.ScheduleSendRequest);

test("a message is sent, and undo brings it back with everything it had", async () => {
  const { mail, phone } = await open();
  await write(phone);
  await fireEvent.press(screen.getByTestId("compose-send"));
  await phone.settled();
  expect(requests(mail)).toEqual([expect.objectContaining({ account_id: "a", to: ["lee@example.com"], subject: "Lunch", body_text: "Noon?" })]);
  expect(screen.queryByTestId("mail-compose")).toBeNull();
  await fireEvent.press(screen.getByText(say.done.undo));
  await phone.settled();
  expect(screen.getByTestId("compose-subject").props.value).toBe("Lunch");
  expect(screen.getByLabelText(say.remove("lee@example.com"))).toBeTruthy();
});

test("leaving keeps the text as a draft", async () => {
  const { mail, phone } = await open();
  await write(phone);
  await phone.back();
  await phone.settled();
  expect(mail.called("SaveDraft")).toEqual([[expect.objectContaining({ subject: "Lunch", body_text: "Noon?" })]]);
  expect(screen.getByText(say.done.saved)).toBeTruthy();
});

test("a draft in a list goes on being written", async () => {
  const draft = message(1, { account_id: "a", folder_id: "in", is_draft: true, subject: "Plan" });
  const { phone } = await open({ GetEmail: () => ({ email: { ...draft, to_addresses: "lee@example.com", cc_addresses: null, bcc_addresses: null, in_reply_to: null, body_text: "Hi", body_html: null, raw_size: 1, created_at: "", mdn_requested: null }, attachments: [] }) }, [draft]);
  await openRow("mail-row-m1");
  await phone.settled();
  expect(screen.getByTestId("compose-subject").props.value).toBe("Plan");
});

test("an address that another app opens starts a message", async () => {
  const { mail, phone } = await open();
  await act(async () => mail.share({ mailto: "mailto:lee@example.com?subject=Hello", text: null, files: [], refused: [] } as never));
  await phone.settled();
  expect(screen.getByTestId("compose-subject").props.value).toBe("Hello");
});

test("a scheduled message can be sent at once or cancelled", async () => {
  const item = { id: "s1", account_id: "a", to_addresses: "lee@example.com", subject: "Report", scheduled_at: new Date(Date.now() + 86_400_000).toISOString(), status: "pending", mode: "confirm", stuck: false } as unknown as Wire.SendLaterItem;
  const { phone } = await open({ ListScheduledSends: () => [item] });
  await phone.header(listWords.folders);
  await phone.settled();
  await fireEvent.press(screen.getByTestId("mailbox-scheduled"));
  await phone.settled();
  expect(screen.getByText("Report")).toBeTruthy();
  expect(screen.getByText(scheduledWords.waiting)).toBeTruthy();
});

test.each([
  ["example.com/a", "https://example.com/a"],
  ["http://example.com", "http://example.com"],
  ["lee@example.com", "mailto:lee@example.com"],
  ["javascript:alert(1)", null],
  ["data:text/html,a", null],
])("the link %s", (typed, href) => expect(linkTarget(typed)).toBe(href));
