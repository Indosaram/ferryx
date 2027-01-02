import { createNavigationContainerRef, NavigationContainer } from "@react-navigation/native";
import { createNativeStackNavigator, type NativeStackNavigationOptions } from "@react-navigation/native-stack";
import { act, fireEvent, render, screen } from "@testing-library/react-native";
import { Alert, type AlertButton } from "react-native";
import { SafeAreaProvider, initialWindowMetrics } from "react-native-safe-area-context";

import { settle } from "../../../connection/testing/fakes";
import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { MailError, MailStoreProvider, type MailStore, type Wire } from "../data";
import { account, fakeMailSource } from "../data/testing";
import type { MailParams } from "../lists/params";
import { MailNoticeProvider } from "../reader/Notices";
import { hasRichHtml, htmlToText, resolvedBody, SignatureScreen, textToHtml } from "./SignatureScreen";
import { SignaturesScreen } from "./SignaturesScreen";
import { TemplateScreen } from "./TemplateScreen";
import { TemplatesScreen } from "./TemplatesScreen";
import { signatureWords as say } from "./words/signatures";

type Answers = NonNullable<Parameters<typeof fakeMailSource>[0]>;
const Stack = createNativeStackNavigator<MailParams>();

const sig = (id: string, more: Partial<Wire.Signature> = {}): Wire.Signature => ({
  id,
  account_id: "a",
  name: `Sig ${id}`,
  body_html: "<p>Best,<br>Alex</p>",
  body_text: "Best,\nAlex",
  is_default: false,
  created_at: "",
  updated_at: "",
  ...more,
});

const tpl = (id: string, more: Partial<Wire.EmailTemplate> = {}): Wire.EmailTemplate => ({
  id,
  name: `Tpl ${id}`,
  subject: "Hello",
  body_html: "<p>Hi there</p>",
  body_text: "Hi there",
  created_at: "",
  updated_at: "",
  ...more,
});

async function openScreen(initialRouteName: "MailSignatures" | "MailTemplates", answers: Answers = {}, accounts: Wire.AccountSummary[] = [account("a"), account("b")]) {
  const mail = fakeMailSource(answers);
  const store = {
    source: mail.source,
    accounts: {
      get: () => ({ value: accounts, error: null, reading: false }),
      subscribe: () => () => {},
      refresh: async () => undefined,
    },
  } as unknown as MailStore;
  const navigation = createNavigationContainerRef<MailParams>();
  await render(
    <SafeAreaProvider initialMetrics={initialWindowMetrics}>
      <ThemeProvider storage={createMemoryThemeStorage()}>
        <MailStoreProvider store={store}>
          <MailNoticeProvider>
            <NavigationContainer ref={navigation}>
              <Stack.Navigator initialRouteName={initialRouteName}>
                <Stack.Screen name="MailSignatures" component={SignaturesScreen} />
                <Stack.Screen name="MailSignature" component={SignatureScreen} />
                <Stack.Screen name="MailTemplates" component={TemplatesScreen} />
                <Stack.Screen name="MailTemplate" component={TemplateScreen} />
              </Stack.Navigator>
            </NavigationContainer>
          </MailNoticeProvider>
        </MailStoreProvider>
      </ThemeProvider>
    </SafeAreaProvider>,
  );
  await act(settle);
  return {
    mail,
    settled: () => act(settle),
    async header(label: string) {
      const { unstable_headerRightItems: right } = navigation.getCurrentOptions() as NativeStackNavigationOptions;
      const button = right?.({ canGoBack: false }).find((item) => "label" in item && item.label === label);
      if (button?.type !== "button") throw new Error(`Missing header button "${label}"`);
      await act(async () => button.onPress());
      await act(settle);
    },
    async choose(testID: string, entry: string) {
      await fireEvent(screen.getByTestId(testID), "accessibilityAction", { nativeEvent: { actionName: entry } });
      await act(settle);
    },
  };
}

describe("plain-text and HTML conversion", () => {
  it("strips scripts and converts breaks to plain text", () => {
    expect(htmlToText("<p>Hello<br>World</p><script>alert(1)</script>")).toBe("Hello\nWorld");
  });

  it("escapes plain text into paragraph HTML", () => {
    expect(textToHtml("A & B\nLine 2\n\n<Next>")).toBe("<p>A &amp; B<br>Line 2</p><p>&lt;Next&gt;</p>");
  });

  it("keeps rich HTML when plain text is unchanged and replaces it when edited", () => {
    const rich = { body_html: '<p><strong>Jane</strong> <a href="https://example.com">site</a></p>', body_text: "Jane site" };
    expect(hasRichHtml(rich)).toBe(true);
    expect(resolvedBody("Jane site", rich)).toEqual(rich);
    expect(resolvedBody("Jane updated", rich)).toEqual({ body_html: "<p>Jane updated</p>", body_text: "Jane updated" });
  });
});

