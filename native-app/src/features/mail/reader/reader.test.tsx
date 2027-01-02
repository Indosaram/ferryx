// The reader over a mail source of the test and a fake of the two web views.
import { createNavigationContainerRef, NavigationContainer } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";
import { act, fireEvent, render, screen, within } from "@testing-library/react-native";
import * as Clipboard from "expo-clipboard";
import { Alert, AppState, type AppStateStatus, Linking, Text } from "react-native";
import { initialWindowMetrics, SafeAreaProvider } from "react-native-safe-area-context";

import { fakeNetwork, manualClock, settle } from "../../../connection/testing/fakes";
import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { MailError, MailStoreProvider, type Wire } from "../data";
import { createMailStore } from "../data/store";
import { account, fakeMailSource, folder, message } from "../data/testing";
import { UNDO_MS } from "./Notices";
import { MailNoticeProvider, type ReaderParams, type ReaderPorts, ReaderPortsProvider, useReaderScreens } from "./screens";

type Body = { kind: string; html: string; blockImages?: boolean; translation?: string[]; isDark?: boolean };
const mockOffline = jest.fn<Promise<unknown>, [Body]>();
const mockPrint = jest.fn<Promise<void>, [string, string]>();
const mockTranslate = jest.fn<Promise<{ segments: string[]; from: string }>, [string[], string, string]>();
const mockPlatform = { translates: false };

jest.mock("expo", () => {
  const actual = jest.requireActual("expo");
  return {
    ...actual,
    requireNativeModule: (name: string) =>
      name === "FerryxMailWebview"
        ? {
            async run(input: string) {
              const { id, body } = JSON.parse(input);
              return JSON.stringify({ id, body: await mockOffline(body) });
            },
            print: (...args: [string, string]) => mockPrint(...args),
            translate: (...args: [string[], string, string]) => mockTranslate(...args),
            get translates() {
              return mockPlatform.translates;
            },
          }
        : actual.requireNativeModule(name),
    requireNativeView: () => "MessageView",
  };
});
jest.mock("expo-clipboard", () => ({ setStringAsync: jest.fn(async () => true) }));

const full = (number: number, more: Partial<Wire.Email> = {}): Wire.Email => ({
  ...message(number, { is_read: true }), in_reply_to: null, to_addresses: "me@example.com", cc_addresses: null, bcc_addresses: null, body_text: `Plain ${number}`, body_html: null,
  raw_size: 1, created_at: "", mdn_requested: null, ...more,
});
const pdf = (more: Partial<Wire.Attachment> = {}): Wire.Attachment => ({ id: "f1", part_id: "2", email_id: "m1", filename: "plan.pdf", mime_type: "application/pdf", size: 2048, content_id: null, ...more });

type Answers = NonNullable<Parameters<typeof fakeMailSource>[0]>;
const Stack = createNativeStackNavigator<ReaderParams & { Before: undefined }>();

async function open(mails: Wire.Email[], { answers = {}, attachments = [], ports = {} }: { answers?: Answers; attachments?: Wire.Attachment[]; ports?: ReaderPorts } = {}) {
  const fake = fakeMailSource({
    ListAccounts: () => [account("a", { email: "me@example.com" })],
    GetEmail: (id) => ({ email: mails.find((mail) => mail.id === id) as Wire.Email, attachments }),
    ListThread: () => mails,
    ListFolders: () => [folder("a-archive", "a", "Archive")],
    ListEmailLabels: () => [],
    ListLabels: () => [],
    SearchContacts: () => [],
    IsThreadMuted: () => false,
    GetAppSetting: () => null,
    SetAppSetting: () => null,
    ...answers,
  });
  const store = createMailStore(fake.source, { clock: manualClock(), network: fakeNetwork().port });
  const navigation = createNavigationContainerRef<ReaderParams & { Before: undefined }>();
  function Screens() {
    const reader = useReaderScreens();
    return (
      <Stack.Navigator>
        <Stack.Screen name="Before">{() => null}</Stack.Screen>
        {reader}
      </Stack.Navigator>
    );
  }
  const view = await render(
    <SafeAreaProvider initialMetrics={initialWindowMetrics}>
      <ThemeProvider storage={createMemoryThemeStorage()}>
        <MailStoreProvider store={store}>
          <MailNoticeProvider>
            <ReaderPortsProvider value={ports}>
              <NavigationContainer ref={navigation}>
                <Screens />
              </NavigationContainer>
            </ReaderPortsProvider>
          </MailNoticeProvider>
        </MailStoreProvider>
      </ThemeProvider>
    </SafeAreaProvider>,
  );
  await act(async () => {
    navigation.navigate("MailMessage", { emailId: mails[0]?.id ?? "m1" });
    await settle();
  });
  return { ...fake, navigation, view };
}
/** An answer that waits until the test gives it. */
function later<T>() {
  let give = (_value: T) => {};
  const promise = new Promise<T>((resolve) => {
    give = resolve;
  });
  return { promise, give: (value: T) => act(async () => (give(value), settle())) };
}
const press = async (target: Parameters<typeof fireEvent.press>[0]) => {
  await fireEvent.press(target);
  await act(settle);
};
const pageOf = () => screen.getByTestId("mail-html-body").props.page as { id: string; html: string; pictures: boolean };

/** Answers the dialogs of the system with the button of this name. */
const answerDialogs = (...names: string[]) =>
  jest.spyOn(Alert, "alert").mockImplementation((_title, _message, buttons) => {
    const name = names.shift();
    buttons?.find(({ text }) => text === name)?.onPress?.();
  });

beforeEach(() => {
  jest.clearAllMocks();
  mockPlatform.translates = false;
  mockOffline.mockImplementation(async ({ kind, html, blockImages }) =>
    kind === "body" ? { html: `<safe>${html}`, blockedCount: blockImages ? 2 : 0, trackersBlocked: 1, trackerDomains: ["t.example"] } : kind === "segments" ? { segments: ["Hallo"] } : { html: "<print>" },
  );
  mockPrint.mockResolvedValue(undefined);
});
afterEach(() => {
  jest.useRealTimers();
  jest.restoreAllMocks();
});

