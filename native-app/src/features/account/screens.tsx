import { createNativeStackNavigator } from "@react-navigation/native-stack";
import type { ReactNode } from "react";

import { strings } from "../../strings";
import { useSheetOptions } from "../../ui";
import { AccountSheet } from "./AccountSheet";
import { AppearanceSheet } from "./AppearanceSheet";
import { CheckEmailScreen } from "./CheckEmailScreen";
import { DeleteAccountSheet } from "./DeleteAccountSheet";
import { SignInScreen } from "./SignInScreen";

export type AccountParams = {
  SignIn: undefined;
  /** `resumed`: the app opens with it, so nothing slides in. */
  CheckEmail: { resumed?: boolean } | undefined;
  Account: undefined;
  Appearance: undefined;
  DeleteAccount: undefined;
  /** Internal builds only. */
  BuildInfo: undefined;
  /** See src/vault. */
  Secrets: undefined;
};

/** Screens of other features that the account opens. Each row is there once its feature is (plan todos 10 and 21). */
export type AccountEntries = { phoneAlerts?: () => void; addMail?: () => void };

const Stack = createNativeStackNavigator<AccountParams>();

/** The screens of a phone without an account. `start` is what works without one. */
export const useSignInScreens = (notices: readonly string[], start: ReactNode) => (
  <>
    <Stack.Screen name="SignIn" options={{ title: "Ferryx" }}>
      {(props) => (
        <SignInScreen {...props} notices={notices}>
          {start}
        </SignInScreen>
      )}
    </Stack.Screen>
    <Stack.Screen name="CheckEmail" component={CheckEmailScreen} options={({ route }) => ({ title: strings.account.signIn.waitingTitle, animation: route.params?.resumed ? "none" : "default" })} />
  </>
);

export function useAccountScreens(entries: AccountEntries = {}) {
  const sheet = useSheetOptions();
  return (
    <>
      <Stack.Screen name="Account" options={sheet({ detents: [0.6, 1] })}>
        {(props) => <AccountSheet {...props} entries={entries} />}
      </Stack.Screen>
      <Stack.Screen name="Appearance" component={AppearanceSheet} options={sheet()} />
      <Stack.Screen name="DeleteAccount" component={DeleteAccountSheet} options={sheet()} />
    </>
  );
}
