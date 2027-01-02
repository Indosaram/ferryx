import { type NavigationProp, useNavigation } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { usePhoneData, useSignedIn } from "../features/account/AccountProvider";
import { type AccountParams, useAccountScreens, useSignInScreens } from "../features/account/screens";
import { type MachineParams, useMachineScreens } from "../features/machines/screens";
import { type MailAccountParams, useMailScreens } from "../features/mail/accounts/screens";
import { useLocalMail, usePhoneMailNow } from "../features/mail/data";
import { ReaderCheckScreen } from "../features/mail/reader/check/ReaderCheckScreen";
import { internalBuild } from "../internalBuild";
import { BuildInfoScreen } from "../screens/BuildInfoScreen";
import { strings } from "../strings";
import { Row, RowGroup, useStackOptions } from "../ui";
import { type GalleryParams, useGalleryScreens } from "../ui/gallery/screens";

export type RootStackParamList = GalleryParams &
  AccountParams &
  MachineParams &
  MailAccountParams & {
    /** Internal builds only. */
    MailReaderCheck: undefined;
  };

const Stack = createNativeStackNavigator<RootStackParamList>();

/** Signed out, the app starts with the sign-in; signed in, with the computers. `notices`: what the start could not carry over. */
export function RootStack({ notices }: { notices: readonly string[] }) {
  const signedIn = useSignedIn();
  const signIn = useSignInScreens(notices, <WithoutAccount />);
  const machines = useMachineScreens({ notices });
  const navigation = useNavigation<NavigationProp<RootStackParamList>>();
  const mail = useMailScreens();
  const account = useAccountScreens(mail ? { addMail: () => navigation.navigate("Mail") } : {});
  const internal = useInternalScreens();
  return (
    <Stack.Navigator screenOptions={useStackOptions()}>
      {/* Another key closes every screen of the account that is gone. */}
      <Stack.Group navigationKey={signedIn ? "signed-in" : "signed-out"}>
        {signedIn ? null : signIn}
        {machines}
        {mail}
        {signedIn ? account : null}
        {internal}
      </Stack.Group>
    </Stack.Navigator>
  );
}

/** All there is when Rust did not start: without it nothing can be read or connected. */
export function CoreFailureStack() {
  const internal = useInternalScreens();
  return (
    <Stack.Navigator screenOptions={useStackOptions()}>
      {internalBuild() ? internal : <Stack.Screen name="BuildInfo" component={BuildInfoScreen} options={{ title: "Ferryx" }} />}
    </Stack.Navigator>
  );
}

function useInternalScreens() {
  const gallery = useGalleryScreens();
  if (!internalBuild()) return null;
  return (
    <>
      <Stack.Screen name="BuildInfo" component={BuildInfoScreen} options={{ title: strings.account.buildInfo }} />
      <Stack.Screen name="MailReaderCheck" component={ReaderCheckScreen} options={{ headerShown: false }} />
      {gallery}
    </>
  );
}

/** What works before the sign-in: computers that were paired without an account. */
function WithoutAccount() {
  const navigation = useNavigation<NavigationProp<RootStackParamList>>();
  const paired = usePhoneData((data) => data.hosts().length);
  const mail = usePhoneMailNow();
  const { state, unread } = useLocalMail();
  const say = strings.account;
  if (paired === 0 && !mail && !internalBuild()) return null;
  return (
    <RowGroup>
      {mail ? (
        <Row
          testID="phone-mail"
          icon="mail"
          title={state === "ready" || state === "reset" ? strings.mail.open : strings.mail.addAccount}
          detail={strings.mail.openDetail}
          value={unread > 0 ? strings.mail.unread(unread) : undefined}
          opens
          onPress={() => navigation.navigate("Mail")}
        />
      ) : null}
      {paired > 0 ? (
        <Row testID="paired-computers" icon="computer" title={say.signIn.pairedComputers} detail={say.signIn.pairedDetail(paired)} opens onPress={() => navigation.navigate("Machines")} />
      ) : null}
      {internalBuild() ? <Row testID="open-build-info" icon="settings" title={say.buildInfo} opens onPress={() => navigation.navigate("BuildInfo")} /> : null}
    </RowGroup>
  );
}