describe("the text of a message", () => {
  test("HTML is shown only after it was made safe, with pictures blocked until they are allowed", async () => {
    await open([full(1, { body_html: "<p>raw</p>" })]);
    expect(mockOffline).toHaveBeenCalledWith(expect.objectContaining({ kind: "body", html: "<p>raw</p>", blockImages: true, blockTrackers: true }));
    expect(pageOf()).toEqual({ id: "m1", html: "<safe><p>raw</p>", pictures: false });
    expect(screen.getByText("1 tracker blocked: t.example")).toBeTruthy();
    await press(screen.getByTestId("mail-show-pictures"));
    expect(mockOffline).toHaveBeenLastCalledWith(expect.objectContaining({ blockImages: false }));
    expect(pageOf().pictures).toBe(true);
  });

  test("a message that cannot be made safe is shown as plain text, never raw", async () => {
    mockOffline.mockRejectedValue(new Error("timeout"));
    await open([full(1, { body_html: "<p>raw</p>" })]);
    expect(screen.queryByTestId("mail-html-body")).toBeNull();
    expect(screen.getByText("Plain 1")).toBeTruthy();
    expect(screen.getByText(/could not be shown safely/)).toBeTruthy();
  });

  test("the view grows with its page, and news of another message changes nothing", async () => {
    await open([full(1, { body_html: "<p>raw</p>" })]);
    const view = () => screen.getByTestId("mail-html-body");
    await fireEvent(view(), "height", { nativeEvent: { id: "m9", height: 900 } });
    expect(view()).toHaveStyle({ height: 100 });
    await fireEvent(view(), "height", { nativeEvent: { id: "m1", height: 700 } });
    expect(view()).toHaveStyle({ height: 700 });
    await fireEvent(view(), "height", { nativeEvent: { id: "m1", height: 90_000 } });
    expect(view()).toHaveStyle({ height: 50_000 });
    await fireEvent(view(), "failed", { nativeEvent: { id: "m1" } });
    expect(screen.getByText("Plain 1")).toBeTruthy();
  });

  test("a tapped link opens only when it is secure", async () => {
    const openURL = jest.spyOn(Linking, "openURL").mockResolvedValue(undefined);
    const compose = jest.fn();
    await open([full(1, { body_html: "<p>raw</p>" })], { ports: { compose } });
    const tap = async (url: string) => {
      await fireEvent(screen.getByTestId("mail-html-body"), "link", { nativeEvent: { id: "m1", url } });
      await act(settle);
    };
    await tap("http://example.com/x");
    expect(openURL).not.toHaveBeenCalled();
    await press(screen.getByText("Copy link"));
    expect(Clipboard.setStringAsync).toHaveBeenCalledWith("http://example.com/x");
    await tap("javascript:alert(1)");
    await tap("file:///etc/hosts");
    expect(openURL).not.toHaveBeenCalled();
    await tap("https://example.com/x");
    expect(openURL).toHaveBeenCalledWith("https://example.com/x");
    await tap("mailto:ada@example.com");
    expect(compose).toHaveBeenCalledWith({ kind: "new", accountId: "a", to: "ada@example.com" });
  });

  test("a message without HTML shows its text, or the snippet", async () => {
    await open([full(1, { body_text: null, snippet: "Only this" })]);
    expect(screen.getByTestId("mail-plain-body")).toHaveTextContent("Only this");
    expect(mockOffline).not.toHaveBeenCalled();
  });
});

describe("a conversation", () => {
  test("shows all messages oldest first and reads another one when it is opened", async () => {
    const mails = [full(3), full(1), full(2)];
    const { called } = await open(mails);
    expect(screen.getAllByTestId(/^mail-message-/).map(({ props }) => props.testID)).toEqual(["mail-message-m1", "mail-message-m2", "mail-message-m3"]);
    expect(screen.queryByText("Plain 1")).toBeNull();
    await press(screen.getByTestId("mail-message-m1"));
    expect(screen.getByText("Plain 1")).toBeTruthy();
    expect(called("GetEmail")).toContainEqual(["m1"]);
    await press(screen.getByTestId("mail-message-m1"));
    expect(screen.queryByText("Plain 1")).toBeNull();
  });

  test("offers the older unread messages and opens them together", async () => {
    await open([full(9), ...[1, 2, 3, 4, 5, 6, 7].map((number) => full(number, { is_read: false }))]);
    expect(screen.queryByText("Plain 1")).toBeNull();
    await press(screen.getByText("Open 2 older unread messages"));
    expect(screen.getByText("Plain 1")).toBeTruthy();
    expect(screen.queryByTestId("mail-open-older")).toBeNull();
  });

  test("keeps the open message when the others cannot be loaded", async () => {
    await open([full(1)], { answers: { ListThread: () => Promise.reject(new Error("offline")) } });
    expect(screen.getByText("Plain 1")).toBeTruthy();
    expect(screen.getByText(/other messages of this conversation/)).toBeTruthy();
  });

  test("a failed message can be tried again, and a lost sign-in says so", async () => {
    let error: Error | null = new MailError("IO", "disk");
    const answers: Answers = { GetEmail: () => (error ? Promise.reject(error) : Promise.resolve({ email: full(1), attachments: [] })) };
    await open([full(1)], { answers });
    expect(screen.queryByText("disk")).toBeNull();
    error = null;
    await press(screen.getByText("Try again"));
    expect(screen.getByText("Plain 1")).toBeTruthy();
  });

  test("names the account that has to sign in again", async () => {
    let expired = true;
    let refused = true;
    const answers: Answers = {
      GetEmail: () => (expired ? Promise.reject(new MailError("MAIL_AUTH_REQUIRED", "x")) : Promise.resolve({ email: full(1), attachments: [] })),
      ReconnectAccount: () => {
        if (refused) return Promise.reject(new MailError("IO", "no"));
        expired = false;
        return Promise.resolve(null);
      },
    };
    const { called } = await open([full(1)], { answers });
    expect(screen.getByText(/me@example.com has to be connected again/)).toBeTruthy();
    await press(screen.getByText("Sign in again"));
    expect(screen.getByText(/could not be connected/)).toBeTruthy();
    refused = false;
    await press(screen.getByText("Sign in again"));
    expect(called("ReconnectAccount")).toEqual([["a"], ["a"]]);
    expect(screen.getByText("Plain 1")).toBeTruthy();
  });
});

