import { type NavigationProp, useNavigation } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";
import type { ComponentType } from "react";

import { usePhoneData, useSignedIn } from "../features/account/AccountProvider";
import { type AccountParams, useAccountScreens, useSignInScreens } from "../features/account/screens";
import { type BrowserParams, useBrowserScreens } from "../features/browser/screens";
import { Composer } from "../features/chat/composer";
import { OpenTerminalProvider } from "../features/chat/controls/openTerminal";
import { ChatPane } from "../features/chat/transcript/ChatPane";
import { type FilesParams, useFileScreens } from "../features/files/screens";
import { type PreviewParams, usePreviewScreens } from "../features/preview/screens";
import { useAlertTaps } from "../features/alerts/useAlertTaps";
import { type MachineParams, useMachineScreens } from "../features/machines/screens";
import { type HomeParams, MachineWorktrees, useHomeScreens } from "../features/home/screens";
import { type ChatSheetParams, useChatSheets } from "../features/chat/controls/screens";
import { SessionTerminal } from "../features/terminal/SessionTerminal";
import { type TerminalParams, useTerminalScreens } from "../features/terminal/screens";
import { useWorktreeScreens, type WorktreeScreensOptions } from "../features/worktrees/screens";
import type { SessionContentProps } from "../features/worktrees/sessionContent";
import { type MailAccountParams, useMailScreens } from "../features/mail/accounts/screens";
import { useLocalMail, usePhoneMailNow } from "../features/mail/data";
import { internalBuild } from "../internalBuild";
import { BuildInfoScreen } from "../screens/BuildInfoScreen";
import { strings } from "../strings";
import { Row, RowGroup, useStackOptions } from "../ui";
import { type GalleryParams, useGalleryScreens } from "../ui/gallery/screens";
import { useVaultScreens, type VaultParams } from "../vault/screens";

export type RootStackParamList = GalleryParams & AccountParams & MachineParams & HomeParams & FilesParams & PreviewParams & BrowserParams & ChatSheetParams & TerminalParams & MailAccountParams & VaultParams & {
  /** Builds made with EXPO_PUBLIC_FERRYX_MAIL_CHECK only. */
  MailReaderCheck: undefined;
};

const Stack = createNativeStackNavigator<RootStackParamList>();

// Hostile mail for checking the reader on a phone. Every other build leaves the variable out, and the
// bundler then leaves the branch and its module out.
let ReaderCheck: ComponentType | null = null;
if (process.env.EXPO_PUBLIC_FERRYX_MAIL_CHECK) {
  ReaderCheck = (require("../features/mail/reader/check/ReaderCheckScreen") as typeof import("../features/mail/reader/check/ReaderCheckScreen")).ReaderCheckScreen;
}

const Chat = (props: SessionContentProps) => (
  <OpenTerminalProvider value={props.onSwitch ?? null}>
    <ChatPane {...props} composer={Composer} />
  </OpenTerminalProvider>
);
/** What shows an open session. */
const SESSION: WorktreeScreensOptions = { contents: { chat: Chat, terminal: SessionTerminal } };

/** Signed out, the app starts with the sign-in; signed in, with the worktrees of all computers. `notices`: what the start could not carry over. */
export function RootStack({ notices }: { notices: readonly string[] }) {
  const signedIn = useSignedIn();
  const signIn = useSignInScreens(notices, <WithoutAccount />);
  const home = useHomeScreens(signedIn ? notices : [], SESSION);
  const worktrees = useWorktreeScreens(SESSION);
  const machines = useMachineScreens({ notices: [], Content: MachineWorktrees });
  const navigation = useNavigation<NavigationProp<RootStackParamList>>();
  const mail = useMailScreens();
  const account = useAccountScreens({ phoneAlerts: () => navigation.navigate("Alerts"), ...(mail ? { addMail: () => navigation.navigate("Mail") } : {}) });
  const files = useFileScreens();
  const preview = usePreviewScreens();
  const browser = useBrowserScreens();
  const chat = useChatSheets();
  const terminal = useTerminalScreens();
  const vault = useVaultScreens();
  const internal = useInternalScreens();
  useAlertTaps();
  return (
    <Stack.Navigator screenOptions={useStackOptions()}>
      {/* Another key closes every screen of the account that is gone. */}
      <Stack.Group navigationKey={signedIn ? "signed-in" : "signed-out"}>
        {signedIn ? null : signIn}
        {home}
        {worktrees}
        {machines}
        {files}
        {preview}
        {browser}
        {chat}
        {mail}
        {signedIn ? account : null}
        {terminal}
        {vault}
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
      {ReaderCheck ? <Stack.Screen name="MailReaderCheck" component={ReaderCheck} options={{ headerShown: false }} /> : null}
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
        <Row testID="paired-computers" icon="computer" title={say.signIn.pairedComputers} detail={say.signIn.pairedDetail(paired)} opens onPress={() => navigation.navigate("Home")} />
      ) : null}
      {paired > 0 ? <Row testID="open-secrets" icon="lock" title={strings.vault.secrets.title} opens onPress={() => navigation.navigate("Secrets")} /> : null}
      {internalBuild() ? <Row testID="open-build-info" icon="settings" title={say.buildInfo} opens onPress={() => navigation.navigate("BuildInfo")} /> : null}
    </RowGroup>
  );
}
