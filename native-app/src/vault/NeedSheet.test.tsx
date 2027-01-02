import { NavigationContainer } from "@react-navigation/native";
import { fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import { SafeAreaProvider, initialWindowMetrics } from "react-native-safe-area-context";

import { createMemoryThemeStorage, ThemeProvider } from "../ui";
import { NeedSheet } from "./NeedSheet";
import { type Vault, useVault } from "./VaultProvider";
import type { Approval, Listing } from "./wire";

jest.mock("./VaultProvider", () => ({ useVault: jest.fn() }));

type Props = Parameters<typeof NeedSheet>[0];

const approval: Approval = {
  id: "need-1",
  principal: "agent-1",
  kind: { kind: "need", title: "Stripe", itemKind: "api_key", reason: "Billing", hosts: [] },
  text: "{}",
};

const listing: Listing = {
  approvals: [approval],
  texts: new Map([["need-1", "{}"]]),
  items: [],
  machines: {},
  approvers: ["phone-1"],
};

const makeVault = (fulfill = jest.fn(async () => undefined)): Vault => ({
  machine: "account:studio",
  name: "Studio",
  approvals: { fulfill } as unknown as Vault["approvals"],
  listing,
  connected: true,
});

afterEach(() => jest.resetAllMocks());

test("typed input stays when the vault disconnects and submits after reconnecting", async () => {
  const goBack = jest.fn();
  const navigation = { goBack } as unknown as Props["navigation"];
  const route = { key: "VaultNeed-1", name: "VaultNeed", params: { machine: "account:studio", approval: "need-1" } } as unknown as Props["route"];
  const tree = () => (
    <SafeAreaProvider initialMetrics={initialWindowMetrics}>
      <ThemeProvider storage={createMemoryThemeStorage()}>
        <NavigationContainer>
          <NeedSheet navigation={navigation} route={route} />
        </NavigationContainer>
      </ThemeProvider>
    </SafeAreaProvider>
  );

  jest.mocked(useVault).mockReturnValue(makeVault());
  const { rerender } = await render(tree());

  await fireEvent.changeText(screen.getByTestId("vault-need-title"), "Stripe Live");
  await fireEvent.changeText(screen.getByTestId("vault-need-value"), "sk_live_123");

  jest.mocked(useVault).mockReturnValue(null);
  await rerender(tree());

  expect(screen.getByTestId("vault-need")).toBeTruthy();
  expect(screen.getByTestId("vault-need-title").props.value).toBe("Stripe Live");
  expect(screen.getByTestId("vault-need-value").props.value).toBe("sk_live_123");

  const fulfill = jest.fn(async () => undefined);
  jest.mocked(useVault).mockReturnValue(makeVault(fulfill));
  await rerender(tree());

  await fireEvent.press(screen.getByTestId("vault-need-save"));
  await waitFor(() => expect(fulfill).toHaveBeenCalledTimes(1));
  expect(goBack).toHaveBeenCalledTimes(1);
});