describe("the buttons", () => {
  test("an archived message leaves at once and is moved only when the undo is over", async () => {
    const { called, navigation } = await open([full(1)]);
    jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate", "queueMicrotask"] });
    await press(screen.getByTestId("mail-action-archive"));
    expect(navigation.getCurrentRoute()?.name).toBe("Before");
    expect(called("MoveEmail")).toEqual([]);
    await act(async () => void jest.advanceTimersByTime(UNDO_MS));
    await act(settle);
    expect(called("MoveEmail")).toEqual([["m1", "a-archive"]]);
  });

  test("a second tap archives nothing twice, and a message closed meanwhile stays closed", async () => {
    const folders = later<Wire.Folder[]>();
    const { called, navigation } = await open([full(1)], { answers: { ListFolders: () => folders.promise } });
    jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate", "queueMicrotask"] });
    await press(screen.getByTestId("mail-action-archive"));
    await press(screen.getByTestId("mail-action-archive"));
    await act(async () => navigation.navigate("MailAddress", { accountId: "a", address: "ada@example.com" }));
    await folders.give([folder("a-archive", "a", "Archive")]);
    expect(navigation.getCurrentRoute()?.name).toBe("MailAddress");
    await act(async () => void jest.advanceTimersByTime(UNDO_MS));
    await act(settle);
    expect(called("MoveEmail")).toEqual([["m1", "a-archive"]]);
  });

  test("leaving the app ends the time to undo, and the undo is gone", async () => {
    const listeners: ((state: AppStateStatus) => void)[] = [];
    jest.spyOn(AppState, "addEventListener").mockImplementation((_type, listener) => {
      listeners.push(listener);
      return { remove() {} } as ReturnType<typeof AppState.addEventListener>;
    });
    const { called } = await open([full(1)]);
    await press(screen.getByTestId("mail-action-delete"));
    expect(screen.getByText("Undo")).toBeTruthy();
    await act(async () => {
      for (const listener of listeners) listener("background");
      await settle();
    });
    expect(called("DeleteEmail")).toEqual([["m1"]]);
    expect(screen.queryByText("Undo")).toBeNull();
  });

  test("an undone delete deletes nothing", async () => {
    const { called } = await open([full(1)]);
    jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate", "queueMicrotask"] });
    await press(screen.getByTestId("mail-action-delete"));
    await press(screen.getByText("Undo"));
    await act(async () => void jest.advanceTimersByTime(UNDO_MS * 2));
    await act(settle);
    expect(called("DeleteEmail")).toEqual([]);
  });

  test("without a trash folder it asks before it deletes for good", async () => {
    const alert = answerDialogs("Delete for good");
    const { called } = await open([full(1)], { answers: { DeleteEmail: () => Promise.reject(new MailError("MAIL_NO_TRASH", "x")) } });
    jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate", "queueMicrotask"] });
    await press(screen.getByTestId("mail-action-delete"));
    await act(async () => void jest.advanceTimersByTime(UNDO_MS));
    await act(settle);
    expect(alert).toHaveBeenCalledTimes(1);
    expect(called("PermanentDeleteEmail")).toEqual([["m1"]]);
  });

  test("an action that nobody carries out is not offered", async () => {
    await open([full(1)]);
    expect(screen.queryByTestId("mail-action-reply")).toBeNull();
    expect(screen.queryByTestId("mail-action-forward")).toBeNull();
    expect(screen.getByTestId("mail-action-star")).toBeTruthy();
  });

  test("a failed composer and a failed star say so", async () => {
    const compose = jest.fn(() => Promise.reject(new Error("x")));
    await open([full(1)], { ports: { compose }, answers: { ToggleStar: () => Promise.reject(new Error("x")) } });
    await press(screen.getByTestId("mail-action-reply"));
    expect(compose).toHaveBeenCalledWith(expect.objectContaining({ kind: "reply", all: false }));
    expect(screen.getByText("The reply could not be started.")).toBeTruthy();
    await press(screen.getByTestId("mail-action-star"));
    expect(screen.getByText("The star could not be changed.")).toBeTruthy();
  });

  test("the order of the buttons is the one of the settings", async () => {
    await open([full(1)], { answers: { GetAppSetting: (key) => (key === "toolbar_config" ? JSON.stringify({ primary: ["delete", "print", "pop-out", "nonsense"], overflow: [] }) : null) } });
    expect(screen.getAllByTestId(/^mail-action-/).map(({ props }) => props.testID)).toEqual(["mail-action-delete", "mail-action-print"]);
    await press(screen.getByTestId("mail-action-print"));
    expect(mockOffline).toHaveBeenLastCalledWith(expect.objectContaining({ kind: "print", subject: "Subject 1" }));
    expect(mockPrint).toHaveBeenCalledWith("<print>", "Subject 1");
  });

  test("another part of mail hears what is open until it closes", async () => {
    const closed = jest.fn();
    const opened = jest.fn(() => closed);
    const { view } = await open([full(1)], { ports: { opened } });
    expect(opened).toHaveBeenCalledWith(expect.objectContaining({ id: "m1" }));
    await view.unmount();
    expect(closed).toHaveBeenCalledTimes(1);
  });
});

