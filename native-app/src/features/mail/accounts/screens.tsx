import { createNativeStackNavigator, type NativeStackScreenProps } from "@react-navigation/native-stack";
import type { ComponentType } from "react";
import { View } from "react-native";

import type { ProviderId } from "../../../../../ui/src/mail/common/mail/mail_onboarding_config";
import { strings } from "../../../strings";
import { Loading, Screen, space, useSheetOptions } from "../../../ui";
import { ComposeScreen } from "../compose/ComposeScreen";
import { ScheduledScreen, ScheduledTimeSheet } from "../compose/ScheduledScreen";
import { ComposeLinkSheet, ComposeTemplateSheet, ComposeTimeSheet } from "../compose/sheets";
import { composeWords, scheduledWords } from "../compose/words";
import { useMailStoreNow, usePhoneMailNow } from "../data";
import { FoldersScreen, MoveScreen } from "../lists/FoldersScreen";
import type { MailParams, OpenMailbox } from "../lists/params";
import { SearchScreen } from "../lists/SearchScreen";
import { TimeSheet } from "../lists/TimeSheet";
import { listWords } from "../lists/words";
import { useReaderScreens } from "../reader/screens";
import { AccountScreen } from "./AccountScreen";
import { AddedScreen } from "./AddedScreen";
import { CredentialsScreen } from "./CredentialsScreen";
import { ExchangeScreen } from "./ExchangeScreen";
import { MailAccountsScreen, MailScreen } from "./MailScreen";
import { ProviderPicker } from "./ProviderPicker";
import { SetupStep } from "./SetupStep";
import { SignInScreen } from "./SignInScreen";
import { TourSheet } from "./TourSheet";

export type MailAccountParams = {
  /** Without `open` it is the inbox of every account. */
  Mail: { open: OpenMailbox } | undefined;
  MailAdd: undefined;
  MailSignIn: { provider: "gmail" | "outlook" };
  MailCredentials: { provider: ProviderId };
  MailExchange: undefined;
  /** `folders` is false when the first look at the new account's folders failed. */
  MailAdded: { account: string; folders: boolean };
  MailAccount: { account: string };
  MailTour: undefined;
};

const Stack = createNativeStackNavigator<MailParams>();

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
const Accounts = opened(MailAccountsScreen);
const Folders = opened(FoldersScreen);
const Move = opened(MoveScreen);
const Search = opened(SearchScreen);
const Time = opened(TimeSheet);
const Compose = opened(ComposeScreen);
const Scheduled = opened(ScheduledScreen);
const ScheduledTime = opened(ScheduledTimeSheet);
const ComposeTime = opened(ComposeTimeSheet);
const ComposeLink = opened(ComposeLinkSheet);
const ComposeTemplate = opened(ComposeTemplateSheet);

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

/** Mail works with and without a Ferryx account. The navigator that gets these needs a `MailLayer` above it. */
export function useMailScreens() {
  const sheet = useSheetOptions();
  const reader = useReaderScreens();
  const say = strings.mail;
  if (!usePhoneMailNow()) return null;
  return (
    <>
      <Stack.Screen name="Mail" component={MailScreen} options={{ title: say.title }} />
      <Stack.Screen name="MailFolders" component={Folders} options={{ title: listWords.folders }} />
      <Stack.Screen name="MailAccounts" component={Accounts} options={{ title: listWords.accounts }} />
      <Stack.Screen name="MailSearch" component={Search} options={{ title: listWords.find.title }} />
      <Stack.Screen name="MailMove" component={Move} options={{ title: listWords.actions.move }} />
      <Stack.Screen name="MailTime" component={Time} options={sheet()} />
      <Stack.Screen name="MailCompose" component={Compose} options={{ title: composeWords.title.new }} />
      <Stack.Screen name="MailComposeTime" component={ComposeTime} options={sheet()} />
      <Stack.Screen name="MailComposeLink" component={ComposeLink} options={sheet()} />
      <Stack.Screen name="MailComposeTemplate" component={ComposeTemplate} options={sheet()} />
      <Stack.Screen name="MailScheduled" component={Scheduled} options={{ title: scheduledWords.title }} />
      <Stack.Screen name="MailScheduledTime" component={ScheduledTime} options={sheet()} />
      {reader}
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