test("signatures retry after a failed load and preserve HTML when only metadata changes", async () => {
  const richHtml = '<p><strong>Work</strong> <a href="https://example.com">web</a></p>';
  let attempt = 0;
  const { mail, settled } = await openScreen("MailSignatures", {
    ListSignatures: () => {
      attempt += 1;
      if (attempt === 1) throw new MailError("UNKNOWN", "offline");
      return [sig("1", { account_id: "a", name: "Work", body_html: richHtml, body_text: "Work web", is_default: false })];
    },
    UpdateSignature: (_id, request) => sig("1", request),
  });

  await fireEvent.press(screen.getByText(say.retry));
  await settled();
  expect(screen.getByTestId("signature-1")).toBeTruthy();

  await fireEvent.press(screen.getByTestId("signature-1"));
  await settled();
  await fireEvent.changeText(screen.getByTestId("signature-name"), "Office");
  await fireEvent.press(screen.getByTestId("signature-default"));
  await fireEvent.press(screen.getByTestId("signature-save"));
  await settled();

  expect(mail.called("UpdateSignature")).toEqual([
    ["1", { account_id: "a", name: "Office", body_html: richHtml, body_text: "Work web", is_default: true }],
  ]);
});

test("failed signature deletion restores the row after confirmation", async () => {
  const ask = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  const { mail, choose, settled } = await openScreen("MailSignatures", {
    ListSignatures: () => [sig("1", { name: "Personal" })],
    DeleteSignature: () => {
      throw new MailError("UNKNOWN", "failed");
    },
  });

  await choose("signature-1", say.delete);
  expect(mail.called("DeleteSignature")).toEqual([]);
  const buttons = ask.mock.calls[0]?.[2] as AlertButton[];
  await act(async () => buttons[1]?.onPress?.());
  await settled();

  expect(mail.called("DeleteSignature")).toEqual([["1"]]);
  expect(screen.getByTestId("signature-1")).toBeTruthy();
  ask.mockRestore();
});

test("templates can be created, edited without losing HTML, and deleted", async () => {
  const ask = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  const richHtml = "<p><em>Thanks</em> for reaching out</p>";
  let list: Wire.EmailTemplate[] = [tpl("1", { name: "Intro", subject: "Welcome", body_html: richHtml, body_text: "Thanks for reaching out" })];
  const { mail, header, choose, settled } = await openScreen("MailTemplates", {
    ListTemplates: () => list,
    CreateTemplate: (request) => {
      const created = tpl("2", request);
      list = [...list, created];
      return created;
    },
    UpdateTemplate: (id, request) => {
      const updated = tpl(id, request);
      list = list.map((item) => (item.id === id ? updated : item));
      return updated;
    },
    DeleteTemplate: (id) => {
      list = list.filter((item) => item.id !== id);
      return null;
    },
  });

  await header(say.templates.add);
  await fireEvent.changeText(screen.getByTestId("template-name"), "Follow up");
  await fireEvent.changeText(screen.getByTestId("template-subject"), "Checking in");
  await fireEvent.changeText(screen.getByTestId("template-body"), "Any news?");
  await fireEvent.press(screen.getByTestId("template-save"));
  await settled();
  expect(mail.called("CreateTemplate")).toEqual([
    [{ name: "Follow up", subject: "Checking in", body_html: "<p>Any news?</p>", body_text: "Any news?" }],
  ]);

  await fireEvent.press(screen.getByTestId("template-1"));
  await settled();
  await fireEvent.changeText(screen.getByTestId("template-subject"), "Updated");
  await fireEvent.press(screen.getByTestId("template-save"));
  await settled();
  expect(mail.called("UpdateTemplate")).toEqual([
    ["1", { name: "Intro", subject: "Updated", body_html: richHtml, body_text: "Thanks for reaching out" }],
  ]);

  await choose("template-2", say.delete);
  const buttons = ask.mock.calls[0]?.[2] as AlertButton[];
  await act(async () => buttons[1]?.onPress?.());
  await settled();
  expect(mail.called("DeleteTemplate")).toEqual([["2"]]);
  expect(screen.queryByTestId("template-2")).toBeNull();
  ask.mockRestore();
});