/** Chooses from a menu of the system, which draws its entries itself. */
const choose = async (menu: string, label: string) => {
  await fireEvent(screen.getByTestId(menu), "pressAction", { nativeEvent: { event: label } });
  await act(settle);
};

describe("menus", () => {
  test("a conversation is muted and unmuted with a word, and a failure says so", async () => {
    let fails = false;
    const { called } = await open([full(1)], { answers: { IsThreadMuted: () => true, MuteThread: () => (fails ? Promise.reject(new Error("x")) : null) } });
    await choose("mail-more", "Unmute conversation");
    expect(called("UnmuteThread")).toEqual([["a", "<m1@example.com>"]]);
    expect(screen.getByText("Conversation unmuted")).toBeTruthy();
    fails = true;
    await choose("mail-more", "Mute conversation");
    expect(screen.getByText("The conversation could not be muted or unmuted.")).toBeTruthy();
  });

  test("a message is marked unread and closed", async () => {
    const { called, navigation } = await open([full(1)]);
    await choose("mail-more", "Mark as unread");
    expect(called("MarkUnread")).toEqual([["m1"]]);
    expect(navigation.getCurrentRoute()?.name).toBe("Before");
  });

  test("pin, snooze, remind and delegate do what they say", async () => {
    const snooze = jest.fn();
    const remind = jest.fn();
    const { called, navigation } = await open([full(1)], { ports: { snooze, remind } });
    await choose("mail-more", "Pin");
    await choose("mail-more", "Unpin");
    expect([called("PinEmail"), called("UnpinEmail")]).toEqual([[["m1"]], [["m1"]]]);
    await choose("mail-more", "Snooze");
    await choose("mail-more", "Remind me");
    expect([snooze.mock.calls, remind.mock.calls]).toEqual([[["m1"]], [["m1"]]]);
    await choose("mail-more", "Delegate");
    expect(navigation.getCurrentRoute()?.name).toBe("MailDelegate");
  });

  test("a hidden button comes back with the undo", async () => {
    await open([full(1)]);
    await choose("mail-action-star", "Hide this button");
    expect(screen.queryByTestId("mail-action-star")).toBeNull();
    await press(screen.getByText("Undo"));
    expect(screen.getByTestId("mail-action-star")).toBeTruthy();
    await choose("mail-action-star", "Move to the menu");
    expect(screen.queryByTestId("mail-action-star")).toBeNull();
    await choose("mail-more", "Customize buttons");
    expect(screen.getByTestId("mail-toolbar-sheet")).toBeTruthy();
  });

  test("the undo of one button leaves the others where they were put since", async () => {
    let stored: string | null = null;
    await open([full(1)], { answers: { GetAppSetting: () => stored, SetAppSetting: (_key, value) => ((stored = JSON.stringify(value)), null) } });
    await choose("mail-action-star", "Hide this button");
    await choose("mail-action-archive", "Move to the menu");
    await press(screen.getByText("Undo"));
    expect(screen.getByTestId("mail-action-star")).toBeTruthy();
    expect(screen.queryByTestId("mail-action-archive")).toBeNull();
  });

  test("the buttons are never saved over an order that was not read, and a failed save is taken back", async () => {
    let answer: () => Promise<null> = () => Promise.reject(new Error("offline"));
    const { called } = await open([full(1)], { answers: { GetAppSetting: () => answer(), SetAppSetting: () => Promise.reject(new Error("offline")) } });
    await choose("mail-action-star", "Hide this button");
    expect(called("SetAppSetting")).toEqual([]);
    expect(screen.getByText("The setting could not be saved.")).toBeTruthy();
    answer = () => Promise.resolve(null);
    await choose("mail-action-star", "Hide this button");
    expect(called("SetAppSetting")).toHaveLength(1);
    expect(screen.getByTestId("mail-action-star")).toBeTruthy();
  });

  test("changes of the buttons are saved one after the other", async () => {
    const first = later<null>();
    const answers = [first.promise, Promise.resolve(null)];
    const { called } = await open([full(1)], { answers: { SetAppSetting: () => answers.shift() ?? null } });
    await choose("mail-action-star", "Hide this button");
    await choose("mail-action-archive", "Move to the menu");
    expect(screen.queryByTestId("mail-action-archive")).toBeNull();
    expect(called("SetAppSetting")).toHaveLength(1);
    await first.give(null);
    expect(called("SetAppSetting")).toHaveLength(2);
  });

  test("the view menu changes the colors and the pictures", async () => {
    await open([full(1, { body_html: "<p>raw</p>" })]);
    const before = mockOffline.mock.calls.at(-1)?.[0].isDark;
    await choose("mail-view", "Dark background");
    expect(mockOffline).toHaveBeenLastCalledWith(expect.objectContaining({ isDark: !before }));
    await choose("mail-view", "Show pictures (2 blocked)");
    expect(pageOf().pictures).toBe(true);
    await choose("mail-view", "Show pictures");
    expect(pageOf().pictures).toBe(false);
  });

  test("the AI summary and category are shown and put away", async () => {
    await open([full(1)], { answers: { GetEmailSummary: () => ({ summary: "In short" }) as never, ClassifyEmail: () => ({ category: "promotion" }) as never } });
    await choose("mail-assistant", "Summarize");
    expect(screen.getByText("In short")).toBeTruthy();
    await press(screen.getByText("Summary"));
    expect(screen.queryByText("In short")).toBeNull();
    await choose("mail-assistant", "Classify");
    expect(screen.getByText("Classified as Promotion")).toBeTruthy();
    await press(screen.getByText("Dismiss"));
    expect(screen.queryByText("Classified as Promotion")).toBeNull();
  });

  test("an answer that comes after the message was closed opens nothing", async () => {
    let answer = (_draft: { draft: string }) => {};
    const compose = jest.fn();
    const { navigation } = await open([full(1)], { ports: { compose }, answers: { GetReplyDraft: () => new Promise((resolve) => (answer = resolve as typeof answer)) } });
    await press(screen.getByTestId("mail-action-reply-ai"));
    await act(async () => {
      navigation.goBack();
      await settle();
      answer({ draft: "late" });
      await settle();
    });
    expect(compose).not.toHaveBeenCalled();
  });

  test("a label is removed, and comes back with the undo", async () => {
    let labels = [{ id: "l1", account_id: "a", name: "Work", color: "#ff0000", created_at: "" }];
    const all = labels;
    const { called } = await open([full(1)], {
      answers: {
        ListEmailLabels: () => labels,
        RemoveLabelFromEmail() {
          labels = [];
          return null;
        },
        AddLabelToEmail() {
          labels = all;
          return null;
        },
      },
    });
    await fireEvent(screen.getByLabelText("Work"), "pressAction", { nativeEvent: { event: "Remove the label Work" } });
    await act(settle);
    expect(screen.queryByLabelText("Work")).toBeNull();
    await press(screen.getByText("Undo"));
    expect(called("AddLabelToEmail")).toEqual([["m1", "l1"]]);
    expect(screen.getByLabelText("Work")).toBeTruthy();
  });
});

