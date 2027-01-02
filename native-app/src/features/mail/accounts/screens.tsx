import { createNativeStackNavigator, type NativeStackScreenProps } from "@react-navigation/native-stack";
import type { ComponentType } from "react";
import { View } from "react-native";

import type { ProviderId } from "../../../../../ui/src/mail/common/mail/mail_onboarding_config";
import { strings } from "../../../strings";
import { Loading, Screen, space, useSheetOptions } from "../../../ui";
import { useMailStoreNow, usePhoneMailNow } from "../data";
import { AccountScreen } from "./AccountScreen";
import { AddedScreen } from "./AddedScreen";
import { CredentialsScreen } from "./CredentialsScreen";
import { ExchangeScreen } from "./ExchangeScreen";
import { MailScreen } from "./MailScreen";
import { ProviderPicker } from "./ProviderPicker";
import { SetupStep } from "./SetupStep";
import { SignInScreen } from "./SignInScreen";
import { TourSheet } from "./TourSheet";

export type MailAccountParams = {
  Mail: undefined;
  MailAdd: undefined;
  MailSignIn: { provider: "gmail" | "outlook" };
  MailCredentials: { provider: ProviderId };
  MailExchange: undefined;
  /** `folders` is false when the first look at the new account's folders failed. */
  MailAdded: { account: string; folders: boolean };
  MailAccount: { account: string };
  MailTour: undefined;
};

const Stack = createNativeStackNavigator<MailAccountParams>();

/** The screens that need an open mail store wait here while the chosen computer is being reached. */
const opened = <Props extends object>(Body: ComponentType<Props>) =>
  function Opened(props: Props) {
    return useMailStoreNow() ? <Body {...props} /> : <Loading label={strings.mail.preparing} />;
  };
const SignIn = opened(SignInScreen);
const Credentials = opened(CredentialsScreen);
const Exchange = opened(ExchangeScreen);
const Added = opened(AddedScreen);
const Account = opened(AccountScreen);

function AddScreen({ navigation }: NativeStackScreenProps<MailAccountParams, "MailAdd">) {
  return (
    <Screen testID="mail-add-account">
      <View style={{ gap: space.l }}>
        <SetupStep step={1} />
        <ProviderPicker navigation={navigation} />
      </View>
    </Screen>
  );
}

/** Mail works with and without a Ferryx account. `Mailbox` is what an open mailbox shows (plan todo 22). */
export function useMailScreens({ Mailbox }: { Mailbox?: ComponentType } = {}) {
  const sheet = useSheetOptions();
  const say = strings.mail;
  if (!usePhoneMailNow()) return null;
  return (
    <>
      <Stack.Screen name="Mail" options={{ title: say.title }}>
        {(props) => <MailScreen {...props} Mailbox={Mailbox} />}
      </Stack.Screen>
      <Stack.Screen name="MailAdd" component={AddScreen} options={{ title: say.addAccount }} />
      <Stack.Screen name="MailSignIn" component={SignIn} options={{ title: say.addAccount }} />
      <Stack.Screen name="MailCredentials" component={Credentials} options={{ title: say.credentials.title }} />
      <Stack.Screen name="MailExchange" component={Exchange} options={{ title: say.exchange.title }} />
      <Stack.Screen name="MailAdded" component={Added} options={{ title: say.title, headerBackVisible: false, gestureEnabled: false }} />
      <Stack.Screen name="MailAccount" component={Account} options={{ title: say.account.title }} />
      <Stack.Screen name="MailTour" component={TourSheet} options={sheet()} />
    </>
  );
}
