import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { Alert, View } from "react-native";

import { internalBuild } from "../../internalBuild";
import { strings } from "../../strings";
import { haptic, Row, RowGroup, Screen, Sheet, useTheme } from "../../ui";
import { useAccount, usePhoneData } from "./AccountProvider";
import type { AccountEntries, AccountParams } from "./screens";

/** The account and what belongs to it. */
export function AccountSheet({ navigation, entries }: NativeStackScreenProps<AccountParams, "Account"> & { entries: AccountEntries }) {
  const { signOut } = useAccount();
  const { mode } = useTheme();
  const email = usePhoneData((data) => data.accountEmail());
  const say = strings.account;
  const askSignOut = () =>
    Alert.alert(say.signOutQuestion, say.signOutDetail, [
      { text: say.cancel, style: "cancel" },
      {
        text: say.signOut,
        style: "destructive",
        onPress: () => {
          haptic("warning");
          void signOut();
        },
      },
    ]);
  return (
    <Sheet title={say.title} scrolls onClose={navigation.goBack}>
      <Screen testID="account">
        <View>
          <RowGroup>
            <Row testID="account-email" icon="person" title={email ?? say.noEmail} overline={email ? say.signedInAs : undefined} />
          </RowGroup>
          <RowGroup>
            <Row testID="open-theme" icon="palette" title={say.theme} value={say.themeMode[mode]} opens onPress={() => navigation.navigate("Appearance")} />
            <Row testID="open-secrets" icon="lock" title={strings.vault.secrets.title} opens onPress={() => navigation.navigate("Secrets")} />
            {entries.phoneAlerts ? <Row testID="open-alerts" icon="notifications" title={say.phoneAlerts} opens onPress={entries.phoneAlerts} /> : null}
            {entries.addMail ? <Row testID="add-mail" icon="mail" title={say.addMail} opens onPress={entries.addMail} /> : null}
            {internalBuild() ? <Row testID="open-build-info" icon="settings" title={say.buildInfo} opens onPress={() => navigation.navigate("BuildInfo")} /> : null}
          </RowGroup>
          <RowGroup>
            <Row testID="sign-out" icon="undo" title={say.signOut} onPress={askSignOut} />
            <Row testID="open-delete" icon="delete" title={say.remove.open} opens onPress={() => navigation.navigate("DeleteAccount")} />
          </RowGroup>
        </View>
      </Screen>
    </Sheet>
  );
}