describe("the head of a message", () => {
  test("names the sender and every recipient, and a tap opens the address", async () => {
    const { navigation } = await open([full(1, { to_addresses: '["me@example.com","Ada <ada@example.com>"]', cc_addresses: '["bob@example.com"]' })]);
    for (const shown of ["sender@example.com", "me@example.com", "Ada <ada@example.com>", "bob@example.com", "To", "Cc"]) expect(screen.getByText(shown)).toBeTruthy();
    await press(screen.getByText("Ada <ada@example.com>"));
    expect(navigation.getCurrentRoute()).toMatchObject({ name: "MailAddress", params: { accountId: "a", address: "ada@example.com" } });
  });

  test("a tap copies the subject", async () => {
    await open([full(1)]);
    await press(screen.getByTestId("mail-subject"));
    expect(Clipboard.setStringAsync).toHaveBeenCalledWith("Subject 1");
    expect(screen.getByText("Subject copied")).toBeTruthy();
  });

  test("a lookalike address is marked and explained", async () => {
    await open([full(1, { from_address: "pay@xn--pple-43d.com" })]);
    await press(screen.getByTestId("mail-lookalike"));
    expect(screen.getByText(/may imitate an address you know/)).toBeTruthy();
  });
});

describe("translation", () => {
  const AUTOMATIC: Answers = { GetAppSetting: (key) => (key === "translation_config" ? JSON.stringify({ provider: "byok", defaultTargetLang: "en" }) : null) };
  test("knows the language of a message that is only HTML", async () => {
    mockPlatform.translates = true;
    mockOffline.mockImplementation(async ({ kind }) => (kind === "segments" ? { segments: ["안녕하세요 반갑습니다", "여러분"] } : { html: "x", blockedCount: 0, trackersBlocked: 0, trackerDomains: [] }));
    mockTranslate.mockResolvedValue({ segments: ["Hello", "you"], from: "ko" });
    await open([full(1, { body_text: "", body_html: "<p>안녕</p>", snippet: "" })]);
    await choose("mail-assistant", "Translate");
    expect(mockTranslate).toHaveBeenLastCalledWith(["안녕하세요 반갑습니다", "여러분"], "ko", "en");
  });

  test("is not offered where the phone cannot translate", async () => {
    await open([full(1)]);
    await choose("mail-assistant", "Translate");
    expect(mockTranslate).not.toHaveBeenCalled();
  });

  test("says what went wrong, and remembers another language", async () => {
    mockPlatform.translates = true;
    const { called } = await open([full(1, { body_text: "Bonjour tout le monde" })], { answers: AUTOMATIC });
    mockTranslate.mockRejectedValueOnce(Object.assign(new Error("raw"), { code: "TRANSLATION_UNAVAILABLE" }));
    await choose("mail-assistant", "Translate");
    expect(screen.getByText("This phone cannot translate that language.")).toBeTruthy();
    mockTranslate.mockResolvedValueOnce({ segments: ["x"], from: "en" });
    await choose("mail-assistant", "Translate");
    expect(screen.getByText("This message is already in that language.")).toBeTruthy();
    mockTranslate.mockResolvedValue({ segments: ["Hello everybody"], from: "fr" });
    await choose("mail-assistant", "Translate");
    expect(screen.getByTestId("mail-plain-body")).toHaveTextContent("Hello everybody");
    expect(screen.getByText("Translated from French to English")).toBeTruthy();
    await fireEvent(screen.getByLabelText("Translate into"), "pressAction", { nativeEvent: { event: "Korean" } });
    await act(settle);
    expect(mockTranslate).toHaveBeenLastCalledWith(["Bonjour tout le monde"], "en", "ko");
    expect(called("SetAppSetting").at(-1)?.[1]).toMatchObject({ provider: "byok", defaultTargetLang: "ko" });
  });
});

test("a forward and a reply to everybody start in the composer with their message", async () => {
  const compose = jest.fn();
  await open([full(1)], { ports: { compose } });
  await press(screen.getByTestId("mail-action-forward"));
  await press(screen.getAllByLabelText("Forward").at(0) as never);
  await press(screen.getAllByLabelText("Reply all").at(0) as never);
  expect(compose.mock.calls.map(([{ kind, all, email }]) => [kind, all, email.id])).toEqual([
    ["forward", undefined, "m1"],
    ["forward", undefined, "m1"],
    ["reply", true, "m1"],
  ]);
});

test("the card of an invitation stands above the text", async () => {
  await open([full(1)], { ports: { invite: ({ email }) => <Text>{`Invitation in ${email.id}`}</Text> } });
  expect(screen.getByText("Invitation in m1")).toBeTruthy();
});

