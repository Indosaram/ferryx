import { type NavigationProp, useNavigation } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { usePhoneData, useSignedIn } from "../features/account/AccountProvider";
import { type AccountParams, useAccountScreens, useSignInScreens } from "../features/account/screens";
import { type MachineParams, useMachineScreens } from "../features/machines/screens";
import { type HomeParams, MachineWorktrees, useHomeScreens } from "../features/home/screens";
import { SessionTerminal } from "../features/terminal/SessionTerminal";
import { type TerminalParams, useTerminalScreens } from "../features/terminal/screens";
import { useWorktreeScreens, type WorktreeScreensOptions } from "../features/worktrees/screens";
import { internalBuild } from "../internalBuild";
import { BuildInfoScreen } from "../screens/BuildInfoScreen";
import { strings } from "../strings";
import { Row, RowGroup, useStackOptions } from "../ui";
import { type GalleryParams, useGalleryScreens } from "../ui/gallery/screens";

export type RootStackParamList = GalleryParams & AccountParams & MachineParams & HomeParams & TerminalParams;

const Stack = createNativeStackNavigator<RootStackParamList>();

/** What shows an open session: plan todo 15 adds `chat`. */
const SESSION: WorktreeScreensOptions = { contents: { terminal: SessionTerminal } };

/** Signed out, the app starts with the sign-in; signed in, with the worktrees of all computers. `notices`: what the start could not carry over. */
export function RootStack({ notices }: { notices: readonly string[] }) {
  const signedIn = useSignedIn();
  const signIn = useSignInScreens(notices, <WithoutAccount />);
  const home = useHomeScreens(signedIn ? notices : [], SESSION);
  const worktrees = useWorktreeScreens(SESSION);
  const machines = useMachineScreens({ notices: [], Content: MachineWorktrees });
  const account = useAccountScreens();
  const terminal = useTerminalScreens();
  const internal = useInternalScreens();
  return (
    <Stack.Navigator screenOptions={useStackOptions()}>
      {/* Another key closes every screen of the account that is gone. */}
      <Stack.Group navigationKey={signedIn ? "signed-in" : "signed-out"}>
        {signedIn ? null : signIn}
        {home}
        {worktrees}
        {machines}
        {signedIn ? account : null}
        {terminal}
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
      {gallery}
    </>
  );
}

/** What works before the sign-in: computers that were paired without an account. */
function WithoutAccount() {
  const navigation = useNavigation<NavigationProp<RootStackParamList>>();
  const paired = usePhoneData((data) => data.hosts().length);
  const say = strings.account;
  if (paired === 0 && !internalBuild()) return null;
  return (
    <RowGroup>
      {paired > 0 ? (
        <Row testID="paired-computers" icon="computer" title={say.signIn.pairedComputers} detail={say.signIn.pairedDetail(paired)} opens onPress={() => navigation.navigate("Home")} />
      ) : null}
      {internalBuild() ? <Row testID="open-build-info" icon="settings" title={say.buildInfo} opens onPress={() => navigation.navigate("BuildInfo")} /> : null}
    </RowGroup>
  );
}
