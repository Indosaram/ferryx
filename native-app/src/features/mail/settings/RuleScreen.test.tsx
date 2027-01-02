import { NavigationContainer } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";
import { act, fireEvent, render, screen } from "@testing-library/react-native";
import { Alert, type AlertButton } from "react-native";
import { SafeAreaProvider, initialWindowMetrics } from "react-native-safe-area-context";

import { settle } from "../../../connection/testing/fakes";
import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { MailError, MailStoreProvider, type MailStore, type Wire } from "../data";
import { account, fakePhoneMail, folder } from "../data/testing";
import { MailNoticeProvider } from "../reader/Notices";
import { RuleScreen } from "./RuleScreen";
import { RulesScreen } from "./RulesScreen";
import { rulesWords as say } from "./words/rules";

type Answers = NonNullable<Parameters<typeof fakePhoneMail>[0]>;
type StackParams = { MailRules: undefined; MailRule: { accountId: string; ruleId?: string } };

const Stack = createNativeStackNavigator<StackParams>();

const rule = (id: string, name: string, more: Partial<Wire.MailRule> = {}): Wire.MailRule => ({
  id,
  account_id: "a",
  name,
  priority: 0,
  is_enabled: true,
  conditions: [{ field: "from", operator: "contains", value: "acme.com" }],
  actions: [{ type: "move_to_folder", value: "Receipts" }],
  stop_processing: false,
  created_at: "2027-01-01T00:00:00Z",
  updated_at: "2027-01-01T00:00:00Z",
  ...more,
});

const screened = (email: string, status: Wire.ScreenedSender["status"] = "pending"): Wire.ScreenedSender => ({
  account_id: "a",
  sender_email: email,
  sender_name: null,
  status,
  first_email_id: null,
  first_seen_at: "2027-01-01T00:00:00Z",
  decided_at: null,
  email_count: 1,
  latest_subject: null,
  latest_date: null,
  latest_email_id: null,
});

function createStore(mail: ReturnType<typeof fakePhoneMail>, accounts: readonly Wire.AccountSummary[]): MailStore {
  const snapshot = { value: accounts, error: null, reading: false };
  return {
    source: mail.phone,
    accounts: { get: () => snapshot, subscribe: () => () => {}, refresh: async () => undefined },
    onEvent: (listener) => mail.phone.subscribe(listener),
  } as unknown as MailStore;
}

async function openRules(answers: Answers = {}, accounts = [account("a")], initialRoute: keyof StackParams = "MailRules", ruleParams?: StackParams["MailRule"]) {
  const mail = fakePhoneMail({
    ListAccounts: () => [...accounts],
    ListFolders: () => [folder("in", "a", "Inbox"), { ...folder("rec", "a", "Custom"), name: "Receipts" }],
    ListMailRules: () => [],
    ListScreenedSenders: () => [],
    GetAppSetting: () => "false",
    ...answers,
  });
  const store = createStore(mail, accounts);
  render(
    <SafeAreaProvider initialMetrics={initialWindowMetrics}>
      <ThemeProvider storage={createMemoryThemeStorage()}>
        <MailStoreProvider store={store}>
          <MailNoticeProvider>
            <NavigationContainer>
              <Stack.Navigator initialRouteName={initialRoute}>
                <Stack.Screen name="MailRules" component={RulesScreen as never} />
                <Stack.Screen name="MailRule" component={RuleScreen as never} initialParams={ruleParams} />
              </Stack.Navigator>
            </NavigationContainer>
          </MailNoticeProvider>
        </MailStoreProvider>
      </ThemeProvider>
    </SafeAreaProvider>,
  );
  await act(settle);
  return { mail };
}

async function choose(testID: string, actionName: string) {
  await fireEvent(screen.getByTestId(testID), "accessibilityAction", { nativeEvent: { actionName } });
  await act(settle);
}

test("toggles, reorders and deletes rules, rolling back on failure", async () => {
  const ask = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  let failToggle = true;
  const { mail } = await openRules({
    ListMailRules: () => [rule("r1", "First"), rule("r2", "Second")],
    UpdateMailRule: () => {
      if (failToggle) throw new MailError("FAIL", "no");
      return rule("r1", "First", { is_enabled: false });
    },
  });

  await choose("rule-r1", say.actions.disable);
  expect(screen.getByText("First")).toBeTruthy();

  failToggle = false;
  await choose("rule-r1", say.actions.disable);
  expect(mail.called("UpdateMailRule")).toContainEqual([{ id: "r1", is_enabled: false }]);

  await choose("rule-r2", say.actions.moveUp);
  expect(mail.called("ReorderMailRules")).toEqual([["a", ["r2", "r1"]]]);

  await choose("rule-r1", say.actions.delete);
  const buttons = ask.mock.calls[0]?.[2] as AlertButton[];
  await act(async () => buttons[1]?.onPress?.());
  await act(settle);
  expect(mail.called("DeleteMailRule")).toEqual([["r1"]]);
  expect(screen.queryByTestId("rule-r1")).toBeNull();
  ask.mockRestore();
});

test("validates a new rule and creates it disabled when turned off", async () => {
  const { mail } = await openRules(
    {
      CreateMailRule: (req) => ({ ...rule("created-1", req.name), conditions: req.conditions, actions: req.actions, stop_processing: Boolean(req.stop_processing) }),
    },
    [account("a")],
    "MailRule",
    { accountId: "a" },
  );

  fireEvent.press(screen.getByTestId("rule-save"));
  await act(settle);
  expect(mail.called("CreateMailRule")).toEqual([]);

  fireEvent.changeText(screen.getByTestId("rule-name"), "Acme");
  fireEvent.changeText(screen.getByTestId("condition-value-0"), "acme.com");
  fireEvent.changeText(screen.getByTestId("action-folder-0"), "Receipts");
  fireEvent.press(screen.getByTestId("rule-enabled"));
  fireEvent.press(screen.getByTestId("rule-save"));
  await act(settle);

  expect(mail.called("CreateMailRule")).toEqual([
    [
      {
        account_id: "a",
        name: "Acme",
        conditions: [{ field: "from", operator: "contains", value: "acme.com" }],
        actions: [{ type: "move_to_folder", value: "Receipts" }],
        stop_processing: false,
      },
    ],
  ]);
  expect(mail.called("UpdateMailRule")).toEqual([[{ id: "created-1", is_enabled: false }]]);
});

test("rolls back a failed gatekeeper toggle and approves a pending sender", async () => {
  const { mail } = await openRules({
    ListScreenedSenders: (_accountId, status) => (status === "pending" ? [screened("new@example.com")] : []),
    SetGatekeeperEnabled: () => {
      throw new MailError("FAIL", "no");
    },
  });

  fireEvent.press(screen.getByTestId("gatekeeper-switch"));
  await act(settle);
  expect(screen.getByTestId("gatekeeper-switch").props.accessibilityState.checked).toBe(false);

  await choose("sender-new@example.com", say.gatekeeper.approve);
  expect(mail.called("ApproveSender")).toEqual([["a", "new@example.com"]]);
});