test("only the first tracker domains are named", async () => {
  mockOffline.mockResolvedValue({ html: "", blockedCount: 0, trackersBlocked: 5, trackerDomains: ["a.com", "b.com", "c.com", "d.com", "e.com"] });
  await open([full(1, { body_html: "<p>raw</p>" })]);
  expect(screen.getByText("5 trackers blocked: a.com, b.com, c.com +2 more")).toBeTruthy();
});

describe("attachments", () => {
  test("a file is downloaded when it is opened, and not before", async () => {
    const { called, handed } = await open([full(1)], { attachments: [pdf()], answers: { DownloadAttachment: () => "token-1" } });
    expect(screen.getByText("1 attachment")).toBeTruthy();
    expect(called("DownloadAttachment")).toEqual([]);
    await press(screen.getByText("Open"));
    expect(called("DownloadAttachment")).toEqual([["a", 1, "a-inbox", "2", "plan.pdf"]]);
    expect(handed).toEqual([["token-1", "open", "plan.pdf"]]);
  });

  test("a dangerous file is opened only after a yes", async () => {
    answerDialogs("Cancel", "Open anyway");
    const { called } = await open([full(1)], { attachments: [pdf({ filename: "report.exe.pdf" })], answers: { DownloadAttachment: () => "t" } });
    await press(screen.getByText("Open"));
    expect(called("DownloadAttachment")).toEqual([]);
    await press(screen.getByText("Open"));
    expect(called("DownloadAttachment")).toHaveLength(1);
  });

  test("a file is not asked about twice, nor after its message was closed", async () => {
    const questions = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
    await open([full(1)], { attachments: [pdf({ filename: "report.exe.pdf" })] });
    await press(screen.getByText("Open"));
    await press(screen.getByText("Open"));
    expect(questions).toHaveBeenCalledTimes(1);
  });

  test("a refused type of a closed message asks nothing", async () => {
    const questions = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
    const download = later<string>();
    const { source, navigation } = await open([full(1)], { attachments: [pdf()], answers: { DownloadAttachment: () => download.promise } });
    jest.spyOn(source, "handOff").mockRejectedValue(new MailError("MAIL_ATTACHMENT_BLOCKED", "x", { saveInstead: true }));
    await press(screen.getByText("Open"));
    await act(async () => navigation.goBack());
    await download.give("t");
    expect(questions).not.toHaveBeenCalled();
  });

  test("a refused type can be saved instead, without a second download", async () => {
    answerDialogs("Save");
    const { source, called } = await open([full(1)], { attachments: [pdf()], answers: { DownloadAttachment: () => "t" } });
    const handOff = jest.spyOn(source, "handOff").mockImplementation(async (_token, action) => {
      if (action === "open") throw new MailError("MAIL_ATTACHMENT_BLOCKED", "x", { saveInstead: true });
      return true;
    });
    await press(screen.getByText("Open"));
    expect(handOff).toHaveBeenLastCalledWith("t", "save", "plan.pdf");
    expect(called("DownloadAttachment")).toHaveLength(1);
    expect(screen.getByText("Saved plan.pdf")).toBeTruthy();
  });

  test("a failed save says so and claims nothing", async () => {
    await open([full(1)], { attachments: [pdf()], answers: { DownloadAttachment: () => Promise.reject(new Error("x")) } });
    await press(screen.getByLabelText("Save plan.pdf"));
    expect(screen.getByText("The attachment could not be saved.")).toBeTruthy();
    expect(screen.queryByText(/^Saved/)).toBeNull();
  });

  test("a picture is fetched on a tap", async () => {
    await open([full(1)], { attachments: [pdf({ filename: "cat.png", mime_type: "image/png" })], answers: { DownloadAttachment: () => "t" } });
    await press(screen.getByText("Show picture"));
    expect(screen.getByLabelText("cat.png")).toHaveProp("source", { uri: "data:image/png;base64,AQID" });
  });
});

describe("protected messages", () => {
  const CIPHER = "-----BEGIN PGP MESSAGE-----";
  test("asks for the passphrase, tries again and shows the text in place of the body", async () => {
    const { called } = await open([full(1, { body_text: CIPHER, body_html: "<p>raw</p>" })], {
      answers: {
        DecryptEmailPgp({ passphrase }) {
          if (passphrase === undefined) throw new MailError("MAIL_PGP_PASSPHRASE_REQUIRED", "x");
          if (passphrase !== "right") throw new MailError("MAIL_PGP_PASSPHRASE_INCORRECT", "x");
          return { plaintext: "the secret" } as never;
        },
      },
    });
    expect(called("DecryptEmailPgp")).toEqual([]);
    await press(screen.getByTestId("mail-decrypt-pgp"));
    const submit = async (text: string) => {
      await fireEvent.changeText(screen.getByTestId("mail-passphrase"), text);
      await press(screen.getByText("Decrypt"));
    };
    await submit("wrong");
    expect(screen.getByText("This passphrase does not open your key.")).toBeTruthy();
    await submit("right");
    expect(screen.getByTestId("mail-plain-body")).toHaveTextContent("the secret");
    expect(screen.queryByTestId("mail-html-body")).toBeNull();
  });

  test.each([
    [{ valid: true, trusted: true, signer_matches_from: true, signer_email: "ada@example.com" }, "Signed by ada@example.com"],
    [{ valid: true, trusted: true, signer_matches_from: false, signer_email: "eve@example.com" }, "Signed by eve@example.com, who is not the sender"],
    [{ valid: true, trusted: false }, /nobody you trust/],
    [{ valid: false }, "The signature is not valid."],
  ])("an S/MIME signature %#", async (answer, words) => {
    await open([full(1, { body_text: "multipart/signed" })], { answers: { VerifyEmailSmime: () => answer as never } });
    await press(screen.getByTestId("mail-verify-smime"));
    expect(screen.getByText(words)).toBeTruthy();
  });
});

describe("around the message", () => {
  test("a quick reply stays in its conversation, and a failed one keeps its text", async () => {
    let fails = true;
    const { called } = await open([full(1, { to_addresses: "me@example.com, ada@example.com" })], {
      answers: {
        GetReplyContext: () => ({ original_message_id: "<m1@example.com>", original_references: "<m0>" }) as Wire.ReplyContext,
        SendEmail: () => (fails ? Promise.reject(new Error("x")) : ({ status: "sent" } as never)),
      },
    });
    await press(screen.getByTestId("mail-quick-reply"));
    await fireEvent.changeText(screen.getByTestId("mail-quick-reply-text"), "On my way");
    await press(screen.getByLabelText("Reply all"));
    expect(screen.getByTestId("mail-quick-reply-text")).toHaveProp("value", "On my way");
    fails = false;
    await press(screen.getByLabelText("Reply all"));
    expect(called("SendEmail").at(-1)).toEqual([
      { account_id: "a", to: ["sender@example.com", "ada@example.com"], subject: "Re: Subject 1", body_text: "On my way", in_reply_to: "<m1@example.com>", references: "<m0> <m1@example.com>" },
    ]);
    expect(screen.getByText("Reply sent")).toBeTruthy();
    expect(screen.getByText("Quick reply")).toBeTruthy();
  });

  test("a read receipt is sent only on a tap", async () => {
    const { called } = await open([full(1, { mdn_requested: "sender@example.com" })]);
    expect(called("SendMdnReceipt")).toEqual([]);
    await press(screen.getByText("Send receipt"));
    expect(called("SendMdnReceipt")).toEqual([[{ emailId: "m1", accountId: "a" }]]);
    expect(screen.queryByTestId("mail-receipt")).toBeNull();
  });

  test("a note is saved when its field is left, and an unchanged one is not", async () => {
    const { called } = await open([full(1)], { answers: { GetEmailNote: () => ({ body: "call back", updated_at: "" }) } });
    await fireEvent(screen.getByTestId("mail-note"), "blur");
    await act(settle);
    expect(called("SetEmailNote")).toEqual([]);
    await fireEvent.changeText(screen.getByTestId("mail-note"), "call Tuesday");
    await fireEvent(screen.getByTestId("mail-note"), "blur");
    await act(settle);
    expect(called("SetEmailNote")).toEqual([["m1", "call Tuesday"]]);
  });

  test("a note that is being saved while the message closes is saved once, and later words come last", async () => {
    const first = later<null>();
    const answers = [first.promise, Promise.resolve(null)];
    const { called, navigation } = await open([full(1)], { answers: { GetEmailNote: () => ({ body: "a", updated_at: "" }), SetEmailNote: () => answers.shift() ?? null } });
    await fireEvent.changeText(screen.getByTestId("mail-note"), "ab");
    await fireEvent(screen.getByTestId("mail-note"), "blur");
    await fireEvent.changeText(screen.getByTestId("mail-note"), "abc");
    await fireEvent(screen.getByTestId("mail-note"), "blur");
    await act(async () => navigation.goBack());
    expect(called("SetEmailNote")).toEqual([["m1", "ab"]]);
    await first.give(null);
    expect(called("SetEmailNote")).toEqual([["m1", "ab"], ["m1", "abc"]]);
  });

  test("AI answers only when asked, and its settings are one tap away", async () => {
    const assistantSettings = jest.fn();
    const { called } = await open([full(1)], { ports: { assistantSettings, compose: jest.fn() }, answers: { GetReplyDraft: () => Promise.reject(new MailError("MAIL_AI_NOT_CONFIGURED", "raw")) } });
    expect(called("GetReplyDraft")).toEqual([]);
    await press(screen.getByTestId("mail-action-reply-ai"));
    expect(screen.queryByText("raw")).toBeNull();
    await press(screen.getByText("Open AI settings"));
    expect(assistantSettings).toHaveBeenCalledTimes(1);
  });

  test("a language that is always translated is translated on the phone, where the phone can", async () => {
    mockPlatform.translates = true;
    mockTranslate.mockResolvedValue({ segments: ["Hello"], from: "ko" });
    await open([full(1, { body_text: "안녕하세요 반갑습니다 여러분", body_html: "<p>안녕</p>" })], {
      answers: { GetAppSetting: (key) => (key === "translation_config" ? JSON.stringify({ alwaysTranslateFrom: ["ko"], defaultTargetLang: "en" }) : null) },
    });
    expect(mockTranslate).toHaveBeenCalledWith(["Hallo"], "ko", "en");
    expect(mockOffline).toHaveBeenLastCalledWith(expect.objectContaining({ kind: "body", translation: ["Hello"] }));
    await press(screen.getByLabelText("Close the translation"));
    expect(mockOffline).toHaveBeenLastCalledWith(expect.not.objectContaining({ translation: ["Hello"] }));
  });
});

test.each([
  ["translation is switched off", { provider: "skip" }, "안녕하세요 반갑습니다 여러분", "<p>x</p>"],
  ["it is the own language", { defaultTargetLang: "ko" }, "안녕하세요 반갑습니다 여러분", "<p>x</p>"],
  ["the language is not known", {}, "안녕", "<p>x</p>"],
  ["the message is long", {}, "안녕하세요 반갑습니다 여러분", "x".repeat(9_000)],
])("nothing is translated by itself when %s", async (_why, config, body_text, body_html) => {
  mockPlatform.translates = true;
  await open([full(1, { body_text, body_html })], { answers: { GetAppSetting: (key) => (key === "translation_config" ? JSON.stringify({ alwaysTranslateFrom: ["ko"], defaultTargetLang: "en", ...config }) : null) } });
  expect(mockTranslate).not.toHaveBeenCalled();
});

describe("the sheets", () => {
  const go = async (navigation: Awaited<ReturnType<typeof open>>["navigation"], to: () => void) =>
    act(async () => {
      expect(navigation.isReady()).toBe(true);
      to();
      await settle();
    });

  test("a sender is blocked after a yes and the time to undo", async () => {
    answerDialogs("Block sender");
    const { called, navigation } = await open([full(1)]);
    await go(navigation, () => navigation.navigate("MailAddress", { accountId: "a", address: "sender@example.com" }));
    jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate", "queueMicrotask"] });
    await press(screen.getByTestId("mail-block"));
    expect(called("BlockSender")).toEqual([]);
    await act(async () => void jest.advanceTimersByTime(UNDO_MS));
    await act(settle);
    expect(called("BlockSender")).toEqual([["a", "sender@example.com", true]]);
  });

  test("an address is copied, written to and searched for", async () => {
    const compose = jest.fn();
    const search = jest.fn();
    const { navigation } = await open([full(1)], { ports: { compose, search } });
    const use = async (label: string) => {
      await go(navigation, () => navigation.navigate("MailAddress", { accountId: "a", address: "sender@example.com" }));
      await press(screen.getByText(label));
      expect(navigation.getCurrentRoute()?.name).toBe("MailMessage");
    };
    await use("Copy address");
    expect(Clipboard.setStringAsync).toHaveBeenCalledWith("sender@example.com");
    await use("Write a message");
    expect(compose).toHaveBeenCalledWith({ kind: "new", accountId: "a", to: "sender@example.com" });
    await use("Search messages from this address");
    expect(search).toHaveBeenCalledWith("from:sender@example.com");
  });

  test("a priority that is not saved jumps back", async () => {
    const contact = { id: "c1", email: "Sender@example.com", is_vip: false } as Wire.Contact;
    const { navigation } = await open([full(1)], { answers: { SearchContacts: () => [contact], ToggleVip: () => Promise.reject(new Error("x")) } });
    await go(navigation, () => navigation.navigate("MailAddress", { accountId: "a", address: "sender@example.com" }));
    await press(screen.getByTestId("mail-vip"));
    expect(screen.getByTestId("mail-vip")).not.toBeChecked();
    expect(screen.getByText("The priority could not be changed.")).toBeTruthy();
  });

  test("a label is found by its name and added", async () => {
    const labels = ["Work", "Family"].map((name) => ({ id: name, account_id: "a", name, color: "#f00", created_at: "" }));
    const { called, navigation } = await open([full(1)], { answers: { ListLabels: () => labels } });
    await go(navigation, () => navigation.navigate("MailLabels", { emailId: "m1", accountId: "a" }));
    await fireEvent.changeText(screen.getByTestId("mail-label-filter"), "FAM");
    expect(screen.queryByText("Work")).toBeNull();
    await press(screen.getByText("Family"));
    expect(called("AddLabelToEmail")).toEqual([["m1", "Family"]]);
    expect(navigation.getCurrentRoute()?.name).toBe("MailMessage");
  });

  test("two taps on a label add it once and close only the sheet", async () => {
    const added = later<null>();
    const labels = [{ id: "Work", account_id: "a", name: "Work", color: "#f00", created_at: "" }];
    const { called, navigation } = await open([full(1)], { answers: { ListLabels: () => labels, AddLabelToEmail: () => added.promise } });
    await go(navigation, () => navigation.navigate("MailLabels", { emailId: "m1", accountId: "a" }));
    await press(screen.getByText("Work"));
    await press(screen.getByText("Work"));
    await go(navigation, () => navigation.goBack());
    await added.give(null);
    expect(called("AddLabelToEmail")).toHaveLength(1);
    expect(navigation.getCurrentRoute()?.name).toBe("MailMessage");
  });

  test("labels that cannot be loaded say so and can be tried again", async () => {
    let fails = true;
    const labels = [{ id: "Work", account_id: "a", name: "Work", color: "#f00", created_at: "" }];
    const { navigation } = await open([full(1)], { answers: { ListLabels: () => (fails ? Promise.reject(new Error("offline")) : labels) } });
    await go(navigation, () => navigation.navigate("MailLabels", { emailId: "m1", accountId: "a" }));
    expect(screen.getByText("The labels could not be loaded.")).toBeTruthy();
    fails = false;
    await press(screen.getByText("Try again"));
    expect(screen.getByText("Work")).toBeTruthy();
  });

  test("a message is delegated to one address, and a failure keeps what was typed", async () => {
    let fails = true;
    const { called, navigation } = await open([full(1)], { answers: { DelegateEmail: () => (fails ? Promise.reject(new Error("x")) : null) } });
    await go(navigation, () => navigation.navigate("MailDelegate", { emailId: "m1", accountId: "a" }));
    await fireEvent.changeText(screen.getByTestId("mail-delegate-to"), "ada");
    await press(screen.getByTestId("mail-delegate-send"));
    expect(called("DelegateEmail")).toEqual([]);
    await fireEvent.changeText(screen.getByTestId("mail-delegate-to"), "ada@example.com");
    await press(screen.getByTestId("mail-delegate-send"));
    expect(screen.getByTestId("mail-delegate-to")).toHaveProp("value", "ada@example.com");
    fails = false;
    await press(screen.getByTestId("mail-delegate-send"));
    expect(called("DelegateEmail").at(-1)).toEqual([{ emailId: "m1", accountId: "a", delegateTo: "ada@example.com", note: "" }]);
    expect(navigation.getCurrentRoute()?.name).toBe("MailMessage");
  });

  test("the sheet of the buttons lists every button of a phone once", async () => {
    const { navigation } = await open([full(1)]);
    await go(navigation, () => navigation.navigate("MailToolbar"));
    expect(within(screen.getByTestId("mail-toolbar-sheet")).getAllByTestId(/^mail-place-/)).toHaveLength(12);
  });
});
